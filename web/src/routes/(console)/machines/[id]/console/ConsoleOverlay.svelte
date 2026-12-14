<script lang="ts">
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import ConsoleStatusOverlay from '#lib/console/ConsoleStatusOverlay.svelte';
	import type { ConsoleProblem } from '#lib/console/rules.js';
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';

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
</script>

{#snippet loadError()}
	<div class="overlay-c">
		<div class="panel" role="alert">
			<h1 class="ptitle">Couldn’t open this machine</h1>
			<p class="phint">{machineError?.message}</p>
			<div class="row">
				<button type="button" class="btn btn-pri" onclick={onretryMachine}>Try again</button>
				<a class="btn btn-gh" href="/">Back to machines</a>
			</div>
		</div>
	</div>
{/snippet}

{#snippet startBtn()}
	<button type="button" class="btn btn-pri" disabled={starting} onclick={onstart}>
		<Icon name="play" />{starting
			? isHibernated
				? 'Resuming…'
				: 'Starting…'
			: isHibernated
				? 'Resume machine'
				: 'Start machine'}
	</button>
{/snippet}

<ConsoleStatusOverlay
	{phase}
	{waitingForBoot}
	{protocol}
	{problem}
	{lostReason}
	{idleMessage}
	backHref="/machines/{machineId}"
	backLabel="Back to machine"
	waitingTitle="Waiting for the {what} to finish starting…"
	openingTitle="Opening the {what}…"
	waitingHint="Attempt {attempt ||
		1} of {maxAttempts}. This can take up to a minute while the machine finishes starting."
	reconnectingHint="Connection dropped, often during a restart or resolution change. Attempt {attempt ||
		1} of {maxAttempts}."
	step1Label="Reaching {machine?.node_name || 'the compute node'}"
	step2Label="Opening the {what}"
	idleBody="The machine is still running, but it may hibernate or stop automatically if it stays idle. Reconnect to continue."
	disconnectedTitle="Disconnected. The machine is still running."
	closedBody="You closed the console."
	lostSuffix="Reconnect to continue."
	priority={machineError ? loadError : undefined}
	failedPrimaryAction={canStartAction ? startBtn : undefined}
	{onreconnect}
	{onretryNow}
	{oncancel}
/>
