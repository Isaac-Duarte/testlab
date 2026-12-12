<script lang="ts">
	// A download/check/build job on the Images screen: its steps, progress, and the server's
	// log as it works. Builds take 15+ minutes, so it says plainly that closing the tab is fine.
	import { createQuery } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import type { Job } from '#lib/api/types/Job.js';
	import { cancelJob } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { jobLogQuery } from '#lib/data/queries.svelte.js';
	import { timeLeft } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';

	let {
		jobId,
		what,
		minutes,
		canCancel = false
	}: {
		jobId: string;
		/** "Building the Windows 11 base image" */
		what: string;
		/** Rough total minutes, for "about N minutes in all". */
		minutes?: number | null;
		canCancel?: boolean;
	} = $props();

	// The jobs store has it when SSE delivered it; otherwise ask (another tab started it).
	const fetched = createQuery(() => ({
		queryKey: ['job-poll', jobId],
		queryFn: () => api.job(jobId),
		enabled: !jobs.byId[jobId],
		refetchInterval: 5000
	}));
	const job: Job | undefined = $derived(jobs.byId[jobId] ?? fetched.data);
	const steps = $derived(job?.steps ?? []);
	const at = $derived(job?.state === 'succeeded' ? steps.length : (job?.step_index ?? 0));
	const log = jobLogQuery(
		() => jobId,
		40,
		() => !!job
	);
	let lastLogJobId: string | undefined;
	let lastLogTick: string | undefined;
	$effect(() => {
		const jid = job?.id;
		const tick = job?.updated_at;
		if (jid !== lastLogJobId) {
			lastLogJobId = jid;
			lastLogTick = tick;
			return;
		}
		if (tick && lastLogTick !== undefined && tick !== lastLogTick) {
			void log.refetch();
		}
		lastLogTick = tick;
	});
	const lines = $derived((log.data ?? []).slice(-12));
	const isBuild = $derived(job?.kind === 'build_golden');
	const clock = (iso: string) =>
		new Date(iso).toLocaleTimeString(undefined, {
			hour: '2-digit',
			minute: '2-digit',
			second: '2-digit',
			hour12: false
		});
	const startedAgo = $derived(
		job ? Math.max(0, Math.round((Date.now() - new Date(job.created_at).getTime()) / 60000)) : 0
	);
	let cancelOpen = $state(false);
	// For screen readers: one line per step change and at the end, not every progress tick.
	const announce = $derived(
		!job
			? ''
			: job.state === 'succeeded'
				? `${what}: done.`
				: job.state === 'failed'
					? `${what} didn’t work. ${job.error?.message ?? ''}`
					: job.state === 'cancelled'
						? `${what}: cancelled.`
						: steps.length > 1 && job.state === 'running'
							? `${what}: step ${Math.min(at + 1, steps.length)} of ${steps.length}, ${steps[Math.min(at, steps.length - 1)]}.`
							: ''
	);
	let logEl = $state<HTMLElement>();
	$effect(() => {
		void lines.length;
		if (logEl) logEl.scrollTop = logEl.scrollHeight;
	});
</script>

<span class="sr-only" role="status" aria-atomic="true">{announce}</span>
{#if job}
	<div class="stack" style="gap:12px">
		<div class="stack" style="gap:6px">
			<div class="sm" style="display:flex;justify-content:space-between;gap:12px;flex-wrap:wrap">
				<span style="font-weight:600">
					{job.state === 'queued' ? 'Waiting to start' : job.message || what}
				</span>
				<span class="muted num">
					{#if job.eta_seconds !== null}{timeLeft(job.eta_seconds)}{:else if minutes}About {minutes} min
						in all{/if}{#if startedAgo >= 1}, started {startedAgo} min ago{/if}
				</span>
			</div>
			<Progress value={job.state === 'queued' ? null : job.progress} label={what} />
		</div>
		{#if steps.length > 1}
			<ol class="plain stack" style="gap:6px" aria-label="Steps">
				{#each steps as s, i (s)}
					{@const done = i < at}
					{@const now = i === at && job.state === 'running'}
					<li
						class="sm"
						style="display:flex;gap:10px;align-items:center;color:{done || now
							? 'var(--foreground)'
							: 'var(--muted-foreground)'};font-weight:{now ? 600 : 400}"
						aria-current={now ? 'step' : undefined}
					>
						<span
							class="dot"
							style:background={done
								? 'var(--status-running-soft)'
								: now
									? 'var(--status-busy-soft)'
									: 'transparent'}
							style:color={done ? 'var(--status-running)' : 'var(--status-busy)'}
							style:border={done || now ? '0' : '1.5px solid var(--input)'}
						>
							{#if done}<Icon name="check" size={11} stroke={3} />{:else if now}<Spinner
									size={11}
								/>{/if}
						</span>
						<span>
							<span class="sr-only">{done ? 'Done: ' : now ? 'Now: ' : 'Next: '}</span>Step {i + 1} of
							{steps.length}: {s}
						</span>
					</li>
				{/each}
			</ol>
		{/if}
		<div class="note info" style="margin:0">
			<Icon name="info" />
			<span>
				{#if isBuild}
					Unattended install. Progress can stall for several minutes; that’s normal.
					<b style="font-weight:600">You can close this tab</b>; the build continues on the server.
				{:else}
					You can close this tab; it continues on the server.
				{/if}
			</span>
		</div>
		<div class="stack" style="gap:6px">
			<div
				style="display:flex;justify-content:space-between;gap:8px;align-items:baseline;flex-wrap:wrap"
			>
				<span class="sm" style="font-weight:600" id="log-{jobId}">Server log</span>
				{#if isBuild}<a class="xs" href="/api/images/logs/{jobId}" target="_blank" rel="noopener">
						Full build log<span class="sr-only"> (opens in a new tab)</span>
					</a>{/if}
			</div>
			<!-- A log, but not read out line by line: the status above announces each step. It scrolls, so it takes keyboard focus. -->
			<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
			<div
				bind:this={logEl}
				class="cmd"
				role="log"
				aria-live="off"
				tabindex="0"
				aria-labelledby="log-{jobId}"
				style="white-space:pre-wrap;max-height:200px;overflow:auto"
			>
				{#each lines as l, i (i)}<div style="display:flex;gap:14px">
						<span style="opacity:0.6;flex:none">{clock(l.at)}</span><span>{l.message}</span>
					</div>{:else}<span style="opacity:0.6">Waiting for the first update…</span>{/each}
			</div>
		</div>
		{#if canCancel && (job.state === 'running' || job.state === 'queued')}
			<div class="row" style="gap:8px">
				{#if isBuild && job.state === 'running'}
					<a class="btn btn-sec btn-sm" href="/images/builds/{encodeURIComponent(jobId)}/console">
						<Icon name="eye" size={14} />Watch screen
					</a>
				{/if}
				<button type="button" class="btn btn-gh btn-sm" onclick={() => (cancelOpen = true)}>
					{isBuild ? 'Stop the build…' : 'Cancel…'}
				</button>
			</div>
			<Dialog
				bind:open={cancelOpen}
				alert
				title={isBuild ? 'Stop building the base image?' : 'Cancel this?'}
				description={isBuild
					? 'The partly built machine is deleted. A new build starts from the beginning.'
					: 'Progress so far is discarded.'}
			>
				{#snippet actions()}
					<button type="button" class="btn btn-gh" onclick={() => (cancelOpen = false)}>
						Keep going
					</button>
					<button
						type="button"
						class="btn btn-des"
						onclick={() => {
							cancelOpen = false;
							void cancelJob(job, what.charAt(0).toLowerCase() + what.slice(1));
						}}
					>
						{isBuild ? 'Stop the build' : 'Cancel it'}
					</button>
				{/snippet}
			</Dialog>
		{/if}
	</div>
{:else}
	<span class="sm muted">Working on it…</span>
{/if}

<style>
	.dot {
		width: 18px;
		height: 18px;
		border-radius: 9999px;
		display: grid;
		place-items: center;
		flex: none;
	}
</style>
