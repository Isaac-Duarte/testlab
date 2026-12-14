<script lang="ts">
	// Shared unsaved-changes navigation guard + confirmation dialog for full-page editors.
	import { beforeNavigate, goto } from '$app/navigation';
	import { page } from '$app/state';
	import Dialog from '#lib/ui/Dialog.svelte';

	let {
		dirty,
		bypass = false,
		subject
	}: {
		dirty: boolean;
		bypass?: boolean;
		subject: string;
	} = $props();

	let pendingUrl = $state<URL | null>(null);
	let localBypass = false;

	beforeNavigate((nav) => {
		if (bypass || localBypass || !dirty || !nav.to) return;
		if (nav.to.url.pathname === page.url.pathname) return;
		nav.cancel();
		pendingUrl = nav.to.url;
	});

	function confirmLeave() {
		const dest = pendingUrl;
		pendingUrl = null;
		if (!dest) return;
		localBypass = true;
		void goto(dest);
	}
</script>

<Dialog
	bind:open={
		() => !!pendingUrl,
		(v) => {
			if (!v) pendingUrl = null;
		}
	}
	alert
	title="Discard unsaved changes?"
	description="You have unsaved edits to this {subject}. Leaving this page will discard them."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (pendingUrl = null)}>
			Stay on page
		</button>
		<button type="button" class="btn btn-des" onclick={confirmLeave}>Discard &amp; leave</button>
	{/snippet}
</Dialog>
