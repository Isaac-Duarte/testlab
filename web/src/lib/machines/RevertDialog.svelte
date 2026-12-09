<script lang="ts" module>
	export const CLEAN_MEANS = 'Clean is the machine right after setup (or import), before the agent and your changes.';
	/** For machines whose base image carries the agent: clean has it, and Reset to clean keeps it. */
	export const CLEAN_MEANS_WITH_AGENT = 'Clean is the machine right after setup, with the ControlUp agent from its base image, before your changes.';
</script>

<script lang="ts">
	// Go back to a snapshot, or reset to clean. Snapshots survive, so this is a plain confirm,
	// unless "snapshot the current state first" is off: then it can't be undone and says so.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { revertToSnapshot } from '#lib/data/actions.js';
	import { dateTime } from '#lib/domain/format.js';
	import { agentProfilesQuery, installAgent, machineAgentQuery } from '#lib/data/agent.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), m, snapshot }: { open?: boolean; m: Machine; snapshot: Snapshot } = $props();

	// Reinstalling afterwards needs the machine's profile to install automatically on its system.
	const profiles = agentProfilesQuery();
	const agent = machineAgentQuery(
		() => m.id,
		() => open && m.agent_installed
	);
	const cleanHasAgent = $derived(!!agent.data?.clean_has_agent);
	const profile = $derived(profiles.data?.find((p) => p.id === m.agent_profile_id));
	const canReinstall = $derived(!!profile && profile.methods[m.os].method === 'automatic');

	let keepNow = $state(true);
	let reinstall = $state(true);
	$effect(() => {
		if (open) {
			keepNow = true;
			reinstall = true;
		}
	});

	async function go() {
		open = false;
		const again = agentGoes && canReinstall && reinstall ? profile : undefined;
		const job = await revertToSnapshot(m, snapshot.name, keepNow, clean);
		if (!job || !again) return;
		const done = await jobs.waitFor(job.id);
		if (done.state === 'succeeded') void installAgent(m, again.id, again.name);
	}

	const clean = $derived(snapshot.name === 'clean');
	const agentGoes = $derived(clean && m.agent_installed && !cleanHasAgent);
	const title = $derived(clean ? `Reset ${m.name} to clean?` : `Go back to “${snapshot.name}”?`);
	const body = $derived(
		clean
			? `${cleanHasAgent ? CLEAN_MEANS_WITH_AGENT : CLEAN_MEANS} Later changes are lost unless you snapshot them first. Other snapshots are kept.`
			: `${m.name} returns to ${dateTime(snapshot.created_at)}. Later changes are lost unless you snapshot them first. Other snapshots are kept.`
	);
	const button = $derived(keepNow ? (clean ? 'Reset to clean' : 'Go back to snapshot') : clean ? 'Reset and lose changes' : 'Go back and lose changes');
</script>

<Dialog bind:open alert {title} description={body}>
	{#if agentGoes}
		<p class="sm" style="display:flex;gap:8px">
			<span style="color:var(--status-busy);flex:none;margin-top:1px"><Icon name="warning" size={16} /></span>
			<span>The ControlUp agent is removed too: clean predates it.</span>
		</p>
		<label class="check" for="reinstall-after">
			<input id="reinstall-after" type="checkbox" checked={canReinstall && reinstall} onchange={(e) => (reinstall = e.currentTarget.checked)} disabled={!canReinstall} />
			<span>
				<span class="label">Install the ControlUp agent again afterwards{profile ? ` (${profile.name})` : ''}</span>
				{#if !canReinstall}<span class="help" style="display:block;margin-top:2px">This profile has no automatic install for this system. Reinstall from the Agent tab.</span>{/if}
			</span>
		</label>
	{/if}
	<label class="check" for="keep-now">
		<input id="keep-now" type="checkbox" bind:checked={keepNow} />
		<span>
			<span class="label">Snapshot the current state first</span>
			<span class="help" style="display:block;margin-top:2px">Saved as “before-reset” with today’s date.</span>
		</span>
	</label>
	{#if !keepNow}<p class="sm" style="color:var(--status-error-text);font-weight:600" role="status">You can’t undo this.</p>{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Keep current state</button>
		<button
			type="button"
			class="btn {keepNow ? 'btn-pri' : 'btn-des'}"
			onclick={() => void go()}>{button}</button
		>
	{/snippet}
</Dialog>
