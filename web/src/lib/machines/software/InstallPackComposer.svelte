<script lang="ts">
	// Inline software pack install/reinstall composer for the Machine → Software tab.
	// Replaces InstallPackDialog with native `.tile` + `.radio` pack selection and rendered help_md.
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
	import { installMachinePack } from '#lib/data/pack-actions.js';
	import { getSession, packQuery } from '#lib/data/queries.svelte.js';
	import { defaultProfileIdForPack, profilesForPack } from '#lib/domain/packs.js';
	import { resourceScopeLabel, resourceVisibilityLabel } from '#lib/domain/roles.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import { asText } from './param-helpers.js';

	let {
		m,
		compatiblePacks,
		installedPackIds,
		allProfiles,
		preselectPackId,
		preselectProfileId,
		onclose
	}: {
		m: Machine;
		compatiblePacks: SoftwarePackSummary[];
		installedPackIds: readonly string[];
		allProfiles: PackProfile[] | undefined;
		preselectPackId?: string;
		preselectProfileId?: string;
		onclose: () => void;
	} = $props();

	const session = getSession();

	let search = $state('');
	let packId = $state('');
	let profileId = $state('');
	let options = $state<Record<string, unknown>>({});
	let busy = $state(false);

	const visiblePacks = $derived.by(() => {
		const q = search.trim().toLowerCase();
		if (!q) return compatiblePacks;
		return compatiblePacks.filter(
			(p) =>
				p.name.toLowerCase().includes(q) ||
				p.slug.toLowerCase().includes(q) ||
				p.category.toLowerCase().includes(q)
		);
	});

	const packSummary = $derived(compatiblePacks.find((p) => p.id === packId));
	const packDetail = packQuery(
		() => packId,
		() => !!packId
	);
	const profiles = $derived(packId ? profilesForPack(allProfiles, packId) : []);
	const optionDefs = $derived(
		(packDetail.data?.manifest.install_options ?? []).filter(
			(o) => !o.os_only || o.os_only.length === 0 || o.os_only.includes(m.os)
		)
	);
	const isReinstall = $derived(packSummary ? installedPackIds.includes(packSummary.id) : false);
	const needsProfileSetup = $derived(
		Boolean(packSummary?.requires_profile && profiles.length === 0)
	);

	function ownerNameFor(item: {
		scope: 'global' | 'user';
		owner_id?: string;
		owner_name?: string;
	}) {
		if (item.scope !== 'user') return undefined;
		return item.owner_name ?? (item.owner_id ? session.nameOf(item.owner_id) : undefined);
	}

	$effect(() => {
		const prePack = preselectPackId;
		const preProf = preselectProfileId;
		untrack(() => {
			const target =
				(prePack && compatiblePacks.find((p) => p.id === prePack)) || compatiblePacks[0];
			packId = target?.id ?? '';
			profileId =
				preProf ?? (target ? (defaultProfileIdForPack(target, allProfiles ?? []) ?? '') : '');
			options = {};
		});
	});

	function selectPack(nextId: string) {
		packId = nextId;
		const summary = compatiblePacks.find((p) => p.id === nextId);
		profileId = summary ? (defaultProfileIdForPack(summary, allProfiles ?? []) ?? '') : '';
		options = {};
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy || !packSummary || needsProfileSetup) return;
		busy = true;
		try {
			await installMachinePack(m, packSummary.id, packSummary.name, {
				...(profileId ? { profile_id: profileId } : {}),
				options
			});
			onclose();
		} finally {
			busy = false;
		}
	}
</script>

<form class="composer stack g-14" aria-label="Install software pack" onsubmit={submit}>
	<div class="between">
		<div>
			<h3 class="comp-title">
				{isReinstall ? 'Reinstall software pack' : 'Install software pack'}
			</h3>
			<p class="xs muted">
				Takes a <code class="mono">before-&lt;pack&gt;</code> safety snapshot automatically before installing.
			</p>
		</div>
		<button type="button" class="btn btn-gh btn-sm" disabled={busy} onclick={onclose}>Close</button>
	</div>

	{#if compatiblePacks.length > 6}
		<SearchBox bind:value={search} label="Filter compatible packs" placeholder="Filter packs…" />
	{/if}

	<div class="tile-grid" role="radiogroup" aria-label="Available software packs">
		{#each visiblePacks as p (p.id)}
			{@const checked = p.id === packId}
			{@const installed = installedPackIds.includes(p.id)}
			{@const missingProf = p.requires_profile && profilesForPack(allProfiles, p.id).length === 0}
			<button
				type="button"
				class="tile pack-tile"
				role="radio"
				aria-checked={checked}
				onclick={() => selectPack(p.id)}
			>
				<div class="row g-10" style="align-items:flex-start;flex-wrap:nowrap">
					<span class="radio"><span></span></span>
					<div class="stack g-4 min-0 grow">
						<span class="sm semi wrap-any">{p.name}</span>
						<span class="xs muted">
							v{p.version}
							{#if installed}
								· Installed
							{:else if missingProf}
								· Needs profile
							{:else if !p.requires_profile}
								· Stateless
							{:else}
								· {p.profile_count} {p.profile_count === 1 ? 'profile' : 'profiles'}
							{/if}
						</span>
						<div class="row g-4">
							<span class="chip">{resourceScopeLabel(p.scope, ownerNameFor(p))}</span>
							<span class="chip">{resourceVisibilityLabel(p.visibility)}</span>
							{#each p.required_node_labels as lbl (lbl)}
								<span class="chip mono" title="Required compute node label">
									<Icon name="nodes" size={11} />{lbl}
								</span>
							{/each}
						</div>
					</div>
				</div>
			</button>
		{/each}
	</div>

	{#if needsProfileSetup && packSummary}
		<div class="note warn">
			<span class="sm">
				This pack requires a profile before it can be installed.
				{#if session.canWriteMachines}
					<a href="/software/packs/{packSummary.id}/profiles/new">Create profile</a>.
				{:else}
					Ask an admin or team member to add a profile under Software.
				{/if}
			</span>
		</div>
	{:else if packSummary}
		<div class="config-grid">
			{#if profiles.length > 0 || packSummary.requires_profile}
				<div class="field">
					<label class="label" for="inst-prof">Profile</label>
					<select id="inst-prof" class="input sm" bind:value={profileId}>
						{#if !packSummary.requires_profile}
							<option value="">No profile (defaults)</option>
						{/if}
						{#each profiles as prof (prof.id)}
							<option value={prof.id}>
								{prof.name}{prof.scope === 'user'
									? ` (${resourceScopeLabel(prof.scope, ownerNameFor(prof))})`
									: ''}
							</option>
						{/each}
					</select>
				</div>
			{/if}

			{#if optionDefs.length > 0}
				<div class="stack g-8">
					{#each optionDefs as opt (opt.key)}
						<div class="opt-box stack g-4">
							{#if opt.kind === 'bool'}
								<label class="check">
									<input
										type="checkbox"
										checked={Boolean(options[opt.key] ?? opt.default)}
										onchange={(e) => (options = { ...options, [opt.key]: e.currentTarget.checked })}
									/>
									<span class="stack g-2">
										<span class="sm semi">{opt.label}</span>
										{#if opt.help_md}
											<Markdown text={opt.help_md} class="xs muted" />
										{:else if opt.defer_start}
											<span class="xs muted">
												Service starts on next boot instead of immediately.
											</span>
										{/if}
									</span>
								</label>
							{:else if opt.values}
								<div class="field">
									<label class="label" for="opt-{opt.key}">{opt.label}</label>
									<select
										id="opt-{opt.key}"
										class="input sm"
										value={asText(options[opt.key] ?? opt.default)}
										onchange={(e) => (options = { ...options, [opt.key]: e.currentTarget.value })}
									>
										{#each opt.values as v (v)}<option value={v}>{v}</option>{/each}
									</select>
									{#if opt.help_md}
										<Markdown text={opt.help_md} class="xs muted" />
									{/if}
								</div>
							{/if}
						</div>
					{/each}
				</div>
			{/if}
		</div>
	{/if}

	<div class="between">
		<span class="xs muted">
			{#if packSummary}
				{packSummary.description || `${packSummary.name} v${packSummary.version}`}
			{/if}
		</span>
		<button
			type="submit"
			class="btn btn-sec btn-sm"
			disabled={busy ||
				!packSummary ||
				needsProfileSetup ||
				(packSummary.requires_profile && !profileId)}
		>
			{#if busy}
				Starting…
			{:else if packSummary}
				{isReinstall ? `Reinstall ${packSummary.name}` : `Install ${packSummary.name}`}
			{:else}
				Install pack
			{/if}
		</button>
	</div>
</form>

<style>
	.composer {
		padding: 16px;
		border: 1px solid var(--ring);
		border-radius: var(--radius-lg);
		background: var(--card);
		animation: tl-fade-in 120ms var(--ease-enter) both;
	}
	.comp-title {
		font-size: 14.5px;
		font-weight: 600;
		margin: 0;
	}
	.tile-grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(210px, 100%), 1fr));
		gap: 10px;
	}
	.pack-tile {
		padding: 11px 12px;
	}
	.pack-tile[aria-checked='true'] {
		padding: 10px 11px;
	}
	.config-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 12px;
		align-items: start;
	}
	.opt-box {
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	@media (prefers-reduced-motion: reduce) {
		.composer {
			animation: none;
		}
	}
</style>
