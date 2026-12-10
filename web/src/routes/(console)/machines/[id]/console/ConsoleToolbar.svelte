<script lang="ts">
	// Dark toolbar for the remote console: keeps the machine name and Disconnect visible on
	// small screens and collapses secondary actions into "More".
	import { Popover } from 'bits-ui';
	import LoginPopover from '#lib/console/LoginPopover.svelte';
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';

	let {
		machineId,
		machineName,
		imported,
		terminal,
		canAct,
		phase,
		live,
		fit,
		readOnly = false,
		recording = false,
		statusText,
		fullscreen,
		onctrlAltDel,
		ontype,
		ontoggleFit,
		ontoggleFullscreen,
		ontoggleRecord,
		ondisconnect,
		onreconnect
	}: {
		machineId: string;
		machineName: string | undefined;
		imported: boolean;
		terminal: boolean;
		canAct: boolean;
		phase: ConsolePhase;
		live: boolean;
		fit: boolean;
		readOnly?: boolean;
		recording?: boolean;
		statusText: string;
		fullscreen: boolean;
		onctrlAltDel: () => void;
		ontype: (text: string) => void;
		ontoggleFit: () => void;
		ontoggleFullscreen: () => void;
		ontoggleRecord: () => void;
		ondisconnect: () => void;
		onreconnect: () => void;
	} = $props();

	let clipText = $state('');
	let clipOpen = $state(false);
	let clipInline = $state(false);

	function sendClip() {
		if (clipText) ontype(clipText);
		clipText = '';
		clipOpen = false;
		clipInline = false;
	}

	const more: MenuItem[] = $derived([
		...(readOnly || terminal
			? []
			: [{ label: 'Send Ctrl+Alt+Del', disabled: !live, run: onctrlAltDel }]),
		...(readOnly
			? []
			: [{ label: 'Paste text…', disabled: !live, run: () => (clipInline = true) }]),
		{
			label: recording ? 'Stop recording' : 'Record session',
			run: ontoggleRecord
		},
		{
			label: !fit ? 'Fit to window' : 'Actual size',
			disabled: !live,
			run: ontoggleFit
		},
		{ label: fullscreen ? 'Leave fullscreen' : 'Fullscreen', run: ontoggleFullscreen }
	]);
</script>

<div role="toolbar" aria-label="Remote console" class="bar">
	<a class="btn btn-gh btn-sm back-link" href="/machines/{machineId}">
		<Icon name="chevronLeft" size={15} /><span class="wide">Back to machine</span><span
			class="narrow sr-only"
		>
			Back to machine
		</span>
	</a>
	<span aria-hidden="true" class="sep wide"></span>
	<span class="who">
		<span class="mono machine-name">{machineName ?? '…'}</span>
		{#if readOnly}<span class="pill ro">Read-only</span>{/if}
		{#if recording && live}<span class="pill rec">
				<span class="rec-dot" aria-hidden="true"></span>Recording
			</span>{/if}
		<span class="state" role="status">{statusText}</span>
	</span>
	<span class="wide-flex">
		{#if !readOnly}
			{#if !terminal}<button
					type="button"
					class="btn btn-gh btn-sm"
					disabled={!live}
					onclick={onctrlAltDel}
				>
					<Icon name="keyboard" size={15} />Send Ctrl+Alt+Del
				</button>{/if}
			{#if canAct && machineName && !imported}<LoginPopover {machineId} {live} {ontype} />{/if}
			<Popover.Root bind:open={clipOpen}>
				<Popover.Trigger class="btn btn-gh btn-sm" disabled={!live}>
					<Icon name="clipboard" size={15} />Clipboard
				</Popover.Trigger>
				<Popover.Portal>
					<Popover.Content class="popover clip" sideOffset={8} align="end">
						{@render clip('clip-in')}
					</Popover.Content>
				</Popover.Portal>
			</Popover.Root>
		{/if}
		<button
			type="button"
			class="btn btn-gh btn-sm"
			class:rec-active={recording}
			aria-pressed={recording}
			onclick={ontoggleRecord}
		>
			<Icon name="record" size={14} />{recording ? 'Stop recording' : 'Record'}
		</button>
		<button type="button" class="btn btn-gh btn-sm" disabled={!live} onclick={ontoggleFit}>
			<Icon name="fit" size={15} />{!fit ? 'Fit to window' : 'Actual size'}
		</button>
		<button type="button" class="btn btn-gh btn-sm" onclick={ontoggleFullscreen}>
			<Icon name="fullscreen" size={15} />{fullscreen ? 'Leave fullscreen' : 'Fullscreen'}
		</button>
		<span aria-hidden="true" class="sep"></span>
	</span>
	{#if phase === 'connected' || phase === 'connecting' || phase === 'reconnecting' || phase === 'requesting'}
		<button type="button" class="btn btn-gh btn-sm" onclick={ondisconnect}>
			<Icon name="unplug" size={15} />Disconnect
		</button>
	{:else if phase === 'lost' || phase === 'closed' || phase === 'idle'}
		<button type="button" class="btn btn-pri btn-sm" onclick={onreconnect}>Reconnect</button>
	{/if}
	<span class="narrow-flex"><Menu label="More console actions" items={more} size="sm" /></span>
</div>

{#if clipInline}
	<!-- Small screens: the same panel, opened from "More". -->
	<div class="narrow-block clip-inline">{@render clip('clip-in-sm')}</div>
{/if}

{#snippet clip(inputId: string)}
	<form
		class="stack g-8"
		onsubmit={(e) => {
			e.preventDefault();
			sendClip();
		}}
	>
		<label for={inputId} class="clip-label">Paste text into the machine</label>
		<textarea id={inputId} rows="3" bind:value={clipText} class="clip-ta"></textarea>
		<div class="clip-foot">
			<span class="clip-hint">Typed into the machine as keystrokes</span>
			<button type="submit" class="btn btn-pri btn-sm" disabled={!clipText}>Send text</button>
		</div>
	</form>
{/snippet}

<style>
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
	.back-link {
		padding-left: 6px;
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
	.machine-name {
		font-size: 13.5px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.state {
		font-weight: 400;
		font-size: 12.5px;
		color: var(--console-subtle);
		white-space: nowrap;
	}
	.pill {
		display: inline-flex;
		align-items: center;
		gap: 5px;
		padding: 2px 8px;
		border-radius: 999px;
		font-size: 11.5px;
		font-weight: 600;
		white-space: nowrap;
	}
	.pill.ro {
		background: rgb(59 130 246 / 0.18);
		color: #93c5fd;
		border: 1px solid rgb(59 130 246 / 0.35);
	}
	.pill.rec {
		background: rgb(239 68 68 / 0.18);
		color: #fca5a5;
		border: 1px solid rgb(239 68 68 / 0.35);
	}
	.rec-dot {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: #ef4444;
	}
	.bar :global(.btn-gh.rec-active) {
		color: #fca5a5;
	}
	.wide-flex {
		display: inline-flex;
		align-items: center;
		gap: 4px;
	}
	.narrow-flex,
	.narrow-block,
	.narrow {
		display: none;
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
	.clip-label {
		font-size: 13px;
		font-weight: 600;
		color: var(--console-foreground-strong);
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
	.clip-foot {
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 8px;
	}
	.clip-hint {
		font-size: 12px;
		color: var(--console-muted);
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
