<script lang="ts">
	// Status and recovery overlays over the console stage: connecting progress, connection
	// failure (with Start / Retry), disconnected dialog, and machine-load error.
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { ConsoleProblem } from '#lib/console/rules.js';
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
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

	const FOCUSABLE =
		'button:not([disabled]), a[href], input:not([disabled]), textarea:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';

	function dialogFocus(node: HTMLElement, opts?: { onEscape?: () => void }) {
		let currentOpts = opts;
		const prev = document.activeElement instanceof HTMLElement ? document.activeElement : null;

		function focusables() {
			return Array.from(node.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
				(el) => el.offsetParent !== null
			);
		}

		const initial =
			node.querySelector<HTMLElement>('.btn-pri:not([disabled])') ?? focusables()[0] ?? node;
		initial.focus();

		function onKeydown(e: KeyboardEvent) {
			if (e.key === 'Escape' && !e.defaultPrevented && currentOpts?.onEscape) {
				e.preventDefault();
				currentOpts.onEscape();
				return;
			}
			if (e.key !== 'Tab') return;
			const items = focusables();
			if (items.length === 0) {
				e.preventDefault();
				node.focus();
				return;
			}
			const first = items[0]!;
			const last = items[items.length - 1]!;
			const active = document.activeElement;
			if (e.shiftKey) {
				if (active === first || !node.contains(active)) {
					e.preventDefault();
					last.focus();
				}
			} else if (active === last || !node.contains(active)) {
				e.preventDefault();
				first.focus();
			}
		}

		window.addEventListener('keydown', onKeydown);
		return {
			update(nextOpts?: { onEscape?: () => void }) {
				currentOpts = nextOpts;
			},
			destroy() {
				window.removeEventListener('keydown', onKeydown);
				if (
					prev &&
					prev.isConnected &&
					(document.activeElement === document.body || node.contains(document.activeElement))
				) {
					prev.focus();
				}
			}
		};
	}

	const canStartAction = $derived(
		!!problem?.canStart &&
			canAct &&
			machine?.state !== 'running' &&
			machine?.state !== 'creating' &&
			machine?.state !== 'starting'
	);
	const isHibernated = $derived(machine?.state === 'hibernated');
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
	<div class="overlay-c">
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
	<div class="overlay-c" role="status">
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
			<div class="stack g-8 steps-list">
				<span class="step-line">
					<span class="step-dot" class:step-ok={phase !== 'requesting'} aria-hidden="true">
						{phase === 'requesting' ? '•' : '✓'}
					</span>Reaching the host
				</span>
				<span class="step-line">
					<span class="step-dot" aria-hidden="true">•</span>Opening the {what}{protocol
						? ` (${protocol.toUpperCase()})`
						: ''}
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
	<div class="overlay-c">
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
		width: min(440px, 100%);
		display: flex;
		flex-direction: column;
		gap: 12px;
		box-shadow: var(--shadow-lg);
	}
	.spin-row {
		display: flex;
		gap: 12px;
		align-items: center;
	}
	.ptitle {
		font-size: 16px;
		font-weight: 600;
		/* Machine names can be one long word. */
		overflow-wrap: anywhere;
		color: var(--console-foreground-strong);
		font-family: var(--font-sans);
		letter-spacing: 0;
	}
	.ptitle.lg {
		font-size: 18px;
		line-height: 26px;
	}
	.psub {
		font-size: 13px;
		color: var(--console-subtle);
	}
	.pbody {
		font-size: 14px;
		color: var(--console-foreground);
	}
	.phint {
		font-size: 14px;
		color: var(--console-muted);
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
