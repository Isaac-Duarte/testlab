<script lang="ts" module>
	export const CLEAN_MEANS = 'Clean = the machine right after Testlab set it up (or imported it), before the agent and your changes.';
</script>

<script lang="ts">
	// Go back to a snapshot, or reset to clean. Snapshots survive, so this is a plain confirm,
	// unless "snapshot the current state first" is off: then it can't be undone and says so.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { revertToSnapshot } from '#lib/data/actions.js';
	import { dateTime } from '#lib/domain/format.js';
	import { AGENT_ACTIONS_AVAILABLE, AGENT_LATER } from '#lib/stubs/agent.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), m, snapshot }: { open?: boolean; m: Machine; snapshot: Snapshot } = $props();

	let keepNow = $state(true);
	let reinstall = $state(AGENT_ACTIONS_AVAILABLE);
	$effect(() => {
		if (open) {
			keepNow = true;
			reinstall = AGENT_ACTIONS_AVAILABLE;
		}
	});

	const clean = $derived(snapshot.name === 'clean');
	const agentGoes = $derived(clean && m.agent_installed);
	const title = $derived(clean ? `Reset ${m.name} to clean?` : `Go back to “${snapshot.name}”?`);
	const body = $derived(
		clean
			? `${CLEAN_MEANS} Everything since then is lost unless you snapshot it first. Your snapshots stay.`
			: `${m.name} returns to ${dateTime(snapshot.created_at)}. Changes since then are lost unless you snapshot them first. Your snapshots stay.`
	);
	const button = $derived(keepNow ? (clean ? 'Reset to clean' : 'Go back to snapshot') : clean ? 'Reset and lose changes' : 'Go back and lose changes');
</script>

<Dialog bind:open alert {title} description={body}>
	{#if agentGoes}
		<p class="sm" style="display:flex;gap:8px">
			<span style="color:var(--status-busy);flex:none;margin-top:1px"><Icon name="warning" size={16} /></span>
			<span>The ControlUp agent goes too: clean is from before it was installed.</span>
		</p>
		<label class="check" for="reinstall-after">
			<input id="reinstall-after" type="checkbox" bind:checked={reinstall} disabled={!AGENT_ACTIONS_AVAILABLE} />
			<span>
				<span class="label">Install the ControlUp agent again afterwards</span>
				{#if !AGENT_ACTIONS_AVAILABLE}<span class="help" style="display:block;margin-top:2px">{AGENT_LATER}. Until then, install it inside the machine the usual way.</span>{/if}
			</span>
		</label>
	{/if}
	<label class="check" for="keep-now">
		<input id="keep-now" type="checkbox" bind:checked={keepNow} />
		<span>
			<span class="label">Snapshot the current state first</span>
			<span class="help" style="display:block;margin-top:2px">Saved as “before-reset” with today’s date, so you can come back to now.</span>
		</span>
	</label>
	{#if !keepNow}<p class="sm" style="color:var(--status-error-text);font-weight:600" role="status">You can’t undo this.</p>{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Keep current state</button>
		<button
			type="button"
			class="btn {keepNow ? 'btn-pri' : 'btn-des'}"
			onclick={() => {
				open = false;
				void revertToSnapshot(m, snapshot.name, keepNow, clean);
			}}>{button}</button
		>
	{/snippet}
</Dialog>
