<script lang="ts">
	// Status and completion overlays over the image-build console stage: waiting for boot,
	// reconnecting across unattended reboots, post-shutdown saving/ended states, and errors.
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { Job } from '#lib/api/types/Job.js';
	import type { ConsoleProblem } from '#lib/console/rules.js';
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
	import { dialogFocus } from '#lib/ui/dialog-focus.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';
	import type { BuildEndedState } from './build-console.js';

	let {
		jobId,
		buildTitle,
		job,
		jobError,
		isAdmin,
		notBuildJob,
		buildEnded,
		stepSummary,
		phase,
		attempt,
		maxAttempts,
		waitingForBoot,
		conflictMessage,
		protocol,
		problem,
		lostReason,
		idleMessage,
		onreconnect,
		onretryNow,
		oncancel,
		onretryJob
	}: {
		jobId: string;
		buildTitle: string;
		job: Job | undefined;
		jobError: Error | null;
		isAdmin: boolean;
		notBuildJob: boolean;
		buildEnded: BuildEndedState | null;
		stepSummary: string;
		phase: ConsolePhase;
		attempt: number;
		maxAttempts: number;
		waitingForBoot: boolean;
		conflictMessage: string;
		protocol: ConsoleProtocol | null;
		problem: ConsoleProblem | null;
		lostReason: string;
		idleMessage: string;
		onreconnect: () => void;
		onretryNow: () => void;
		oncancel: () => void;
		onretryJob: () => void;
	} = $props();

	const logUrl = $derived(`/api/images/logs/${encodeURIComponent(jobId)}`);
</script>

<svelte:window
	onkeydown={(e: KeyboardEvent) => {
		if (e.key === 'Escape' && !e.defaultPrevented && phase === 'reconnecting' && !buildEnded) {
			e.preventDefault();
			oncancel();
		}
	}}
/>

{#if !isAdmin}
	<div class="overlay-c">
		<div class="panel" role="alert">
			<h1 class="ptitle lg">Admin access required</h1>
			<p class="phint">Only admins can watch image build screens.</p>
			<div class="row action-row">
				<a class="btn btn-pri" href="/images">Back to images</a>
			</div>
		</div>
	</div>
{:else if jobError && !job}
	<div class="overlay-c">
		<div class="panel" role="alert">
			<h1 class="ptitle lg">Couldn’t load this build</h1>
			<p class="phint">{jobError.message}</p>
			<div class="row action-row">
				<button type="button" class="btn btn-pri" onclick={onretryJob}>Try again</button>
				<a class="btn btn-gh" href="/images">Back to images</a>
			</div>
		</div>
	</div>
{:else if notBuildJob}
	<div class="overlay-c">
		<div class="panel" role="alert">
			<h1 class="ptitle lg">No build screen for this job</h1>
			<p class="phint">Live screens are only available while building a base image.</p>
			<div class="row action-row">
				<a class="btn btn-pri" href="/images">Back to images</a>
			</div>
		</div>
	</div>
{:else if buildEnded}
	<div class="overlay-c">
		<div class="panel" role={buildEnded.kind === 'failed' ? 'alert' : 'status'}>
			<div class="spin-row">
				{#if buildEnded.kind === 'saving'}
					<Spinner size={18} style="color:var(--console-status-busy)" />
				{:else if buildEnded.kind === 'succeeded'}
					<span class="end-icon ok" aria-hidden="true"><Icon name="check" size={16} /></span>
				{:else if buildEnded.kind === 'failed'}
					<span class="end-icon err" aria-hidden="true"><Icon name="warning" size={16} /></span>
				{:else}
					<span class="end-icon stop" aria-hidden="true"><Icon name="stop" size={15} /></span>
				{/if}
				<h1 class="ptitle lg">{buildEnded.title}</h1>
			</div>
			<p class="phint">{buildEnded.hint}</p>
			{#if buildEnded.kind === 'saving' && job}
				<div class="stack g-6">
					<Progress value={job.progress} label={buildTitle} />
					{#if stepSummary}<span class="psub num">{stepSummary}</span>{/if}
				</div>
			{/if}
			<div class="row action-row">
				<a class="btn btn-pri" href="/images">Back to images</a>
				<a class="btn btn-sec" href={logUrl} target="_blank" rel="noopener">
					<Icon name="external" size={14} />Full build log<span class="sr-only">
						(opens in a new tab)
					</span>
				</a>
			</div>
		</div>
	</div>
{:else if phase === 'requesting' || phase === 'connecting' || phase === 'reconnecting'}
	<div class="overlay-c" role="status">
		<div class="panel">
			<div class="spin-row">
				<Spinner size={18} style="color:var(--console-status-busy)" />
				<span class="ptitle">
					{phase === 'reconnecting'
						? waitingForBoot
							? 'Waiting for the build screen…'
							: 'Reconnecting…'
						: 'Opening the build screen…'}
				</span>
			</div>
			{#if stepSummary}
				<span class="pstep num">{stepSummary}</span>
			{/if}
			<span class="psub">
				{#if phase === 'reconnecting'}
					{#if waitingForBoot}
						{conflictMessage ? `${conflictMessage}. ` : ''}Attempt {attempt || 1} of {maxAttempts}.
						The screen opens once the temporary machine starts.
					{:else}
						Connection dropped, often during a setup restart or resolution change. Attempt {attempt ||
							1} of {maxAttempts}.
					{/if}
				{:else}
					Usually a few seconds.
				{/if}
			</span>
			<div class="stack g-8 steps-list">
				<span class="step-line">
					<span class="step-dot" class:step-ok={phase !== 'requesting'} aria-hidden="true">
						{phase === 'requesting' ? '•' : '✓'}
					</span>Reaching the host
				</span>
				<span class="step-line">
					<span class="step-dot" aria-hidden="true">•</span>Opening the display{protocol
						? ` (${protocol.toUpperCase()})`
						: ''}
				</span>
			</div>
			{#if phase === 'reconnecting'}
				<div class="row action-row">
					<button type="button" class="btn btn-pri" onclick={onretryNow}>Retry now</button>
					<button type="button" class="btn btn-gh" onclick={oncancel}>Cancel</button>
					<a class="btn btn-gh" href={logUrl} target="_blank" rel="noopener">
						Full build log<span class="sr-only"> (opens in a new tab)</span>
					</a>
				</div>
			{/if}
		</div>
	</div>
{:else if phase === 'idle'}
	<div class="overlay-c translucent">
		<div
			class="panel"
			role="alertdialog"
			aria-modal="true"
			tabindex="-1"
			aria-labelledby="idle-t"
			aria-describedby="idle-d"
			use:dialogFocus
		>
			<h1 id="idle-t" class="ptitle lg">
				{idleMessage || 'Disconnected due to inactivity'}
			</h1>
			<p id="idle-d" class="phint">
				The build continues on the server. Reconnect to keep watching.
			</p>
			<div class="row action-row">
				<button type="button" class="btn btn-pri" onclick={onreconnect}>Reconnect</button>
				<a class="btn btn-gh" href="/images">Back to images</a>
			</div>
		</div>
	</div>
{:else if phase === 'failed' && problem}
	<div class="overlay-c">
		<div class="panel" role="alert">
			<h1 class="ptitle lg">{problem.title}</h1>
			{#if problem.detail}<p class="pbody">{problem.detail}</p>{/if}
			{#if problem.hint}<p class="phint">{problem.hint}</p>{/if}
			<div class="row action-row">
				{#if problem.retryable}
					<button type="button" class="btn btn-pri" onclick={onreconnect}>Try again</button>
				{/if}
				<a class="btn {problem.retryable ? 'btn-gh' : 'btn-pri'}" href="/images">Back to images</a>
				<a class="btn btn-gh" href={logUrl} target="_blank" rel="noopener">
					Full build log<span class="sr-only"> (opens in a new tab)</span>
				</a>
			</div>
		</div>
	</div>
{:else if phase === 'lost' || phase === 'closed'}
	<div class="overlay-c translucent">
		<div
			class="panel"
			role="alertdialog"
			aria-modal="true"
			tabindex="-1"
			aria-labelledby="dc-t"
			aria-describedby="dc-d"
			use:dialogFocus
		>
			<h1 id="dc-t" class="ptitle lg">Disconnected. The build continues on the server.</h1>
			<p id="dc-d" class="phint">
				{phase === 'closed'
					? 'You closed the build screen.'
					: `${lostReason} Reconnect to keep watching.`}
			</p>
			<div class="row action-row">
				<button type="button" class="btn btn-pri" onclick={onreconnect}>Reconnect</button>
				<a class="btn btn-gh" href="/images">Back to images</a>
				<a class="btn btn-gh" href={logUrl} target="_blank" rel="noopener">
					Full build log<span class="sr-only"> (opens in a new tab)</span>
				</a>
			</div>
		</div>
	</div>
{/if}

<style>
	.overlay-c {
		position: absolute;
		inset: 0;
		display: grid;
		place-items: center;
		background: var(--console-background);
		padding: 16px;
	}
	.overlay-c.translucent {
		background: color-mix(in srgb, var(--console-background) 72%, transparent);
	}
	.panel {
		background: var(--console-toolbar);
		border: 1px solid var(--console-border);
		border-radius: var(--radius-xl);
		padding: 24px 28px;
		width: min(460px, 100%);
		display: flex;
		flex-direction: column;
		gap: 12px;
		box-shadow: var(--shadow-lg);
	}
	.panel :global(.btn-gh) {
		color: var(--console-foreground);
	}
	.spin-row {
		display: flex;
		gap: 12px;
		align-items: center;
	}
	.end-icon {
		width: 26px;
		height: 26px;
		border-radius: 9999px;
		display: grid;
		place-items: center;
		flex: none;
	}
	.end-icon.ok {
		background: var(--status-running-soft);
		color: var(--console-status-running);
	}
	.end-icon.err {
		background: var(--status-error-soft);
		color: var(--status-error-text);
	}
	.end-icon.stop {
		background: var(--status-stopped-soft);
		color: var(--status-stopped-text);
	}
	.ptitle {
		font-size: 16px;
		font-weight: 600;
		overflow-wrap: anywhere;
		color: var(--console-foreground-strong);
		font-family: var(--font-sans);
		letter-spacing: 0;
	}
	.ptitle.lg {
		font-size: 18px;
		line-height: 26px;
	}
	.pstep {
		font-size: 13px;
		font-weight: 500;
		color: var(--console-foreground);
		overflow-wrap: anywhere;
	}
	.psub {
		font-size: 13px;
		color: var(--console-subtle);
		overflow-wrap: anywhere;
	}
	.pbody {
		font-size: 14px;
		color: var(--console-foreground);
		overflow-wrap: anywhere;
	}
	.phint {
		font-size: 14px;
		color: var(--console-muted);
		overflow-wrap: anywhere;
	}
	.steps-list {
		font-size: 13px;
	}
	.step-line {
		display: flex;
		gap: 8px;
		align-items: center;
	}
	.step-dot {
		color: var(--console-status-busy);
	}
	.step-dot.step-ok {
		color: var(--console-status-running);
	}
	.action-row {
		padding-top: 4px;
		flex-wrap: wrap;
	}
</style>
