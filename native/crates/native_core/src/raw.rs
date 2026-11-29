use std::path::Path;

use moxcms::ColorProfile;
use rawler::decoders::dng::DngDecoder;
use rawler::decoders::{Decoder, RawDecodeParams};
use rawler::dng::profile_render::GainTable;
use rawler::formats::tiff::GenericTiffReader;
use rawler::formats::tiff::reader::TiffReader;
use rawler::rawsource::RawSource;
use rawler::tags::DngTag;
use rs_vips::VipsImage as Image;
use rs_vips::enums::Interpretation;
use rs_vips::voption::{Setter, VOption};

use crate::colour::{Linear, REFERENCE_WHITE_NITS};
use crate::ictcp::{self, Adjust, Shoulder};
use crate::image::Fit;
use crate::vips::{self, Result};

/// Puts an 18% grey card at 18% of reference white after the contrast: ISO 12232 leaves half a
/// stop above a 100% reflector, and cameras about a third of a stop more.
const GAIN: f64 = 2.37;
const CONTRAST: f64 = 1.2;
const CHROMA: f64 = 1.4;

// The black point is the darkest luminance, capped at a share of the mean.
const BLACK_PERCENTILE: f64 = 0.1;
const BLACK_CAP: f64 = 0.08;

// Exposure rises until the brightest pixels reach `PEAK` or the median `MEDIAN_FLOOR` after the
// contrast, or the mean above the black point reaches `MEAN_FLOOR`, whichever needs most, by at
// most `MAX_LIFT`. Then it falls until no more than the pixels past `WHITE_PERCENTILE` are above
// reference white, but never below the camera's exposure.
const PEAK_PERCENTILE: f64 = 99.9;
const PEAK: f64 = 400.0 / REFERENCE_WHITE_NITS;
const MEAN_FLOOR: f64 = 0.176_776_695_296_636_9; // 2^-2.5
const MEDIAN_FLOOR: f64 = 10.0 / REFERENCE_WHITE_NITS;
const MAX_LIFT: f64 = 16.0;
const WHITE_PERCENTILE: f64 = 75.0;

/// Highlights roll off from reference white toward 1000 nits.
const SHOULDER: Shoulder = Shoulder {
    knee: 1.0,
    ceiling: 1000.0 / REFERENCE_WHITE_NITS,
};

/// The uniform part of a DNG gain table map is the gain all but this percentage of the pixels get.
const UNIFORM_PERCENTILE: f64 = 1.0;

pub(crate) fn is_raw(path: &str) -> bool {
    vips::loader(path).is_some_and(|loader| loader.to_bytes().starts_with(b"VipsForeignLoadDcRaw"))
}

fn load(path: &str) -> Result<Image> {
    Ok(Image::dcrawload_with_opts(
        path,
        VOption::new().set("bitdepth", 16),
    )?)
}

/// `percent` in parts per hundred thousand, so that shares of a pixel count are exact.
fn parts(percent: f64) -> u64 {
    (percent * 1000.0).round() as u64
}

/// The luminance of the first bin by which `percent` of the pixels in `histogram` are counted,
/// given each bin's.
fn percentile(histogram: &[u32], luminance: &[f64], percent: f64) -> f64 {
    let total: u64 = histogram.iter().map(|&count| u64::from(count)).sum();
    let bin = histogram
        .iter()
        .scan(0, |seen, &count| {
            *seen += u64::from(count);
            Some(*seen)
        })
        .position(|seen| seen * 100_000 >= parts(percent) * total)
        .unwrap_or(histogram.len() - 1);
    luminance[bin]
}

/// The DNG gain table map, which ProRAW tone maps with, read without decoding the pixels.
fn gain_table(path: &str) -> Option<GainTable> {
    // A file rawler can't read, even one it panics on, has no table.
    std::panic::catch_unwind(|| {
        let source = RawSource::new_lazy(Path::new(path)).ok()?;
        let tiff = GenericTiffReader::new(&mut source.reader(), 0, 0, None, &[]).ok()?;
        // Only DNG carries one.
        if !tiff.has_entry(DngTag::DNGVersion) {
            return None;
        }
        let image = DngDecoder::new(&source, tiff, rawler::global_loader())
            .and_then(|decoder| decoder.raw_image(&source, &RawDecodeParams::default(), true))
            .ok()?;
        GainTable::new(image.effective_gain_table_map(0)?)
    })
    .ok()
    .flatten()
}

/// The gain `table` gives all but `UNIFORM_PERCENTILE` of `linear` after `baseline`, never below 1.
/// The table reads RIMM, the linear ProPhoto RGB the DNG specification applies it in.
fn uniform_gain(table: &GainTable, linear: &Linear, baseline: f64) -> Result<f64> {
    let rimm = linear
        .to(&ColorProfile::new_pro_photo_rgb())?
        .linear(&[baseline], &[0.0])?;
    let (width, height) = (rimm.get_width() as usize, rimm.get_height() as usize);
    let mut gains: Vec<f32> = vips::read::<f32>(&rimm)?
        .as_chunks::<3>()
        .0
        .iter()
        .enumerate()
        .map(|(index, &rgb)| {
            let u = ((index % width) as f32 + 0.5) / width as f32;
            let v = ((index / width) as f32 + 0.5) / height as f32;
            table.gain(rgb, u, v)
        })
        .collect();
    let rank = (gains.len() as u64 * parts(UNIFORM_PERCENTILE) / 100_000) as usize;
    let (_, gain, _) = gains.select_nth_unstable_by(rank, f32::total_cmp);
    Ok(f64::from(*gain).max(1.0))
}

/// Derives the adjustments from the histogram of I codes of an image already scaled by `gain`,
/// given the luminance of each code.
pub fn analyse(histogram: &[u32], luminance: &[f64], gain: f64) -> Adjust {
    let total: f64 = histogram.iter().map(|&count| f64::from(count)).sum();
    let mean_above = |black: f64| {
        histogram
            .iter()
            .zip(luminance)
            .map(|(&count, &level)| f64::from(count) * (level - black).max(0.0))
            .sum::<f64>()
            / total
    };
    let level = |percent| percentile(histogram, luminance, percent);
    let black = level(BLACK_PERCENTILE).min(BLACK_CAP * mean_above(0.0));
    let above = |percent| level(percent) - black;
    let lift = (PEAK.powf(1.0 / CONTRAST) / above(PEAK_PERCENTILE))
        .max(MEAN_FLOOR / mean_above(black))
        .max(MEDIAN_FLOOR.powf(1.0 / CONTRAST) / above(50.0))
        .clamp(1.0, MAX_LIFT)
        .min((1.0 / above(WHITE_PERCENTILE)).max(1.0));

    Adjust {
        exposure: gain * lift,
        black: black * lift,
        contrast: CONTRAST,
        chroma: CHROMA,
        shoulder: Some(SHOULDER),
    }
}

/// Camera RAW as linear light at the size asked for, and the adjustments its pixels call for.
pub(crate) fn develop(path: &str, size: Option<u32>) -> Result<(Linear, Adjust)> {
    let decoded = load(path)?;
    // The loader's own tag reads as upright once it has decoded the pixels.
    let orientation = decoded.get_int("orientation")?;
    // LibRaw renders linear BT.2020, kept as it is until the adjustments. A monochrome sensor's
    // one band is the grey all three share.
    let mut linear = Linear::with_primaries(
        decoded
            .colourspace(Interpretation::Rgb16)?
            .linear(&[1.0 / 65535.0], &[0.0])?,
        ColorProfile::new_bt2020(),
    );
    let baseline = decoded
        .get_double("raw-baseline-exposure")
        .unwrap_or(0.0)
        .exp2();
    // Only the gain table's uniform part joins the exposure: the rest is ProRAW's local tone map.
    let uniform = match gain_table(path) {
        Some(table) => uniform_gain(&table, &linear, baseline)?,
        None => 1.0,
    };
    let gain = GAIN * baseline * uniform;
    let adjust = analyse(
        &ictcp::histogram(&linear, gain)?,
        &ictcp::luminance()?,
        gain,
    );
    if let Some(scale) = Fit::Outside.scale(&decoded, size) {
        linear = linear.resize(scale)?;
    }
    let linear = linear.map(|image| {
        let mut image = image.copy()?;
        image.set_int("orientation", orientation)?;
        Ok(image)
    })?;
    Ok((linear, adjust))
}

#[cfg(test)]
mod tests {
    use rawler::camera_profile::{GainData, GainTableMap};
    use rs_vips::enums::BandFormat;

    use super::*;

    /// A table indexed by the brightest channel, from `left` to `right` across the image.
    fn table(left: [f32; 2], right: [f32; 2]) -> GainTable {
        GainTable::new(&GainTableMap {
            points: [1, 2, 2],
            spacing: [1.0, 1.0],
            origin: [0.0, 0.0],
            input_weights: [0.0, 0.0, 0.0, 0.0, 1.0],
            gamma: 1.0,
            gain_min: 0.0,
            gain_max: 0.0,
            gains: GainData::F32([left, right].concat()),
        })
        .unwrap()
    }

    /// A grey ramp from black to `top` across 100 pixels, in RIMM.
    fn ramp(top: f32) -> Linear {
        vips::init().unwrap();
        let samples = (0..100).flat_map(|x| [x as f32 / 99.0 * top; 3]).collect();
        Linear::with_primaries(
            vips::owned(samples, 100, 1, 3, BandFormat::Float).unwrap(),
            ColorProfile::new_pro_photo_rgb(),
        )
    }

    #[test]
    fn takes_the_gain_every_pixel_gets() {
        // The upper half of the ramp is past the end of the table.
        let table = table([3.0, 2.0], [3.0, 2.0]);
        assert_eq!(uniform_gain(&table, &ramp(1.0), 1.0).unwrap(), 2.0);
    }

    #[test]
    fn reads_the_table_after_the_exposure() {
        let table = table([3.0, 2.0], [3.0, 2.0]);
        assert_eq!(uniform_gain(&table, &ramp(0.5), 2.0).unwrap(), 2.0);
        assert!(uniform_gain(&table, &ramp(0.5), 1.0).unwrap() > 2.0);
    }

    #[test]
    fn reads_the_table_in_rimm() {
        // sRGB red 0.6 is about 0.32 in RIMM's wider red.
        vips::init().unwrap();
        let red = Linear::with_primaries(
            vips::owned(vec![0.6f32, 0.0, 0.0], 1, 1, 3, BandFormat::Float).unwrap(),
            ColorProfile::new_srgb(),
        );
        let gain = uniform_gain(&table([3.0, 2.0], [3.0, 2.0]), &red, 1.0).unwrap();
        assert!((gain - 2.365).abs() < 0.01, "{gain}");
    }

    #[test]
    fn follows_the_table_across_the_image() {
        // 4 at the left edge to 2 at the right; the second pixel from the right is at 98.5%.
        let gain = uniform_gain(&table([4.0, 4.0], [2.0, 2.0]), &ramp(1.0), 1.0).unwrap();
        assert!((gain - 2.03).abs() < 1e-4, "{gain}");
    }

    #[test]
    fn never_darkens() {
        let table = table([0.5, 0.5], [0.5, 0.5]);
        assert_eq!(uniform_gain(&table, &ramp(1.0), 1.0).unwrap(), 1.0);
    }

    #[test]
    fn derives_the_same_adjustments_at_every_size() {
        vips::init().unwrap();
        for name in ["Panasonic/DMC-GH4/4_3.rw2", "Ricoh/GR3/Ricoh_GR3-450.DNG"] {
            let path = format!(
                "{}/../../../e2e/test-assets/formats/raw/{name}",
                env!("CARGO_MANIFEST_DIR")
            );
            let (_, full) = develop(&path, None).unwrap();
            for size in [Some(256), Some(1440)] {
                assert_eq!(develop(&path, size).unwrap().1, full, "{name} at {size:?}");
            }
        }
    }

    #[test]
    fn finds_no_table_in_a_dng_without_one() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../e2e/test-assets/formats/raw/Ricoh/GR3/Ricoh_GR3-450.DNG"
        );
        assert!(gain_table(path).is_none());
    }
}
