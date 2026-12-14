<script lang="ts">
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { Job } from '#lib/api/types/Job.js';
	import ConsoleStatusOverlay from '#lib/console/ConsoleStatusOverlay.svelte';
	import type { ConsoleProblem } from '#lib/console/rules.js';
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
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
	const hasPriority = $derived(!isAdmin || (!!jobError && !job) || notBuildJob || !!buildEnded);
</script>

{#snippet buildLogLink()}
	<a class="btn btn-gh" href={logUrl} target="_blank" rel="noopener">
		Full build log<span class="sr-only"> (opens in a new tab)</span>
	</a>
{/snippet}

{#snippet priorityState()}
	<div class="overlay-c">
		{#if !isAdmin}
			<div class="panel wide" role="alert">
				<h1 class="ptitle lg">Operator or admin access required</h1>
				<p class="phint">Only admins and operators can watch image build screens.</p>
				<div class="row action-row"><a class="btn btn-pri" href="/images">Back to images</a></div>
			</div>
		{:else if jobError && !job}
			<div class="panel wide" role="alert">
				<h1 class="ptitle lg">Couldn’t load this build</h1>
				<p class="phint">{jobError.message}</p>
				<div class="row action-row">
					<button type="button" class="btn btn-pri" onclick={onretryJob}>Try again</button>
					<a class="btn btn-gh" href="/images">Back to images</a>
				</div>
			</div>
		{:else if notBuildJob}
			<div class="panel wide" role="alert">
				<h1 class="ptitle lg">No build screen for this job</h1>
				<p class="phint">Live screens are only available while building a base image.</p>
				<div class="row action-row"><a class="btn btn-pri" href="/images">Back to images</a></div>
			</div>
		{:else if buildEnded}
			<div class="panel wide" role={buildEnded.kind === 'failed' ? 'alert' : 'status'}>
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
		{/if}
	</div>
{/snippet}

<ConsoleStatusOverlay
	{phase}
	{waitingForBoot}
	{protocol}
	{problem}
	{lostReason}
	{idleMessage}
	wide
	allowEscapeCancel={!buildEnded}
	backHref="/images"
	backLabel="Back to images"
	waitingTitle="Waiting for the build screen…"
	openingTitle="Opening the build screen…"
	waitingHint="{conflictMessage ? `${conflictMessage}. ` : ''}Attempt {attempt ||
		1} of {maxAttempts}. The screen opens once the temporary machine starts."
	reconnectingHint="Connection dropped, often during a setup restart or resolution change. Attempt {attempt ||
		1} of {maxAttempts}."
	step1Label="Reaching the build node"
	step2Label="Opening the display"
	{stepSummary}
	idleBody="The build continues on the server. Reconnect to keep watching."
	disconnectedTitle="Disconnected. The build continues on the server."
	closedBody="You closed the build screen."
	lostSuffix="Reconnect to keep watching."
	priority={hasPriority ? priorityState : undefined}
	extraAction={buildLogLink}
	{onreconnect}
	{onretryNow}
	{oncancel}
/>

<style>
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
</style>
