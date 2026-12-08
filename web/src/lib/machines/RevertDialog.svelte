<script lang="ts">
	// Go back to a snapshot (or reset to clean). Snapshots survive, so a plain confirm is
	// enough, with an offer to save "now" first.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { revertToSnapshot } from '#lib/data/actions.js';
	import { dateTime } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';

	let { open = $bindable(false), m, snapshot }: { open?: boolean; m: Machine; snapshot: Snapshot } = $props();

	let keepNow = $state(true);
	const clean = $derived(snapshot.name === 'clean');
	const title = $derived(clean ? `Reset ${m.name} to clean?` : `Go back to “${snapshot.name}”?`);
	const body = $derived(
		clean
			? `${m.name} returns to how it was when it was first set up (${dateTime(snapshot.created_at)}). Everything since then is lost unless you snapshot it first. Your snapshots stay.`
			: `${m.name} returns to ${dateTime(snapshot.created_at)}. Changes since then are lost unless you snapshot them first. Your snapshots stay.`
	);
</script>

<Dialog bind:open {title} description={body}>
	<label class="check" for="keep-now">
		<input id="keep-now" type="checkbox" bind:checked={keepNow} />
		<span>
			<span class="label">Snapshot the current state first</span>
			<span class="help" style="display:block;margin-top:2px">Saved as “before-going-back” with today’s date, so you can return to now.</span>
		</span>
	</label>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Keep current state</button>
		<button
			type="button"
			class="btn btn-pri"
			onclick={() => {
				open = false;
				void revertToSnapshot(m, snapshot.name, keepNow, clean);
			}}>{clean ? 'Reset to clean' : 'Go back to snapshot'}</button
		>
	{/snippet}
</Dialog>
