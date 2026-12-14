<script lang="ts">
	// Step 5 of the new-machine wizard: live creation progress, step checklist, and
	// launch/recovery actions once the create job completes or fails.
	import type { Job } from '#lib/api/types/Job.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { OsChoice } from '#lib/domain/catalog.js';
	import type { PlanStep } from '#lib/domain/create-plan.js';
	import { timeLeft } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		machine,
		os,
		isIsoBoot = false,
		isoName = '',
		job,
		plan,
		createPct,
		createAt,
		ready,
		creatorName,
		onbackToReview,
		onagain
	}: {
		machine: Machine;
		os: OsChoice;
		isIsoBoot?: boolean;
		isoName?: string;
		job: Job | undefined;
		plan: PlanStep[];
		createPct: number;
		createAt: number;
		ready: boolean;
		creatorName: string;
		onbackToReview: () => void;
		onagain: () => void;
	} = $props();

	const failed = $derived(job?.state === 'failed' || job?.state === 'cancelled');
	const clampedPct = $derived(Math.max(0, Math.min(100, createPct)));
</script>

<section class="card creating-card">
	<div aria-hidden="true" class="monitor">
		<div class="screen" class:is-ready={ready} class:is-failed={failed}>
			<div class="fill" style:height="{clampedPct}%"></div>
			<span class="num big">{createPct}%</span>
		</div>
		<div class="stand"></div>
	</div>
	<div class="stack g-18">
		{#if failed && job}
			<StatusBadge
				class="self-start"
				look={{
					tone: 'err',
					shape: 'triangle',
					label: job.state === 'failed' ? 'Didn’t work' : 'Cancelled'
				}}
			/>
			<h2 id="wizard-step" tabindex="-1" class="creating-title">
				Couldn’t create {machine.name}
			</h2>
			{#if job.error}<ErrorNote error={job.error} />{/if}
			<div class="row">
				<button type="button" class="btn btn-pri btn-lg" onclick={onbackToReview}>
					Back to review
				</button>
				<a class="btn btn-gh btn-lg" href="/">Go to machines</a>
			</div>
		{:else}
			<StatusBadge
				class="self-start"
				look={ready
					? { tone: 'run', shape: 'circle', label: 'Ready' }
					: { tone: 'busy', shape: 'ring', label: `Creating ${createPct}%` }}
			/>
			<h2 id="wizard-step" tabindex="-1" class="creating-title">
				{ready ? `${machine.name} is ready` : `Creating ${machine.name}`}
			</h2>
			<ol class="plain stack g-12">
				{#each plan as s, i (s.label)}
					{@const done = i < createAt || ready}
					{@const now = !done && i === createAt}
					<li class="plan-item" aria-current={now ? 'step' : undefined}>
						<span class="plan-dot" class:done class:now>
							{#if done}
								<Icon name="check" size={13} stroke={2.5} />
							{:else if now}
								<Spinner size={14} />
							{/if}
						</span>
						<span class="plan-label" class:done class:now>
							Step {i + 1} of {plan.length}: {s.label.charAt(0).toLowerCase() + s.label.slice(1)}
						</span>
					</li>
				{/each}
			</ol>
			<div class="stack g-6">
				<Progress
					value={job && job.state !== 'queued' ? createPct / 100 : null}
					label="Creating {machine.name}"
					size="thick"
				/>
				<span class="sm muted">
					{job?.eta_seconds !== null && job?.eta_seconds !== undefined
						? `${timeLeft(job.eta_seconds)}. `
						: ''}{ready ? `Created by ${creatorName}.` : `Started by ${creatorName}.`}
				</span>
			</div>
			{#if !ready && machine.os === 'windows' && !isIsoBoot}
				<div class="note info" role="note" style="max-width:520px">
					<Icon name="clock" /><span>
						Windows takes about {os.minutes} minutes, including
						<b class="semi">one automatic restart</b>. Progress can stall for several minutes;
						that’s normal.
					</span>
				</div>
			{/if}
			{#if ready && isIsoBoot}
				<div class="note info" role="note" style="max-width:520px">
					<Icon name="info" /><span>
						Booted from <b class="semi">{isoName || 'the ISO'}</b>. Install the OS in the console,
						then eject the ISO on the machine’s page.
					</span>
				</div>
			{/if}
			{#if !ready}
				<p class="sm muted">You can close this tab. Progress shows on the machine’s card.</p>
			{/if}
			<div class="row">
				{#if ready}
					<a class="btn btn-pri btn-lg" href="/machines/{machine.id}/console">
						<Icon name={os.terminal ? 'terminal' : 'desktop'} size={18} />{isIsoBoot
							? 'Open console'
							: os.terminal
								? 'Open terminal'
								: 'Open desktop'}
					</a>
					<a class="btn btn-gh btn-lg" href="/machines/{machine.id}">Details</a>
				{:else}
					<a class="btn btn-pri btn-lg" href="/?new={machine.id}">Go to machines</a>
				{/if}
				<button type="button" class="btn btn-gh btn-lg" onclick={onagain}>Create another</button>
			</div>
		{/if}
	</div>
</section>

<style>
	.creating-card {
		padding: clamp(20px, 4vw, 40px);
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(300px, 100%), 1fr));
		gap: 40px;
		align-items: center;
	}
	.creating-title {
		font-size: 28px;
		line-height: 34px;
		overflow-wrap: anywhere;
	}
	.monitor {
		display: flex;
		flex-direction: column;
		align-items: center;
	}
	.screen {
		position: relative;
		width: min(320px, 100%);
		aspect-ratio: 16 / 10;
		border-radius: 12px;
		border: 2px solid var(--border);
		background:
			radial-gradient(color-mix(in srgb, var(--foreground) 7%, transparent) 1px, transparent 1px) 0
				0 / 16px 16px,
			var(--muted);
		overflow: hidden;
		display: grid;
		place-items: center;
	}
	.fill {
		position: absolute;
		inset: auto 0 0 0;
		background: color-mix(in srgb, var(--status-busy) 24%, transparent);
		border-top: 2px solid var(--status-busy);
		transition: height 320ms var(--ease-standard);
	}
	.screen.is-ready .fill {
		background: color-mix(in srgb, var(--status-running) 22%, transparent);
		border-top-color: var(--status-running);
	}
	.screen.is-failed .fill {
		background: color-mix(in srgb, var(--status-error) 20%, transparent);
		border-top-color: var(--status-error);
	}
	.big {
		position: relative;
		font-size: 36px;
		font-weight: 600;
		letter-spacing: -0.02em;
		color: var(--foreground);
	}
	.stand {
		width: 72px;
		height: 12px;
		background: var(--border);
		border-radius: 0 0 6px 6px;
	}
	.plan-item {
		display: flex;
		gap: 12px;
		align-items: center;
	}
	.plan-dot {
		width: 24px;
		height: 24px;
		border-radius: 9999px;
		display: grid;
		place-items: center;
		flex: none;
		color: var(--status-busy);
		border: 1.5px solid var(--input);
	}
	.plan-dot.done {
		background: var(--status-running-soft);
		border-color: var(--status-running);
		color: var(--status-running-text);
	}
	.plan-dot.now {
		border-color: var(--status-busy);
	}
	.plan-label {
		color: var(--muted-foreground);
	}
	.plan-label.done,
	.plan-label.now {
		color: var(--foreground);
		font-weight: 500;
	}
	@media (prefers-reduced-motion: reduce) {
		.fill {
			transition: none;
		}
	}
</style>
