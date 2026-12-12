<script lang="ts">
	// Admin → Software → Profiles tab: list/filter/create/edit/delete profiles.
	import { packsApi } from '#lib/api/packs.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { packProfilesQuery, packsQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import ProfileEditorDialog from './ProfileEditorDialog.svelte';

	const packs = packsQuery();
	const profiles = packProfilesQuery();

	let filterPackId = $state('');
	let editorOpen = $state(false);
	let editingProfile = $state<PackProfile | null>(null);
	let deleting = $state<PackProfile | null>(null);
	let deleteBusy = $state(false);

	const filtered = $derived(
		(profiles.data ?? []).filter((p) => !filterPackId || p.pack_id === filterPackId)
	);

	function packName(packId: string, fallbackSlug: string): string {
		return packs.data?.find((p) => p.id === packId)?.name ?? fallbackSlug;
	}

	async function confirmDelete() {
		const target = deleting;
		if (!target) return;
		deleteBusy = true;
		const ok = await attempt(async () => {
			await packsApi.deleteProfile(target.id);
			return true;
		}, `Couldn’t delete profile “${target.name}”`);
		deleteBusy = false;
		if (ok) {
			deleting = null;
			toasts.success(`Deleted profile “${target.name}”`);
			void refresh(keys.packProfiles());
			void refresh(keys.packs);
		}
	}
</script>

<section class="stack g-16" aria-label="Pack profiles">
	<div class="between">
		<div class="row g-10">
			<label class="sr-only" for="pf-filter">Filter by pack</label>
			<select id="pf-filter" class="input sm" style="width:220px" bind:value={filterPackId}>
				<option value="">All software packs</option>
				{#each packs.data ?? [] as p (p.id)}
					<option value={p.id}>{p.name}</option>
				{/each}
			</select>
		</div>
		<button
			type="button"
			class="btn btn-pri btn-sm"
			disabled={(packs.data?.length ?? 0) === 0}
			onclick={() => {
				editingProfile = null;
				editorOpen = true;
			}}
		>
			<Icon name="plus" size={14} />New profile
		</button>
	</div>

	{#if profiles.isPending}
		<div class="stack g-10" aria-busy="true">
			<Skeleton h="68px" r="10px" />
		</div>
	{:else if profiles.isError}
		<ErrorNote
			error={profiles.error}
			context="Couldn’t load pack profiles"
			onretry={() => profiles.refetch()}
		/>
	{:else if filtered.length === 0}
		<div class="card pad stack g-12" style="align-items:flex-start">
			<p class="sm muted">
				{(packs.data?.length ?? 0) === 0
					? 'Create a software pack first before adding profiles.'
					: 'No profiles yet. Create one to bind tenant parameters and sealed secrets.'}
			</p>
			{#if (packs.data?.length ?? 0) > 0}
				<button
					type="button"
					class="btn btn-pri btn-sm"
					onclick={() => {
						editingProfile = null;
						editorOpen = true;
					}}
				>
					New profile
				</button>
			{/if}
		</div>
	{:else}
		<div class="stack g-10">
			{#each filtered as prof (prof.id)}
				<article class="card pad prof-row">
					<div class="stack g-6 min-0 grow">
						<div class="row g-8">
							<span class="semi">{prof.name}</span>
							<span class="chip accent">{packName(prof.pack_id, prof.pack_slug)}</span>
							{#if prof.secret_keys_set.length > 0}
								<span class="chip ok">
									<Icon name="lock" size={11} />{prof.secret_keys_set.length}
									{prof.secret_keys_set.length === 1 ? 'secret' : 'secrets'} sealed
								</span>
							{/if}
							{#if prof.artifacts.length > 0}
								<span class="chip">
									{prof.artifacts.length} custom
									{prof.artifacts.length === 1 ? 'artifact' : 'artifacts'}
								</span>
							{/if}
						</div>
						<div class="row g-8 xs muted">
							<span>{Object.keys(prof.params).length} parameters set</span>
							<span>
								· {prof.machine_count}
								{prof.machine_count === 1 ? 'machine' : 'machines'}
							</span>
						</div>
					</div>
					<div class="row g-6">
						<button
							type="button"
							class="btn btn-sec btn-sm"
							onclick={() => {
								editingProfile = prof;
								editorOpen = true;
							}}
						>
							Edit
						</button>
						<button type="button" class="btn btn-red btn-sm" onclick={() => (deleting = prof)}>
							Delete
						</button>
					</div>
				</article>
			{/each}
		</div>
	{/if}
</section>

<ProfileEditorDialog bind:open={editorOpen} packs={packs.data ?? []} profile={editingProfile} />

<Dialog
	bind:open={
		() => !!deleting,
		(v) => {
			if (!v && !deleteBusy) deleting = null;
		}
	}
	alert
	title={deleting ? `Delete profile “${deleting.name}”?` : 'Delete profile?'}
	description="Deletes this profile and its sealed secrets. Existing machines keep their installed software."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={deleteBusy}
			onclick={() => (deleting = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={deleteBusy}
			onclick={() => void confirmDelete()}
		>
			{deleteBusy ? 'Deleting…' : 'Delete profile'}
		</button>
	{/snippet}
</Dialog>

<style>
	.prof-row {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 16px;
		flex-wrap: wrap;
	}
	.prof-row > .grow {
		flex: 1 1 220px;
	}
</style>
