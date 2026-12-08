<script lang="ts">
	// Image library (WP-08/09). Top: each operating system's checklist (what it needs before
	// machines can be created from it). Bottom: every file in the library, with delete.
	// Admins manage it; members see the same page read-only.
	import { page } from '$app/state';
	import type { Image } from '#lib/api/types/Image.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { capacityQuery, catalogQuery, getSession, imagesQuery, machinesQuery } from '#lib/data/queries.svelte.js';
	import { osSetup, fileSize, usedByLine, deleteBlocker } from '#lib/domain/images.js';
	import { tick } from 'svelte';
	import DeleteImageDialog from '#lib/images/DeleteImageDialog.svelte';
	import OsSetupCard from '#lib/images/OsSetupCard.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import type { StatusLook } from '#lib/domain/status.js';

	const session = getSession();
	const cat = catalogQuery();
	const imgs = imagesQuery();
	const cap = capacityQuery();
	const machines = machinesQuery(session);

	const catalog = $derived(cat.data);
	const library = $derived(imgs.data);
	const loadError = $derived(cat.error ?? imgs.error);
	const setups = $derived(catalog && library ? catalog.os.map((o) => osSetup(o, library, catalog.media)) : []);
	const automated = $derived(setups.filter((s) => !s.manual));
	const manual = $derived(setups.filter((s) => s.manual));
	// The page's one primary button: the quickest thing not done yet (a download beats a build).
	const primaryOs = $derived(
		(automated.find((s) => !s.ready && s.os.setup === 'download' && s.next) ?? automated.find((s) => !s.ready && s.next))?.os.id
	);
	const nothingReady = $derived(setups.length > 0 && !setups.some((s) => s.ready));
	const totalBytes = $derived((imgs.data ?? []).reduce((n, i) => n + (i.size_bytes ?? 0), 0));

	const catalogName = (id: string) => cat.data?.os.find((o) => o.id === id)?.name ?? cat.data?.media.find((m) => m.id === id)?.name ?? id;
	const kindLabel = (i: Image) => (i.kind === 'golden' ? 'Base image' : 'Installer or driver disc');

	function look(i: Image): StatusLook {
		if (i.state === 'ready') return { tone: 'run', shape: 'circle', label: 'Ready' };
		if (i.state === 'failed') return { tone: 'err', shape: 'triangle', label: 'Didn’t work' };
		const kind = i.job_id ? jobs.byId[i.job_id]?.kind : undefined;
		return { tone: 'busy', shape: 'ring', label: kind === 'build_golden' || (i.kind === 'golden' && cat.data?.os.find((o) => o.id === i.catalog_id)?.setup === 'build') ? 'Building' : !i.managed ? 'Checking' : 'Downloading' };
	}

	let toDelete = $state<Image | null>(null);
	let deleteOpen = $state(false);
	const users = $derived(
		toDelete?.kind === 'golden' ? (machines.data ?? []).filter((m) => m.os_variant === toDelete?.catalog_id).map((m) => m.name) : []
	);

	// Arriving from the wizard ("Build the Windows 11 base image first"): scroll to that OS.
	$effect(() => {
		const hash = page.url.hash;
		if (hash && setups.length) void tick().then(() => document.querySelector(hash)?.scrollIntoView({ block: 'start' }));
	});

	const cols = $derived(session.isAdmin ? 'grid-template-columns:minmax(240px,2fr) minmax(160px,1.2fr) 90px minmax(130px,1fr) 52px' : 'grid-template-columns:minmax(240px,2fr) minmax(160px,1.2fr) 90px minmax(130px,1fr)');
</script>

<svelte:head><title>Images · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Images</h1>
			<p class="lead">
				Every machine is a quick copy of a <b style="font-weight:600">base image</b>. An admin prepares each operating system’s base image once, here, and then the whole team can create machines from it.
			</p>
		</div>
	</div>

	{#if !session.isAdmin}
		<div class="note info" role="note"><Icon name="info" /><span>Only admins can add, build or delete images. This page shows what’s ready and what’s being prepared.</span></div>
	{:else if nothingReady}
		<div class="note info" role="note">
			<Icon name="info" />
			<span><b style="font-weight:600">Start here.</b> Nothing can be created yet. The quickest start is <b style="font-weight:600">Ubuntu Server</b>: press Download below and it’s ready in a few minutes. Windows 11 needs its installer ISO and a 15-minute build.</span>
		</div>
	{/if}

	{#if loadError}
		<ErrorNote error={loadError} context="Couldn’t load the image library" onretry={() => (cat.refetch(), imgs.refetch())} />
	{:else if !catalog || !library}
		<div class="stack" style="gap:16px" aria-busy="true"><Skeleton h="150px" r="10px" /><Skeleton h="220px" r="10px" /></div>
		<span class="sr-only" role="status">Loading the image library…</span>
	{:else}
		<div class="stack" style="gap:16px">
			{#each automated as s (s.os.id)}
				<OsSetupCard setup={s} isAdmin={session.isAdmin} hostname={cap.data?.hostname} primary={s.os.id === primaryOs} />
			{/each}
		</div>

		{#if manual.length}
			<section class="card pad stack" style="gap:10px" aria-labelledby="later-t">
				<h2 id="later-t" class="sec-title">Not automated yet</h2>
				<p class="sm muted">These show in the New machine list so people know they’re coming, but nobody can create them yet.</p>
				<ul class="plain stack" style="gap:6px">
					{#each manual as s (s.os.id)}
						<li class="sm" style="display:flex;gap:8px;flex-wrap:wrap"><span style="font-weight:600">{s.os.name}</span><span class="muted">{s.os.reason ?? 'Not automated yet.'}</span></li>
					{/each}
				</ul>
			</section>
		{/if}

		<section class="card stack" style="padding:16px 20px;gap:8px" aria-label="Disk on the host">
			{#if cap.data}
				{@const used = cap.data.disk_total_gib - cap.data.disk_free_gib}
				<div style="display:flex;justify-content:space-between;gap:8px;flex-wrap:wrap"><span style="font-weight:600">Disk on {cap.data.hostname}</span><span class="sm num">{used} of {cap.data.disk_total_gib} GB used</span></div>
				<Meter label="Disk on the host" total={cap.data.disk_total_gib} valueText="{used} of {cap.data.disk_total_gib} GB used" segments={[{ value: used, kind: 'used' }]} />
				<span class="xs muted">{cap.data.disk_free_gib} GB free for images, machines and snapshots. The files below take {totalBytes ? fileSize(totalBytes) : 'nothing yet'}{library.some((i) => !i.managed) ? ' (files added from the host stay where they are)' : ''}.</span>
			{:else}
				<span class="sm muted">Checking the host’s disk…</span>
			{/if}
		</section>

		<section class="card scroll" aria-labelledby="files-t">
			<div style="padding:16px 20px 4px"><h2 id="files-t" class="sec-title">Files in the library</h2></div>
			{#if library.length === 0}
				<p class="sm muted" style="padding:8px 20px 18px">No files yet. They appear here as they’re downloaded, added or built.</p>
			{:else}
				<div role="table" aria-labelledby="files-t" style="min-width:760px">
					<div role="row" class="trow head" style={cols}>
						<span role="columnheader">File</span><span role="columnheader">Status</span><span role="columnheader" class="r">Size</span><span role="columnheader">Used by</span>
						{#if session.isAdmin}<span role="columnheader"><span class="sr-only">Delete</span></span>{/if}
					</div>
					{#each library as i (i.id)}
						{@const j = i.job_id ? jobs.byId[i.job_id] : undefined}
						<div role="row" class="trow" style={cols}>
							<div role="cell" class="stack" style="gap:2px;min-width:0">
								<span style="font-weight:600;overflow-wrap:anywhere">{i.name}</span>
								<span class="xs muted">{kindLabel(i)} for {catalogName(i.catalog_id)}{i.managed ? '' : ', added from the host'}</span>
								{#if session.isAdmin && i.path}<span class="xs muted mono" style="overflow-wrap:anywhere">{i.path}</span>{/if}
							</div>
							<div role="cell" class="stack" style="gap:5px;min-width:0">
								<StatusBadge look={look(i)} dense />
								{#if i.state === 'pending' && j}
									<Progress size="hair" value={j.state === 'queued' ? null : j.progress} label="{i.name}: {j.message}" />
									<span class="xs muted" style="overflow-wrap:anywhere">{j.message}</span>
								{:else if i.state === 'failed' && i.error}
									<span class="xs err-text" style="overflow-wrap:anywhere">{i.error}</span>
								{:else if i.state === 'ready'}
									<span class="xs muted">{i.sha256 ? 'Checksum recorded' : ''}</span>
								{/if}
							</div>
							<div role="cell" class="r num sm">{fileSize(i.size_bytes) || '–'}</div>
							<div role="cell" class="sm">{usedByLine(i)}</div>
							{#if session.isAdmin}
								<div role="cell" class="r">
									<button
										type="button"
										class="btn btn-gh btn-icon btn-sm"
										aria-label="Delete {i.name}{deleteBlocker(i) ? ' (can’t yet)' : ''}"
										title={deleteBlocker(i) ?? 'Delete'}
										onclick={() => {
											toDelete = i;
											deleteOpen = true;
										}}><Icon name="trash" /></button
									>
								</div>
							{/if}
						</div>
					{/each}
				</div>
			{/if}
		</section>
		<p class="sm muted">A base image can’t be deleted while any machine uses it: machines are built on top of it and keep reading from it. An installer can’t be deleted while a base image built from it exists.</p>
	{/if}
</div>

{#if toDelete && session.isAdmin}<DeleteImageDialog bind:open={deleteOpen} img={toDelete} {users} />{/if}
