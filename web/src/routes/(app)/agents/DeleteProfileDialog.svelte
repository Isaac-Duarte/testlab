<script lang="ts">
	// Delete confirmation dialog for an agent profile.
	import type { AgentProfile } from '#lib/api/types/AgentProfile.js';
	import { deleteAgentProfile } from '#lib/data/agent-actions.js';
	import Dialog from '#lib/ui/Dialog.svelte';

	let {
		open = $bindable(false),
		profile,
		ondeleted
	}: {
		open: boolean;
		profile: AgentProfile;
		ondeleted: () => void;
	} = $props();

	async function confirmDelete() {
		const target = profile;
		open = false;
		if (await deleteAgentProfile(target)) ondeleted();
	}
</script>

<Dialog
	bind:open
	alert
	title="Delete “{profile.name}”?"
	description="Its tenant, registration code, installers and steps are permanently removed. Existing agents keep running."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Keep it</button>
		<button type="button" class="btn btn-des" onclick={() => void confirmDelete()}>
			Delete profile
		</button>
	{/snippet}
</Dialog>
