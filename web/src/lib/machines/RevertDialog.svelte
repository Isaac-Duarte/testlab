<script lang="ts">
	// Go back to a snapshot, or reset to clean. Offers "Reinstall removed packs afterwards"
	// using `snapshot.clean_packs` / `snapshot.packs_snapshot` diffing.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { revertToSnapshot } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { installMachinePack } from '#lib/data/pack-actions.js';
	import { dateTime } from '#lib/domain/format.js';
	import { removedPacksOnRevert } from '#lib/domain/packs.js';
	import { CLEAN_MEANS, CLEAN_MEANS_WITH_PACKS } from '#lib/domain/snapshots.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		m,
		snapshot
	}: { open?: boolean; m: Machine; snapshot: Snapshot } = $props();

	let keepNow = $state(true);
	let reinstall = $state(true);
	$effect(() => {
		if (open) {
			keepNow = true;
			reinstall = true;
		}
	});

	const clean = $derived(snapshot.name === 'clean');
	const cleanHasPacks = $derived(
		clean && ((snapshot.clean_packs?.length ?? 0) > 0 || (snapshot.packs_snapshot?.length ?? 0) > 0)
	);
	const removedPacks = $derived(removedPacksOnRevert(m.packs ?? [], snapshot));

	async function go() {
		open = false;
		const toReinstall = reinstall ? [...removedPacks] : [];
		const job = await revertToSnapshot(m, snapshot.name, keepNow, clean);
		if (!job || toReinstall.length === 0) return;
		const done = await jobs.waitFor(job.id);
		if (done.state !== 'succeeded') return;
		for (const pack of toReinstall) {
			const installJob = await installMachinePack(m, pack.pack_id, pack.pack_name, {
				...(pack.profile_id ? { profile_id: pack.profile_id } : {}),
				options: {}
			});
			if (installJob) await jobs.waitFor(installJob.id);
		}
	}

	const title = $derived(clean ? `Reset ${m.name} to clean?` : `Go back to “${snapshot.name}”?`);
	const body = $derived(
		clean
			? `${cleanHasPacks ? CLEAN_MEANS_WITH_PACKS : CLEAN_MEANS} Later changes are lost unless you snapshot them first. Other snapshots are kept.`
			: `${m.name} returns to ${dateTime(snapshot.created_at)}. Later changes are lost unless you snapshot them first. Other snapshots are kept.`
	);
	const button = $derived(
		keepNow
			? clean
				? 'Reset to clean'
				: 'Go back to snapshot'
			: clean
				? 'Reset and lose changes'
				: 'Go back and lose changes'
	);
</script>

<Dialog bind:open alert {title} description={body}>
	{#if removedPacks.length > 0}
		<p class="sm" style="display:flex;gap:8px">
			<span style="color:var(--status-busy);flex:none;margin-top:1px">
				<Icon name="warning" size={16} />
			</span>
			<span>
				{removedPacks.length === 1
					? `${removedPacks[0]?.pack_name} will be removed by this revert.`
					: `${removedPacks.length} software packs (${removedPacks.map((p) => p.pack_name).join(', ')}) will be removed by this revert.`}
			</span>
		</p>
		<label class="check" for="reinstall-after">
			<input id="reinstall-after" type="checkbox" bind:checked={reinstall} />
			<span>
				<span class="label">Reinstall removed packs afterwards</span>
				<span class="help" style="display:block;margin-top:2px">
					Automatically queues installs for {removedPacks.map((p) => p.pack_name).join(', ')} once the
					revert finishes.
				</span>
			</span>
		</label>
	{/if}
	<label class="check" for="keep-now">
		<input id="keep-now" type="checkbox" bind:checked={keepNow} />
		<span>
			<span class="label">Snapshot the current state first</span>
			<span class="help" style="display:block;margin-top:2px">
				Saved as “before-reset” with today’s date.
			</span>
		</span>
	</label>
	{#if !keepNow}<p class="sm" style="color:var(--status-error-text);font-weight:600" role="status">
			You can’t undo this.
		</p>{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button type="button" class="btn {keepNow ? 'btn-pri' : 'btn-des'}" onclick={() => void go()}>
			{button}
		</button>
	{/snippet}
</Dialog>
