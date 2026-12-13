// Machine and job status as shape + word + colour (never colour alone).
import type { Job } from '#lib/api/types/Job.js';
import type { JobKind } from '#lib/api/types/JobKind.js';
import type { MachineState } from '#lib/api/types/MachineState.js';

export type Tone = 'run' | 'stop' | 'busy' | 'err' | 'pause';
/** circle = running, square = stopped, ring (spins) = busy, triangle = error, bars = paused, moon = hibernated */
export type Shape = 'circle' | 'square' | 'ring' | 'triangle' | 'bars' | 'moon' | 'diamond';

export interface StatusLook {
	tone: Tone;
	shape: Shape;
	label: string;
}

const TONE_SHAPE: Record<Tone, Shape> = {
	run: 'circle',
	stop: 'square',
	busy: 'ring',
	err: 'triangle',
	pause: 'bars'
};

const STATES: Record<MachineState, { tone: Tone; label: string; shape?: Shape }> = {
	running: { tone: 'run', label: 'Running' },
	stopped: { tone: 'stop', label: 'Stopped' },
	creating: { tone: 'busy', label: 'Creating' },
	starting: { tone: 'busy', label: 'Starting' },
	stopping: { tone: 'busy', label: 'Stopping' },
	deleting: { tone: 'busy', label: 'Deleting' },
	paused: { tone: 'pause', label: 'Paused' },
	// Memory saved to disk: no host RAM or vCPUs held; a crescent tells it apart from Paused and Stopped.
	hibernated: { tone: 'pause', label: 'Hibernated', shape: 'moon' },
	error: { tone: 'err', label: 'Needs attention' },
	unknown: { tone: 'stop', label: 'Status unknown' },
	// Only a copy in the archive: no VM, no RAM, no disk quota. A diamond tells it apart from Stopped.
	archived: { tone: 'stop', label: 'Archived', shape: 'diamond' }
};

/** What a running job is doing to a machine, as a busy-badge verb. */
export const JOB_VERBS: Partial<Record<JobKind, string>> = {
	create_machine: 'Creating',
	delete_machine: 'Deleting',
	start_machine: 'Starting',
	stop_machine: 'Stopping',
	hibernate: 'Hibernating',
	reboot_machine: 'Restarting',
	snapshot: 'Saving snapshot',
	revert: 'Going back',
	delete_snapshot: 'Deleting snapshot',
	install_pack: 'Installing software',
	uninstall_pack: 'Uninstalling software',
	check_pack_health: 'Checking software',
	collect_pack_logs: 'Collecting logs',
	run_pack_action: 'Running action',
	run_runbook: 'Running runbook',
	archive_machine: 'Archiving',
	restore_machine: 'Restoring',
	make_image: 'Making base image',
	resize_machine: 'Resizing',
	clone: 'Cloning',
	update_media: 'Updating disc',
	update_node: 'Updating node'
};

export function isActiveJob(j: Pick<Job, 'state'>): boolean {
	return j.state === 'queued' || j.state === 'running';
}

/** Header of the jobs panel: "2 running", "1 running, 1 waiting", "1 waiting". */
export function activeJobsSummary(jobs: Pick<Job, 'state'>[]): string {
	const waiting = jobs.filter((j) => j.state === 'queued').length;
	const running = jobs.length - waiting;
	return [running ? `${running} running` : '', waiting ? `${waiting} waiting` : '']
		.filter(Boolean)
		.join(', ');
}

/** A queued job's label: "Waiting", then how long once it has waited a minute ("Waiting 4 min"). */
export function waitingLabel(j: Pick<Job, 'created_at'>, now = Date.now()): string {
	const min = Math.floor((now - new Date(j.created_at).getTime()) / 60_000);
	if (!(min >= 1)) return 'Waiting';
	return min < 60 ? `Waiting ${min} min` : `Waiting ${Math.floor(min / 60)} h`;
}

/**
 * Badge for a machine. A running job on it wins (its verb is more precise than the state),
 * and a known progress is appended: "Creating 62%".
 */
export function machineStatus(state: MachineState, job?: Job | null): StatusLook {
	if (job && isActiveJob(job)) {
		// Going back to the snapshot called clean is always shown as "Resetting".
		const verb =
			job.kind === 'revert' && /["“]clean["”]/.test(job.message)
				? 'Resetting'
				: JOB_VERBS[job.kind];
		if (verb) {
			const pct =
				job.progress !== null &&
				job.progress !== undefined &&
				(job.kind === 'create_machine' || job.kind === 'clone')
					? ` ${Math.round(job.progress * 100)}%`
					: '';
			return { tone: 'busy', shape: 'ring', label: verb + pct };
		}
	}
	const s = STATES[state] ?? STATES.unknown;
	return { tone: s.tone, shape: s.shape ?? TONE_SHAPE[s.tone], label: s.label };
}

export function jobStatus(j: Pick<Job, 'state'>): StatusLook {
	switch (j.state) {
		case 'queued':
			return { tone: 'busy', shape: 'ring', label: 'Waiting' };
		case 'running':
			return { tone: 'busy', shape: 'ring', label: 'Running' };
		case 'succeeded':
			return { tone: 'run', shape: 'circle', label: 'Succeeded' };
		case 'failed':
			return { tone: 'err', shape: 'triangle', label: 'Couldn’t finish' };
		case 'cancelled':
			return { tone: 'stop', shape: 'square', label: 'Cancelled' };
	}
}

/** Plain words for a job kind ("Take snapshot"), for activity lists. */
export const JOB_NAMES: Record<JobKind, string> = {
	create_machine: 'Create machine',
	delete_machine: 'Delete machine',
	start_machine: 'Start',
	stop_machine: 'Stop',
	hibernate: 'Hibernate',
	reboot_machine: 'Restart',
	download_image: 'Download image',
	build_golden: 'Prepare image',
	install_pack: 'Install software pack',
	uninstall_pack: 'Uninstall software pack',
	check_pack_health: 'Check software pack',
	collect_pack_logs: 'Collect pack logs',
	run_pack_action: 'Run pack action',
	run_runbook: 'Run runbook',
	snapshot: 'Take snapshot',
	revert: 'Go back to snapshot',
	delete_snapshot: 'Delete snapshot',
	archive_machine: 'Archive machine',
	restore_machine: 'Restore machine',
	backup_image: 'Back up image',
	restore_image: 'Restore image from backup',
	make_image: 'Make base image',
	resize_machine: 'Resize machine',
	clone: 'Clone machine',
	update_media: 'Update optical drive',
	update_node: 'Update node'
};

/** Machine states that hold host RAM and count as "running" for quotas (labd's `is_active`). */
export const ACTIVE_STATES: readonly MachineState[] = ['running', 'starting', 'paused', 'creating'];
export const TRANSIENT_STATES: readonly MachineState[] = [
	'creating',
	'starting',
	'stopping',
	'deleting'
];

/** "Creating win11-test", "Saving snapshot on win11-test"; falls back to the job's own message. */
export function jobTitle(j: Pick<Job, 'kind' | 'message'>, machineName?: string): string {
	const verb = JOB_VERBS[j.kind];
	if (!verb || !machineName) return j.message;
	const on = [
		'snapshot',
		'revert',
		'delete_snapshot',
		'install_pack',
		'uninstall_pack',
		'collect_pack_logs',
		'check_pack_health',
		'run_pack_action',
		'run_runbook',
		'update_media'
	].includes(j.kind);
	return `${verb} ${on ? 'on ' : ''}${machineName}`;
}
