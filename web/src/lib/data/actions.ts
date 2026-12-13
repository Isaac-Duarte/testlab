// Machine actions: call labd, follow the job, and say how it went (toasts with message + hint,
// and a way out: "Try again", "Force stop").
import { goto } from '$app/navigation';
import { api } from '#lib/api/client.js';
import { toUiError } from '#lib/api/errors.js';
import { machinesApi } from '#lib/api/machines.js';
import type { CloneMachineRequest } from '#lib/api/types/CloneMachineRequest.js';
import type { MoveMachineRequest } from '#lib/api/types/MoveMachineRequest.js';
import type { TransferMachineRequest } from '#lib/api/types/TransferMachineRequest.js';
import type { UpdateMachineRequest } from '#lib/api/types/UpdateMachineRequest.js';
import type { CreateMachineRequest } from '#lib/api/types/CreateMachineRequest.js';
import type { CreateMachineResponse } from '#lib/api/types/CreateMachineResponse.js';
import type { CreateMachinesRequest } from '#lib/api/types/CreateMachinesRequest.js';
import type { CreateMachinesResponse } from '#lib/api/types/CreateMachinesResponse.js';
import type { Job } from '#lib/api/types/Job.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { MakeImageMode } from '#lib/api/types/MakeImageMode.js';
import type { ResizeMachineRequest } from '#lib/api/types/ResizeMachineRequest.js';
import type { Snapshot } from '#lib/api/types/Snapshot.js';
import { stampedName } from '#lib/domain/names.js';
import { upsertById } from './apply-event.js';
import { jobs } from './jobs.svelte.js';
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

type M = Pick<Machine, 'id' | 'name'> & Partial<Pick<Machine, 'packs' | 'archive' | 'state'>>;

export async function startMachine(m: M): Promise<Job | undefined> {
	const resuming = m.state === 'hibernated';
	const failed = resuming ? `Couldn’t resume ${m.name}` : `Couldn’t start ${m.name}`;
	const job = await attempt(
		() => api.startMachine(m.id),
		failed,
		() => void startMachine(m)
	);
	if (job)
		jobs.track(job, {
			running: resuming ? `Resuming ${m.name}` : `Starting ${m.name}`,
			done: `${m.name} is running`,
			failed,
			retry: () => void startMachine(m)
		});
	return job;
}

export async function stopMachine(m: M, force = false): Promise<Job | undefined> {
	const discarding = m.state === 'hibernated' && force;
	const failed = discarding
		? `Couldn’t discard saved state for ${m.name}`
		: force
			? `Couldn’t force stop ${m.name}`
			: `Couldn’t stop ${m.name}`;
	const forceAction: ToastAction[] = force
		? []
		: [{ label: 'Force stop', run: () => void stopMachine(m, true) }];
	const job = await attempt(
		() => api.stopMachine(m.id, { force }),
		failed,
		() => void stopMachine(m, force)
	);
	if (job)
		jobs.track(job, {
			running: discarding
				? `Discarding saved state for ${m.name}`
				: force
					? `Force stopping ${m.name}`
					: `Stopping ${m.name}`,
			done: `${m.name} is stopped`,
			doneBody: discarding
				? 'Saved memory state discarded. Uses no RAM while stopped.'
				: 'Disk and snapshots kept. Uses no RAM while stopped.',
			failed,
			failActions: () => forceAction
		});
	return job;
}

export async function hibernateMachine(m: M): Promise<Job | undefined> {
	const failed = `Couldn’t hibernate ${m.name}`;
	const job = await attempt(
		() => api.hibernateMachine(m.id),
		failed,
		() => void hibernateMachine(m)
	);
	if (job)
		jobs.track(job, {
			running: `Hibernating ${m.name}`,
			done: `${m.name} is hibernated`,
			doneBody: 'Memory saved to disk. Uses no RAM while hibernated.',
			failed,
			retry: () => void hibernateMachine(m)
		});
	return job;
}

export async function rebootMachine(m: M): Promise<Job | undefined> {
	const failed = `Couldn’t restart ${m.name}`;
	const job = await attempt(
		() => api.rebootMachine(m.id),
		failed,
		() => void rebootMachine(m)
	);
	if (job)
		jobs.track(job, {
			running: `Restarting ${m.name}`,
			done: `${m.name} is restarting`,
			failed,
			retry: () => void rebootMachine(m)
		});
	return job;
}

export async function deleteMachine(m: M, confirmName: string): Promise<Job | undefined> {
	const failed = `Couldn’t delete ${m.name}`;
	const job = await attempt(() => api.deleteMachine(m.id, { confirm_name: confirmName }), failed);
	if (job)
		jobs.track(job, {
			running: `Deleting ${m.name}`,
			done: `${m.name} was deleted`,
			doneBody: m.archive
				? 'Its archived copy is gone too.'
				: 'Its disk and snapshots are gone too.',
			failed
		});
	return job;
}

/** Make a base image from a Windows or Linux machine. Throws so the dialog can show why not. */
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
		...(requiredNodeLabels && requiredNodeLabels.length > 0
			? { required_node_labels: requiredNodeLabels }
			: {})
	});
	void queryClient.invalidateQueries({ queryKey: keys.images });
	jobs.track(res.job, {
		running: `Making the base image “${name}”`,
		done: `Base image “${name}” is ready`,
		doneBody: `${m.name} is back as it was. Pick the image in New machine.`,
		failed: `Couldn’t make the base image “${name}”`
	});
	return res.job;
}

/** Attach or swap a ready ISO into a machine's optical drive. */
export async function attachMachineMedia(
	m: M,
	imageId: string,
	imageName: string,
	targetDev?: string
): Promise<Job | undefined> {
	const failed = `Couldn’t attach ${imageName} to ${m.name}`;
	const job = await attempt(
		() =>
			api.attachMedia(m.id, {
				image_id: imageId,
				...(targetDev ? { target_dev: targetDev } : {})
			}),
		failed,
		() => void attachMachineMedia(m, imageId, imageName, targetDev)
	);
	if (job) {
		jobs.track(job, {
			running: `Attaching ${imageName} to ${m.name}`,
			done: `Attached ${imageName} to ${m.name}`,
			failed,
			retry: () => void attachMachineMedia(m, imageId, imageName, targetDev)
		});
	}
	return job;
}

/** Eject an ISO from a machine's optical drive. */
export async function ejectMachineMedia(
	m: M,
	imageName: string,
	targetDev?: string
): Promise<Machine | undefined> {
	const failed = `Couldn’t eject ${imageName} from ${m.name}`;
	const updated = await attempt(
		() => api.ejectMedia(m.id, targetDev ? { target_dev: targetDev } : {}),
		failed,
		() => void ejectMachineMedia(m, imageName, targetDev)
	);
	if (updated) {
		queryClient.setQueryData(keys.machine(m.id), updated);
		queryClient.setQueryData<Machine[]>(keys.machines, (list) => upsertById(list, updated));
		void queryClient.invalidateQueries({ queryKey: keys.machineMedia(m.id) });
		void queryClient.invalidateQueries({ queryKey: keys.images });
		toasts.success(`Ejected ${imageName} from ${m.name}`);
	}
	return updated;
}

/** Archive: stop it, copy it (compressed) to the archive drive, then remove it from the host. */
export async function archiveMachine(m: M): Promise<Job | undefined> {
	const failed = `Couldn’t archive ${m.name}`;
	const job = await attempt(
		() => api.archiveMachine(m.id),
		failed,
		() => void archiveMachine(m)
	);
	if (job)
		jobs.track(job, {
			running: `Archiving ${m.name}`,
			done: `${m.name} is archived`,
			doneBody:
				'Freed from its compute node and your disk quota. Listed under Archived on Machines.',
			failed,
			retry: () => void archiveMachine(m)
		});
	return job;
}

/** Restore an archived machine onto the host; `start` starts it once it's back. */
export async function restoreMachine(m: M, start = false): Promise<Job | undefined> {
	const failed = `Couldn’t restore ${m.name}`;
	const job = await attempt(
		() => api.restoreMachine(m.id, { start }),
		failed,
		() => void restoreMachine(m, start)
	);
	if (job)
		jobs.track(job, {
			running: `Restoring ${m.name}`,
			done: start ? `${m.name} is back and running` : `${m.name} is back`,
			doneBody: start ? undefined : 'Restored and stopped.',
			failed,
			retry: () => void restoreMachine(m, start)
		});
	return job;
}

/** Move a machine to another compatible compute node. Throws so the dialog can show errors inline. */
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

/** Transfer machine ownership (admin human session). Throws so the dialog can show errors inline. */
export async function transferMachine(
	m: M,
	req: TransferMachineRequest,
	newOwnerName: string
): Promise<Machine> {
	const updated = await machinesApi.transfer(m.id, req);
	queryClient.setQueryData(keys.machine(m.id), updated);
	queryClient.setQueryData<Machine[]>(keys.machines, (list) => upsertById(list, updated));
	void queryClient.invalidateQueries({ queryKey: keys.users });
	void queryClient.invalidateQueries({ queryKey: ['audit'] });
	toasts.success(`Transferred ${m.name} to ${newOwnerName}`);
	return updated;
}

/** Change a machine's CPU, RAM, and/or (grow-only) disk size. */
export async function resizeMachine(m: M, req: ResizeMachineRequest): Promise<Job | undefined> {
	const failed = `Couldn’t resize ${m.name}`;
	const job = await attempt(
		() => api.resizeMachine(m.id, req),
		failed,
		() => void resizeMachine(m, req)
	);
	if (job)
		jobs.track(job, {
			running: `Resizing ${m.name}`,
			done: req.restart ? `${m.name} was resized and started` : `${m.name} was resized`,
			doneBody:
				req.disk_gib !== undefined
					? req.restart
						? 'The guest partition expands automatically as it boots.'
						: 'The guest partition will expand automatically the next time it starts.'
					: undefined,
			failed,
			retry: () => void resizeMachine(m, req)
		});
	return job;
}

/**
 * Fork/clone a machine (or one of its snapshots) into a new independent machine.
 * Throws on API error so the modal can display validation or capacity errors inline.
 */
export async function cloneMachine(m: M, req: CloneMachineRequest): Promise<CreateMachineResponse> {
	const res = await api.cloneMachine(m.id, req);
	void queryClient.invalidateQueries({ queryKey: keys.machines });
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

export async function takeSnapshot(
	m: M,
	name: string,
	description: string,
	quiet = false
): Promise<Job | undefined> {
	const failed = `Couldn’t save snapshot “${name}”`;
	const job = await attempt(
		() => api.createSnapshot(m.id, { name, description }),
		failed,
		() => void takeSnapshot(m, name, description)
	);
	if (job)
		jobs.track(job, {
			running: quiet ? undefined : `Saving snapshot “${name}”`,
			// Quiet (the automatic one before a reset): the reset's own toast mentions it.
			done: quiet ? undefined : `Snapshot “${name}” saved`,
			doneBody: `Available on ${m.name}’s Snapshots tab.`,
			failed
		});
	return job;
}

/**
 * Go back to a snapshot. With `keepNow`, first snapshot the current state (and only go back
 * once that worked), so the user can return to now.
 */
export async function revertToSnapshot(
	m: M,
	snapshot: string,
	keepNow: boolean,
	isClean = false
): Promise<Job | undefined> {
	const what = isClean ? `reset ${m.name} to clean` : `go back to “${snapshot}”`;
	const failed = `Couldn’t ${what}`;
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
	const job = await attempt(
		() => api.revertSnapshot(m.id, snapshot),
		failed,
		() => void revertToSnapshot(m, snapshot, false, isClean)
	);
	if (job)
		jobs.track(job, {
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
		});
	return job;
}

export async function deleteSnapshot(m: M, name: string): Promise<Job | undefined> {
	const failed = `Couldn’t delete snapshot “${name}”`;
	const job = await attempt(
		() => api.deleteSnapshot(m.id, name),
		failed,
		() => void deleteSnapshot(m, name)
	);
	if (job) jobs.track(job, { done: `Snapshot “${name}” deleted`, failed });
	return job;
}

/** Delete a console session recording (owner or admin). */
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
		void queryClient.invalidateQueries({ queryKey: keys.recordings(machineId) });
		toasts.success('Recording deleted');
	}
	return !!ok;
}

/** Rename a machine (owner or admin). Throws on API error so the dialog can show it inline. */
export async function renameMachine(m: M, name: string): Promise<Machine> {
	const r = await api.updateMachine(m.id, { name });
	queryClient.setQueryData(keys.machine(m.id), r);
	queryClient.setQueryData<Machine[]>(keys.machines, (list) => upsertById(list, r));
	toasts.success(`Renamed to ${r.name}`);
	return r;
}

/** Update a machine's visibility, group, direct shares, or tags (owner or admin). */
export async function updateMachineSettings(
	m: M,
	req: UpdateMachineRequest,
	successMessage = 'Saved'
): Promise<Machine> {
	const r = await api.updateMachine(m.id, req);
	queryClient.setQueryData(keys.machine(m.id), r);
	queryClient.setQueryData<Machine[]>(keys.machines, (list) => upsertById(list, r));
	toasts.success(successMessage);
	return r;
}

/** Share with the whole team, or stop sharing (owner or admin). */
export async function setShared(m: M, shared: boolean): Promise<boolean> {
	const r = await attempt(
		() => api.updateMachine(m.id, { shared }),
		shared ? `Couldn’t share ${m.name}` : `Couldn’t stop sharing ${m.name}`,
		() => void setShared(m, shared)
	);
	if (r) {
		queryClient.setQueryData(keys.machine(m.id), r);
		queryClient.setQueryData<Machine[]>(keys.machines, (list) => upsertById(list, r));
		toasts.success(shared ? `${m.name} is shared` : `${m.name} is no longer shared`);
	}
	return !!r;
}

export async function cancelJob(job: Job, what: string): Promise<void> {
	await attempt(() => api.cancelJob(job.id), `Couldn’t cancel ${what}`);
}

/** Create one machine and track its setup job. Throws on API error so the wizard can show it inline. */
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

/** Create 2–10 machines in one batch and track each setup job. Throws on API error for inline display. */
export async function createMachinesBatch(
	req: CreateMachinesRequest
): Promise<CreateMachinesResponse> {
	const res = await api.createMachines(req);
	for (const { machine: m, job } of res.machines) {
		jobs.track(job, { failed: `Couldn’t create ${m.name}` });
	}
	return res;
}

/** Prefetch a machine's snapshots and locate its `clean` snapshot, showing a toast if missing or unreachable. */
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
