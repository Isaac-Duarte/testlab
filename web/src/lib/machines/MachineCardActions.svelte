<script lang="ts">
	// Action bar at the bottom of MachineCard: primary next action for the machine's state,
	// Details link, and overflow menu.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { startMachine } from '#lib/data/actions.js';
	import { firstName } from '#lib/domain/format.js';
	import type { Tone } from '#lib/domain/status.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';

	let {
		m,
		href,
		archived,
		busy,
		tone,
		terminal,
		canAct,
		canWatch = canAct,
		canManage,
		nodeOffline = false,
		ownerName,
		hasMenu,
		menu,
		onrestore,
		ondelete
	}: {
		m: Machine;
		href: string;
		archived: boolean;
		busy: boolean;
		tone: Tone;
		terminal: boolean;
		canAct: boolean;
		canWatch?: boolean;
		canManage: boolean;
		nodeOffline?: boolean;
		ownerName: string;
		hasMenu: boolean;
		menu: MenuItem[];
		onrestore: () => void;
		ondelete: () => void;
	} = $props();

	let starting = $state(false);
	async function start() {
		if (starting) return;
		starting = true;
		await startMachine(m);
		starting = false;
	}
</script>

<div class="card-actions">
	{#if archived && !busy}
		{#if canManage}
			<button type="button" class="btn btn-sec btn-sm" disabled={nodeOffline} onclick={onrestore}>
				<Icon name="undo" />Restore…
			</button>
			<button type="button" class="btn btn-gh btn-sm" onclick={ondelete}>Delete…</button>
		{/if}
		<a class="btn btn-gh btn-sm" {href}>Details</a>
	{:else if !canAct}
		{#if canWatch && tone === 'run' && !busy && !nodeOffline}
			<a class="btn btn-sec btn-sm" href="{href}/console?watch=1">
				<Icon name="eye" />Watch (read-only)
			</a>
			<a class="btn btn-gh btn-sm" {href}>Details</a>
		{:else}
			<a class="btn btn-gh btn-sm" {href}>View details</a>
			<span class="xs muted">
				{canWatch
					? 'View-only access.'
					: `Not shared. Only ${firstName(ownerName)} and admins can open it.`}
			</span>
		{/if}
	{:else if busy}
		<a class="btn btn-sec btn-sm" {href}>Watch progress</a>
	{:else if tone === 'run'}
		{#if nodeOffline}
			<button type="button" class="btn btn-pri btn-sm" disabled>
				<Icon name={terminal ? 'terminal' : 'desktop'} />{terminal
					? 'Open terminal'
					: 'Open desktop'}
			</button>
		{:else}
			<a class="btn btn-pri btn-sm" href="{href}/console">
				<Icon name={terminal ? 'terminal' : 'desktop'} />{terminal
					? 'Open terminal'
					: 'Open desktop'}
			</a>
		{/if}
		<a class="btn btn-gh btn-sm" {href}>Details</a>
	{:else if tone === 'err'}
		<button
			type="button"
			class="btn btn-sec btn-sm"
			disabled={starting || nodeOffline}
			onclick={() => void start()}
		>
			Try again
		</button>
		<a class="btn btn-gh btn-sm" {href}>Show details</a>
	{:else if m.state === 'hibernated'}
		<button
			type="button"
			class="btn btn-pri btn-sm"
			disabled={starting || nodeOffline}
			onclick={() => void start()}
		>
			<Icon name="play" />Resume
		</button>
		<a class="btn btn-gh btn-sm" {href}>Details</a>
	{:else if m.state === 'stopped'}
		<button
			type="button"
			class="btn btn-pri btn-sm"
			disabled={starting || nodeOffline}
			onclick={() => void start()}
		>
			<Icon name="play" />Start
		</button>
		<a class="btn btn-gh btn-sm" {href}>Details</a>
	{:else}
		<a class="btn btn-sec btn-sm" {href}>Details</a>
	{/if}
	{#if hasMenu}
		<span class="menu-push">
			<Menu label="More actions for {m.name}" items={menu} size="sm" />
		</span>
	{/if}
</div>

<style>
	.card-actions {
		display: flex;
		gap: 6px;
		flex-wrap: wrap;
		margin-top: auto;
		align-items: center;
	}
	.menu-push {
		margin-left: auto;
	}
</style>
