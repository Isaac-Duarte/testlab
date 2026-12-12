// The global jobs store: every job the user can see, kept live by SSE. Feeds the sidebar
// Jobs panel, the busy badges on machines, and the toasts for jobs started from this tab.
import { api } from '#lib/api/client.js';
import { toUiError } from '#lib/api/errors.js';
import type { Job } from '#lib/api/types/Job.js';
import { isActiveJob } from '#lib/domain/status.js';
import { isNewerJob } from './apply-event.js';
import { toasts, type ToastAction } from './toasts.svelte.js';

export interface TrackOptions {
	/** Toast title while it runs, e.g. "Starting win11-test". Omit for a result-only toast. */
	running?: string;
	/** Buttons on the running toast, e.g. "Watch progress". */
	runningActions?: ToastAction[];
	/** Title when it worked, e.g. "win11-test is running". Omit for no success toast. */
	done?: string;
	doneBody?: string;
	/** "What happened" when it fails, e.g. "Couldn’t start win11-test". */
	failed: string;
	/** Offered as "Try again" on failure. */
	retry?: () => void;
	/** Extra buttons on failure (e.g. "Force stop"), given the failed job. */
	failActions?: (job: Job) => ToastAction[];
	onDone?: (job: Job) => void;
}

const TERMINAL = new Set<Job['state']>(['succeeded', 'failed', 'cancelled']);
const POLL_MS = 5000;
export const MAX_TERMINAL_JOBS = 200;

class Jobs {
	byId = $state<Record<string, Job>>({});
	loaded = $state(false);
	/** What each job said, in order, as seen by this tab (a live log tail until labd streams real logs). */
	log = $state<Record<string, { at: string; message: string }[]>>({});

	#tracked = new Map<string, TrackOptions & { toastId?: number }>();
	#waiters = new Map<string, ((j: Job) => void)[]>();
	#lastSeen = new Map<string, number>();
	#poller: ReturnType<typeof setInterval> | undefined;

	/** Queued and running jobs, oldest first. */
	get active(): Job[] {
		return Object.values(this.byId)
			.filter(isActiveJob)
			.sort((a, b) => a.created_at.localeCompare(b.created_at));
	}

	/** The newest queued/running job on a machine, if any. */
	activeFor(machineId: string): Job | undefined {
		let best: Job | undefined;
		for (const j of Object.values(this.byId)) {
			if (j.machine_id === machineId && isActiveJob(j) && (!best || j.created_at > best.created_at))
				best = j;
		}
		return best;
	}

	upsert(job: Job) {
		if (!isNewerJob(job, this.byId[job.id])) return;
		const lines = (this.log[job.id] ??= []);
		const said = job.error ? job.error.message : job.message;
		if (said && lines[lines.length - 1]?.message !== said) {
			lines.push({ at: job.updated_at, message: said });
			if (lines.length > 50) lines.splice(0, lines.length - 50);
		}
		this.byId[job.id] = job;
		this.#lastSeen.set(job.id, Date.now());
		if (TERMINAL.has(job.state)) {
			this.#finish(job);
			this.#pruneTerminal();
		}
	}

	#pruneTerminal() {
		const terminal = Object.values(this.byId).filter(
			(j) => TERMINAL.has(j.state) && !this.#tracked.has(j.id) && !this.#waiters.has(j.id)
		);
		if (terminal.length <= MAX_TERMINAL_JOBS) return;
		terminal.sort(
			(a, b) =>
				a.updated_at.localeCompare(b.updated_at) ||
				a.created_at.localeCompare(b.created_at) ||
				a.id.localeCompare(b.id)
		);
		const evict = terminal.length - MAX_TERMINAL_JOBS;
		for (let i = 0; i < evict; i += 1) {
			const id = terminal[i]!.id;
			delete this.byId[id];
			delete this.log[id];
			this.#lastSeen.delete(id);
		}
	}

	/** Seed from `GET /api/jobs` (on start and after a resync). */
	async load() {
		try {
			const list = await api.jobs({ limit: 100 });
			for (const j of list) this.upsert(j);
		} catch {
			// The panel just stays empty; pages show their own errors.
		} finally {
			this.loaded = true;
		}
	}

	/** Show progress and the result of a job started from this tab. */
	track(job: Job, opts: TrackOptions) {
		const toastId = opts.running
			? toasts.push({
					kind: 'job',
					title: opts.running,
					jobId: job.id,
					actions: opts.runningActions
				})
			: undefined;
		this.#tracked.set(job.id, { ...opts, toastId });
		this.upsert(job);
		// Fast jobs can finish (over SSE) before the POST that started them answers.
		const known = this.byId[job.id];
		if (known && !TERMINAL.has(job.state) && TERMINAL.has(known.state)) this.#finish(known);
		else this.#ensurePolling();
	}

	/** Resolves when the job finishes (any outcome). */
	waitFor(jobId: string): Promise<Job> {
		const j = this.byId[jobId];
		if (j && TERMINAL.has(j.state)) return Promise.resolve(j);
		return new Promise((resolve) => {
			this.#waiters.set(jobId, [...(this.#waiters.get(jobId) ?? []), resolve]);
			this.#ensurePolling();
		});
	}

	#finish(job: Job) {
		const waiters = this.#waiters.get(job.id);
		if (waiters) {
			this.#waiters.delete(job.id);
			for (const w of waiters) w(job);
		}
		const t = this.#tracked.get(job.id);
		if (!t) return;
		this.#tracked.delete(job.id);
		if (t.toastId !== undefined) toasts.dismiss(t.toastId);
		if (job.state === 'succeeded') {
			if (t.done) toasts.success(t.done, t.doneBody);
		} else if (job.state === 'cancelled') {
			toasts.push({
				kind: 'info',
				title: `${t.failed.replace(/^Couldn’t /, 'Cancelled: ')}`,
				body: 'Nothing else changed.'
			});
		} else {
			const e = toUiError(
				job.error ?? { code: 'internal', message: job.message, hint: null },
				t.failed
			);
			const actions: ToastAction[] = [...(t.failActions?.(job) ?? [])];
			if (t.retry) actions.push({ label: 'Try again', run: t.retry });
			toasts.error(e.title, e.detail, e.hint, actions);
		}
		t.onDone?.(job);
	}

	/** Backup for when SSE is down: poll jobs someone is waiting on that went quiet. */
	#ensurePolling() {
		if (this.#poller) return;
		this.#poller = setInterval(() => void this.#pollTick(), POLL_MS);
	}

	async #pollTick() {
		const ids = new Set([...this.#tracked.keys(), ...this.#waiters.keys()]);
		if (ids.size === 0) {
			clearInterval(this.#poller);
			this.#poller = undefined;
			return;
		}
		for (const id of ids) {
			if (Date.now() - (this.#lastSeen.get(id) ?? 0) < POLL_MS) continue;
			try {
				this.upsert(await api.job(id));
			} catch {
				// try again next tick
			}
		}
	}
}

export const jobs = new Jobs();
