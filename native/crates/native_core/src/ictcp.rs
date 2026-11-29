use codecs::color::{CicpColorPrimaries, TransferCharacteristics};
use moxcms::ColorProfile;
use rs_vips::VipsImage as Image;
use rs_vips::enums::{
    BandFormat, Interpretation, OperationMath, OperationMath2, OperationRelational,
};
use rs_vips::voption::{Setter, VOption};

use crate::colour::{self, Linear};
use crate::vips::{self, Result};

/// scRGB to LMS, and LMS after the PQ curve to ICtCp (BT.2100 table 7).
const LMS: [f64; 9] = [
    0.29580935, 0.62310130, 0.08108934, 0.15624898, 0.72732572, 0.11642530, 0.03513566, 0.15657473,
    0.80828961,
];
const ICTCP: [f64; 9] = [
    0.5,
    0.5,
    0.0,
    6610.0 / 4096.0,
    -13613.0 / 4096.0,
    7003.0 / 4096.0,
    17933.0 / 4096.0,
    -17390.0 / 4096.0,
    -543.0 / 4096.0,
];

fn matrix(values: &[f64; 9]) -> Result<Image> {
    Ok(Image::new_matrix_from_array(3, 3, values)?)
}

/// ICtCp for PQ as floats, from scRGB. Stands in for the conversion libvips is yet to release.
fn to_ictcp(scrgb: &Image) -> Result<Image> {
    // BT.709 primaries leave the channels as they are, so this is the PQ curve alone.
    let signal = colour::pq(&scrgb.recomb(&matrix(&LMS)?)?, CicpColorPrimaries::Bt709)?;
    Ok(signal
        .linear(&[1.0 / 65535.0], &[0.0])?
        .recomb(&matrix(&ICTCP)?)?)
}

fn from_ictcp(ictcp: &Image) -> Result<Image> {
    let mut signal = ictcp
        .recomb(&matrix(&ICTCP)?.matrixinvert()?)?
        .linear(&[65535.0], &[0.5])?
        .cast(BandFormat::Ushort)?
        .copy_with_opts(VOption::new().set("interpretation", Interpretation::Rgb16 as i32))?;
    for (tag, value) in [
        ("cicp-colour-primaries", CicpColorPrimaries::Bt709 as i32),
        (
            "cicp-transfer-characteristics",
            TransferCharacteristics::Smpte2084 as i32,
        ),
        ("cicp-matrix-coefficients", 0),
        ("cicp-full-range-flag", 1),
    ] {
        signal.set_int(tag, value)?;
    }
    let mut lms = vips::operation("CICP2scRGB", VOption::new().set("in", &signal))?.copy()?;
    colour::remove_cicp_and_clli(&mut lms)?;
    Ok(lms.recomb(&matrix(&LMS)?.matrixinvert()?)?)
}

/// I as a 16-bit code.
fn codes(intensity: &Image) -> Result<Image> {
    Ok(intensity
        .linear(&[f64::from(u16::MAX)], &[0.5])?
        .cast(BandFormat::Ushort)?)
}

/// A row of the luminance every I code has, with 1.0 at reference white.
fn code_luminance() -> Result<Image> {
    let intensity = Image::identity_with_opts(VOption::new().set("ushort", true))?
        .linear(&[1.0 / f64::from(u16::MAX)], &[0.0])?;
    Ok(from_ictcp(&intensity.bandjoin_const(&[0.0, 0.0])?)?.extract_band(0)?)
}

/// Luminance above `knee` rolls off toward `ceiling`, both relative to reference white: its stops
/// past the knee follow tanh, so they keep 1 - tanh² of their contrast.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shoulder {
    pub knee: f64,
    pub ceiling: f64,
}

impl Shoulder {
    fn apply(&self, luminance: &Image) -> Result<Image> {
        let headroom = (self.ceiling / self.knee).ln();
        let rolled = luminance
            .linear(&[1.0 / self.knee], &[0.0])?
            .math(OperationMath::Log)?
            .linear(&[1.0 / headroom], &[0.0])?
            .math(OperationMath::Tanh)?
            .linear(&[headroom], &[0.0])?
            .math(OperationMath::Exp)?
            .linear(&[self.knee], &[0.0])?;
        Ok(luminance
            .relational_const(OperationRelational::More, &[self.knee])?
            .ifthenelse(&rolled, luminance)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Adjust {
    /// Gain on linear light.
    pub exposure: f64,
    /// Luminance taken off after the gain, with 1.0 at reference white.
    pub black: f64,
    /// Exponent on luminance about reference white.
    pub contrast: f64,
    /// Scale on Ct and Cp.
    pub chroma: f64,
    /// Roll-off of the highlights after the contrast.
    pub shoulder: Option<Shoulder>,
}

impl Adjust {
    /// Maps an I code to its adjusted I: black point, contrast, then the shoulder.
    fn tone_table(&self) -> Result<Image> {
        let mut luminance = code_luminance()?
            .linear(&[1.0], &[-self.black])?
            .clamp_with_opts(VOption::new().set("min", 0.0).set("max", f64::MAX))?
            .math2_const(OperationMath2::Pow, &[self.contrast])?;
        if let Some(shoulder) = &self.shoulder {
            luminance = shoulder.apply(&luminance)?;
        }
        let grey = Image::bandjoin(&[luminance.clone(), luminance.clone(), luminance])?;
        Ok(to_ictcp(&grey)?.extract_band(0)?)
    }

    pub fn apply(&self, linear: &Linear) -> Result<Linear> {
        let scrgb = linear.to(&ColorProfile::new_srgb())?;
        let ictcp = to_ictcp(&scrgb.linear(&[self.exposure], &[0.0])?)?;
        let intensity = codes(&ictcp.extract_band(0)?)?.maplut(&self.tone_table()?)?;
        let chroma = colour::bands(&ictcp, 1, 2)?.linear(&[self.chroma], &[0.0])?;
        let adjusted = from_ictcp(&Image::bandjoin(&[intensity, chroma])?)?;
        Ok(Linear::scrgb(adjusted))
    }
}

/// The luminance every I code has, with 1.0 at reference white.
pub fn luminance() -> Result<Vec<f64>> {
    Ok(vips::read::<f32>(&code_luminance()?)?
        .into_iter()
        .map(f64::from)
        .collect())
}

/// How many pixels of `linear` have each I code after `gain`.
pub fn histogram(linear: &Linear, gain: f64) -> Result<Vec<u32>> {
    let scrgb = linear
        .to(&ColorProfile::new_srgb())?
        .linear(&[gain], &[0.0])?;
    let histogram = codes(&to_ictcp(&scrgb)?.extract_band(0)?)?.hist_find()?;
    // libvips sizes the histogram to the largest code present.
    vips::read(&histogram.cast(BandFormat::Uint)?)
}
