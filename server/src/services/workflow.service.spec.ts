import { WorkflowTrigger } from '@immich/plugin-sdk';
import { BadRequestException } from '@nestjs/common';
import { WorkflowResult, WorkflowType } from 'src/enum.js';
import { Resource } from 'src/resource-paths.js';
import { WorkflowService } from 'src/services/workflow.service.js';
import { factory, newDate, newUuid } from 'test/small.factory.js';
import { ServiceMocks, expectResourceEvents, newTestService } from 'test/utils.js';

const newWorkflow = (overrides: Partial<{ id: string; trigger: WorkflowTrigger }> = {}) => ({
  id: overrides.id ?? newUuid(),
  trigger: overrides.trigger ?? WorkflowTrigger.AssetCreate,
  name: 'My workflow',
  description: null,
  enabled: true,
  logging: false,
  createdAt: newDate(),
  updatedAt: newDate(),
  steps: [{ enabled: true, methodName: 'archive', pluginName: 'core', config: { foo: 'bar' } }],
});

const newPluginMethod = (overrides: Partial<{ id: string; types: WorkflowType[] }> = {}) => ({
  id: overrides.id ?? newUuid(),
  name: 'archive',
  pluginName: 'core',
  types: overrides.types ?? [WorkflowType.AssetV1],
});

describe(WorkflowService.name, () => {
  let sut: WorkflowService;
  let mocks: ServiceMocks;

  beforeEach(() => {
    ({ sut, mocks } = newTestService(WorkflowService));
  });

  describe('getTriggers', () => {
    it('should list every trigger with its supported workflow types', () => {
      const triggers = sut.getTriggers();

      expect(triggers.map(({ trigger }) => trigger)).toEqual(Object.values(WorkflowTrigger));
      expect(triggers).toContainEqual({ trigger: WorkflowTrigger.AssetCreate, types: [WorkflowType.AssetV1] });
    });
  });

  describe('search', () => {
    it('should scope the search to the authenticated user and map the result', async () => {
      const auth = factory.auth();
      const workflow = newWorkflow();
      mocks.workflow.search.mockResolvedValue([workflow]);

      const result = await sut.search(auth, { enabled: true });

      expect(mocks.workflow.search).toHaveBeenCalledWith({ enabled: true, userId: auth.user.id });
      expect(result).toEqual([
        expect.objectContaining({
          id: workflow.id,
          createdAt: workflow.createdAt.toISOString(),
          steps: [{ method: 'core#archive', config: { foo: 'bar' }, enabled: true }],
        }),
      ]);
    });
  });

  describe('get', () => {
    it('should require read access', async () => {
      const auth = factory.auth();
      const id = newUuid();
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set());

      await expect(sut.get(auth, id)).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.workflow.get).not.toHaveBeenCalled();
    });

    it('should throw when the workflow does not exist', async () => {
      const id = newUuid();
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([id]));
      mocks.workflow.get.mockResolvedValue(void 0);

      await expect(sut.get(factory.auth(), id)).rejects.toThrow('Workflow not found');
    });

    it('should return the mapped workflow', async () => {
      const workflow = newWorkflow();
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([workflow.id]));
      mocks.workflow.get.mockResolvedValue(workflow);

      await expect(sut.get(factory.auth(), workflow.id)).resolves.toEqual(
        expect.objectContaining({ id: workflow.id, trigger: WorkflowTrigger.AssetCreate }),
      );
    });
  });

  describe('share', () => {
    it('should expose only the shareable fields', async () => {
      const workflow = newWorkflow();
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([workflow.id]));
      mocks.workflow.get.mockResolvedValue(workflow);

      const result = await sut.share(factory.auth(), workflow.id);

      expect(result).not.toHaveProperty('id');
      expect(result).toEqual(
        expect.objectContaining({ trigger: workflow.trigger, name: workflow.name, description: null }),
      );
    });
  });

  describe('create', () => {
    it('should resolve step methods, persist them for the owner and notify the web', async () => {
      const auth = factory.auth();
      const method = newPluginMethod();
      const workflow = newWorkflow();
      mocks.plugin.getForValidation.mockResolvedValue([method]);
      mocks.workflow.create.mockResolvedValue(workflow);

      const result = await sut.create(auth, {
        trigger: WorkflowTrigger.AssetCreate,
        name: 'My workflow',
        steps: [
          { method: 'core#archive', config: { foo: 'bar' } },
          { method: 'core#archive', config: null, enabled: false },
        ],
      });

      expect(mocks.workflow.create).toHaveBeenCalledWith(
        { trigger: WorkflowTrigger.AssetCreate, name: 'My workflow', ownerId: auth.user.id },
        [
          { enabled: true, config: { foo: 'bar' }, pluginMethodId: method.id },
          { enabled: false, config: null, pluginMethodId: method.id },
        ],
      );
      expect(result.steps).toEqual([]);
      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.workflows()] });
    });

    it('should create a workflow without steps', async () => {
      mocks.plugin.getForValidation.mockResolvedValue([]);
      mocks.workflow.create.mockResolvedValue(newWorkflow());

      await sut.create(factory.auth(), { trigger: WorkflowTrigger.AssetTagged });

      expect(mocks.workflow.create).toHaveBeenCalledWith(expect.anything(), []);
    });

    it('should reject an unknown method', async () => {
      mocks.plugin.getForValidation.mockResolvedValue([newPluginMethod()]);

      await expect(
        sut.create(factory.auth(), {
          trigger: WorkflowTrigger.AssetCreate,
          steps: [{ method: 'core#missing', config: null }],
        }),
      ).rejects.toThrow('Unknown method core#missing');

      expect(mocks.workflow.create).not.toHaveBeenCalled();
      expect(mocks.resource.send).not.toHaveBeenCalled();
    });

    it('should reject a malformed method string', async () => {
      mocks.plugin.getForValidation.mockResolvedValue([newPluginMethod()]);

      await expect(
        sut.create(factory.auth(), {
          trigger: WorkflowTrigger.AssetCreate,
          steps: [{ method: 'not a method', config: null }],
        }),
      ).rejects.toThrow('Unknown method not a method');
    });

    it('should reject a method that is incompatible with the trigger', async () => {
      mocks.plugin.getForValidation.mockResolvedValue([newPluginMethod({ types: [] })]);

      await expect(
        sut.create(factory.auth(), {
          trigger: WorkflowTrigger.AssetCreate,
          steps: [{ method: 'core#archive', config: null }],
        }),
      ).rejects.toThrow('Method "core#archive" is incompatible with workflow trigger: "AssetCreate"');

      expect(mocks.workflow.create).not.toHaveBeenCalled();
    });
  });

  describe('update', () => {
    it('should require update access', async () => {
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set());

      await expect(sut.update(factory.auth(), newUuid(), { name: 'renamed' })).rejects.toBeInstanceOf(
        BadRequestException,
      );

      expect(mocks.workflow.update).not.toHaveBeenCalled();
    });

    it('should update fields without touching steps when none are given', async () => {
      const auth = factory.auth();
      const workflow = newWorkflow();
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([workflow.id]));
      mocks.workflow.get.mockResolvedValue(workflow);
      mocks.workflow.update.mockResolvedValue({ ...workflow, name: 'renamed' });

      const result = await sut.update(auth, workflow.id, { name: 'renamed' });

      expect(mocks.plugin.getForValidation).not.toHaveBeenCalled();
      expect(mocks.workflow.update).toHaveBeenCalledWith(workflow.id, { name: 'renamed' }, undefined);
      expect(result.name).toBe('renamed');
      expectResourceEvents(mocks, { userIds: [auth.user.id], changed: [Resource.workflow({ id: workflow.id })] });
    });

    it('should validate new steps against the current trigger when the trigger is unchanged', async () => {
      const workflow = newWorkflow({ trigger: WorkflowTrigger.AssetTagged });
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([workflow.id]));
      mocks.workflow.get.mockResolvedValue(workflow);
      mocks.plugin.getForValidation.mockResolvedValue([newPluginMethod({ types: [] })]);

      await expect(
        sut.update(factory.auth(), workflow.id, { steps: [{ method: 'core#archive', config: null }] }),
      ).rejects.toThrow('incompatible with workflow trigger: "AssetTagged"');

      expect(mocks.workflow.update).not.toHaveBeenCalled();
    });

    it('should replace the steps with the resolved methods', async () => {
      const workflow = newWorkflow();
      const method = newPluginMethod();
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([workflow.id]));
      mocks.workflow.get.mockResolvedValue(workflow);
      mocks.plugin.getForValidation.mockResolvedValue([method]);
      mocks.workflow.update.mockResolvedValue(workflow);

      await sut.update(factory.auth(), workflow.id, {
        steps: [{ method: 'core#archive', config: null, enabled: false }],
      });

      expect(mocks.workflow.update).toHaveBeenCalledWith(workflow.id, {}, [
        { enabled: false, config: null, pluginMethodId: method.id },
      ]);
    });
  });

  describe('delete', () => {
    it('should require delete access', async () => {
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set());

      await expect(sut.delete(factory.auth(), newUuid())).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.workflow.delete).not.toHaveBeenCalled();
    });

    it('should delete the workflow and notify the web', async () => {
      const auth = factory.auth();
      const id = newUuid();
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([id]));
      mocks.workflow.delete.mockResolvedValue();

      await sut.delete(auth, id);

      expect(mocks.workflow.delete).toHaveBeenCalledWith(id);
      expectResourceEvents(mocks, { userIds: [auth.user.id], deleted: [Resource.workflow({ id })] });
    });
  });

  describe('getLogs', () => {
    it('should map log entries and describe the last step when the run ended early', async () => {
      const id = newUuid();
      const at = newDate();
      const stepLog = {
        id: newUuid(),
        createdAt: at,
        result: WorkflowResult.Halted,
        workflowId: id,
        workflowStepId: newUuid(),
        triggerDataId: newUuid(),
        step: { pluginId: 'core', methodName: 'archive', order: 2 },
      };
      const plainLog = { ...stepLog, id: newUuid(), result: WorkflowResult.Completed, triggerDataId: null, step: null };
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set([id]));
      mocks.workflow.getLogs.mockResolvedValue([stepLog, plainLog]);

      const result = await sut.getLogs(factory.auth(), id, { limit: 10 });

      expect(mocks.workflow.getLogs).toHaveBeenCalledWith(id, { limit: 10 });
      expect(result).toEqual([
        {
          id: stepLog.id,
          at,
          result: WorkflowResult.Halted,
          triggerDataId: stepLog.triggerDataId,
          lastStep: { index: 2, method: 'core#archive' },
        },
        { id: plainLog.id, at, result: WorkflowResult.Completed, triggerDataId: undefined, lastStep: undefined },
      ]);
    });

    it('should require log access', async () => {
      mocks.access.workflow.checkOwnerAccess.mockResolvedValue(new Set());

      await expect(sut.getLogs(factory.auth(), newUuid(), { limit: 10 })).rejects.toBeInstanceOf(BadRequestException);

      expect(mocks.workflow.getLogs).not.toHaveBeenCalled();
    });
  });
});
