<script lang="ts">
	// Dialog for installing or reinstalling a software pack onto a machine.
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
	import { installMachinePack } from '#lib/data/pack-actions.js';
	import { packQuery } from '#lib/data/queries.svelte.js';
	import { defaultProfileIdForPack, profilesForPack } from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import { asText } from './param-helpers.js';

	let {
		open = $bindable(false),
		m,
		compatiblePacks,
		allProfiles,
		preselectPackId,
		preselectProfileId
	}: {
		open?: boolean;
		m: Machine;
		compatiblePacks: SoftwarePackSummary[];
		allProfiles: PackProfile[] | undefined;
		preselectPackId?: string;
		preselectProfileId?: string;
	} = $props();

	let packId = $state('');
	let profileId = $state('');
	let options = $state<Record<string, unknown>>({});
	let busy = $state(false);

	const packSummary = $derived(compatiblePacks.find((p) => p.id === packId));
	const packDetail = packQuery(
		() => packId,
		() => open && !!packId
	);
	const profiles = $derived(packId ? profilesForPack(allProfiles, packId) : []);
	const optionDefs = $derived(
		(packDetail.data?.manifest.install_options ?? []).filter(
			(o) => !o.os_only || o.os_only.length === 0 || o.os_only.includes(m.os)
		)
	);

	let wasOpen = false;
	$effect(() => {
		if (open && !wasOpen) {
			const target =
				(preselectPackId && compatiblePacks.find((p) => p.id === preselectPackId)) ||
				compatiblePacks[0];
			packId = target?.id ?? '';
			profileId =
				preselectProfileId ??
				(target ? (defaultProfileIdForPack(target, allProfiles ?? []) ?? '') : '');
			options = {};
		}
		wasOpen = open;
	});

	function onSelectPack(nextId: string) {
		packId = nextId;
		const summary = compatiblePacks.find((p) => p.id === nextId);
		profileId = summary ? (defaultProfileIdForPack(summary, allProfiles ?? []) ?? '') : '';
		options = {};
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy || !packSummary) return;
		busy = true;
		try {
			await installMachinePack(m, packSummary.id, packSummary.name, {
				...(profileId ? { profile_id: profileId } : {}),
				options
			});
			open = false;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	title="Install software pack on {m.name}"
	description="Takes a before-<pack> safety snapshot automatically before installing."
>
	<form id="install-pack-form" class="stack g-14" onsubmit={submit}>
		<div class="field">
			<label class="label" for="inst-pack">Software pack</label>
			<select
				id="inst-pack"
				class="input"
				value={packId}
				onchange={(e) => onSelectPack(e.currentTarget.value)}
			>
				{#each compatiblePacks as p (p.id)}
					<option value={p.id}>{p.name} (v{p.version})</option>
				{/each}
			</select>
		</div>

		{#if profiles.length > 0 || packSummary?.requires_profile}
			<div class="field">
				<label class="label" for="inst-prof">Profile</label>
				{#if profiles.length === 0}
					<p class="xs err-text">
						This pack requires a profile. Ask an admin to create one on Software → Profiles.
					</p>
				{:else}
					<select id="inst-prof" class="input" bind:value={profileId}>
						{#if !packSummary?.requires_profile}
							<option value="">No profile (defaults)</option>
						{/if}
						{#each profiles as prof (prof.id)}
							<option value={prof.id}>{prof.name}</option>
						{/each}
					</select>
				{/if}
			</div>
		{/if}

		{#if optionDefs.length > 0}
			<div class="stack g-10">
				<span class="label">Install options</span>
				{#each optionDefs as opt (opt.key)}
					{#if opt.kind === 'bool'}
						<label class="check">
							<input
								type="checkbox"
								checked={Boolean(options[opt.key] ?? opt.default)}
								onchange={(e) => (options = { ...options, [opt.key]: e.currentTarget.checked })}
							/>
							<span>
								<span class="sm semi">{opt.label}</span>
								{#if opt.defer_start}
									<span class="help">Service starts on next boot instead of immediately.</span>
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
						</div>
					{/if}
				{/each}
			</div>
		{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			Cancel
		</button>
		<button
			type="submit"
			form="install-pack-form"
			class="btn btn-pri"
			disabled={busy || !packSummary || (packSummary.requires_profile && !profileId)}
		>
			{busy ? 'Starting…' : 'Install pack'}
		</button>
	{/snippet}
</Dialog>
