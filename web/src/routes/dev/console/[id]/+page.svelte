<!--
	DEV HARNESS for the console tunnel (WP-06). Not the real console UI (that comes with
	WP-05). Open /dev/console/<machine id>, optionally with ?protocol=vnc|rdp|ssh.
-->
<script lang="ts">
	import { onMount } from 'svelte';
	import { page } from '$app/state';
	import { api, LabApiError } from '#lib/api/client.js';
	import type { ConsoleProtocol } from '#lib/api/types/ConsoleProtocol.js';
	import type { OpenConsoleRequest } from '#lib/api/types/OpenConsoleRequest.js';
	import type { OpenConsoleResponse } from '#lib/api/types/OpenConsoleResponse.js';
	import Guacamole, { KEYSYM, type Client, type Mouse } from '#lib/console/guacamole.js';

	const STATES = ['idle', 'connecting', 'waiting', 'connected', 'disconnecting', 'disconnected'];

	let screen: HTMLDivElement | undefined = $state();
	let status = $state('requesting a console token');
	let protocol: ConsoleProtocol | null = $state(null);
	let error: { message: string; hint: string | null } | null = $state(null);
	let client: Client | null = null;

	function size(el: HTMLElement) {
		const ratio = window.devicePixelRatio || 1;
		return {
			width: Math.max(1, Math.round(el.clientWidth * ratio)),
			height: Math.max(1, Math.round(el.clientHeight * ratio)),
			dpi: Math.round(96 * ratio)
		};
	}

	/** Scale the remote display to fit the box (it's rendered in device pixels). */
	function fit() {
		if (!client || !screen) return;
		const d = client.getDisplay();
		if (!d.getWidth() || !d.getHeight()) return;
		d.scale(Math.min(screen.clientWidth / d.getWidth(), screen.clientHeight / d.getHeight()));
	}

	function ctrlAltDel() {
		if (!client) return;
		const keys = [KEYSYM.ControlLeft, KEYSYM.AltLeft, KEYSYM.Delete];
		for (const k of keys) client.sendKeyEvent(1, k);
		for (const k of [...keys].reverse()) client.sendKeyEvent(0, k);
		screen?.focus();
	}

	function disconnect() {
		client?.disconnect();
	}

	onMount(() => {
		const el = screen!;
		let disposed = false;
		let keyboard: InstanceType<typeof Guacamole.Keyboard> | null = null;

		const onResize = () => {
			if (!client) return;
			const s = size(el);
			client.sendSize(s.width, s.height);
			fit();
		};

		void (async () => {
			const requested = page.url.searchParams.get('protocol') as ConsoleProtocol | null;
			const body: OpenConsoleRequest = {
				...size(el),
				timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
				...(requested ? { protocol: requested } : {})
			};
			let res: OpenConsoleResponse;
			try {
				res = await api<OpenConsoleResponse>(`/machines/${page.params.id}/console`, {
					method: 'POST',
					body: JSON.stringify(body)
				});
			} catch (e) {
				status = 'failed';
				error =
					e instanceof LabApiError
						? { message: e.body.message, hint: e.body.hint }
						: { message: String(e), hint: null };
				return;
			}
			if (disposed) return;
			protocol = res.protocol;

			const c = new Guacamole.Client(new Guacamole.WebSocketTunnel(res.ws_url));
			client = c;
			const display = c.getDisplay();
			el.appendChild(display.getElement());
			display.onresize = fit;

			c.onstatechange = (s) => (status = STATES[s] ?? String(s));
			c.onerror = (s) => {
				error = {
					message: s.message || `Console error ${s.code}`,
					hint: `Guacamole status ${s.code}`
				};
			};

			// Guacamole.Mouse cancels mousedown, so focus the box for the keyboard by hand.
			display.getElement().addEventListener('mousedown', () => el.focus());
			const mouse = new Guacamole.Mouse(display.getElement());
			mouse.onEach(['mousedown', 'mousemove', 'mouseup'], (e) => {
				c.sendMouseState((e as Mouse.Event).state, true);
			});

			keyboard = new Guacamole.Keyboard(el);
			keyboard.onkeydown = (keysym) => {
				c.sendKeyEvent(1, keysym);
			};
			keyboard.onkeyup = (keysym) => c.sendKeyEvent(0, keysym);

			window.addEventListener('resize', onResize);
			c.connect('token=' + encodeURIComponent(res.token));
			el.focus();
		})();

		return () => {
			disposed = true;
			window.removeEventListener('resize', onResize);
			keyboard?.reset();
			client?.disconnect();
			client = null;
		};
	});
</script>

<svelte:head><title>Console (dev) · Testlab</title></svelte:head>

<div class="page">
	<header>
		<strong>Console dev harness</strong>
		<span class="meta">machine {page.params.id}</span>
		{#if protocol}<span class="meta">{protocol.toUpperCase()}</span>{/if}
		<span class="meta" data-testid="console-state">{status}</span>
		<span class="spacer"></span>
		<button type="button" onclick={ctrlAltDel} disabled={status !== 'connected'}>
			Ctrl+Alt+Del
		</button>
		<button type="button" onclick={disconnect} disabled={status !== 'connected'}>Disconnect</button>
	</header>
	{#if error}
		<p class="error" role="alert">
			{error.message}{#if error.hint}<br /><small>{error.hint}</small>{/if}
		</p>
	{/if}
	<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
	<div
		class="screen"
		bind:this={screen}
		tabindex="0"
		role="application"
		aria-label="Remote desktop"
	></div>
</div>

<style>
	.page {
		display: flex;
		flex-direction: column;
		height: 100vh;
		background: var(--background);
		color: var(--foreground);
	}
	header {
		display: flex;
		align-items: center;
		gap: var(--space-3, 0.75rem);
		padding: var(--space-2, 0.5rem) var(--space-4, 1rem);
		border-bottom: 1px solid var(--border);
		font-size: var(--text-sm, 0.875rem);
	}
	.meta {
		color: var(--muted-foreground);
		font-family: 'JetBrains Mono Variable', monospace;
	}
	.spacer {
		flex: 1;
	}
	button {
		padding: 0.25rem 0.75rem;
		border: 1px solid var(--border);
		border-radius: 6px;
		background: var(--secondary);
		color: var(--secondary-foreground);
		cursor: pointer;
	}
	button:disabled {
		opacity: 0.5;
		cursor: default;
	}
	.error {
		margin: 0;
		padding: var(--space-2, 0.5rem) var(--space-4, 1rem);
		background: var(--status-error-soft);
		color: var(--status-error-text);
	}
	.screen {
		flex: 1;
		min-height: 0;
		overflow: hidden;
		background: #000;
		outline: none;
		display: flex;
		align-items: center;
		justify-content: center;
	}
	.screen:focus-visible {
		box-shadow: inset 0 0 0 2px var(--ring);
	}
</style>
