<script lang="ts">
	// Image library. labd has no image endpoints yet: the list is SAMPLE data under a
	// Coming soon banner, and the host disk numbers are real.
	import { capacityQuery } from '#lib/data/queries.svelte.js';
	import type { OsKind } from '#lib/domain/catalog.js';
	import ComingSoon from '#lib/ui/ComingSoon.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	const cap = capacityQuery();
	const LATER = 'Arrives in a later release';

	type State = 'done' | 'downloading' | 'available';
	const SAMPLE: { id: string; name: string; kind: OsKind; state: State; size: string; note: string; pct?: number; custom?: boolean }[] = [
		{ id: 'win11-24h2', name: 'Windows 11 24H2 Enterprise', kind: 'win', state: 'done', size: '6.2 GB', note: 'Checksum matches. Used by 3 machines.' },
		{ id: 'winsrv-2025', name: 'Windows Server 2025 Datacenter', kind: 'win', state: 'done', size: '5.8 GB', note: 'Checksum matches. Used by 1 machine.' },
		{ id: 'ubuntu-24.04-desktop', name: 'Ubuntu Desktop 24.04', kind: 'linux', state: 'done', size: '5.9 GB', note: 'Checksum matches. Used by 2 machines.' },
		{ id: 'ubuntu-24.04-server', name: 'Ubuntu Server 24.04', kind: 'linux', state: 'done', size: '2.6 GB', note: 'Checksum matches.' },
		{ id: 'fedora-45-workstation', name: 'Fedora 45 Workstation', kind: 'linux', state: 'downloading', size: '2.4 GB', note: '1.1 of 2.4 GB, about 1 min left', pct: 0.46 },
		{ id: 'chromeos-flex', name: 'ChromeOS Flex', kind: 'cros', state: 'available', size: '1.3 GB', note: 'Download it once and the whole team can use it.' },
		{ id: 'gpo-lab-2026-12', name: 'GPO lab baseline', kind: 'win', state: 'done', size: '7.1 GB', note: 'No checksum to compare. Uploaded by an admin.', custom: true }
	];
	let filter = $state<'all' | State | 'custom'>('all');
	const rows = $derived(SAMPLE.filter((r) => filter === 'all' || (filter === 'custom' ? r.custom : r.state === filter)));
	const count = (f: State | 'custom') => SAMPLE.filter((r) => (f === 'custom' ? r.custom : r.state === f)).length;
	const cols = 'grid-template-columns:minmax(260px,2fr) minmax(240px,2fr) 110px 150px';
</script>

<svelte:head><title>Images · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Images</h1>
			<p class="lead">Images are the install discs machines are built from. Download one once and everyone on the team can build machines from it.</p>
		</div>
		<Tip text={LATER}><button type="button" class="btn btn-pri btn-lg" disabled><Icon name="upload" size={18} />Add image</button></Tip>
	</div>

	<ComingSoon what="The image library" />

	<section class="card stack" style="padding:16px 20px;gap:8px" aria-label="Disk on the host">
		{#if cap.data}
			{@const used = cap.data.disk_total_gib - cap.data.disk_free_gib}
			<div style="display:flex;justify-content:space-between;gap:8px"><span style="font-weight:600">Disk on the host</span><span class="sm num">{used} of {cap.data.disk_total_gib} GB used</span></div>
			<Meter label="Disk on the host" total={cap.data.disk_total_gib} valueText="{used} of {cap.data.disk_total_gib} GB used" segments={[{ value: used, kind: 'used' }]} />
			<span class="xs muted">{cap.data.disk_free_gib} GB free for images, machines and snapshots. This bar is real; the list below is sample data.</span>
		{:else}
			<span class="sm muted">Checking the host’s disk…</span>
		{/if}
	</section>

	<div class="row" style="justify-content:space-between">
		<Segmented
			label="Show images"
			bind:value={filter}
			options={[
				{ value: 'all', label: 'All', count: SAMPLE.length },
				{ value: 'done', label: 'Downloaded', count: count('done') },
				{ value: 'available', label: 'Not downloaded', count: count('available') },
				{ value: 'custom', label: 'Custom', count: count('custom') }
			]}
		/>
		<span class="sm muted">Checksums are checked after every download.</span>
	</div>

	<section class="card scroll" aria-label="Images (sample)">
		<div role="table" aria-label="Images (sample)" style="min-width:820px">
			<div role="row" class="trow head" style={cols}>
				<span role="columnheader">Image</span><span role="columnheader">Status</span><span role="columnheader" class="r">Size</span><span role="columnheader"><span class="sr-only">Actions</span></span>
			</div>
			{#each rows as r (r.id)}
				<div role="row" class="trow" style={cols}>
					<div role="cell" class="row" style="gap:10px;flex-wrap:nowrap">
						<OsIcon kind={r.kind} size="sm" />
						<div style="min-width:0">
							<div style="font-weight:600" class="row">{r.name}{#if r.custom}<span class="chip">Custom upload</span>{/if}</div>
							<div class="mono xs muted">{r.id}</div>
						</div>
					</div>
					<div role="cell" class="stack" style="gap:5px">
						{#if r.state === 'done'}
							<span class="badge dense s-run" style="align-self:flex-start"><svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><circle cx="5" cy="5" r="4" fill="currentColor" /></svg>Ready</span>
						{:else if r.state === 'downloading'}
							<span class="badge dense s-busy" style="align-self:flex-start"><svg class="spin" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><circle cx="5" cy="5" r="3.6" fill="none" stroke="currentColor" stroke-width="1.8" stroke-dasharray="15 8" /></svg>Downloading {Math.round((r.pct ?? 0) * 100)}%</span>
							<div class="prog"><span style="width:{(r.pct ?? 0) * 100}%"></span></div>
						{:else}
							<span class="badge dense s-stop" style="align-self:flex-start"><svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true"><rect x="1.5" y="1.5" width="7" height="7" rx="1.5" fill="currentColor" /></svg>Not downloaded</span>
						{/if}
						<span class="xs muted">{r.note}</span>
					</div>
					<div role="cell" class="r num sm">{r.size}</div>
					<div role="cell" class="r">
						<Tip text={LATER}><button type="button" class="btn btn-sm {r.state === 'available' ? 'btn-sec' : 'btn-gh'}" disabled>{r.state === 'available' ? 'Download' : r.state === 'downloading' ? 'Cancel' : 'Remove'}</button></Tip>
					</div>
				</div>
			{/each}
		</div>
	</section>
</div>
