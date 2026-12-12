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

	const failed = $derived(job?.state === 'failed' || job?.state === 'cancelled');
	const clampedPct = $derived(Math.max(0, Math.min(100, createPct)));
</script>

<section class="card creating-card">
	<div aria-hidden="true" class="monitor">
		<div class="screen" class:is-ready={ready} class:is-failed={failed}>
			<div class="screen-grid"></div>
			<div class="fill" style:height="{clampedPct}%">
				<svg
					class="wave wave-back"
					viewBox="0 0 320 24"
					preserveAspectRatio="none"
					aria-hidden="true"
				>
					<path d="M0,12 Q40,3 80,12 T160,12 T240,12 T320,12 L320,24 L0,24 Z" />
				</svg>
				<svg
					class="wave wave-front"
					viewBox="0 0 320 24"
					preserveAspectRatio="none"
					aria-hidden="true"
				>
					<path d="M0,12 Q40,21 80,12 T160,12 T240,12 T320,12 L320,24 L0,24 Z" />
					<path class="wave-crest" d="M0,12 Q40,21 80,12 T160,12 T240,12 T320,12" fill="none" />
				</svg>
				{#if !failed}
					<div class="bubbles">
						<span class="bubble b1"></span>
						<span class="bubble b2"></span>
						<span class="bubble b3"></span>
						<span class="bubble b4"></span>
						<span class="bubble b5"></span>
						<span class="bubble b6"></span>
					</div>
				{/if}
			</div>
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
							{#if done}
								<svg
									class="check-svg"
									viewBox="0 0 16 16"
									width="13"
									height="13"
									aria-hidden="true"
								>
									<path
										class="check-path"
										d="M3.2 8.4L6.6 11.8L13 4.8"
										fill="none"
										stroke="currentColor"
										stroke-width="2.6"
										stroke-linecap="round"
										stroke-linejoin="round"
										pathLength="1"
									/>
								</svg>
							{:else if now}<Spinner size={14} />{/if}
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
		transition:
			background-color var(--duration-base) var(--ease-standard),
			border-color var(--duration-base) var(--ease-standard),
			color var(--duration-base) var(--ease-standard);
	}
	.plan-dot.done {
		background: var(--status-running-soft);
		color: var(--status-running);
		border: 0;
		animation: dot-pop 300ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) backwards;
	}
	.plan-dot.now {
		background: var(--status-busy-soft);
		color: var(--status-busy);
		border: 0;
		animation: dot-pulse 2.2s ease-in-out infinite;
	}
	.check-svg {
		display: block;
		overflow: visible;
	}
	.check-path {
		stroke-dasharray: 1;
		stroke-dashoffset: 1;
		animation: check-draw 260ms var(--ease-snappy, cubic-bezier(0.16, 1, 0.3, 1)) 50ms forwards;
	}
	.plan-label {
		font-weight: 400;
		color: var(--muted-foreground);
		transition: color var(--duration-fast) var(--ease-standard);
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
		pointer-events: none;
	}
	.screen {
		position: absolute;
		inset: 0 0 12% 0;
		border-radius: 18px;
		border: 4px solid var(--foreground);
		background: var(--muted);
		overflow: hidden;
		--liquid-front: color-mix(in srgb, var(--primary) 28%, var(--muted));
		--liquid-back: color-mix(in srgb, var(--primary) 14%, transparent);
		--liquid-crest: color-mix(in srgb, var(--primary) 42%, transparent);
		transition: border-color var(--duration-slow) var(--ease-standard);
	}
	.screen.is-ready {
		--liquid-front: color-mix(in srgb, var(--status-running) 22%, var(--muted));
		--liquid-back: color-mix(in srgb, var(--status-running) 12%, transparent);
		--liquid-crest: color-mix(in srgb, var(--status-running) 40%, transparent);
	}
	.screen.is-failed {
		--liquid-front: var(--status-error-soft);
		--liquid-back: color-mix(in srgb, var(--status-error) 10%, transparent);
		--liquid-crest: color-mix(in srgb, var(--status-error) 35%, transparent);
	}
	.screen-grid {
		position: absolute;
		inset: 0;
		background-image: radial-gradient(
			circle,
			color-mix(in srgb, var(--foreground) 12%, transparent) 1px,
			transparent 1px
		);
		background-size: 18px 18px;
		opacity: 0.55;
	}
	.fill {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		background: var(--liquid-front);
		transition:
			height var(--duration-slow) var(--ease-standard),
			background-color var(--duration-slow) var(--ease-standard);
	}
	.wave {
		position: absolute;
		left: 0;
		bottom: calc(100% - 1px);
		width: 200%;
		height: 20px;
		display: block;
	}
	.wave-back {
		animation: beaker-wave-rev 7.4s linear infinite;
	}
	.wave-back path {
		fill: var(--liquid-back);
		transition: fill var(--duration-slow) var(--ease-standard);
	}
	.wave-front {
		animation: beaker-wave 4.8s linear infinite;
	}
	.wave-front path {
		fill: var(--liquid-front);
		transition: fill var(--duration-slow) var(--ease-standard);
	}
	.wave-front .wave-crest {
		fill: none;
		stroke: var(--liquid-crest);
		stroke-width: 1.5;
		vector-effect: non-scaling-stroke;
	}
	.screen.is-failed .wave-back,
	.screen.is-failed .wave-front {
		animation-play-state: paused;
	}
	.bubbles {
		position: absolute;
		inset: 0;
		overflow: hidden;
	}
	.bubble {
		position: absolute;
		bottom: -14px;
		border-radius: 9999px;
		background: color-mix(in srgb, var(--card) 70%, transparent);
		border: 1px solid color-mix(in srgb, var(--card) 85%, transparent);
		opacity: 0;
		animation: bubble-rise var(--dur, 3.6s) ease-in var(--delay, 0s) infinite;
	}
	.screen.is-ready .bubble {
		animation-duration: 6.4s;
	}
	.b1 {
		left: 14%;
		width: 7px;
		height: 7px;
		--dur: 3.4s;
		--delay: -0.6s;
		--sway: 5px;
	}
	.b2 {
		left: 29%;
		width: 10px;
		height: 10px;
		--dur: 4.3s;
		--delay: -2.1s;
		--sway: -6px;
	}
	.b3 {
		left: 48%;
		width: 5px;
		height: 5px;
		--dur: 2.9s;
		--delay: -1.4s;
		--sway: 4px;
	}
	.b4 {
		left: 64%;
		width: 9px;
		height: 9px;
		--dur: 4.1s;
		--delay: -3.2s;
		--sway: -5px;
	}
	.b5 {
		left: 78%;
		width: 6px;
		height: 6px;
		--dur: 3.2s;
		--delay: -0.9s;
		--sway: 5px;
	}
	.b6 {
		left: 88%;
		width: 8px;
		height: 8px;
		--dur: 3.8s;
		--delay: -2.6s;
		--sway: -4px;
	}
	.big {
		position: absolute;
		left: 24px;
		top: 20px;
		z-index: 2;
		font: 600 56px/1 var(--font-display);
		letter-spacing: -0.03em;
		color: var(--foreground);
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
	@keyframes beaker-wave {
		from {
			transform: translateX(0);
		}
		to {
			transform: translateX(-50%);
		}
	}
	@keyframes beaker-wave-rev {
		from {
			transform: translateX(-50%);
		}
		to {
			transform: translateX(0);
		}
	}
	@keyframes bubble-rise {
		0% {
			transform: translate3d(0, 0, 0) scale(0.75);
			opacity: 0;
		}
		18% {
			opacity: 0.78;
		}
		55% {
			transform: translate3d(var(--sway, 4px), -95px, 0) scale(1);
			opacity: 0.65;
		}
		100% {
			transform: translate3d(0, -190px, 0) scale(0.85);
			opacity: 0;
		}
	}
	@keyframes check-draw {
		from {
			stroke-dashoffset: 1;
		}
		to {
			stroke-dashoffset: 0;
		}
	}
	@keyframes dot-pop {
		0% {
			transform: scale(0.82);
		}
		60% {
			transform: scale(1.06);
		}
		100% {
			transform: scale(1);
		}
	}
	@keyframes dot-pulse {
		0%,
		100% {
			box-shadow: 0 0 0 0 color-mix(in srgb, var(--status-busy) 32%, transparent);
		}
		50% {
			box-shadow: 0 0 0 5px color-mix(in srgb, var(--status-busy) 0%, transparent);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.plan-dot.done,
		.plan-dot.now,
		.check-path,
		.wave-back,
		.wave-front,
		.bubble {
			animation: none;
		}
		.check-path {
			stroke-dashoffset: 0;
		}
		.bubbles {
			display: none;
		}
	}
</style>
