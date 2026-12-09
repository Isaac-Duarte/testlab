<script lang="ts">
	// Confirmation dialogs for AgentTab actions: restarting a first-boot agent machine
	// (which registers it) and removing the ControlUp agent.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { rebootMachine } from '#lib/data/actions.js';
	import { uninstallAgent } from '#lib/data/agent.svelte.js';
	import Dialog from '#lib/ui/Dialog.svelte';

	let {
		m,
		restartOpen = $bindable(false),
		uninstallOpen = $bindable(false),
		onmakeimage
	}: {
		m: Machine;
		restartOpen: boolean;
		uninstallOpen: boolean;
		onmakeimage?: () => void;
	} = $props();
</script>

<Dialog
	bind:open={restartOpen}
	alert
	title="Restart {m.name} now?"
	description="Restarting starts the agent, which registers this machine with ControlUp as a device.{onmakeimage
		? ' Want a base image whose machines each register on their own? Make it first, without restarting.'
		: ''}"
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (restartOpen = false)}>Cancel</button>
		{#if onmakeimage}
			<button
				type="button"
				class="btn btn-sec"
				onclick={() => {
					restartOpen = false;
					onmakeimage?.();
				}}
			>
				Make base image…
			</button>
		{/if}
		<button
			type="button"
			class="btn btn-pri"
			onclick={() => {
				restartOpen = false;
				void rebootMachine(m);
			}}
		>
			Restart and register
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={uninstallOpen}
	alert
	title="Remove the agent from {m.name}?"
	description="The machine stops reporting to ControlUp. You can reinstall it from this tab."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (uninstallOpen = false)}>
			Keep the agent
		</button>
		<button
			type="button"
			class="btn btn-des"
			onclick={() => {
				uninstallOpen = false;
				void uninstallAgent(m);
			}}
		>
			Uninstall
		</button>
	{/snippet}
</Dialog>
