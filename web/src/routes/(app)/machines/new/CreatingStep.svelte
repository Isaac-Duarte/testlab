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
		job: Job | undefined;
		plan: PlanStep[];
		createPct: number;
		createAt: number;
		ready: boolean;
		creatorName: string;
		onbackToReview: () => void;
		onagain: () => void;
	} = $props();
</script>

<section class="card creating-card">
	<div aria-hidden="true" class="monitor">
		<div class="screen">
			<div class="fill" style:height="{createPct}%"></div>
			<span class="num big">{createPct}%</span>
		</div>
		<div class="stand"></div>
	</div>
	<div class="stack g-18">
		{#if job?.state === 'failed' || job?.state === 'cancelled'}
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
				</button><a class="btn btn-gh btn-lg" href="/">Go to machines</a>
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
							{#if done}<Icon name="check" size={13} stroke={3} />{:else if now}<Spinner
									size={14}
								/>{/if}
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
			{#if !ready && machine.os === 'windows'}
				<div class="note info win-note" role="note">
					<Icon name="clock" /><span>
						Windows takes about {os.minutes} minutes, including
						<b class="semi">one automatic restart</b>. Progress can stall for several minutes;
						that’s normal.
					</span>
				</div>
			{/if}
			{#if !ready}<p class="sm muted tab-note">
					You can close this tab. Progress shows on the machine’s card.
				</p>{/if}
			<div class="row">
				{#if ready}
					<a class="btn btn-pri btn-lg" href="/machines/{machine.id}/console">
						<Icon name={os.terminal ? 'terminal' : 'desktop'} size={18} />{os.terminal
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
		background: transparent;
		color: var(--status-busy);
		border: 1.5px solid var(--input);
	}
	.plan-dot.done {
		background: var(--status-running-soft);
		color: var(--status-running);
		border: 0;
	}
	.plan-dot.now {
		background: var(--status-busy-soft);
		color: var(--status-busy);
		border: 0;
	}
	.plan-label {
		font-weight: 400;
		color: var(--muted-foreground);
	}
	.plan-label.done {
		color: var(--foreground);
	}
	.plan-label.now {
		font-weight: 600;
		color: var(--foreground);
	}
	.win-note {
		max-width: 480px;
		margin: 0;
	}
	.tab-note {
		max-width: 440px;
	}
	.monitor {
		position: relative;
		aspect-ratio: 16 / 11;
		max-width: 520px;
		width: 100%;
		justify-self: center;
	}
	.screen {
		position: absolute;
		inset: 0 0 12% 0;
		border-radius: 18px;
		border: 4px solid var(--foreground);
		background: var(--muted);
		overflow: hidden;
	}
	.fill {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		background: color-mix(in srgb, var(--primary) 30%, var(--muted));
		transition: height var(--duration-slow) var(--ease-standard);
	}
	.big {
		position: absolute;
		left: 24px;
		top: 20px;
		font: 600 56px/1 var(--font-display);
		letter-spacing: -0.03em;
	}
	.stand {
		position: absolute;
		left: 36%;
		right: 36%;
		bottom: 0;
		height: 6px;
		border-radius: 9999px;
		background: var(--foreground);
	}
</style>
