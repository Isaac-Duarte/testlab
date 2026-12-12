<script lang="ts">
	// Image library. Top: each operating system's checklist (what it needs before
	// machines can be created from it). Bottom: every file in the library, with delete.
	// Admins manage it; members see the same page read-only.
	import { page } from '$app/state';
	import { sentence } from '#lib/api/errors.js';
	import type { Image } from '#lib/api/types/Image.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import {
		capacityQuery,
		catalogQuery,
		getSession,
		imagesQuery
	} from '#lib/data/queries.svelte.js';
	import {
		osSetup,
		fileSize,
		usedByLine,
		deleteBlocker,
		wasCancelled
	} from '#lib/domain/images.js';
	import { tick } from 'svelte';
	import DeleteImageDialog from '#lib/images/DeleteImageDialog.svelte';
	import EditImageDialog from '#lib/images/EditImageDialog.svelte';
	import { meterKind } from '#lib/domain/capacity.js';
	import { dateTime } from '#lib/domain/format.js';
	import OsSetupCard from '#lib/images/OsSetupCard.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import type { StatusLook } from '#lib/domain/status.js';

	const session = getSession();
	const cat = catalogQuery();
	const imgs = imagesQuery();
	const cap = capacityQuery();

	const catalog = $derived(cat.data);
	// Base images made from machines have their own section; the table lists the rest.
	const library = $derived(imgs.data?.filter((i) => !i.custom));
	const customs = $derived(imgs.data?.filter((i) => i.custom) ?? []);
	/** Its creator or an admin may rename or delete a custom image. */
	const mayChange = (i: Image) => session.isAdmin || i.custom?.created_by === session.me.id;
	let toEdit = $state<Image | null>(null);
	let editOpen = $state(false);
	const loadError = $derived(cat.error ?? imgs.error);
	const setups = $derived(
		catalog && library ? catalog.os.map((o) => osSetup(o, library, catalog.media, catalog.os)) : []
	);
	const automated = $derived(setups.filter((s) => !s.manual));
	const manual = $derived(setups.filter((s) => s.manual));
	// The page's one primary button: the quickest thing not done yet (a download beats a build).
	const primaryOs = $derived(
		(
			automated.find((s) => !s.ready && s.os.setup === 'download' && s.next) ??
			automated.find((s) => !s.ready && s.next)
		)?.os.id
	);
	const nothingReady = $derived(setups.length > 0 && !setups.some((s) => s.ready));
	const totalBytes = $derived((imgs.data ?? []).reduce((n, i) => n + (i.size_bytes ?? 0), 0));

	const catalogName = (id: string) =>
		cat.data?.os.find((o) => o.id === id)?.name ??
		cat.data?.media.find((m) => m.id === id)?.name ??
		id;
	/** Baked software packs summary for a custom base image. */
	const bakedPacksNote = (i: Image) =>
		i.baked_packs.length > 0
			? `, includes ${i.baked_packs
					.map((p) => `${p.pack_slug}${p.version ? ` ${p.version}` : ''}`)
					.join(', ')}`
			: '';
	const kindLabel = (i: Image) => (i.kind === 'golden' ? 'Base image' : 'Installer or driver disc');

	function look(i: Image): StatusLook {
		if (i.state === 'ready') return { tone: 'run', shape: 'circle', label: 'Ready' };
		if (wasCancelled(i, i.job_id ? jobs.byId[i.job_id]?.state : undefined))
			return { tone: 'stop', shape: 'square', label: 'Cancelled' };
		if (i.state === 'failed') return { tone: 'err', shape: 'triangle', label: 'Didn’t work' };
		const kind = i.job_id ? jobs.byId[i.job_id]?.kind : undefined;
		return {
			tone: 'busy',
			shape: 'ring',
			label:
				kind === 'build_golden' ||
				(i.kind === 'golden' && cat.data?.os.find((o) => o.id === i.catalog_id)?.setup === 'build')
					? 'Building'
					: !i.managed
						? 'Checking'
						: 'Downloading'
		};
	}

	let toDelete = $state<Image | null>(null);
	let deleteOpen = $state(false);

	// Arriving from the wizard ("Build the Windows 11 base image first"): scroll to that OS.
	$effect(() => {
		const hash = page.url.hash;
		if (hash.length > 1 && setups.length) {
			let targetId = hash.slice(1);
			try {
				targetId = decodeURIComponent(targetId);
			} catch {
				// Invalid percent-encoding: fall back to raw fragment id.
			}
			void tick().then(() => document.getElementById(targetId)?.scrollIntoView({ block: 'start' }));
		}
	});

	const cols = $derived(
		session.isAdmin
			? 'grid-template-columns:minmax(240px,2fr) minmax(160px,1.2fr) 90px minmax(130px,1fr) 52px'
			: 'grid-template-columns:minmax(240px,2fr) minmax(160px,1.2fr) 90px minmax(130px,1fr)'
	);
</script>

<svelte:head><title>Images · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Images</h1>
			<p class="lead">
				Every machine is a linked copy of a <b style="font-weight:600">base image</b>. Prepare each
				OS once here; anyone can then create machines from it.
			</p>
		</div>
	</div>

	{#if !session.isAdmin}
		<div class="note info" role="note">
			<Icon name="info" /><span>
				Only admins can add, build or delete images. Base images you make from your machines (Make
				base image… on the machine’s page) are yours to rename or delete.
			</span>
		</div>
	{:else if nothingReady}
		<div class="note info" role="note">
			<Icon name="info" />
			<span>
				<b style="font-weight:600">No base images yet.</b>
				<b style="font-weight:600">Ubuntu Server</b>
				is quickest: Download, ready in a few minutes. Windows 11 needs its installer ISO and a 15-minute
				build. <LearnMore page="images" about="base images" />
			</span>
		</div>
	{/if}

	{#if loadError}
		<ErrorNote
			error={loadError}
			context="Couldn’t load the image library"
			onretry={() => (cat.refetch(), imgs.refetch())}
		/>
	{:else if !catalog || !library}
		<div class="stack" style="gap:16px" aria-busy="true">
			<Skeleton h="150px" r="10px" /><Skeleton h="220px" r="10px" />
		</div>
		<span class="sr-only" role="status">Loading the image library…</span>
	{:else}
		<div class="stack" style="gap:16px">
			{#each automated as s (s.os.id)}
				<OsSetupCard
					setup={s}
					isAdmin={session.isAdmin}
					hostname={cap.data?.hostname}
					primary={s.os.id === primaryOs}
				/>
			{/each}
		</div>

		<section class="card pad stack" style="gap:12px" aria-labelledby="custom-t">
			<div class="stack" style="gap:4px">
				<h2 id="custom-t" class="sec-title">Made from machines</h2>
				<p class="sm muted">
					Base images made from a Windows or Linux machine with Make base image… on its page. Anyone
					can create machines from them in New machine. <LearnMore
						page="fromMachine"
						about="base images from machines"
					/>
				</p>
			</div>
			{#if customs.length === 0}
				<p class="sm muted">None yet.</p>
			{:else}
				<ul class="plain stack" style="gap:0">
					{#each customs as i (i.id)}
						{@const c = i.custom!}
						{@const j = i.job_id ? jobs.byId[i.job_id] : undefined}
						<li class="custom-row">
							<div class="stack" style="gap:3px;min-width:0;flex:1">
								<div class="row" style="gap:8px">
									<span style="font-weight:600;overflow-wrap:anywhere">{i.name}</span><StatusBadge
										look={look(i)}
										dense
									/>
								</div>
								{#if c.description}<span class="sm" style="overflow-wrap:anywhere">
										{c.description}
									</span>{/if}
								<span class="xs muted" style="overflow-wrap:anywhere">
									{catalogName(i.catalog_id)}, from {c.source_machine_name}, by {session.nameOf(
										c.created_by,
										c.created_by_login
									)}, {dateTime(i.created_at)}.
									{c.disk_gib} GB disk{bakedPacksNote(i)}.
								</span>
								{#if i.state === 'pending'}
									{#if j}
										<Progress
											size="hair"
											value={j.state === 'queued' ? null : j.progress}
											label="{i.name}: {j.message}"
										/>
										<span class="xs muted" style="overflow-wrap:anywhere">{j.message}</span>
									{/if}
									{#if c.source_machine_id}
										<a
											class="btn btn-sec btn-sm self-start"
											style="margin-top:4px"
											href="/machines/{encodeURIComponent(c.source_machine_id)}/console?watch=1"
										>
											<Icon name="eye" size={14} />Watch screen
										</a>
									{/if}
								{:else if i.state === 'failed' && i.error}
									<span class="xs err-text" style="overflow-wrap:anywhere">
										{sentence(i.error)}
									</span>
								{:else if i.state === 'ready'}
									<a class="sm" href="/machines/new?base={i.id}" style="align-self:flex-start">
										New machine from it
									</a>
								{/if}
							</div>
							<div class="stack r" style="gap:2px;flex:none">
								<span class="sm num">{fileSize(i.size_bytes) || '–'}</span>
								<span class="xs muted">{usedByLine(i)}</span>
							</div>
							{#if mayChange(i)}
								<div class="row" style="gap:2px;flex:none">
									<button
										type="button"
										class="btn btn-gh btn-icon btn-sm"
										aria-label="Edit {i.name}"
										title="Rename or describe"
										disabled={i.state === 'pending'}
										onclick={() => ((toEdit = i), (editOpen = true))}
									>
										<Icon name="edit" />
									</button>
									<button
										type="button"
										class="btn btn-gh btn-icon btn-sm"
										aria-label="Delete {i.name}{deleteBlocker(i) ? ' (can’t yet)' : ''}"
										title={deleteBlocker(i) ?? 'Delete'}
										onclick={() => ((toDelete = i), (deleteOpen = true))}
									>
										<Icon name="trash" />
									</button>
								</div>
							{/if}
						</li>
					{/each}
				</ul>
			{/if}
		</section>

		{#if manual.length}
			<section class="card pad stack" style="gap:10px" aria-labelledby="later-t">
				<h2 id="later-t" class="sec-title">Not automated yet</h2>
				<p class="sm muted">Listed in New machine as coming soon; can’t be created yet.</p>
				<ul class="plain stack" style="gap:6px">
					{#each manual as s (s.os.id)}
						<li class="sm" style="display:flex;gap:8px;flex-wrap:wrap">
							<span style="font-weight:600">{s.os.name}</span><span class="muted">
								{s.os.reason ?? 'Not automated yet.'}
							</span>
						</li>
					{/each}
				</ul>
			</section>
		{/if}

		<section class="card stack" style="padding:16px 20px;gap:8px" aria-label="Disk on the host">
			{#if cap.data}
				{@const used = cap.data.disk_total_gib - cap.data.disk_free_gib}
				<div style="display:flex;justify-content:space-between;gap:8px;flex-wrap:wrap">
					<span style="font-weight:600">Disk on {cap.data.hostname}</span><span class="sm num">
						{used} of {cap.data.disk_total_gib} GB used
					</span>
				</div>
				<Meter
					label="Disk on the host"
					total={cap.data.disk_total_gib}
					valueText="{used} of {cap.data.disk_total_gib} GB used"
					segments={[{ value: used, kind: meterKind(used, cap.data.disk_total_gib) }]}
				/>
				<span class="xs muted">
					{cap.data.disk_free_gib} GB free for images, machines and snapshots. The files below take {totalBytes
						? fileSize(totalBytes)
						: 'nothing yet'}{library.some((i) => !i.managed)
						? ' (files added from the host aren’t moved)'
						: ''}.
				</span>
			{:else}
				<span class="sm muted">Checking the host’s disk…</span>
			{/if}
		</section>

		<!-- Focusable so keyboard users can scroll the table sideways on narrow screens (axe: scrollable-region-focusable). -->
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<section class="card scroll" aria-labelledby="files-t" tabindex="0">
			<div style="padding:16px 20px 4px">
				<h2 id="files-t" class="sec-title">Files in the library</h2>
			</div>
			{#if library.length === 0}
				<p class="sm muted" style="padding:8px 20px 18px">No files yet.</p>
			{:else}
				<div role="table" aria-labelledby="files-t" style="min-width:760px">
					<div role="row" class="trow head" style={cols}>
						<span role="columnheader">File</span><span role="columnheader">Status</span><span
							role="columnheader"
							class="r"
						>
							Size
						</span><span role="columnheader">Used by</span>
						{#if session.isAdmin}<span role="columnheader">
								<span class="sr-only">Delete</span>
							</span>{/if}
					</div>
					{#each library as i (i.id)}
						{@const j = i.job_id ? jobs.byId[i.job_id] : undefined}
						<div role="row" class="trow" style={cols}>
							<div role="cell" class="stack" style="gap:2px;min-width:0">
								<span style="font-weight:600;overflow-wrap:anywhere">{i.name}</span>
								<span class="xs muted">
									{kindLabel(i)} for {catalogName(i.catalog_id)}{i.managed
										? ''
										: ', added from the host'}
								</span>
								{#if session.isAdmin && i.path}<span
										class="xs muted mono"
										style="overflow-wrap:anywhere"
									>
										{i.path}
									</span>{/if}
							</div>
							<div role="cell" class="stack" style="gap:5px;min-width:0">
								<StatusBadge look={look(i)} dense />
								{#if i.state === 'pending' && j}
									<Progress
										size="hair"
										value={j.state === 'queued' ? null : j.progress}
										label="{i.name}: {j.message}"
									/>
									<span class="xs muted" style="overflow-wrap:anywhere">{j.message}</span>
								{:else if i.state === 'failed' && i.error}
									<span class="xs err-text" style="overflow-wrap:anywhere">
										{sentence(i.error)}
									</span>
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
										}}
									>
										<Icon name="trash" />
									</button>
								</div>
							{/if}
						</div>
					{/each}
				</div>
			{/if}
		</section>
		<p class="sm muted">
			A base image can’t be deleted while machines use it. An installer can’t be deleted while a
			base image built from it exists.
		</p>
	{/if}
</div>

{#if toDelete && mayChange(toDelete)}<DeleteImageDialog
		bind:open={deleteOpen}
		img={toDelete}
	/>{/if}
{#if toEdit && mayChange(toEdit)}<EditImageDialog bind:open={editOpen} img={toEdit} />{/if}

<style>
	.custom-row {
		display: flex;
		gap: 16px;
		align-items: flex-start;
		padding: 12px 0;
		border-top: 1px solid var(--border);
	}
	.custom-row:first-child {
		border-top: 0;
		padding-top: 0;
	}
	.r {
		text-align: right;
		align-items: flex-end;
	}
	@media (max-width: 640px) {
		.custom-row {
			flex-wrap: wrap;
		}
	}
</style>
