<script lang="ts">
	// Machines (home): mine or the team's, search, a card per machine, host capacity.
	// Archived machines only show under the Archived filter.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import {
		capacityQuery,
		getSession,
		groupsQuery,
		machinesQuery
	} from '#lib/data/queries.svelte.js';
	import { splitArchived } from '#lib/domain/archive.js';
	import { osLabel } from '#lib/domain/catalog.js';
	import { firstName, plural } from '#lib/domain/format.js';
	import BatchProgress from '#lib/machines/BatchProgress.svelte';
	import CapacityStrip from '#lib/machines/CapacityStrip.svelte';
	import MachineCard from '#lib/machines/MachineCard.svelte';
	import WelcomeEmpty from '#lib/machines/WelcomeEmpty.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const session = getSession();
	const machines = machinesQuery();
	const cap = capacityQuery();
	const groups = groupsQuery();

	const split = $derived(splitArchived(machines.data ?? []));
	const all = $derived(split.onHost);
	const mine = $derived(session.mine(split.onHost));
	const archivedAll = $derived(split.archived);
	const archivedMine = $derived(session.mine(split.archived));

	type View = 'mine' | 'team' | 'archived';
	// The view lives in the URL so sidebar links, Back/Forward, and shared links stay in sync.
	const view = $derived.by<View>(() => {
		const fromUrl = page.url.searchParams.get('view');
		if (fromUrl === 'team' || fromUrl === 'archived') return fromUrl;
		// Viewers own no machines; default them to the shared/visible fleet view.
		if (session.isViewer && !fromUrl) return 'team';
		return 'mine';
	});
	let q = $state('');
	let nodeFilter = $state('');
	let groupFilter = $state('');
	let tagFilter = $state('');

	function setView(next: View) {
		if (next === view) return;
		const u = new URL(page.url.href);
		if (next === 'mine' && !session.isViewer) u.searchParams.delete('view');
		else u.searchParams.set('view', next);
		void goto(u, { replace: true, reset: false });
	}

	const filterNodes = $derived.by(() => {
		const out: { id: string; name: string }[] = [];
		const add = (id: string, name: string) => {
			if (!id || out.some((x) => x.id === id)) return;
			out.push({ id, name: name || id });
		};
		for (const n of cap.data?.nodes ?? []) add(n.id, n.name);
		for (const m of machines.data ?? []) add(m.node_id, m.node_name || m.node_id);
		return out.sort((a, b) => a.name.localeCompare(b.name));
	});

	const filterGroups = $derived.by(() => {
		const out: { id: string; name: string }[] = [];
		const add = (id: string, name: string) => {
			if (!id || out.some((x) => x.id === id)) return;
			out.push({ id, name: name || id });
		};
		for (const g of groups.data ?? []) add(g.id, g.name);
		for (const m of machines.data ?? []) {
			if (m.group_id) add(m.group_id, m.group_name ?? m.group_id);
		}
		return out.sort((a, b) => a.name.localeCompare(b.name));
	});

	const filterTags = $derived.by(() => {
		const out: string[] = [];
		for (const m of machines.data ?? []) {
			for (const t of m.tags) {
				if (t && !out.includes(t)) out.push(t);
			}
		}
		return out.sort((a, b) => a.localeCompare(b));
	});

	const hasActiveFilters = $derived(!!(q.trim() || nodeFilter || groupFilter || tagFilter));

	function clearFilters() {
		q = '';
		nodeFilter = '';
		groupFilter = '';
		tagFilter = '';
	}

	const list = $derived(view === 'mine' ? mine : view === 'team' ? all : archivedAll);
	const shown = $derived.by(() => {
		const needle = q.trim().toLowerCase();
		const sorted = [...list].sort((a, b) => b.created_at.localeCompare(a.created_at));
		return sorted.filter((m) => {
			if (nodeFilter && m.node_id !== nodeFilter) return false;
			if (groupFilter && m.group_id !== groupFilter) return false;
			if (tagFilter && !m.tags.includes(tagFilter)) return false;
			if (!needle) return true;
			return [
				m.name,
				osLabel(m),
				session.nameOf(m.owner_id, m.owner_login),
				m.owner_login,
				m.node_name,
				m.group_name ?? '',
				...m.tags
			].some((s) => s.toLowerCase().includes(needle));
		});
	});
	const emptyMine = $derived(
		machines.isSuccess && view === 'mine' && mine.length === 0 && !hasActiveFilters
	);
	const freshId = $derived(page.url.searchParams.get('new'));
	// Machines just created together in a batch from the wizard.
	const batchIds = $derived((page.url.searchParams.get('batch') ?? '').split(',').filter(Boolean));
	function dismissBatch() {
		const u = new URL(page.url.href);
		u.searchParams.delete('batch');
		void goto(u, { replace: true, reset: false });
	}
</script>

<svelte:head><title>Machines · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Machines</h1>
			<p class="lead">
				Test VMs on your compute nodes, opened in the browser. Take a snapshot before you break
				something.
			</p>
		</div>
		{#if !emptyMine && session.canWriteMachines}
			<a class="btn btn-pri btn-lg" href="/machines/new" data-tour="new-machine">
				<Icon name="plus" size={18} stroke={2.2} />New machine
			</a>
		{/if}
	</div>

	<CapacityStrip machines={machines.data} />

	{#if batchIds.length && machines.data}<BatchProgress
			ids={batchIds}
			machines={machines.data}
			ondismiss={dismissBatch}
		/>{/if}

	<div class="filter-bar">
		<div class="row filter-controls">
			<Segmented
				label="Whose machines"
				bind:value={() => view, setView}
				options={[
					{ value: 'mine', label: 'Mine', count: mine.length },
					{ value: 'team', label: 'Team', count: all.length },
					{ value: 'archived', label: 'Archived', count: archivedAll.length }
				]}
			/>
			<SearchBox
				bind:value={q}
				label="Search machines"
				placeholder="Name, OS, tag, or owner"
				width="190px"
			/>
			{#if filterNodes.length > 1}
				<select
					class="input sm filter-select"
					aria-label="Filter by compute node"
					bind:value={nodeFilter}
				>
					<option value="">All nodes</option>
					{#each filterNodes as n (n.id)}
						<option value={n.id}>{n.name}</option>
					{/each}
				</select>
			{/if}
			{#if filterGroups.length > 0}
				<select
					class="input sm filter-select"
					aria-label="Filter by group"
					bind:value={groupFilter}
				>
					<option value="">All groups</option>
					{#each filterGroups as g (g.id)}
						<option value={g.id}>{g.name}</option>
					{/each}
				</select>
			{/if}
			{#if filterTags.length > 0}
				<select class="input sm filter-select" aria-label="Filter by tag" bind:value={tagFilter}>
					<option value="">All tags</option>
					{#each filterTags as t (t)}
						<option value={t}>#{t}</option>
					{/each}
				</select>
			{/if}
		</div>
		{#if machines.isSuccess && !emptyMine}
			<span class="sm muted" role="status">
				{view === 'mine'
					? 'Your machines'
					: view === 'team'
						? 'Visible machines'
						: 'Archived machines'}, {shown.length} shown
			</span>
		{/if}
	</div>

	{#if machines.isPending}
		<div class="grid" aria-busy="true">
			{#each [1, 2, 3] as i (i)}
				<div class="card" style="padding:14px;display:flex;flex-direction:column;gap:12px">
					<Skeleton h="124px" r="8px" /><Skeleton w="60%" h="16px" /><Skeleton
						w="40%"
						h="22px"
						r="9999px"
					/><Skeleton w="50%" h="30px" r="8px" />
				</div>
			{/each}
		</div>
		<span class="sr-only" role="status">Loading machines…</span>
	{:else if machines.isError}
		<ErrorNote
			error={machines.error}
			context="Couldn’t load the machines"
			onretry={() => machines.refetch()}
		/>
	{:else if emptyMine}
		<WelcomeEmpty
			name={firstName(session.me.display_name)}
			teamCount={all.length}
			onteam={() => setView('team')}
		/>
		{#if archivedMine.length}
			<p class="sm muted">
				You also have {plural(archivedMine.length, 'archived machine')} under
				<button type="button" class="link-btn" onclick={() => setView('archived')}>
					Archived
				</button>.
			</p>
		{/if}
	{:else if shown.length === 0}
		<div
			class="card"
			style="padding:28px;display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap"
		>
			{#if hasActiveFilters}
				<span style="font-size:16px">No machines match the current filters.</span>
				<button type="button" class="btn btn-sec" onclick={clearFilters}>
					Clear filters ({list.length})
				</button>
			{:else if view === 'archived'}
				<span style="font-size:16px">
					No archived machines. Archive an idle machine from its page to free node space.
				</span>
			{:else}
				<span style="font-size:16px">No machines yet.</span>
				{#if session.canWriteMachines}
					<a class="btn btn-sec" href="/machines/new">New machine</a>
				{/if}
			{/if}
		</div>
	{:else}
		<div class="grid">
			{#each shown as m (m.id)}
				<MachineCard
					{m}
					job={jobs.activeFor(m.id)}
					canAct={session.canUse(m)}
					canWatch={session.canViewConsole(m)}
					canManage={session.canManage(m)}
					ownerName={session.nameOf(m.owner_id, m.owner_login)}
					showOwner={view !== 'mine'}
					isMine={m.owner_id === session.me.id}
					fresh={m.id === freshId || batchIds.includes(m.id)}
				/>
			{/each}
		</div>
		{#if view === 'archived'}
			<p class="sm muted">
				Archived machines are stored compressed on the archive drive. They use no RAM and don’t
				count toward disk quotas.
			</p>
		{:else if view === 'mine' && all.length > mine.length}
			<p class="sm muted">
				{plural(all.length - mine.length, 'more machine')} under
				<button type="button" class="link-btn" onclick={() => setView('team')}>Team</button>.
			</p>
		{/if}
	{/if}
</div>

<style>
	.filter-bar {
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 12px;
		flex-wrap: wrap;
	}
	.filter-controls {
		gap: 8px;
		flex-wrap: wrap;
	}
	.filter-select {
		width: auto;
		min-width: 100px;
		max-width: 148px;
	}
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(268px, 100%), 1fr));
		gap: 16px;
	}
</style>
