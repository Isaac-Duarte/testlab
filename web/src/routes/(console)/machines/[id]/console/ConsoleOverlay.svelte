<script lang="ts">
	// Status and recovery overlays over the console stage: connecting progress, connection
	// failure (with Start / Retry), disconnected dialog, and machine-load error.
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { ConsoleProblem } from '#lib/console/rules.js';
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
	import { dialogFocus } from '#lib/ui/dialog-focus.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';

	let {
		machineId,
		machine,
		machineError,
		what,
		phase,
		attempt,
		maxAttempts,
		waitingForBoot,
		protocol,
		problem,
		lostReason,
		idleMessage,
		canAct,
		starting,
		onstart,
		onreconnect,
		onretryNow,
		oncancel,
		onretryMachine
	}: {
		machineId: string;
		machine: Machine | undefined;
		machineError: Error | null;
		what: string;
		phase: ConsolePhase;
		attempt: number;
		maxAttempts: number;
		waitingForBoot: boolean;
		protocol: ConsoleProtocol | null;
		problem: ConsoleProblem | null;
		lostReason: string;
		idleMessage: string;
		canAct: boolean;
		starting: boolean;
		onstart: () => void;
		onreconnect: () => void;
		onretryNow: () => void;
		oncancel: () => void;
		onretryMachine: () => void;
	} = $props();

	const canStartAction = $derived(
		!!problem?.canStart &&
			canAct &&
			machine?.state !== 'running' &&
			machine?.state !== 'creating' &&
			machine?.state !== 'starting'
	);
	const isHibernated = $derived(machine?.state === 'hibernated');

	const hostReached = $derived(
		phase === 'connecting' || (phase === 'reconnecting' && waitingForBoot)
	);
	const hop1State = $derived<'done' | 'active'>(hostReached ? 'done' : 'active');
	const hop2State = $derived<'idle' | 'active'>(phase === 'requesting' ? 'idle' : 'active');
	const hostNodeState = $derived<'done' | 'active'>(hostReached ? 'done' : 'active');
	const guestNodeState = $derived<'idle' | 'active'>(phase === 'requesting' ? 'idle' : 'active');
	const step1Done = $derived(phase !== 'requesting');
</script>

<svelte:window
	onkeydown={(e: KeyboardEvent) => {
		if (e.key === 'Escape' && !e.defaultPrevented && phase === 'reconnecting') {
			e.preventDefault();
			oncancel();
		}
	}}
/>

{#if machineError}
	<div class="overlay-c handshake-stage is-error">
		<div class="panel" role="alert">
			<h1 class="ptitle">Couldn’t open this machine</h1>
			<p class="phint">{machineError.message}</p>
			<div class="row">
				<button type="button" class="btn btn-pri" onclick={onretryMachine}>Try again</button><a
					class="btn btn-gh"
					href="/"
				>
					Back to machines
				</a>
			</div>
		</div>
	</div>
{:else if phase === 'requesting' || phase === 'connecting' || phase === 'reconnecting'}
	<div class="overlay-c handshake-stage" role="status">
		<div class="panel">
			<div class="spin-row">
				<Spinner size={18} style="color:var(--console-status-busy)" />
				<span class="ptitle">
					{phase === 'reconnecting'
						? waitingForBoot
							? `Waiting for the ${what} to finish starting…`
							: 'Reconnecting…'
						: `Opening the ${what}…`}
				</span>
			</div>
			<span class="psub">
				{phase === 'reconnecting'
					? waitingForBoot
						? `Attempt ${attempt || 1} of ${maxAttempts}. This can take up to a minute while the machine finishes starting.`
						: `Connection dropped, often during a restart or resolution change. Attempt ${attempt || 1} of ${maxAttempts}.`
					: 'Usually a few seconds.'}
			</span>

			<div class="handshake-trace" aria-hidden="true">
				<svg class="handshake-svg" viewBox="0 0 340 58" width="100%" aria-hidden="true">
					<!-- Hop 1: Browser -> Host -->
					<g class="ht-hop is-{hop1State}">
						<path class="ht-track" d="M 57 22 L 150 22" />
						{#if hop1State === 'active'}
							<path class="ht-flow" d="M 57 22 L 150 22" />
							<path class="ht-pulse" d="M 57 22 L 150 22" pathLength="100" />
							<path class="ht-pulse-core" d="M 57 22 L 150 22" pathLength="100" />
						{/if}
						<path class="ht-arrow" d="M 145 18.5 L 150.5 22 L 145 25.5" />
					</g>

					<!-- Hop 2: Host -> Guest -->
					<g
						class="ht-hop is-{hop2State}"
						style:--hop-delay={hop1State === 'active' ? '0.45s' : '0s'}
					>
						<path class="ht-track" d="M 189 22 L 282 22" />
						{#if hop2State === 'active'}
							<path class="ht-flow" d="M 189 22 L 282 22" />
							<path class="ht-pulse" d="M 189 22 L 282 22" pathLength="100" />
							<path class="ht-pulse-core" d="M 189 22 L 282 22" pathLength="100" />
						{/if}
						<path class="ht-arrow" d="M 277 18.5 L 282.5 22 L 277 25.5" />
					</g>

					<!-- Node 1: Browser -->
					<g class="ht-node is-done">
						<circle class="ht-node-bg" cx="38" cy="22" r="13" />
						<rect class="ht-node-icon" x="32" y="17.5" width="12" height="9" rx="1.8" />
						<path class="ht-node-icon" d="M 32 20.5 L 44 20.5" />
						<text class="ht-label" x="38" y="51" text-anchor="middle">Browser</text>
					</g>

					<!-- Node 2: Host -->
					<g class="ht-node is-{hostNodeState}">
						{#if hostNodeState === 'active'}
							<circle class="ht-node-ring" cx="170" cy="22" r="13" />
						{/if}
						<circle class="ht-node-bg" cx="170" cy="22" r="13" />
						<rect class="ht-node-icon" x="164" y="17" width="12" height="4.2" rx="1.1" />
						<rect class="ht-node-icon" x="164" y="22.8" width="12" height="4.2" rx="1.1" />
						<text class="ht-label" x="170" y="51" text-anchor="middle">Host</text>
					</g>

					<!-- Node 3: Guest -->
					<g class="ht-node is-{guestNodeState}">
						{#if guestNodeState === 'active'}
							<circle class="ht-node-ring" cx="302" cy="22" r="13" />
						{/if}
						<circle class="ht-node-bg" cx="302" cy="22" r="13" />
						<rect class="ht-node-icon" x="296" y="17.5" width="12" height="9" rx="1.8" />
						<path class="ht-node-icon" d="M 299 20.5 L 301.2 22.3 L 299 24.1" />
						<path class="ht-node-icon" d="M 303 24.1 L 305.5 24.1" />
						<text class="ht-label" x="302" y="51" text-anchor="middle">Guest</text>
					</g>
				</svg>
			</div>

			<div class="stack g-8 steps-list">
				<span class="step-line" class:step-active={!step1Done}>
					<span class="step-mark" aria-hidden="true">
						<svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
							{#if step1Done}
								<circle class="step-mark-ring" cx="8" cy="8" r="6.8" />
								<path class="step-check-path" d="M 4.6 8.2 L 6.9 10.5 L 11.6 5.6" pathLength="1" />
							{:else}
								<circle class="step-dot-pulse" cx="8" cy="8" r="3.6" />
								<circle class="step-dot-core" cx="8" cy="8" r="3" />
							{/if}
						</svg>
					</span>Reaching the host
				</span>
				<span class="step-line" class:step-wait={!step1Done} class:step-active={step1Done}>
					<span class="step-mark" aria-hidden="true">
						<svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
							{#if step1Done}
								<circle class="step-dot-pulse" cx="8" cy="8" r="3.6" />
								<circle class="step-dot-core" cx="8" cy="8" r="3" />
							{:else}
								<circle class="step-dot-idle" cx="8" cy="8" r="2.6" />
							{/if}
						</svg>
					</span>Opening the {what}{protocol ? ` (${protocol.toUpperCase()})` : ''}
				</span>
			</div>
			{#if phase === 'reconnecting'}
				<div class="row action-row">
					<button type="button" class="btn btn-pri" onclick={onretryNow}>Retry now</button>
					<button type="button" class="btn btn-gh" onclick={oncancel}>Cancel</button>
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
				The machine is still running, but it may hibernate or stop automatically if it stays idle.
				Reconnect to continue.
			</p>
			<div class="row action-row">
				<button type="button" class="btn btn-pri" onclick={onreconnect}>Reconnect</button>
				<a class="btn btn-gh" href="/machines/{machineId}">Back to machine</a>
			</div>
		</div>
	</div>
{:else if phase === 'failed' && problem}
	<div class="overlay-c handshake-stage is-error">
		<div class="panel" role="alert">
			<h1 class="ptitle lg">{problem.title}</h1>
			{#if problem.detail}<p class="pbody">{problem.detail}</p>{/if}
			{#if problem.hint}<p class="phint">{problem.hint}</p>{/if}
			<div class="row action-row">
				{#if canStartAction}
					<button type="button" class="btn btn-pri" disabled={starting} onclick={onstart}>
						<Icon name="play" />{starting
							? isHibernated
								? 'Resuming…'
								: 'Starting…'
							: isHibernated
								? 'Resume machine'
								: 'Start machine'}
					</button>
				{/if}
				{#if problem.retryable}<button
						type="button"
						class="btn {canStartAction ? 'btn-gh' : 'btn-pri'}"
						onclick={onreconnect}
					>
						Try again
					</button>{/if}
				<a class="btn btn-gh" href="/machines/{machineId}">Back to machine</a>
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
			<h1 id="dc-t" class="ptitle lg">Disconnected. The machine is still running.</h1>
			<p id="dc-d" class="phint">
				{phase === 'closed' ? 'You closed the console.' : `${lostReason} Reconnect to continue.`}
			</p>
			<div class="row action-row">
				<button type="button" class="btn btn-pri" onclick={onreconnect}>Reconnect</button>
				<a class="btn btn-gh" href="/machines/{machineId}">Back to machine</a>
			</div>
		</div>
	</div>
{/if}
