// Toast-wrapped actions for per-machine software packs and runbook execution.
import { packsApi } from '#lib/api/packs.js';
import type { InstallPackRequest } from '#lib/api/types/InstallPackRequest.js';
import type { Job } from '#lib/api/types/Job.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
import { attempt, refresh, trackAttemptedJob } from './actions.js';
import { keys } from './query.js';
import { toasts } from './toasts.svelte.js';

type M = Pick<Machine, 'id' | 'name'>;

function refreshMachinePacks(id: string) {
	void refresh(keys.machinePacks(id));
	void refresh(keys.machine(id));
	void refresh(keys.machines);
}

export const installMachinePack = (
	m: M,
	packId: string,
	packName: string,
	req: InstallPackRequest
): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => packsApi.installPack(m.id, packId, req),
		{
			running: `Installing ${packName} on ${m.name}`,
			done: `${packName} installed on ${m.name}`,
			failed: `Couldn’t install ${packName} on ${m.name}`
		},
		{ retryAttempt: () => void installMachinePack(m, packId, packName, req) }
	);

export const uninstallMachinePack = (
	m: M,
	packId: string,
	packName: string
): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => packsApi.uninstallPack(m.id, packId),
		{
			running: `Uninstalling ${packName} from ${m.name}`,
			done: `${packName} uninstalled from ${m.name}`,
			failed: `Couldn’t uninstall ${packName} from ${m.name}`
		},
		{ retryAttempt: () => void uninstallMachinePack(m, packId, packName) }
	);

export const checkMachinePack = (
	m: M,
	packId: string,
	packName: string
): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => packsApi.checkPack(m.id, packId),
		{
			running: `Checking ${packName} on ${m.name}`,
			done: `${packName} health check complete`,
			failed: `Couldn’t check ${packName} on ${m.name}`
		},
		{ retryAttempt: () => void checkMachinePack(m, packId, packName) }
	);

export const collectMachinePackLogs = (
	m: M,
	packId: string,
	packName: string
): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => packsApi.collectPackLogs(m.id, packId),
		{
			running: `Collecting ${packName} logs from ${m.name}`,
			done: `${packName} logs ready to download`,
			failed: `Couldn’t collect ${packName} logs from ${m.name}`
		},
		{ retryAttempt: () => void collectMachinePackLogs(m, packId, packName) }
	);

export const runMachinePackAction = (
	m: M,
	packId: string,
	actionSlug: string,
	actionLabel: string,
	params: Record<string, unknown> = {}
): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => packsApi.runPackAction(m.id, packId, actionSlug, { params }),
		{
			running: `Running ${actionLabel} on ${m.name}`,
			done: `${actionLabel} finished on ${m.name}`,
			failed: `Couldn’t run “${actionLabel}” on ${m.name}`
		},
		{ retryAttempt: () => void runMachinePackAction(m, packId, actionSlug, actionLabel, params) }
	);

export async function tickGuidedPackStep(
	m: M,
	packId: string,
	stepIndex: number,
	done: boolean,
	profileId?: string
): Promise<MachinePackDetail | undefined> {
	const detail = await attempt(
		() =>
			packsApi.guidedStep(m.id, packId, {
				step_index: stepIndex,
				done,
				...(profileId ? { profile_id: profileId } : {})
			}),
		'Couldn’t update checklist step'
	);
	if (detail) refreshMachinePacks(m.id);
	return detail;
}

export async function completeGuidedPack(
	m: M,
	packId: string,
	packName: string,
	profileId?: string
): Promise<MachinePackDetail | undefined> {
	const detail = await attempt(
		() =>
			packsApi.guidedComplete(m.id, packId, {
				...(profileId ? { profile_id: profileId } : {})
			}),
		`Couldn’t mark ${packName} as installed`
	);
	if (detail) {
		toasts.success(`${packName} marked installed`);
		refreshMachinePacks(m.id);
	}
	return detail;
}

export const runMachineRunbook = (
	m: M,
	slug: string,
	name: string,
	params: Record<string, unknown> = {}
): Promise<Job | undefined> =>
	trackAttemptedJob(
		() => packsApi.runRunbook(m.id, slug, { params }),
		{
			running: `Running ${name} on ${m.name}`,
			done: `${name} finished on ${m.name}`,
			failed: `Couldn’t run “${name}” on ${m.name}`
		},
		{ retryAttempt: () => void runMachineRunbook(m, slug, name, params) }
	);
