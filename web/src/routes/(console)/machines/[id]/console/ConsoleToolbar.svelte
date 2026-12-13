<script lang="ts">
	// Dark toolbar for the remote console: keeps the machine name and Disconnect visible on
	// small screens and collapses secondary actions into "More".
	import { Popover } from 'bits-ui';
	import type { AttachedMedia } from '#lib/api/types/AttachedMedia.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import LoginPopover from '#lib/console/LoginPopover.svelte';
	import type { ConsolePhase } from '#lib/console/session.svelte.js';
	import { attachMachineMedia, ejectMachineMedia } from '#lib/data/actions.js';
	import { imagesQuery } from '#lib/data/queries.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';

	let {
		machineId,
		machine = undefined,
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
		machine?: Machine;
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
	let loginInline = $state(false);
	let mediaOpen = $state(false);
	let mediaInline = $state(false);
	let mediaIsoId = $state('');
	let mediaBusy = $state(false);
	let lastMachineId = $state('');

	const imgs = imagesQuery();
	const readyIsos = $derived(
		(imgs.data ?? []).filter((i) => i.kind === 'iso' && i.state === 'ready')
	);
	const canManageMedia = $derived(
		!readOnly && canAct && !!machine && !imported && machine.provider === 'libvirt'
	);
	const mountedMedia = $derived((machine?.attached_media ?? []).filter((s) => !!s.image_id));

	$effect(() => {
		if (machineId !== lastMachineId) {
			lastMachineId = machineId;
			clipText = '';
			clipOpen = false;
			clipInline = false;
			loginInline = false;
			mediaOpen = false;
			mediaInline = false;
			mediaIsoId = '';
		}
	});

	$effect(() => {
		if ((mediaOpen || mediaInline) && !mediaIsoId && readyIsos.length > 0) {
			mediaIsoId = readyIsos[0]!.id;
		}
	});

	async function attachSelectedIso() {
		if (!machine || !mediaIsoId || mediaBusy) return;
		const chosen = readyIsos.find((i) => i.id === mediaIsoId);
		if (!chosen) return;
		mediaBusy = true;
		try {
			await attachMachineMedia(
				machine,
				chosen.id,
				chosen.name,
				mountedMedia[0]?.target_dev ?? undefined
			);
			mediaOpen = false;
			mediaInline = false;
		} finally {
			mediaBusy = false;
		}
	}

	async function ejectSlot(slot: AttachedMedia) {
		if (!machine || mediaBusy) return;
		mediaBusy = true;
		try {
			await ejectMachineMedia(machine, slot.image_name ?? slot.target_dev, slot.target_dev);
		} finally {
			mediaBusy = false;
		}
	}

	function sendClip() {
		if (clipText) ontype(clipText);
		clipText = '';
		clipOpen = false;
		clipInline = false;
	}

	const canSignIn = $derived(
		!readOnly && canAct && !!machineName && !imported && !machine?.iso_boot
	);

	const more: MenuItem[] = $derived([
		...(readOnly || terminal
			? []
			: [{ label: 'Send Ctrl+Alt+Del', disabled: !live, run: onctrlAltDel }]),
		...(canSignIn
			? [
					{
						label: 'Sign-in details…',
						run: () => {
							clipInline = false;
							mediaInline = false;
							loginInline = true;
						}
					}
				]
			: []),
		...(canManageMedia
			? [
					{
						label: 'Optical drive…',
						run: () => {
							clipInline = false;
							loginInline = false;
							mediaInline = true;
						}
					}
				]
			: []),
		...(readOnly
			? []
			: [
					{
						label: 'Paste text…',
						disabled: !live,
						run: () => {
							loginInline = false;
							mediaInline = false;
							clipInline = true;
						}
					}
				]),
		...(canAct
			? [
					{
						label: recording ? 'Stop recording' : 'Record session',
						run: ontoggleRecord
					}
				]
			: []),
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
		{#if readOnly}<span class="pill ro">View only</span>{/if}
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
			{#if canSignIn}<LoginPopover {machineId} {live} {ontype} />{/if}
			{#if canManageMedia}
				<Popover.Root bind:open={mediaOpen}>
					<Popover.Trigger class="btn btn-gh btn-sm">
						<Icon name="images" size={15} />Media{mountedMedia.length > 0
							? ` (${mountedMedia.length})`
							: ''}
					</Popover.Trigger>
					<Popover.Portal>
						<Popover.Content class="dark popover clip" sideOffset={8} align="end">
							{@render mediaPanel('console-media-iso', false)}
						</Popover.Content>
					</Popover.Portal>
				</Popover.Root>
			{/if}
			<Popover.Root bind:open={clipOpen}>
				<Popover.Trigger class="btn btn-gh btn-sm" disabled={!live}>
					<Icon name="clipboard" size={15} />Clipboard
				</Popover.Trigger>
				<Popover.Portal>
					<Popover.Content class="dark popover clip" sideOffset={8} align="end">
						{@render clip('clip-in', false)}
					</Popover.Content>
				</Popover.Portal>
			</Popover.Root>
		{/if}
		{#if canAct}
			<button
				type="button"
				class="btn btn-gh btn-sm"
				class:rec-active={recording}
				aria-pressed={recording}
				onclick={ontoggleRecord}
			>
				<Icon name="record" size={14} />{recording ? 'Stop recording' : 'Record'}
			</button>
		{/if}
		<button type="button" class="btn btn-gh btn-sm" disabled={!live} onclick={ontoggleFit}>
			<Icon name="fit" size={15} />{!fit ? 'Fit to window' : 'Actual size'}
		</button>
		<button type="button" class="btn btn-gh btn-sm" onclick={ontoggleFullscreen}>
			<Icon name="fullscreen" size={15} />{fullscreen ? 'Leave fullscreen' : 'Fullscreen'}
		</button>
		{#if phase !== 'failed'}<span aria-hidden="true" class="sep"></span>{/if}
	</span>
	{#if phase === 'connected' || phase === 'connecting' || phase === 'reconnecting' || phase === 'requesting'}
		<button type="button" class="btn btn-gh btn-sm" onclick={ondisconnect}>
			<Icon name="unplug" size={15} />Disconnect
		</button>
	{:else if phase === 'lost' || phase === 'closed' || phase === 'idle'}
		<button type="button" class="btn btn-sec btn-sm" onclick={onreconnect}>Reconnect</button>
	{/if}
	<span class="narrow-flex">
		<Menu label="More console actions" items={more} size="sm" dark />
	</span>
</div>

{#if clipInline}
	<!-- Small screens: the same panel, opened from "More". -->
	<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
	<div
		class="narrow-block clip-inline"
		role="region"
		aria-label="Paste text into the machine"
		onkeydown={(e) => {
			if (e.key === 'Escape') clipInline = false;
		}}
	>
		{@render clip('clip-in-sm', true)}
	</div>
{/if}

{#if loginInline && canSignIn}
	<div class="narrow-block clip-inline">
		<LoginPopover {machineId} {live} {ontype} inline onclose={() => (loginInline = false)} />
	</div>
{/if}

{#if mediaInline && canManageMedia}
	<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
	<div
		class="narrow-block clip-inline"
		role="region"
		aria-label="Optical drive"
		onkeydown={(e) => {
			if (e.key === 'Escape') mediaInline = false;
		}}
	>
		{@render mediaPanel('console-media-iso-sm', true)}
	</div>
{/if}

{#snippet mediaPanel(selectId: string, inline: boolean)}
	<div class="stack g-10">
		<span class="clip-label">Optical drive</span>
		{#if mountedMedia.length === 0}
			<span class="clip-hint">No disc attached.</span>
		{:else}
			<ul class="plain stack g-6">
				{#each mountedMedia as slot (slot.target_dev)}
					<li class="between-sm" style="align-items:center">
						<span class="xs wrap-any" style="color:var(--console-foreground-strong)">
							{slot.image_name ?? slot.target_dev}
						</span>
						<button
							type="button"
							class="btn btn-sec btn-sm"
							disabled={mediaBusy}
							onclick={() => void ejectSlot(slot)}
						>
							Eject
						</button>
					</li>
				{/each}
			</ul>
		{/if}
		{#if readyIsos.length > 0}
			<form
				class="stack g-8"
				onsubmit={(e) => {
					e.preventDefault();
					void attachSelectedIso();
				}}
			>
				<label for={selectId} class="clip-hint">Attach or swap ISO</label>
				<select id={selectId} class="input sm" bind:value={mediaIsoId}>
					{#each readyIsos as iso (iso.id)}
						<option value={iso.id}>{iso.name}</option>
					{/each}
				</select>
				<div class="clip-actions">
					{#if inline}
						<button type="button" class="btn btn-gh btn-sm" onclick={() => (mediaInline = false)}>
							Close
						</button>
					{/if}
					<button type="submit" class="btn btn-pri btn-sm" disabled={mediaBusy || !mediaIsoId}>
						{mediaBusy ? 'Updating…' : mountedMedia.length > 0 ? 'Swap ISO' : 'Attach ISO'}
					</button>
				</div>
			</form>
		{:else}
			<span class="clip-hint">No ready ISOs in the library.</span>
		{/if}
	</div>
{/snippet}

{#snippet clip(inputId: string, inline: boolean)}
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
			<div class="clip-actions">
				{#if inline}
					<button type="button" class="btn btn-gh btn-sm" onclick={() => (clipInline = false)}>
						Cancel
					</button>
				{/if}
				<button type="submit" class="btn btn-pri btn-sm" disabled={!clipText}>Send text</button>
			</div>
		</div>
	</form>
{/snippet}

<style>
	.machine-name {
		font-size: 13.5px;
		min-width: min(72px, 100%);
		flex: 0 1 auto;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	.pill.rec {
		background: var(--status-error-soft);
		color: var(--status-error-text);
		border: 1px solid color-mix(in srgb, var(--status-error) 35%, transparent);
	}
	.rec-dot {
		width: 7px;
		height: 7px;
		border-radius: 50%;
		background: var(--status-error);
	}
	.bar :global(.btn-gh.rec-active) {
		color: var(--status-error-text);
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
		flex-wrap: wrap;
	}
	.clip-actions {
		display: inline-flex;
		align-items: center;
		gap: 6px;
		margin-left: auto;
	}
	.clip-hint {
		font-size: 12px;
		color: var(--console-muted);
	}
</style>
