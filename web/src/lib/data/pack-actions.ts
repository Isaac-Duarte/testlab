// Toast-wrapped actions for per-machine software packs and runbook execution.
import { packsApi } from '#lib/api/packs.js';
import type { InstallPackRequest } from '#lib/api/types/InstallPackRequest.js';
import type { Job } from '#lib/api/types/Job.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
import { attempt, refresh } from './actions.js';
import { jobs } from './jobs.svelte.js';
import { keys } from './query.js';
import { toasts } from './toasts.svelte.js';

type M = Pick<Machine, 'id' | 'name'>;

export async function installMachinePack(
	m: M,
	packId: string,
	packName: string,
	req: InstallPackRequest
): Promise<Job | undefined> {
	const failed = `Couldn’t install ${packName} on ${m.name}`;
	const job = await attempt(
		() => packsApi.installPack(m.id, packId, req),
		failed,
		() => void installMachinePack(m, packId, packName, req)
	);
	if (job) {
		jobs.track(job, {
			running: `Installing ${packName} on ${m.name}`,
			done: `${packName} installed on ${m.name}`,
			failed
		});
	}
	return job;
}

export async function uninstallMachinePack(
	m: M,
	packId: string,
	packName: string
): Promise<Job | undefined> {
	const failed = `Couldn’t uninstall ${packName} from ${m.name}`;
	const job = await attempt(
		() => packsApi.uninstallPack(m.id, packId),
		failed,
		() => void uninstallMachinePack(m, packId, packName)
	);
	if (job) {
		jobs.track(job, {
			running: `Uninstalling ${packName} from ${m.name}`,
			done: `${packName} uninstalled from ${m.name}`,
			failed
		});
	}
	return job;
}

export async function checkMachinePack(
	m: M,
	packId: string,
	packName: string
): Promise<Job | undefined> {
	const failed = `Couldn’t check ${packName} on ${m.name}`;
	const job = await attempt(
		() => packsApi.checkPack(m.id, packId),
		failed,
		() => void checkMachinePack(m, packId, packName)
	);
	if (job) {
		jobs.track(job, {
			running: `Checking ${packName} on ${m.name}`,
			done: `${packName} health check complete`,
			failed
		});
	}
	return job;
}

export async function collectMachinePackLogs(
	m: M,
	packId: string,
	packName: string
): Promise<Job | undefined> {
	const failed = `Couldn’t collect ${packName} logs from ${m.name}`;
	const job = await attempt(
		() => packsApi.collectPackLogs(m.id, packId),
		failed,
		() => void collectMachinePackLogs(m, packId, packName)
	);
	if (job) {
		jobs.track(job, {
			running: `Collecting ${packName} logs from ${m.name}`,
			done: `${packName} logs ready to download`,
			failed
		});
	}
	return job;
}

export async function runMachinePackAction(
	m: M,
	packId: string,
	actionSlug: string,
	actionLabel: string,
	params: Record<string, unknown> = {}
): Promise<Job | undefined> {
	const failed = `Couldn’t run “${actionLabel}” on ${m.name}`;
	const job = await attempt(
		() => packsApi.runPackAction(m.id, packId, actionSlug, { params }),
		failed,
		() => void runMachinePackAction(m, packId, actionSlug, actionLabel, params)
	);
	if (job) {
		jobs.track(job, {
			running: `Running ${actionLabel} on ${m.name}`,
			done: `${actionLabel} finished on ${m.name}`,
			failed
		});
	}
	return job;
}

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
	if (detail) {
		void refresh(keys.machinePacks(m.id));
		void refresh(keys.machine(m.id));
		void refresh(keys.machines);
	}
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
		void refresh(keys.machinePacks(m.id));
		void refresh(keys.machine(m.id));
		void refresh(keys.machines);
	}
	return detail;
}

export async function runMachineRunbook(
	m: M,
	slug: string,
	name: string,
	params: Record<string, unknown> = {}
): Promise<Job | undefined> {
	const failed = `Couldn’t run “${name}” on ${m.name}`;
	const job = await attempt(
		() => packsApi.runRunbook(m.id, slug, { params }),
		failed,
		() => void runMachineRunbook(m, slug, name, params)
	);
	if (job) {
		jobs.track(job, {
			running: `Running ${name} on ${m.name}`,
			done: `${name} finished on ${m.name}`,
			failed
		});
	}
	return job;
}
