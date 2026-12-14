<script lang="ts">
	// Shared status and recovery overlays for machine and image-build consoles:
	// connecting/reconnecting progress, inactivity timeout, connection failure, and disconnect dialogs.
	import type { Snippet } from 'svelte';
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { ConsoleProblem } from './rules.js';
	import type { ConsolePhase } from './session.svelte.js';
	import { dialogFocus } from '#lib/ui/dialog-focus.js';
	import Spinner from '#lib/ui/Spinner.svelte';

	let {
		phase,
		waitingForBoot,
		protocol,
		problem,
		lostReason,
		idleMessage,
		backHref,
		backLabel,
		wide = false,
		allowEscapeCancel = true,
		waitingTitle,
		openingTitle,
		waitingHint,
		reconnectingHint,
		step1Label,
		step2Label,
		stepSummary = '',
		idleBody,
		disconnectedTitle,
		closedBody,
		lostSuffix,
		priority,
		failedPrimaryAction,
		extraAction,
		onreconnect,
		onretryNow,
		oncancel
	}: {
		phase: ConsolePhase;
		waitingForBoot: boolean;
		protocol: ConsoleProtocol | null;
		problem: ConsoleProblem | null;
		lostReason: string;
		idleMessage: string;
		backHref: string;
		backLabel: string;
		wide?: boolean;
		allowEscapeCancel?: boolean;
		waitingTitle: string;
		openingTitle: string;
		waitingHint: string;
		reconnectingHint: string;
		step1Label: string;
		step2Label: string;
		stepSummary?: string;
		idleBody: string;
		disconnectedTitle: string;
		closedBody: string;
		lostSuffix: string;
		priority?: Snippet;
		failedPrimaryAction?: Snippet;
		extraAction?: Snippet;
		onreconnect: () => void;
		onretryNow: () => void;
		oncancel: () => void;
	} = $props();

	const panelCls = $derived(wide ? 'panel wide' : 'panel');
</script>

<svelte:window
	onkeydown={(e: KeyboardEvent) => {
		if (
			e.key === 'Escape' &&
			!e.defaultPrevented &&
			phase === 'reconnecting' &&
			allowEscapeCancel
		) {
			e.preventDefault();
			oncancel();
		}
	}}
/>

{#if priority}
	{@render priority()}
{:else if phase === 'requesting' || phase === 'connecting' || phase === 'reconnecting'}
	<div class="overlay-c" role="status">
		<div class={panelCls}>
			<div class="spin-row">
				<Spinner size={18} style="color:var(--console-status-busy)" />
				<span class="ptitle">
					{phase === 'reconnecting'
						? waitingForBoot
							? waitingTitle
							: 'Reconnecting…'
						: openingTitle}
				</span>
			</div>
			{#if stepSummary}
				<span class="pstep num">{stepSummary}</span>
			{/if}
			<span class="psub">
				{phase === 'reconnecting'
					? waitingForBoot
						? waitingHint
						: reconnectingHint
					: 'Usually a few seconds.'}
			</span>
			<div class="stack g-8 steps-list">
				<span class="step-line" class:step-active={phase === 'requesting'}>
					<span class="step-dot" class:step-ok={phase !== 'requesting'} aria-hidden="true">
						{phase === 'requesting' ? '•' : '✓'}
					</span>{step1Label}
				</span>
				<span
					class="step-line"
					class:step-wait={phase === 'requesting'}
					class:step-active={phase !== 'requesting'}
				>
					<span class="step-dot" aria-hidden="true">•</span>{step2Label}{protocol
						? ` (${protocol.toUpperCase()})`
						: ''}
				</span>
			</div>
			{#if phase === 'reconnecting'}
				<div class="row action-row">
					<button type="button" class="btn btn-pri" onclick={onretryNow}>Retry now</button>
					<button type="button" class="btn btn-gh" onclick={oncancel}>Cancel</button>
					{@render extraAction?.()}
				</div>
			{/if}
		</div>
	</div>
{:else if phase === 'idle'}
	<div class="overlay-c translucent">
		<div
			class={panelCls}
			role="alertdialog"
			aria-modal="true"
			tabindex="-1"
			aria-labelledby="idle-t"
			aria-describedby="idle-d"
			use:dialogFocus
		>
			<h1 id="idle-t" class="ptitle lg">{idleMessage || 'Disconnected due to inactivity'}</h1>
			<p id="idle-d" class="phint">{idleBody}</p>
			<div class="row action-row">
				<button type="button" class="btn btn-pri" onclick={onreconnect}>Reconnect</button>
				<a class="btn btn-gh" href={backHref}>{backLabel}</a>
			</div>
		</div>
	</div>
{:else if phase === 'failed' && problem}
	<div class="overlay-c">
		<div class={panelCls} role="alert">
			<h1 class="ptitle lg">{problem.title}</h1>
			{#if problem.detail}<p class="pbody">{problem.detail}</p>{/if}
			{#if problem.hint}<p class="phint">{problem.hint}</p>{/if}
			<div class="row action-row">
				{@render failedPrimaryAction?.()}
				{#if problem.retryable}
					<button
						type="button"
						class="btn {failedPrimaryAction ? 'btn-gh' : 'btn-pri'}"
						onclick={onreconnect}
					>
						Try again
					</button>
				{/if}
				<a
					class="btn {!failedPrimaryAction && !problem.retryable ? 'btn-pri' : 'btn-gh'}"
					href={backHref}
				>
					{backLabel}
				</a>
				{@render extraAction?.()}
			</div>
		</div>
	</div>
{:else if phase === 'lost' || phase === 'closed'}
	<div class="overlay-c translucent">
		<div
			class={panelCls}
			role="alertdialog"
			aria-modal="true"
			tabindex="-1"
			aria-labelledby="dc-t"
			aria-describedby="dc-d"
			use:dialogFocus
		>
			<h1 id="dc-t" class="ptitle lg">{disconnectedTitle}</h1>
			<p id="dc-d" class="phint">
				{phase === 'closed' ? closedBody : `${lostReason} ${lostSuffix}`}
			</p>
			<div class="row action-row">
				<button type="button" class="btn btn-pri" onclick={onreconnect}>Reconnect</button>
				<a class="btn btn-gh" href={backHref}>{backLabel}</a>
				{@render extraAction?.()}
			</div>
		</div>
	</div>
{/if}
