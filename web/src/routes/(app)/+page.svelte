<script lang="ts">
	// Machines (home): mine or the team's, search, a card per machine, host capacity.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { getSession, machinesQuery } from '#lib/data/queries.svelte.js';
	import { osLabel } from '#lib/domain/catalog.js';
	import { firstName, plural } from '#lib/domain/format.js';
	import CapacityStrip from '#lib/machines/CapacityStrip.svelte';
	import MachineCard from '#lib/machines/MachineCard.svelte';
	import WelcomeEmpty from '#lib/machines/WelcomeEmpty.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const session = getSession();
	const machines = machinesQuery(session);

	const all = $derived(machines.data ?? []);
	const mine = $derived(session.mine(machines.data));

	// The view lives in the URL so Back and shared links keep it.
	let view = $state<'mine' | 'team'>(page.url.searchParams.get('view') === 'team' ? 'team' : 'mine');
	let q = $state('');
	$effect(() => {
		const want = view === 'team' ? 'team' : null;
		if (page.url.searchParams.get('view') === want) return;
		const u = new URL(page.url.href);
		if (want) u.searchParams.set('view', want);
		else u.searchParams.delete('view');
		void goto(u, { replace: true, reset: false });
	});

	const list = $derived(view === 'mine' ? mine : all);
	const shown = $derived.by(() => {
		const needle = q.trim().toLowerCase();
		const sorted = [...list].sort((a, b) => b.created_at.localeCompare(a.created_at));
		if (!needle) return sorted;
		return sorted.filter((m) =>
			[m.name, osLabel(m), session.nameOf(m.owner_id, m.owner_login), m.owner_login].some((s) => s.toLowerCase().includes(needle))
		);
	});
	const emptyMine = $derived(machines.isSuccess && view === 'mine' && mine.length === 0 && !q.trim());
	const freshId = $derived(page.url.searchParams.get('new'));
</script>

<svelte:head><title>Machines · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Machines</h1>
			<p class="lead">Test computers on the team’s shared host that open right here in your browser. Break them on purpose: a snapshot puts them back in one click.</p>
		</div>
		{#if !emptyMine}
			<a class="btn btn-pri btn-lg" href="/machines/new"><Icon name="plus" size={18} stroke={2.2} />New machine</a>
		{/if}
	</div>

	<CapacityStrip machines={machines.data} admin={session.isAdmin} />

	<div style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap">
		<div class="row" style="gap:12px">
			<Segmented
				label="Whose machines"
				bind:value={view}
				options={[
					{ value: 'mine', label: 'Mine', count: mine.length },
					{ value: 'team', label: 'Team', count: all.length }
				]}
			/>
			<SearchBox bind:value={q} label="Search machines" placeholder="Name, system or owner" width="280px" />
		</div>
		{#if machines.isSuccess && !emptyMine}
			<span class="sm muted" role="status">{view === 'mine' ? 'Your machines' : session.isAdmin ? 'Everyone’s machines' : 'Yours and the ones teammates shared'}, {shown.length} shown</span>
		{/if}
	</div>

	{#if machines.isPending}
		<div class="grid" aria-busy="true">
			{#each [1, 2, 3] as i (i)}
				<div class="card" style="padding:14px;display:flex;flex-direction:column;gap:12px">
					<Skeleton h="124px" r="8px" /><Skeleton w="60%" h="16px" /><Skeleton w="40%" h="22px" r="9999px" /><Skeleton w="50%" h="30px" r="8px" />
				</div>
			{/each}
		</div>
		<span class="sr-only" role="status">Loading machines…</span>
	{:else if machines.isError}
		<ErrorNote error={machines.error} context="Couldn’t load the machines" onretry={() => machines.refetch()} />
	{:else if emptyMine}
		<WelcomeEmpty name={firstName(session.me.display_name)} teamCount={all.length} onteam={() => (view = 'team')} />
	{:else if shown.length === 0}
		<div class="card" style="padding:28px;display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap">
			{#if q.trim()}
				<span style="font-size:16px">No machines match “{q.trim()}”.</span>
				<button type="button" class="btn btn-sec" onclick={() => (q = '')}>Clear the search to see all {list.length}</button>
			{:else}
				<span style="font-size:16px">Nobody on the team has a machine yet.</span>
				<a class="btn btn-pri" href="/machines/new">Create the first one</a>
			{/if}
		</div>
	{:else}
		<div class="grid">
			{#each shown as m (m.id)}
				<MachineCard
					{m}
					job={jobs.activeFor(m.id)}
					canAct={session.canAct(m)}
					ownerName={session.nameOf(m.owner_id, m.owner_login)}
					showOwner={view === 'team'}
					isMine={m.owner_id === session.me.id}
					fresh={m.id === freshId}
				/>
			{/each}
		</div>
		{#if view === 'mine' && all.length > mine.length}
			<p class="sm muted">
				{plural(all.length - mine.length, 'more machine')} under <button type="button" class="link-btn" onclick={() => (view = 'team')}>Team</button>.
			</p>
		{/if}
	{/if}
</div>

<style>
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(268px, 1fr));
		gap: 16px;
	}
</style>
