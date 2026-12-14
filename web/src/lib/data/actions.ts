// Machine actions: call labd, follow the job, and say how it went (toasts with message + hint,
// and a way out: "Try again", "Force stop").
import { goto } from '$app/navigation';
import { api } from '#lib/api/client.js';
import { toUiError } from '#lib/api/errors.js';
import { machinesApi } from '#lib/api/machines.js';
import type { CloneMachineRequest } from '#lib/api/types/CloneMachineRequest.js';
import type { CreateMachineRequest } from '#lib/api/types/CreateMachineRequest.js';
import type { CreateMachineResponse } from '#lib/api/types/CreateMachineResponse.js';
import type { CreateMachinesRequest } from '#lib/api/types/CreateMachinesRequest.js';
import type { CreateMachinesResponse } from '#lib/api/types/CreateMachinesResponse.js';
import type { Job } from '#lib/api/types/Job.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { MakeImageMode } from '#lib/api/types/MakeImageMode.js';
import type { MoveMachineRequest } from '#lib/api/types/MoveMachineRequest.js';
import type { ResizeMachineRequest } from '#lib/api/types/ResizeMachineRequest.js';
import type { Snapshot } from '#lib/api/types/Snapshot.js';
import type { TransferMachineRequest } from '#lib/api/types/TransferMachineRequest.js';
import type { UpdateMachineRequest } from '#lib/api/types/UpdateMachineRequest.js';
import { stampedName } from '#lib/domain/names.js';
import { upsertById } from './apply-event.js';
import { jobs, type TrackOptions } from './jobs.svelte.js';
import { snapshotsQueryOptions } from './queries.svelte.js';
import { keys, queryClient } from './query.js';
import { toasts, type ToastAction } from './toasts.svelte.js';

/** Run a request; on failure show "what happened" + why + hint, with "Try again" if it may help. */
export async function attempt<T>(
	fn: () => Promise<T>,
	failed: string,
	retry?: () => void,
	extra: ToastAction[] = []
): Promise<T | undefined> {
	try {
		return await fn();
	} catch (err) {
		const e = toUiError(err, failed);
		const actions = [...extra];
		if (retry && e.retryable) actions.push({ label: 'Try again', run: retry });
		toasts.error(e.title, e.detail, e.hint, actions);
		return undefined;
	}
}

/** Shared helper for toast-wrapped job-returning mutations. */
export async function trackAttemptedJob(
	fn: () => Promise<Job>,
	labels: TrackOptions & { failed: string },
	opts: { retryAttempt?: () => void; onStarted?: () => void } = {}
): Promise<Job | undefined> {
	const job = await attempt(fn, labels.failed, opts.retryAttempt ?? labels.retry);
	if (job) {
		opts.onStarted?.();
		jobs.track(job, labels);
	}
	return job;
}

function syncMachineCache(updated: Machine) {
	queryClient.setQueryData(keys.machine(updated.id), updated);
	queryClient.setQueryData<Machine[]>(keys.machines, (list) => upsertById(list, updated));
}

type M = Pick<Machine, 'id' | 'name'> & Partial<Pick<Machine, 'packs' | 'archive' | 'state'>>;

export function startMachine(m: M): Promise<Job | undefined> {
	const resuming = m.state === 'hibernated';
	return trackAttemptedJob(() => api.startMachine(m.id), {
		running: resuming ? `Resuming ${m.name}` : `Starting ${m.name}`,
		done: `${m.name} is running`,
		failed: resuming ? `Couldn’t resume ${m.name}` : `Couldn’t start ${m.name}`,
		retry: () => void startMachine(m)
	});
}

export function stopMachine(m: M, force = false): Promise<Job | undefined> {
	const discarding = m.state === 'hibernated' && force;
	const forceAction: ToastAction[] = force
		? []
		: [{ label: 'Force stop', run: () => void stopMachine(m, true) }];
	return trackAttemptedJob(
		() => api.stopMachine(m.id, { force }),
		{
			running: discarding
				? `Discarding saved state for ${m.name}`
				: force
					? `Force stopping ${m.name}`
					: `Stopping ${m.name}`,
			done: `${m.name} is stopped`,
			doneBody: discarding
				? 'Saved memory state discarded. Uses no RAM while stopped.'
				: 'Disk and snapshots kept. Uses no RAM while stopped.',
			failed: discarding
				? `Couldn’t discard saved state for ${m.name}`
				: force
					? `Couldn’t force stop ${m.name}`
					: `Couldn’t stop ${m.name}`,
			failActions: () => forceAction
		},
		{ retryAttempt: () => void stopMachine(m, force) }
	);
}

export function hibernateMachine(m: M): Promise<Job | undefined> {
	return trackAttemptedJob(() => api.hibernateMachine(m.id), {
		running: `Hibernating ${m.name}`,
		done: `${m.name} is hibernated`,
		doneBody: 'Memory saved to disk. Uses no RAM while hibernated.',
		failed: `Couldn’t hibernate ${m.name}`,
		retry: () => void hibernateMachine(m)
	});
}

export function rebootMachine(m: M): Promise<Job | undefined> {
	return trackAttemptedJob(() => api.rebootMachine(m.id), {
		running: `Restarting ${m.name}`,
		done: `${m.name} is restarting`,
		failed: `Couldn’t restart ${m.name}`,
		retry: () => void rebootMachine(m)
	});
}

export function deleteMachine(m: M, confirmName: string): Promise<Job | undefined> {
	return trackAttemptedJob(() => api.deleteMachine(m.id, { confirm_name: confirmName }), {
		running: `Deleting ${m.name}`,
		done: `${m.name} was deleted`,
		doneBody: m.archive ? 'Its archived copy is gone too.' : 'Its disk and snapshots are gone too.',
		failed: `Couldn’t delete ${m.name}`
	});
}

export async function makeImage(
	m: M,
	name: string,
	description: string,
	mode?: MakeImageMode,
	requiredNodeLabels?: string[]
): Promise<Job> {
	const res = await api.makeImage(m.id, {
		name,
		description,
		...(mode ? { mode } : {}),
		...(requiredNodeLabels?.length ? { required_node_labels: requiredNodeLabels } : {})
	});
	void refresh(keys.images);
	jobs.track(res.job, {
		running: `Making the base image “${name}”`,
		done: `Base image “${name}” is ready`,
		doneBody: `${m.name} is back as it was. Pick the image in New machine.`,
		failed: `Couldn’t make the base image “${name}”`
	});
	return res.job;
}

export function attachMachineMedia(
	m: M,
	imageId: string,
	imageName: string,
	targetDev?: string
): Promise<Job | undefined> {
	return trackAttemptedJob(
		() =>
			api.attachMedia(m.id, {
				image_id: imageId,
				...(targetDev ? { target_dev: targetDev } : {})
			}),
		{
			running: `Attaching ${imageName} to ${m.name}`,
			done: `Attached ${imageName} to ${m.name}`,
			failed: `Couldn’t attach ${imageName} to ${m.name}`,
			retry: () => void attachMachineMedia(m, imageId, imageName, targetDev)
		}
	);
}

export async function ejectMachineMedia(
	m: M,
	imageName: string,
	targetDev?: string
): Promise<Machine | undefined> {
	const updated = await attempt(
		() => api.ejectMedia(m.id, targetDev ? { target_dev: targetDev } : {}),
		`Couldn’t eject ${imageName} from ${m.name}`,
		() => void ejectMachineMedia(m, imageName, targetDev)
	);
	if (updated) {
		syncMachineCache(updated);
		void refresh(keys.machineMedia(m.id));
		void refresh(keys.images);
		toasts.success(`Ejected ${imageName} from ${m.name}`);
	}
	return updated;
}

export function archiveMachine(m: M): Promise<Job | undefined> {
	return trackAttemptedJob(() => api.archiveMachine(m.id), {
		running: `Archiving ${m.name}`,
		done: `${m.name} is archived`,
		doneBody: 'Freed from its compute node and your disk quota. Listed under Archived on Machines.',
		failed: `Couldn’t archive ${m.name}`,
		retry: () => void archiveMachine(m)
	});
}

export function restoreMachine(m: M, start = false): Promise<Job | undefined> {
	return trackAttemptedJob(() => api.restoreMachine(m.id, { start }), {
		running: `Restoring ${m.name}`,
		done: start ? `${m.name} is back and running` : `${m.name} is back`,
		doneBody: start ? undefined : 'Restored and stopped.',
		failed: `Couldn’t restore ${m.name}`,
		retry: () => void restoreMachine(m, start)
	});
}

export async function moveMachine(
	m: M,
	req: MoveMachineRequest,
	targetNodeName: string
): Promise<Job> {
	const job = await machinesApi.move(m.id, req);
	jobs.track(job, {
		running: `Moving ${m.name} to ${targetNodeName}`,
		done: `${m.name} moved to ${targetNodeName}`,
		doneBody: req.keep_running
			? 'Running on the destination node.'
			: 'Available on the destination node.',
		failed: `Couldn’t move ${m.name} to ${targetNodeName}`
	});
	return job;
}

export async function transferMachine(
	m: M,
	req: TransferMachineRequest,
	newOwnerName: string
): Promise<Machine> {
	const updated = await machinesApi.transfer(m.id, req);
	syncMachineCache(updated);
	void refresh(keys.users);
	void refresh(['audit']);
	toasts.success(`Transferred ${m.name} to ${newOwnerName}`);
	return updated;
}

export function resizeMachine(m: M, req: ResizeMachineRequest): Promise<Job | undefined> {
	return trackAttemptedJob(() => api.resizeMachine(m.id, req), {
		running: `Resizing ${m.name}`,
		done: req.restart ? `${m.name} was resized and started` : `${m.name} was resized`,
		doneBody:
			req.disk_gib !== undefined
				? req.restart
					? 'The guest partition expands automatically as it boots.'
					: 'The guest partition will expand automatically the next time it starts.'
				: undefined,
		failed: `Couldn’t resize ${m.name}`,
		retry: () => void resizeMachine(m, req)
	});
}

export async function cloneMachine(m: M, req: CloneMachineRequest): Promise<CreateMachineResponse> {
	const res = await api.cloneMachine(m.id, req);
	void refresh(keys.machines);
	const start = req.start === true;
	const newName = res.machine.name;
	jobs.track(res.job, {
		running: req.snapshot
			? `Forking ${m.name} @ ${req.snapshot} into ${newName}`
			: `Cloning ${m.name} into ${newName}`,
		runningActions: [
			{ label: 'Open machine', run: () => void goto(`/machines/${res.machine.id}`) }
		],
		done: start ? `${newName} is ready and running` : `${newName} is ready`,
		doneBody: start ? undefined : 'Cloned and stopped.',
		failed: `Couldn’t clone ${m.name} into ${newName}`
	});
	return res;
}

export function takeSnapshot(
	m: M,
	name: string,
	description: string,
	quiet = false
): Promise<Job | undefined> {
	return trackAttemptedJob(
		() => api.createSnapshot(m.id, { name, description }),
		{
			running: quiet ? undefined : `Saving snapshot “${name}”`,
			done: quiet ? undefined : `Snapshot “${name}” saved`,
			doneBody: `Available on ${m.name}’s Snapshots tab.`,
			failed: `Couldn’t save snapshot “${name}”`
		},
		{ retryAttempt: () => void takeSnapshot(m, name, description) }
	);
}

export async function revertToSnapshot(
	m: M,
	snapshot: string,
	keepNow: boolean,
	isClean = false
): Promise<Job | undefined> {
	const failed = `Couldn’t ${isClean ? `reset ${m.name} to clean` : `go back to “${snapshot}”`}`;
	let saveName: string | undefined;
	if (keepNow) {
		saveName = stampedName('before-reset');
		const saving = await takeSnapshot(
			m,
			saveName,
			`Saved automatically before going back to ${snapshot}`,
			true
		);
		if (!saving) return undefined;
		const done = await jobs.waitFor(saving.id);
		if (done.state !== 'succeeded') {
			toasts.error(
				failed,
				'Couldn’t snapshot the current state first, so nothing was changed.',
				'Try again, or go back without saving the current state.'
			);
			return undefined;
		}
	}
	return trackAttemptedJob(
		() => api.revertSnapshot(m.id, snapshot),
		{
			running: isClean ? `Resetting ${m.name} to clean` : `Going back to “${snapshot}”`,
			done: isClean ? `${m.name} is clean again` : `${m.name} is back at “${snapshot}”`,
			doneBody:
				[
					saveName ? `The previous state is saved as “${saveName}”.` : '',
					isClean &&
					(m.packs?.some((p) => p.state === 'installed' || p.state === 'degraded') ?? false)
						? 'Software packs installed after clean were removed.'
						: ''
				]
					.filter(Boolean)
					.join(' ') || undefined,
			failed
		},
		{ retryAttempt: () => void revertToSnapshot(m, snapshot, false, isClean) }
	);
}

export function deleteSnapshot(m: M, name: string): Promise<Job | undefined> {
	return trackAttemptedJob(
		() => api.deleteSnapshot(m.id, name),
		{ done: `Snapshot “${name}” deleted`, failed: `Couldn’t delete snapshot “${name}”` },
		{ retryAttempt: () => void deleteSnapshot(m, name) }
	);
}

export async function deleteRecording(machineId: string, recordingId: string): Promise<boolean> {
	const ok = await attempt(
		async () => {
			await api.deleteRecording(recordingId);
			return true;
		},
		'Couldn’t delete recording',
		() => void deleteRecording(machineId, recordingId)
	);
	if (ok) {
		void refresh(keys.recordings(machineId));
		toasts.success('Recording deleted');
	}
	return !!ok;
}

export async function updateMachineSettings(
	m: M,
	req: UpdateMachineRequest,
	successMessage = 'Saved'
): Promise<Machine> {
	const r = await api.updateMachine(m.id, req);
	syncMachineCache(r);
	toasts.success(successMessage);
	return r;
}

export const renameMachine = (m: M, name: string): Promise<Machine> =>
	updateMachineSettings(m, { name }, `Renamed to ${name}`);

export async function setShared(m: M, shared: boolean): Promise<boolean> {
	const r = await attempt(
		() => api.updateMachine(m.id, { shared }),
		shared ? `Couldn’t share ${m.name}` : `Couldn’t stop sharing ${m.name}`,
		() => void setShared(m, shared)
	);
	if (r) {
		syncMachineCache(r);
		toasts.success(shared ? `${m.name} is shared` : `${m.name} is no longer shared`);
	}
	return !!r;
}

export async function cancelJob(job: Job, what: string): Promise<void> {
	await attempt(() => api.cancelJob(job.id), `Couldn’t cancel ${what}`);
}

export async function createMachine(
	req: CreateMachineRequest,
	cleanSnap: boolean
): Promise<CreateMachineResponse> {
	const res = await api.createMachine(req);
	const m = res.machine;
	jobs.track(res.job, {
		running: `Creating ${m.name}`,
		runningActions: [{ label: 'Watch progress', run: () => void goto(`/machines/${m.id}`) }],
		done: `${m.name} is ready`,
		doneBody: cleanSnap ? 'Its clean snapshot is saved: reset to clean any time.' : undefined,
		failed: `Couldn’t create ${m.name}`
	});
	return res;
}

export async function createMachinesBatch(
	req: CreateMachinesRequest
): Promise<CreateMachinesResponse> {
	const res = await api.createMachines(req);
	for (const { machine: m, job } of res.machines) {
		jobs.track(job, { failed: `Couldn’t create ${m.name}` });
	}
	return res;
}

export async function findCleanSnapshot(m: M): Promise<Snapshot | undefined> {
	try {
		const list = await queryClient.fetchQuery(snapshotsQueryOptions(m.id));
		const clean = list.find((s) => s.name === 'clean');
		if (!clean) {
			toasts.error(
				`Couldn’t reset ${m.name} to clean`,
				'It has no snapshot named clean. Older and imported machines may not have one.',
				'Take a snapshot named clean on its Snapshots tab.'
			);
			return undefined;
		}
		return clean;
	} catch (e) {
		const u = toUiError(e, `Couldn’t reset ${m.name} to clean`);
		toasts.error(u.title, u.detail, u.hint);
		return undefined;
	}
}

/** Refresh the caches a page shows after a mutation that has no event (users, audit). */
export function refresh(key: readonly unknown[]) {
	return queryClient.invalidateQueries({ queryKey: key });
}

export { keys };
