<script lang="ts">
	// The machine's screen in the browser. Always dark; the toolbar keeps the name and
	// Disconnect on small screens and moves the rest into "More".
	import { createQuery } from '@tanstack/svelte-query';
	import { Popover } from 'bits-ui';
	import { onDestroy, onMount, untrack } from 'svelte';
	import { page } from '$app/state';
	import { api } from '#lib/api/client.js';
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import { startMachine } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { meQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { opensTerminal } from '#lib/domain/catalog.js';
	import { MAX_RECONNECTS } from '#lib/console/rules.js';
	import { ConsoleSession } from '#lib/console/session.svelte.js';
	import { canUse } from '#lib/domain/sharing.js';
	import Icon from '#lib/ui/Icon.svelte';
	import LoginPopover from '#lib/console/LoginPopover.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';

	const id = $derived(page.params.id ?? '');
	const me = meQuery();
	const machine = createQuery(() => ({
		queryKey: keys.machine(id),
		queryFn: () => api.machine(id),
		enabled: !!id
	}));
	const m = $derived(machine.data);
	const terminal = $derived(m ? opensTerminal(m) : false);
	const what = $derived(terminal ? 'terminal' : 'desktop');
	// Starting it from here: whoever may use it (owner, admin, or anyone when it's shared).
	const canAct = $derived(!!m && !!me.data && canUse(me.data, m));

	let host = $state<HTMLDivElement>();
	let session = $state<ConsoleSession | null>(null);
	let clipText = $state('');
	let clipOpen = $state(false);
	let clipInline = $state(false);
	let starting = $state(false);

	// Start once we know the machine's name (for messages); reconnects reuse the session.
	let stop: (() => void) | undefined;
	$effect(() => {
		if (session || !host || !m) return;
		const el = host,
			mm = m;
		untrack(() => {
			const requested =
				(page.url.searchParams.get('protocol') as ConsoleProtocol | null) ?? undefined;
			const s = new ConsoleSession(mm.id, mm.name, requested);
			session = s;
			stop = s.mount(el);
		});
	});
	onDestroy(() => stop?.());

	const phase = $derived(session?.phase ?? 'requesting');
	const statusText = $derived(
		phase === 'connected'
			? 'Connected'
			: phase === 'reconnecting'
				? `Reconnecting… (try ${session?.attempt ?? 1} of ${MAX_RECONNECTS})`
				: phase === 'requesting' || phase === 'connecting'
					? 'Connecting…'
					: 'Disconnected'
	);

	let fullscreen = $state(false);
	function toggleFullscreen() {
		if (document.fullscreenElement) void document.exitFullscreen();
		else void document.documentElement.requestFullscreen?.();
	}
	onMount(() => {
		const on = () => (fullscreen = !!document.fullscreenElement);
		document.addEventListener('fullscreenchange', on);
		return () => document.removeEventListener('fullscreenchange', on);
	});

	/** Type into the machine, then hand the keyboard back to the screen (the popover took it). */
	function typeIn(text: string) {
		session?.typeText(text);
		setTimeout(
			() => document.querySelector<HTMLElement>('.console [role="application"]')?.focus(),
			60
		);
	}

	function sendClip() {
		if (clipText) session?.typeText(clipText);
		clipText = '';
		clipOpen = false;
		clipInline = false;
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

	const more: MenuItem[] = $derived([
		...(terminal
			? []
			: [
					{ label: 'Send Ctrl+Alt+Del', disabled: !session?.live, run: () => session?.ctrlAltDel() }
				]),
		{ label: 'Paste text…', disabled: !session?.live, run: () => (clipInline = true) },
		{
			label: session?.fit === false ? 'Fit to window' : 'Actual size',
			disabled: !session?.live,
			run: () => session?.toggleFit()
		},
		{ label: fullscreen ? 'Leave fullscreen' : 'Fullscreen', run: toggleFullscreen }
	]);
</script>

<svelte:head>
	<title>{m ? `${terminal ? 'Terminal' : 'Desktop'} of ${m.name}` : 'Console'} · Testlab</title>
</svelte:head>

<div class="console">
	<div role="toolbar" aria-label="Remote console" class="bar">
		<a class="btn btn-gh btn-sm" href="/machines/{id}" style="padding-left:6px">
			<Icon name="chevronLeft" size={15} /><span class="wide">Back to machine</span><span
				class="narrow sr-only"
			>
				Back to machine
			</span>
		</a>
		<span aria-hidden="true" class="sep wide"></span>
		<span class="who">
			<span
				class="mono"
				style="font-size:13.5px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap"
			>
				{m?.name ?? '…'}
			</span>
			<span class="state" role="status">{statusText}</span>
		</span>
		<span class="wide-flex">
			{#if !terminal}<button
					type="button"
					class="btn btn-gh btn-sm"
					disabled={!session?.live}
					onclick={() => session?.ctrlAltDel()}
				>
					<Icon name="keyboard" size={15} />Send Ctrl+Alt+Del
				</button>{/if}
			{#if canAct && m && !m.imported}<LoginPopover
					machineId={m.id}
					live={!!session?.live}
					ontype={typeIn}
				/>{/if}
			<Popover.Root bind:open={clipOpen}>
				<Popover.Trigger class="btn btn-gh btn-sm" disabled={!session?.live}>
					<Icon name="clipboard" size={15} />Clipboard
				</Popover.Trigger>
				<Popover.Portal>
					<Popover.Content class="popover clip" sideOffset={8} align="end">
						{@render clip('clip-in')}
					</Popover.Content>
				</Popover.Portal>
			</Popover.Root>
			<button
				type="button"
				class="btn btn-gh btn-sm"
				disabled={!session?.live}
				onclick={() => session?.toggleFit()}
			>
				<Icon name="fit" size={15} />{session?.fit === false ? 'Fit to window' : 'Actual size'}
			</button>
			<button type="button" class="btn btn-gh btn-sm" onclick={toggleFullscreen}>
				<Icon name="fullscreen" size={15} />{fullscreen ? 'Leave fullscreen' : 'Fullscreen'}
			</button>
			<span aria-hidden="true" class="sep"></span>
		</span>
		{#if phase === 'connected' || phase === 'connecting' || phase === 'reconnecting' || phase === 'requesting'}
			<button type="button" class="btn btn-gh btn-sm" onclick={() => session?.disconnect()}>
				<Icon name="unplug" size={15} />Disconnect
			</button>
		{:else if phase === 'lost' || phase === 'closed'}
			<button type="button" class="btn btn-pri btn-sm" onclick={() => session?.reconnect()}>
				Reconnect
			</button>
		{/if}
		<span class="narrow-flex"><Menu label="More console actions" items={more} size="sm" /></span>
	</div>

	{#if clipInline}
		<!-- Small screens: the same panel, opened from "More". -->
		<div class="narrow-block clip-inline">{@render clip('clip-in-sm')}</div>
	{/if}

	<div class="stage">
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div
			class="screen"
			bind:this={host}
			tabindex="0"
			role="application"
			aria-label={m
				? `Remote ${what} of ${m.name}. Keys you press go to the machine.`
				: 'Remote screen'}
			class:dim={phase !== 'connected'}
		></div>

		{#if phase === 'requesting' || phase === 'connecting' || phase === 'reconnecting'}
			<div class="overlay-c" role="status">
				<div class="panel">
					<div style="display:flex;gap:12px;align-items:center">
						<Spinner size={18} style="color:var(--console-status-busy)" />
						<span class="ptitle">
							{phase === 'reconnecting' ? 'Reconnecting…' : `Opening the ${what}…`}
						</span>
					</div>
					<span class="psub">
						{phase === 'reconnecting'
							? `Connection dropped, often during a restart or resolution change. Attempt ${session?.attempt ?? 1} of ${MAX_RECONNECTS}.`
							: 'Usually a few seconds.'}
					</span>
					<div class="stack" style="gap:8px;font-size:13px">
						<span style="display:flex;gap:8px;align-items:center">
							<span
								style="color:{phase === 'requesting'
									? 'var(--console-status-busy)'
									: 'var(--console-status-running)'}"
								aria-hidden="true"
							>
								{phase === 'requesting' ? '•' : '✓'}
							</span>Reaching the host
						</span>
						<span style="display:flex;gap:8px;align-items:center">
							<span style="color:var(--console-status-busy)" aria-hidden="true">•</span>Opening the {what}{session?.protocol
								? ` (${session.protocol.toUpperCase()})`
								: ''}
						</span>
					</div>
				</div>
			</div>
		{:else if phase === 'failed' && session?.problem}
			{@const p = session.problem}
			<div class="overlay-c">
				<div class="panel" role="alert">
					<h1 class="ptitle" style="font-size:18px;line-height:26px">{p.title}</h1>
					{#if p.detail}<p style="font-size:14px;color:var(--console-foreground)">
							{p.detail}
						</p>{/if}
					{#if p.hint}<p style="font-size:14px;color:var(--console-muted)">{p.hint}</p>{/if}
					<div class="row" style="padding-top:4px">
						{#if p.canStart && canAct && m?.state !== 'running'}
							<button type="button" class="btn btn-pri" disabled={starting} onclick={startIt}>
								<Icon name="play" />{starting ? 'Starting…' : 'Start machine'}
							</button>
						{/if}
						{#if p.retryable}<button
								type="button"
								class="btn {p.canStart && canAct ? 'btn-gh' : 'btn-pri'}"
								onclick={() => session?.reconnect()}
							>
								Try again
							</button>{/if}
						<a class="btn btn-gh" href="/machines/{id}">Back to machine</a>
					</div>
				</div>
			</div>
		{:else if phase === 'lost' || phase === 'closed'}
			<div class="overlay-c" style="background:rgb(5 7 12 / 0.7)">
				<div class="panel" role="alertdialog" aria-labelledby="dc-t" aria-describedby="dc-d">
					<h1 id="dc-t" class="ptitle" style="font-size:18px;line-height:26px">
						Disconnected. The machine is still running.
					</h1>
					<p id="dc-d" style="font-size:14px;color:var(--console-muted)">
						{phase === 'closed'
							? 'You closed the console.'
							: `${session?.lostReason ?? ''} Reconnect to continue.`}
					</p>
					<div class="row" style="padding-top:4px">
						<button type="button" class="btn btn-pri" onclick={() => session?.reconnect()}>
							Reconnect
						</button>
						<a class="btn btn-gh" href="/machines/{id}">Back to machine</a>
					</div>
				</div>
			</div>
		{/if}
		{#if machine.isError}
			<div class="overlay-c">
				<div class="panel" role="alert">
					<h1 class="ptitle">Couldn’t open this machine</h1>
					<p style="font-size:14px;color:var(--console-muted)">{machine.error.message}</p>
					<div class="row">
						<button type="button" class="btn btn-pri" onclick={() => machine.refetch()}>
							Try again
						</button><a class="btn btn-gh" href="/">Back to machines</a>
					</div>
				</div>
			</div>
		{/if}
	</div>
</div>

{#snippet clip(inputId: string)}
	<form
		class="stack"
		style="gap:8px"
		onsubmit={(e) => {
			e.preventDefault();
			sendClip();
		}}
	>
		<label
			for={inputId}
			style="font-size:13px;font-weight:600;color:var(--console-foreground-strong)"
		>
			Paste text into the machine
		</label>
		<textarea id={inputId} rows="3" bind:value={clipText} class="clip-ta"></textarea>
		<div style="display:flex;justify-content:space-between;align-items:center;gap:8px">
			<span style="font-size:12px;color:var(--console-muted)">
				Typed into the machine as keystrokes
			</span>
			<button type="submit" class="btn btn-pri btn-sm" disabled={!clipText}>Send text</button>
		</div>
	</form>
{/snippet}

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
	.bar {
		background: var(--console-toolbar);
		border-bottom: 1px solid var(--console-border);
		padding: 6px 10px;
		display: flex;
		align-items: center;
		gap: 4px;
		position: relative;
		z-index: 20;
	}
	.bar :global(.btn-gh) {
		color: var(--console-foreground);
	}
	.sep {
		width: 1px;
		height: 20px;
		background: var(--console-border);
		margin: 0 6px;
	}
	.who {
		display: inline-flex;
		align-items: center;
		gap: 8px;
		font-weight: 600;
		margin-right: auto;
		min-width: 0;
	}
	.state {
		font-weight: 400;
		font-size: 12.5px;
		color: var(--console-subtle);
		white-space: nowrap;
	}
	.wide-flex {
		display: inline-flex;
		align-items: center;
		gap: 4px;
	}
	.narrow-flex,
	.narrow-block {
		display: none;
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
	.overlay-c {
		position: absolute;
		inset: 0;
		display: grid;
		place-items: center;
		background: var(--console-background);
		padding: 16px;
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
		box-shadow: 0 20px 48px rgb(0 0 0 / 0.6);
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
	.psub {
		font-size: 13px;
		color: var(--console-subtle);
	}
	:global(.popover.clip) {
		width: 320px;
		background: var(--console-surface);
		border-color: var(--console-border);
	}
	.clip-inline {
		padding: 12px;
		background: var(--console-surface);
		border-bottom: 1px solid var(--console-border);
	}
	.clip-ta {
		resize: none;
		border-radius: 8px;
		border: 1px solid var(--console-input-border);
		background: var(--console-input-background);
		color: var(--console-foreground-strong);
		font: 13px var(--font-mono);
		padding: 8px;
	}
	.narrow {
		display: none;
	}
	@media (max-width: 720px) {
		.wide,
		.wide-flex {
			display: none;
		}
		.narrow-flex {
			display: inline-flex;
		}
		.narrow-block {
			display: block;
		}
	}
</style>
