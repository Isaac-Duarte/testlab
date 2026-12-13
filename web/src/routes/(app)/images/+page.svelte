<script lang="ts">
	// Image library tabbed workspace:
	// - OS setup: per-OS checklists (download/upload/build) with gliding OS family filter
	// - Custom ISOs: admin-uploaded or host-registered bootable ISOs
	// - Made from machines: custom base images captured from VMs
	// - Library files: host disk usage meter + catalog file inventory table
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { Tabs } from 'bits-ui';
	import { tick } from 'svelte';
	import { sentence } from '#lib/api/errors.js';
	import type { Image } from '#lib/api/types/Image.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import {
		isoUploads,
		uploadPhaseLabel,
		uploadProgressRatio
	} from '#lib/data/iso-uploads.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import {
		capacityQuery,
		catalogQuery,
		getSession,
		imagesQuery
	} from '#lib/data/queries.svelte.js';
	import { meterKind } from '#lib/domain/capacity.js';
	import { kindOf } from '#lib/domain/catalog.js';
	import { dateTime } from '#lib/domain/format.js';
	import {
		deleteBlocker,
		fileSize,
		osFamilyLabel,
		osSetup,
		usedByLine,
		wasCancelled
	} from '#lib/domain/images.js';
	import type { StatusLook } from '#lib/domain/status.js';
	import CustomIsoComposer from '#lib/images/CustomIsoComposer.svelte';
	import DeleteImageDialog from '#lib/images/DeleteImageDialog.svelte';
	import EditImageDialog from '#lib/images/EditImageDialog.svelte';
	import OsSetupCard from '#lib/images/OsSetupCard.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	const session = getSession();
	const cat = catalogQuery();
	const imgs = imagesQuery();
	const cap = capacityQuery();

	type ImagesTab = 'setup' | 'isos' | 'custom' | 'files';
	const TABS: readonly ImagesTab[] = ['setup', 'isos', 'custom', 'files'];

	const activeTab = $derived.by<ImagesTab>(() => {
		if (page.url.hash.startsWith('#setup-')) return 'setup';
		const raw = page.url.searchParams.get('tab') as ImagesTab | null;
		return raw && TABS.includes(raw) ? raw : 'setup';
	});

	let isoComposerOpen = $state(false);

	function switchTab(next: string) {
		const t = next as ImagesTab;
		if (t === activeTab) return;
		if (t !== 'isos') isoComposerOpen = false;
		const target = t === 'setup' ? '/images' : `/images?tab=${t}`;
		void goto(target, { replace: true, reset: false });
	}

	const catalog = $derived(cat.data);
	// Partition inventory across tabs without duplication:
	// - Custom base images (`i.custom`) -> Made from machines
	// - Custom ISOs (`i.custom_iso`) -> Custom ISOs
	// - Catalog files -> Library files
	const library = $derived(imgs.data?.filter((i) => !i.custom && !i.custom_iso));
	const customIsos = $derived(imgs.data?.filter((i) => !!i.custom_iso) ?? []);
	const customs = $derived(imgs.data?.filter((i) => !!i.custom) ?? []);
	const customUploads = $derived(isoUploads.customEntries);
	const isObjectStore = $derived(cap.data?.storage_backend === 'object_store');
	const canManageImages = $derived(session.canManageInfra);
	/** Its creator (if not a viewer) or an admin/operator may rename or delete a custom image or custom ISO. */
	const mayChange = (i: Image) =>
		canManageImages ||
		(!session.isViewer &&
			(i.custom?.created_by === session.me.id || i.custom_iso?.created_by === session.me.id));
	let toEdit = $state<Image | null>(null);
	let editOpen = $state(false);
	const loadError = $derived(cat.error ?? imgs.error);
	const setups = $derived(
		catalog && library ? catalog.os.map((o) => osSetup(o, library, catalog.media, catalog.os)) : []
	);
	const automated = $derived(setups.filter((s) => !s.manual));
	const manual = $derived(setups.filter((s) => s.manual));

	type OsFilter = 'all' | OsFamily;
	let osFilter = $state<OsFilter>('all');
	const availableFamilies = $derived.by(() => {
		const seen: OsFamily[] = [];
		for (const s of automated) {
			if (!seen.includes(s.os.os)) seen.push(s.os.os);
		}
		return seen;
	});
	const filterOptions = $derived.by(() => {
		const opts: { value: OsFilter; label: string }[] = [{ value: 'all', label: 'All' }];
		if (availableFamilies.includes('windows')) opts.push({ value: 'windows', label: 'Windows' });
		if (availableFamilies.includes('linux')) opts.push({ value: 'linux', label: 'Linux' });
		if (availableFamilies.includes('mac_os')) opts.push({ value: 'mac_os', label: 'macOS' });
		return opts;
	});
	const filteredAutomated = $derived(
		osFilter === 'all' ? automated : automated.filter((s) => s.os.os === osFilter)
	);

	// The page's one primary button: the quickest thing not done yet (a download beats a build).
	const primaryOs = $derived(
		(
			filteredAutomated.find((s) => !s.ready && s.os.setup === 'download' && s.next) ??
			filteredAutomated.find((s) => !s.ready && s.next)
		)?.os.id
	);
	const nothingReady = $derived(setups.length > 0 && !setups.some((s) => s.ready));
	const totalBytes = $derived((imgs.data ?? []).reduce((n, i) => n + (i.size_bytes ?? 0), 0));

	const catalogName = (id: string, fallbackOs?: OsFamily) => {
		const match =
			cat.data?.os.find((o) => o.id === id)?.name ?? cat.data?.media.find((m) => m.id === id)?.name;
		if (match) return match;
		if ((id === 'custom' || id === 'custom-iso') && fallbackOs) {
			return `${osFamilyLabel(fallbackOs)} (custom ISO)`;
		}
		return id;
	};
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
			osFilter = 'all';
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
		canManageImages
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
				Prepare catalog operating systems, upload custom ISOs, or manage base images saved from
				machines.
			</p>
		</div>
	</div>

	{#if !canManageImages}
		<div class="note info" role="note">
			<Icon name="info" /><span>
				{#if session.isViewer}
					Your Viewer account has read-only access to the image library.
				{:else}
					Only admins and operators can add, build, or delete catalog images. Base images you make
					from your machines (Make base image… on the machine’s page) are yours to rename or delete.
				{/if}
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
		<div class="img-tabs">
			<Tabs.Root value={activeTab} onValueChange={switchTab}>
				<Tabs.List class="tabs" aria-label="Image library sections">
					<Tabs.Trigger class="tab" value="setup">
						OS setup <span class="count">{automated.length}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="isos">
						Custom ISOs <span class="count">{customIsos.length}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="custom">
						Made from machines <span class="count">{customs.length}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="files">
						Library files <span class="count">{library.length}</span>
					</Tabs.Trigger>
				</Tabs.List>

				<!-- TAB 1: OS SETUP -->
				<Tabs.Content value="setup" class="tab-panel stack g-16">
					{#if filterOptions.length > 2}
						<div class="between">
							<span class="xs muted">
								{automated.filter((s) => s.ready).length} of {automated.length} ready
							</span>
							<Segmented
								bind:value={osFilter}
								label="Filter by operating system"
								options={filterOptions}
							/>
						</div>
					{/if}

					<div class="stack g-16">
						{#each filteredAutomated as s, idx (s.os.id)}
							<OsSetupCard
								setup={s}
								isAdmin={canManageImages}
								canCreateMachine={session.canWriteMachines}
								{isObjectStore}
								hostname={cap.data?.hostname}
								primary={s.os.id === primaryOs}
								index={idx}
							/>
						{/each}
					</div>

					{#if manual.length && osFilter === 'all'}
						<section
							class="card pad stack g-10 reveal-rise"
							style="--i:4"
							aria-labelledby="later-t"
						>
							<h2 id="later-t" class="sec-title">Not automated yet</h2>
							<p class="sm muted">Listed in New machine as coming soon; can’t be created yet.</p>
							<ul class="plain stack g-6">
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
				</Tabs.Content>

				<!-- TAB 2: CUSTOM ISOS -->
				<Tabs.Content value="isos" class="tab-panel stack g-16">
					{#if canManageImages && isoComposerOpen}
						<CustomIsoComposer
							hostname={cap.data?.hostname}
							{isObjectStore}
							onclose={() => (isoComposerOpen = false)}
						/>
					{/if}

					<section class="card pad stack g-12" aria-labelledby="isos-t">
						<div class="between">
							<div class="stack g-4 min-0">
								<h2 id="isos-t" class="sec-title">Custom ISOs</h2>
								<p class="sm muted">
									Upload any bootable Linux or Windows ISO to install interactively in the console.
								</p>
							</div>
							{#if canManageImages && !isoComposerOpen}
								<button
									type="button"
									class="btn btn-pri btn-sm"
									onclick={() => (isoComposerOpen = true)}
								>
									<Icon name="upload" size={14} />Add custom ISO
								</button>
							{/if}
						</div>

						{#if customUploads.length > 0}
							<ul class="plain stack" style="gap:0" aria-label="In-progress custom ISO uploads">
								{#each customUploads as u (u.key)}
									<li class="custom-row tray-in">
										<div class="iso-lead">
											<OsIcon kind={kindOf(u.os ?? 'linux')} size="sm" />
											<div class="stack g-6 min-0 grow">
												<div class="row g-8">
													<span class="semi wrap-any">{u.name}</span>
													<StatusBadge
														look={u.status === 'uploading'
															? { tone: 'busy', shape: 'ring', label: 'Uploading' }
															: { tone: 'err', shape: 'triangle', label: 'Didn’t work' }}
														dense
													/>
												</div>
												{#if u.status === 'uploading'}
													<div class="between-sm xs muted">
														<span class="wrap-any">
															<code class="mono">{u.fileName}</code> · {uploadPhaseLabel(
																u.progress
															)}
														</span>
														<span class="num nowrap">
															{fileSize(u.progress?.loaded ?? 0)} / {fileSize(
																u.progress?.total ?? u.sizeBytes
															)}
														</span>
													</div>
													<Progress
														size="hair"
														value={uploadProgressRatio(u.progress)}
														label="Uploading {u.name}"
													/>
													<div class="row g-8">
														<button
															type="button"
															class="btn btn-red btn-sm"
															onclick={() => isoUploads.cancel(u.key)}
														>
															Cancel upload
														</button>
													</div>
												{:else}
													<span class="xs err-text wrap-any">
														{u.error instanceof Error
															? sentence(u.error.message)
															: 'Upload failed.'}
													</span>
													<div class="row g-8">
														<button
															type="button"
															class="btn btn-gh btn-sm"
															onclick={() => isoUploads.clearError(u.key)}
														>
															Dismiss
														</button>
													</div>
												{/if}
											</div>
										</div>
									</li>
								{/each}
							</ul>
						{/if}

						{#if customIsos.length === 0 && customUploads.length === 0}
							<p class="sm muted">
								No custom ISOs yet. Upload an ISO to boot a machine from your own installer.
							</p>
						{:else if customIsos.length > 0}
							<ul class="plain stack" style="gap:0">
								{#each customIsos as i, idx (i.id)}
									{@const ci = i.custom_iso!}
									{@const j = i.job_id ? jobs.byId[i.job_id] : undefined}
									<li class="custom-row reveal-rise" style="--i:{idx}">
										<div class="iso-lead">
											<OsIcon kind={kindOf(ci.os)} size="sm" />
											<div class="stack min-0 grow" style="gap:3px">
												<div class="row g-8">
													<span class="semi wrap-any">{i.name}</span>
													<StatusBadge look={look(i)} dense />
												</div>
												{#if ci.description}
													<span class="sm wrap-any">{ci.description}</span>
												{/if}
												<span class="xs muted wrap-any">
													{osFamilyLabel(ci.os)} · Added by {session.nameOf(
														ci.created_by,
														ci.created_by_login
													)}, {dateTime(i.created_at)}{i.managed
														? ''
														: ' · Registered on controller'}.
												</span>
												{#if i.required_node_labels.length > 0}
													<div class="row g-6" style="flex-wrap:wrap;margin-top:2px">
														{#each i.required_node_labels as lbl (lbl)}
															<span class="chip mono xs">{lbl}</span>
														{/each}
													</div>
												{/if}
												{#if canManageImages && !i.managed && i.path}
													<span class="xs muted mono wrap-any">{i.path}</span>
												{/if}
												{#if i.state === 'pending' && j}
													<Progress
														size="hair"
														value={j.state === 'queued' ? null : j.progress}
														label="{i.name}: {j.message}"
													/>
													<span class="xs muted wrap-any">{j.message}</span>
												{:else if i.state === 'failed' && i.error}
													<span class="xs err-text wrap-any">{sentence(i.error)}</span>
												{:else if i.state === 'ready' && session.canWriteMachines}
													<a
														class="btn btn-sec btn-sm self-start"
														style="margin-top:4px"
														href="/machines/new?iso={encodeURIComponent(i.id)}"
													>
														New machine from ISO
													</a>
												{/if}
											</div>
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
													title="Rename, describe or change OS"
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
				</Tabs.Content>

				<!-- TAB 3: MADE FROM MACHINES -->
				<Tabs.Content value="custom" class="tab-panel stack g-16">
					<section class="card pad stack g-12" aria-labelledby="custom-t">
						<div class="stack g-4">
							<h2 id="custom-t" class="sec-title">Made from machines</h2>
							<p class="sm muted">
								Base images made from a Windows or Linux machine with Make base image… on its page.
								Anyone can create machines from them in New machine. <LearnMore
									page="fromMachine"
									about="base images from machines"
								/>
							</p>
						</div>
						{#if customs.length === 0}
							<p class="sm muted">None yet.</p>
						{:else}
							<ul class="plain stack" style="gap:0">
								{#each customs as i, idx (i.id)}
									{@const c = i.custom!}
									{@const j = i.job_id ? jobs.byId[i.job_id] : undefined}
									<li class="custom-row reveal-rise" style="--i:{idx}">
										<div class="stack" style="gap:3px;min-width:0;flex:1">
											<div class="row g-8">
												<span style="font-weight:600;overflow-wrap:anywhere">
													{i.name}
												</span><StatusBadge look={look(i)} dense />
											</div>
											{#if c.description}<span class="sm" style="overflow-wrap:anywhere">
													{c.description}
												</span>{/if}
											<span class="xs muted" style="overflow-wrap:anywhere">
												{catalogName(i.catalog_id, c.os)}, from {c.source_machine_name}, by {session.nameOf(
													c.created_by,
													c.created_by_login
												)}, {dateTime(i.created_at)}.
												{c.disk_gib} GB disk{c.boot_mode === 'raw'
													? ', raw disk copy'
													: ''}{bakedPacksNote(i)}.
											</span>
											{#if i.required_node_labels.length > 0}
												<div class="row g-6" style="flex-wrap:wrap;margin-top:2px">
													{#each i.required_node_labels as lbl (lbl)}
														<span class="chip mono xs">{lbl}</span>
													{/each}
												</div>
											{/if}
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
														href="/machines/{encodeURIComponent(
															c.source_machine_id
														)}/console?watch=1"
													>
														<Icon name="eye" size={14} />Watch screen
													</a>
												{/if}
											{:else if i.state === 'failed' && i.error}
												<span class="xs err-text" style="overflow-wrap:anywhere">
													{sentence(i.error)}
												</span>
											{:else if i.state === 'ready' && session.canWriteMachines}
												<a
													class="sm"
													href="/machines/new?base={i.id}"
													style="align-self:flex-start"
												>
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
				</Tabs.Content>

				<!-- TAB 4: LIBRARY FILES & STORAGE -->
				<Tabs.Content value="files" class="tab-panel stack g-16">
					<section
						class="card stack reveal-rise"
						style="--i:0;padding:16px 20px;gap:8px"
						aria-label={isObjectStore ? 'Shared object storage' : 'Controller local storage'}
					>
						{#if !cap.data}
							<span class="sm muted">Checking image storage…</span>
						{:else if isObjectStore}
							<div style="display:flex;justify-content:space-between;gap:8px;flex-wrap:wrap">
								<span style="font-weight:600">Shared object storage</span>
								<span class="sm num">
									{totalBytes ? fileSize(totalBytes) : '0 B'} across {(imgs.data ?? []).length}
									{(imgs.data ?? []).length === 1 ? 'file' : 'files'}
								</span>
							</div>
							<span class="xs muted">
								Base images, custom ISOs, and archives are stored in shared object storage and
								cached locally by each compute node on demand.
							</span>
						{:else}
							{@const used = cap.data.disk_total_gib - cap.data.disk_free_gib}
							<div style="display:flex;justify-content:space-between;gap:8px;flex-wrap:wrap">
								<span style="font-weight:600">
									Controller local storage ({cap.data.hostname})
								</span><span class="sm num">
									{used} of {cap.data.disk_total_gib} GB used
								</span>
							</div>
							<Meter
								label="Controller local storage"
								total={cap.data.disk_total_gib}
								valueText="{used} of {cap.data.disk_total_gib} GB used"
								segments={[{ value: used, kind: meterKind(used, cap.data.disk_total_gib) }]}
							/>
							<span class="xs muted">
								{cap.data.disk_free_gib} GB free on the controller filesystem. The library files below
								take {totalBytes ? fileSize(totalBytes) : 'nothing yet'}{library.some(
									(i) => !i.managed
								)
									? ' (files registered by local path aren’t moved)'
									: ''}.
							</span>
						{/if}
					</section>

					<!-- Focusable so keyboard users can scroll the table sideways on narrow screens (axe: scrollable-region-focusable). -->
					<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
					<section
						class="card scroll reveal-rise"
						style="--i:1"
						aria-labelledby="files-t"
						tabindex="0"
					>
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
									{#if canManageImages}<span role="columnheader">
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
													: ', registered on controller'}
											</span>
											{#if i.required_node_labels.length > 0}
												<div class="row g-6" style="flex-wrap:wrap;margin-top:2px">
													{#each i.required_node_labels as lbl (lbl)}
														<span class="chip mono xs">{lbl}</span>
													{/each}
												</div>
											{/if}
											{#if canManageImages && i.path}<span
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
										{#if canManageImages}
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
						A base image can’t be deleted while machines use it. An installer can’t be deleted while
						a base image built from it exists.
					</p>
				</Tabs.Content>
			</Tabs.Root>
		</div>
	{/if}
</div>

{#if toDelete && mayChange(toDelete)}<DeleteImageDialog
		bind:open={deleteOpen}
		img={toDelete}
	/>{/if}
{#if toEdit && mayChange(toEdit)}<EditImageDialog bind:open={editOpen} img={toEdit} />{/if}

<style>
	.img-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
	.custom-row {
		display: flex;
		gap: 16px;
		align-items: flex-start;
		padding: 12px 0;
		border-top: 1px solid var(--border);
	}
	.iso-lead {
		display: flex;
		gap: 12px;
		align-items: flex-start;
		flex: 1 1 240px;
		min-width: 0;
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
		.custom-row .r {
			text-align: left;
			align-items: flex-start;
		}
	}
</style>
