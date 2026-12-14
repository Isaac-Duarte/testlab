<script lang="ts">
	import ResourceSharingEditor from './ResourceSharingEditor.svelte';
	import type { SharingState } from './sharing-state.svelte.js';

	let {
		id,
		sharing,
		canChooseScope,
		ownerName,
		disabled = false,
		resourceLabel
	}: {
		id: string;
		sharing: SharingState;
		canChooseScope: boolean;
		ownerName?: string;
		disabled?: boolean;
		resourceLabel: 'pack' | 'profile' | 'runbook';
	} = $props();
</script>

<section class="card pad stack g-14" aria-labelledby={id}>
	<h2 {id} class="sec-title">Access &amp; sharing</h2>
	<ResourceSharingEditor
		bind:scope={sharing.scope}
		{canChooseScope}
		{ownerName}
		bind:visibility={sharing.visibility}
		bind:allowedRoles={sharing.allowedRoles}
		bind:allowedGroupIds={sharing.allowedGroupIds}
		bind:sharedUserIds={sharing.sharedUserIds}
		{disabled}
		{resourceLabel}
	/>
</section>
