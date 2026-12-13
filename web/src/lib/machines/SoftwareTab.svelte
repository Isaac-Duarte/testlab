<script lang="ts">
	// Machine → Software tab:
	// 1. Inline InstallPackComposer (no modal!) + Installed pack cards with inline Day-2 trays
	// 2. Master-detail Runbooks runner section
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
	import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { runMachinePackAction, uninstallMachinePack } from '#lib/data/pack-actions.js';
	import {
		getSession,
		machinePacksQuery,
		packDetailsQuery,
		packProfilesQuery,
		packsQuery
	} from '#lib/data/queries.svelte.js';
	import { isPackInstalledState, packsForOs } from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Tip from '#lib/ui/Tip.svelte';
	import InstallPackComposer from './software/InstallPackComposer.svelte';
	import MachinePackCard from './software/MachinePackCard.svelte';
	import PackActionDialog from './software/PackActionDialog.svelte';
	import RunbooksSection from './software/RunbooksSection.svelte';
	import type { PackActionTarget } from './software/param-helpers.js';

	let {
		m,
		canAct,
		onmakeimage
	}: {
		m: Machine;
		canAct: boolean;
		onmakeimage?: () => void;
	} = $props();

	const session = getSession();
	const machinePacks = machinePacksQuery(() => m.id);
	const allPacks = packsQuery();
	const allProfiles = packProfilesQuery();

	const compatiblePacks = $derived(packsForOs(allPacks.data, m.os));
	const installedPackIds = $derived(
		(machinePacks.data ?? []).filter((p) => isPackInstalledState(p.state)).map((p) => p.pack_id)
	);
	const effectiveCanAct = $derived(canAct && session.canWriteMachines);
	const running = $derived(m.state === 'running');
	const working = $derived(!!jobs.activeFor(m.id));
	const execDisabledReason = $derived(
		!running ? 'Start the machine first.' : working ? 'Wait for the current job to finish.' : ''
	);

	// Load full pack manifests through TanStack Query so they share cache entries,
	// deduplicate in-flight requests, and never leak across machine switches.
	const packDetails = packDetailsQuery(() => (machinePacks.data ?? []).map((p) => p.pack_id));

	let installOpen = $state(false);
	let installPreselectPackId = $state<string | undefined>(undefined);
	let installPreselectProfileId = $state<string | undefined>(undefined);
	let activeTrayKey = $state<string | null>(null);
	let actionPrompt = $state<PackActionTarget | null>(null);
	let uninstallTarget = $state<MachinePackDetail | null>(null);
	let packsSectionEl = $state.raw<HTMLElement | null>(null);

	function openInstallComposer(preselectPackId?: string, preselectProfileId?: string) {
		installPreselectPackId = preselectPackId;
		installPreselectProfileId = preselectProfileId;
		activeTrayKey = null;
		installOpen = true;
		packsSectionEl?.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
	}

	function handleOpenTray(key: string | null) {
		activeTrayKey = key;
		if (key) installOpen = false;
	}

	function requestUninstall(target: MachinePackDetail) {
		uninstallTarget = target;
	}

	function triggerPackAction(pack: MachinePackDetail, action: PackActionDef) {
		if (action.confirm || (action.params && action.params.length > 0)) {
			actionPrompt = { pack, action };
			return;
		}
		void runMachinePackAction(m, pack.pack_id, action.slug, action.label);
	}

	function actionsForPack(pack: MachinePackDetail): PackActionDef[] {
		const full = packDetails.byId[pack.pack_id];
		if (!full?.manifest.actions) return [];
		return full.manifest.actions.filter(
			(a) => Boolean(a.os[m.os]) && (!a.requires_installed || isPackInstalledState(pack.state))
		);
	}
</script>

<div class="stack g-20">
	<section bind:this={packsSectionEl} class="card pad stack g-16" aria-labelledby="sw-packs-t">
		<div class="between">
			<div>
				<h2 id="sw-packs-t" class="sec-title">Software packs</h2>
				<p class="sm muted" style="margin-top:2px">
					Managed packages, health checks, maintenance actions, diagnostic logs, and guided
					checklists.
				</p>
			</div>
			{#if effectiveCanAct && compatiblePacks.length > 0 && !installOpen}
				{#if execDisabledReason}
					<Tip text={execDisabledReason}>
						<button type="button" class="btn btn-sec btn-sm" disabled>
							<Icon name="plus" size={14} />Install pack
						</button>
					</Tip>
				{:else}
					<button type="button" class="btn btn-sec btn-sm" onclick={() => openInstallComposer()}>
						<Icon name="plus" size={14} />Install pack
					</button>
				{/if}
			{/if}
		</div>

		{#if installOpen && effectiveCanAct && compatiblePacks.length > 0 && !execDisabledReason}
			<InstallPackComposer
				{m}
				{compatiblePacks}
				{installedPackIds}
				allProfiles={allProfiles.data}
				preselectPackId={installPreselectPackId}
				preselectProfileId={installPreselectProfileId}
				onclose={() => (installOpen = false)}
			/>
		{/if}

		{#if machinePacks.isPending}
			<div class="stack g-10" aria-busy="true">
				<Skeleton h="84px" r="10px" />
			</div>
		{:else if machinePacks.isError}
			<ErrorNote
				error={machinePacks.error}
				context="Couldn’t load software packs"
				onretry={() => machinePacks.refetch()}
			/>
		{:else if !machinePacks.data || machinePacks.data.length === 0}
			{#if !installOpen}
				<div class="stack g-10">
					<p class="sm muted">
						{#if compatiblePacks.length === 0}
							No software packs support this operating system yet.{#if session.canWriteMachines}
								&nbsp;Add one on <a href="/software">Software</a>.{/if}
						{:else}
							No software packs installed on {m.name} yet.
						{/if}
					</p>
				</div>
			{/if}
		{:else}
			<div class="stack g-14">
				{#each machinePacks.data as p (p.pack_id)}
					<MachinePackCard
						{m}
						pack={p}
						canAct={effectiveCanAct}
						{execDisabledReason}
						day2Actions={actionsForPack(p)}
						{activeTrayKey}
						onopentray={handleOpenTray}
						oninstall={openInstallComposer}
						onuninstall={requestUninstall}
						onaction={triggerPackAction}
					/>
				{/each}
			</div>
		{/if}

		{#if effectiveCanAct && onmakeimage && (machinePacks.data?.some( (p) => isPackInstalledState(p.state) ) ?? false)}
			<div class="note info">
				<Icon name="info" />
				<span>
					Capture this setup as a reusable base image?
					<button type="button" class="link-btn" onclick={onmakeimage}>Make base image…</button>
				</span>
			</div>
		{/if}
	</section>

	<RunbooksSection {m} canAct={effectiveCanAct} {execDisabledReason} />
</div>

<PackActionDialog bind:target={actionPrompt} {m} />

<Dialog
	bind:open={
		() => !!uninstallTarget,
		(v) => {
			if (!v) uninstallTarget = null;
		}
	}
	alert
	title={uninstallTarget ? `Uninstall ${uninstallTarget.pack_name}?` : 'Uninstall pack?'}
	description="Runs the pack uninstall script inside the machine."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (uninstallTarget = null)}>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			onclick={() => {
				const target = uninstallTarget;
				uninstallTarget = null;
				if (target) void uninstallMachinePack(m, target.pack_id, target.pack_name);
			}}
		>
			Uninstall
		</button>
	{/snippet}
</Dialog>
