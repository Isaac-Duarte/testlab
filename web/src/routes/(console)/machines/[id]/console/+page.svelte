<script lang="ts">
	// The machine's screen in the browser. Always dark; mounts one Guacamole ConsoleSession
	// per machine ID and coordinates toolbar controls with connection overlays.
	import { onMount, untrack } from 'svelte';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { MachineState } from '#lib/api/types/MachineState.js';
	import HitlBanner from '#lib/components/cua/HitlBanner.svelte';
	import { MAX_RECONNECTS } from '#lib/console/rules.js';
	import { ConsoleSession } from '#lib/console/session.svelte.js';
	import { startMachine } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { machineQuery, meQuery } from '#lib/data/queries.svelte.js';
	import { opensTerminal } from '#lib/domain/catalog.js';
	import { canUse } from '#lib/domain/sharing.js';
	import ConsoleOverlay from './ConsoleOverlay.svelte';
	import ConsoleToolbar from './ConsoleToolbar.svelte';

	const id = $derived(page.params.id ?? '');
	const me = meQuery();
	const machine = machineQuery(() => id);
	const m = $derived(machine.data);
	const readyId = $derived(m?.id ?? '');
	const terminal = $derived(m ? opensTerminal(m) : false);
	const what = $derived(terminal ? 'terminal' : 'desktop');
	// Starting it from here: whoever may use it (owner, admin, or anyone when it's shared).
	const canAct = $derived(!!m && !!me.data && canUse(me.data, m));

	let host = $state<HTMLDivElement>();
	let session = $state<ConsoleSession | null>(null);
	let starting = $state(false);
	let fullscreen = $state(false);

	// Mount once the screen container and machine ID are ready; dispose on unmount or machine change.
	$effect(() => {
		const el = host;
		const machineId = readyId;
		if (!el || !machineId) return;
		const stop = untrack(() => {
			const name = m?.name ?? machineId;
			const requested =
				(page.url.searchParams.get('protocol') as ConsoleProtocol | null) ?? undefined;
			const readOnlyParam =
				page.url.searchParams.get('watch') === '1' ||
				page.url.searchParams.get('read_only') === '1' ||
				page.url.searchParams.get('read_only') === 'true';
			const readOnly = readOnlyParam || m?.state === 'creating';
			const record =
				page.url.searchParams.get('record') === '1' ||
				page.url.searchParams.get('record') === 'true';
			const s = new ConsoleSession(machineId, name, requested, undefined, {
				readOnly,
				record,
				retryConflict: () => m?.state === 'creating' || m?.state === 'starting'
			});
			session = s;
			return s.mount(el);
		});
		return () => {
			stop();
			session = null;
		};
	});

	let lastMachineState: MachineState | undefined;
	// Stop retrying immediately if the machine transitions out of running/starting or disappears.
	$effect(() => {
		const s = session;
		const err = machine.isError;
		const state = m?.state;
		const prev = lastMachineState;
		lastMachineState = state;
		if (!s) return;
		if (err) {
			untrack(() => s.cancelRetry());
			return;
		}
		if (state && prev && state !== prev) {
			untrack(() => s.stopForMachineState(state));
		}
	});

	onMount(() => {
		const syncFullscreen = () => (fullscreen = !!document.fullscreenElement);
		document.addEventListener('fullscreenchange', syncFullscreen);
		return () => document.removeEventListener('fullscreenchange', syncFullscreen);
	});

	const phase = $derived(session?.phase ?? 'requesting');
	const maxAttempts = $derived(session?.maxAttempts ?? MAX_RECONNECTS);
	const statusText = $derived(
		phase === 'connected'
			? 'Connected'
			: phase === 'reconnecting'
				? session?.waitingForBoot
					? `Waiting… (attempt ${session?.attempt ?? 1} of ${maxAttempts})`
					: `Reconnecting… (try ${session?.attempt ?? 1} of ${maxAttempts})`
				: phase === 'requesting' || phase === 'connecting'
					? 'Connecting…'
					: 'Disconnected'
	);

	function toggleFullscreen() {
		if (document.fullscreenElement) void document.exitFullscreen();
		else void document.documentElement.requestFullscreen?.();
	}

	/** Type into the machine, then hand the keyboard back to the screen (the popover took it). */
	function typeIn(text: string) {
		session?.typeText(text);
		setTimeout(
			() => document.querySelector<HTMLElement>('.console [role="application"]')?.focus(),
			60
		);
	}

	async function startIt() {
		if (!m) return;
		starting = true;
		const job = await startMachine(m);
		if (job) {
			const done = await jobs.waitFor(job.id);
			if (done.state === 'succeeded') session?.reconnect();
		}
		starting = false;
	}
</script>

<svelte:head>
	<title>{m ? `${terminal ? 'Terminal' : 'Desktop'} of ${m.name}` : 'Console'} · Testlab</title>
</svelte:head>

<div class="console">
	<ConsoleToolbar
		machineId={id}
		machineName={m?.name}
		imported={!!m?.imported}
		{terminal}
		{canAct}
		{phase}
		live={!!session?.live}
		fit={session?.fit ?? true}
		readOnly={session?.readOnly ?? false}
		recording={session?.record ?? false}
		{statusText}
		{fullscreen}
		onctrlAltDel={() => session?.ctrlAltDel()}
		ontype={typeIn}
		ontoggleFit={() => session?.toggleFit()}
		ontoggleFullscreen={toggleFullscreen}
		ontoggleRecord={() => session?.toggleRecording()}
		ondisconnect={() => session?.disconnect()}
		onreconnect={() => session?.reconnect()}
	/>

	{#if m && m.state === 'running'}
		<HitlBanner
			machineId={m.id}
			machineName={m.name}
			{canAct}
			inConsole
			ontakeover={() => {
				if (session?.readOnly) {
					void goto(`/machines/${encodeURIComponent(m.id)}/console`);
				} else {
					host?.focus();
				}
			}}
		/>
	{/if}

	<main class="stage" id="main">
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div
			class="screen"
			bind:this={host}
			tabindex={phase === 'connected' ? 0 : -1}
			role="application"
			aria-label={m
				? session?.readOnly
					? `Read-only remote ${what} of ${m.name}. Input is disabled.`
					: `Remote ${what} of ${m.name}. Keys you press go to the machine.`
				: 'Remote screen'}
			class:dim={phase !== 'connected'}
		></div>

		<ConsoleOverlay
			machineId={id}
			machine={m}
			machineError={machine.isError ? machine.error : null}
			{what}
			{phase}
			attempt={session?.attempt ?? 1}
			{maxAttempts}
			waitingForBoot={session?.waitingForBoot ?? false}
			protocol={session?.protocol ?? null}
			problem={session?.problem ?? null}
			lostReason={session?.lostReason ?? ''}
			idleMessage={session?.idleMessage ?? ''}
			{canAct}
			{starting}
			onstart={startIt}
			onreconnect={() => session?.reconnect()}
			onretryNow={() => session?.retryNow()}
			oncancel={() => session?.disconnect()}
			onretryMachine={() => void machine.refetch()}
		/>
	</main>
</div>

<style>
	.console {
		--hover: rgb(255 255 255 / 0.08);
		--ring: var(--console-ring);
		--foreground: var(--console-foreground);
		height: 100vh;
		display: flex;
		flex-direction: column;
		background: var(--console-background);
		color: var(--console-foreground);
		overflow: hidden;
	}
	.stage {
		flex: 1;
		position: relative;
		min-height: 0;
		overflow: hidden;
	}
	.screen {
		position: absolute;
		inset: 0;
		display: flex;
		align-items: center;
		justify-content: center;
		outline: none;
		overflow: auto;
		transition: opacity var(--duration-slow) var(--ease-standard);
	}
	.screen.dim {
		opacity: 0.35;
	}
	.screen:focus-visible {
		box-shadow: inset 0 0 0 2px var(--ring);
	}
</style>
