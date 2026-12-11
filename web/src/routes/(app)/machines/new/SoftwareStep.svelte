<script lang="ts">
	// Step 3 of the new-machine wizard: multi-pack software selector (ADR-0008).
	// Auto-selects sole profiles, flags packs already baked into a selected custom base image,
	// and configures the clean snapshot option.
	import type { Image } from '#lib/api/types/Image.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
	import type { OsChoice } from '#lib/domain/catalog.js';
	import { profilesForPack } from '#lib/domain/packs.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import type { SelectedPackEntry } from './wizard.svelte.js';

	let {
		os,
		base,
		availablePacks,
		profiles,
		selected,
		ontogglePack,
		onsetProfile,
		cleanSnap = $bindable(),
		loading,
		error,
		onretry
	}: {
		os: OsChoice;
		base: Image | undefined;
		availablePacks: SoftwarePackSummary[];
		profiles: PackProfile[];
		selected: SelectedPackEntry[];
		ontogglePack: (pack: SoftwarePackSummary) => void;
		onsetProfile: (packId: string, profileId: string | undefined) => void;
		cleanSnap: boolean;
		loading: boolean;
		error: unknown;
		onretry: () => void;
	} = $props();

	const bakedPacks = $derived(base?.baked_packs ?? []);
	const bakedByPackId = $derived(new Map(bakedPacks.map((bp) => [bp.pack_id, bp])));

	function isSelected(packId: string): boolean {
		return selected.some((s) => s.packId === packId);
	}

	function selectedProfile(packId: string): string {
		return selected.find((s) => s.packId === packId)?.profileId ?? '';
	}
</script>

<div>
	<h2 id="wizard-step" tabindex="-1" class="step-heading">Software packs</h2>
	<p class="sm muted step-sub">
		Installed automatically after setup and the clean snapshot. You can also add or remove packs
		later on the machine’s Software tab.
	</p>
</div>

{#if bakedPacks.length > 0 && base}
	<div class="stack g-8">
		{#each bakedPacks as bp (bp.pack_id)}
			<div class="note {bp.ready_for_clones ? 'info' : 'warn'}" role="note">
				<Icon name={bp.ready_for_clones ? 'info' : 'warning'} />
				<span>
					{#if bp.ready_for_clones}
						Base image <b class="semi">{base.name}</b> already includes
						<b class="mono">{bp.pack_slug}</b>{bp.version ? ` (${bp.version})` : ''}. No need to
						re-install unless you want a different profile.
					{:else}
						Base image <b class="semi">{base.name}</b> includes <b class="mono">{bp.pack_slug}</b>,
						but it was not generalized for clones. Reinstall or reconfigure after boot if unique
						device registration is required.
					{/if}
				</span>
			</div>
		{/each}
	</div>
{/if}

{#if error}
	<ErrorNote {error} context="Couldn’t load software packs" {onretry} />
{:else if loading}
	<div class="stack g-10" aria-busy="true">
		<Skeleton h="64px" r="10px" />
		<Skeleton h="64px" r="10px" />
	</div>
{:else if availablePacks.length === 0}
	<p class="sm muted">No software packs configured for {os.name} yet.</p>
{:else}
	<div class="stack g-10" role="group" aria-label="Software packs to install">
		{#each availablePacks as pack (pack.id)}
			{@const checked = isSelected(pack.id)}
			{@const matchingProfiles = profilesForPack(profiles, pack.id)}
			{@const baked = bakedByPackId.get(pack.id)}
			{@const missingRequiredProfile = pack.requires_profile && matchingProfiles.length === 0}
			<div class="pack-option" class:selected={checked}>
				<label class="check grow">
					<input
						type="checkbox"
						{checked}
						disabled={missingRequiredProfile}
						onchange={() => ontogglePack(pack)}
					/>
					<span class="stack g-4 min-0 grow">
						<span class="row g-8">
							<span class="semi">{pack.name}</span>
							<span class="chip mono">v{pack.version}</span>
							<span class="chip">{pack.category}</span>
							{#if baked}
								<span class="chip ok">Baked in base image</span>
							{/if}
							{#if !pack.requires_profile}
								<span class="chip">Stateless</span>
							{/if}
						</span>
						{#if pack.description}
							<span class="xs muted">{pack.description}</span>
						{/if}
						{#if missingRequiredProfile}
							<span class="xs err-text">Requires a profile. Ask an admin to create one first.</span>
						{/if}
					</span>
				</label>

				{#if checked && matchingProfiles.length > 0}
					<div class="profile-picker">
						<label class="xs muted" for="wp-prof-{pack.id}">Profile</label>
						<select
							id="wp-prof-{pack.id}"
							class="input sm"
							value={selectedProfile(pack.id)}
							onchange={(e) => onsetProfile(pack.id, e.currentTarget.value || undefined)}
						>
							{#if !pack.requires_profile}
								<option value="">Default (no profile)</option>
							{/if}
							{#each matchingProfiles as prof (prof.id)}
								<option value={prof.id}>{prof.name}</option>
							{/each}
						</select>
					</div>
				{/if}
			</div>
		{/each}
	</div>
{/if}

<div class="divider-top" style="padding-top:16px">
	<label class="check boxed">
		<input type="checkbox" bind:checked={cleanSnap} />
		<span>
			<span class="label">Take a “clean” snapshot right after setup</span>
			<span class="help" style="display:block;margin-top:2px">
				Taken before selected software packs install, so Reset to clean returns to a fresh system.
			</span>
		</span>
	</label>
</div>

<style>
	.step-heading {
		font-size: 22px;
		line-height: 28px;
	}
	.step-sub {
		margin-top: 4px;
	}
	.pack-option {
		display: flex;
		flex-direction: column;
		gap: 10px;
		padding: 14px 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-lg);
		background: var(--card);
	}
	.pack-option.selected {
		border-color: var(--primary);
		background: var(--accent);
	}
	.profile-picker {
		display: flex;
		align-items: center;
		gap: 10px;
		padding-left: 28px;
		max-width: 340px;
	}
</style>
