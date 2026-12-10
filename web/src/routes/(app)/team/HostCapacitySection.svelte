<script lang="ts">
	// Host capacity section on the Team page: RAM (with inline reserve editor),
	// CPU threads, disk meters, and storage locations.
	import { capacityQuery, getSession, machinesQuery } from '#lib/data/queries.svelte.js';
	import { updateHostMemoryReserve } from '#lib/data/team-actions.js';
	import { isActive, meterKind, pendingMibFor } from '#lib/domain/capacity.js';
	import { gb } from '#lib/domain/format.js';
	import StorageSection from '#lib/host/StorageSection.svelte';
	import RemoteNodeCard from '#lib/machines/RemoteNodeCard.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	const session = getSession();
	const cap = capacityQuery();
	const machines = machinesQuery(session);

	const c = $derived(cap.data);
	const hostMachines = $derived(
		(machines.data ?? []).filter((m) => isActive(m) && m.provider !== 'tart')
	);
	const machinesMib = $derived(hostMachines.reduce((s, m) => s + m.resources.memory_mib, 0));
	const vcpus = $derived(hostMachines.reduce((s, m) => s + m.resources.vcpus, 0));
	const diskUsed = $derived(c ? c.disk_total_gib - c.disk_free_gib : 0);
	const nodes = $derived(c?.nodes ?? []);

	// RAM held back for other services (persisted by labd, overriding its config file).
	let reserveEditing = $state(false);
	let reserveGb = $state(0);
	let reserveSaving = $state(false);
	const reserveProblem = $derived(
		!c
			? ''
			: !(reserveGb >= 0)
				? 'Enter a number of GB.'
				: reserveGb * 1024 > c.memory_total_mib
					? `The host only has ${gb(c.memory_total_mib)}.`
					: ''
	);

	async function saveReserve() {
		if (reserveProblem) return;
		reserveSaving = true;
		const r = await updateHostMemoryReserve(reserveGb, () => void saveReserve());
		reserveSaving = false;
		if (r) reserveEditing = false;
	}
</script>

<section class="card pad stack g-18" aria-labelledby="host-t">
	<div class="between">
		<div class="row">
			<h2 id="host-t" class="sec-title">
				The host{#if c}: <span class="mono semi">{c.hostname}</span>{/if}
			</h2>
			{#if c}<span class="badge s-run"><StatusShape shape="circle" />Answering</span>{/if}
		</div>
		{#if c}<span class="xs muted">
				{gb(c.memory_total_mib)} RAM, {c.cpu_threads} CPU threads, {c.disk_total_gib} GB disk
			</span>{/if}
	</div>

	{#if c}
		<div class="cap-grid">
			<div class="stack meter-col">
				<div class="between-sm">
					<span class="semi">RAM</span><span class="sm num">
						{gb(c.memory_total_mib - c.memory_available_mib).replace(' GB', '')} of {gb(
							c.memory_total_mib
						)} used
					</span>
				</div>
				<Meter
					label="RAM on the host"
					total={c.memory_total_mib}
					valueText="{gb(c.memory_reserved_mib)} held back, {gb(machinesMib)} for machines"
					segments={[
						{ value: c.memory_reserved_mib, kind: 'held' },
						{ value: machinesMib, kind: 'used' }
					]}
				/>
				<div class="xs muted row g-12">
					<span>
						<span class="key m-held hatch"></span>Held back {gb(c.memory_reserved_mib)}
					</span>
					<span><span class="key m-used"></span>Machines {gb(machinesMib)}</span>
					<span>
						{gb(Math.max(0, c.memory_available_mib - c.memory_reserved_mib))} free for machines
					</span>
				</div>
				{#if reserveEditing}
					<form
						class="row sm g-8 reserve-form"
						onsubmit={(e) => {
							e.preventDefault();
							void saveReserve();
						}}
					>
						<div class="field g-4">
							<label class="label" for="reserve">RAM held back for other services (GB)</label>
							<input
								id="reserve"
								class="input num sm reserve-input"
								type="number"
								min="0"
								step="1"
								bind:value={reserveGb}
								aria-invalid={!!reserveProblem}
								aria-describedby="reserve-help"
							/>
						</div>
						<button
							type="submit"
							class="btn btn-pri btn-sm"
							disabled={reserveSaving ||
								!!reserveProblem ||
								Math.round(reserveGb * 1024) === c.memory_reserved_mib}
						>
							{reserveSaving ? 'Saving…' : 'Save'}
						</button>
						<button
							type="button"
							class="btn btn-gh btn-sm"
							onclick={() => (reserveEditing = false)}
						>
							Cancel
						</button>
						<span id="reserve-help" class="xs reserve-help {reserveProblem ? 'err-text' : 'muted'}">
							{reserveProblem ||
								'Never given to machines. Starts that would use it are refused; running machines aren’t affected.'}
						</span>
					</form>
				{:else}
					<div class="row sm g-8">
						<span class="muted">
							{gb(c.memory_reserved_mib)} held back for other services on the host.
						</span>
						<button
							type="button"
							class="btn btn-gh btn-sm"
							onclick={() => (
								(reserveGb = Math.round(c.memory_reserved_mib / 1024)),
								(reserveEditing = true)
							)}
						>
							Change
						</button>
					</div>
				{/if}
			</div>

			<div class="stack meter-col">
				<div class="between-sm">
					<span class="semi">CPU threads</span><span class="sm num">
						{vcpus} vCPU on {c.cpu_threads} threads
					</span>
				</div>
				<Meter
					label="vCPU of running machines"
					total={Math.max(c.cpu_threads * 1.5, vcpus)}
					valueText="{vcpus} vCPU on {c.cpu_threads} threads"
					segments={[{ value: vcpus, kind: vcpus > c.cpu_threads * 1.5 ? 'warn' : 'used' }]}
				/>
				<span class="sm muted">
					Machines share threads, so this can go past {c.cpu_threads}. Above about {Math.round(
						c.cpu_threads * 1.5
					)}, everything slows down.
				</span>
			</div>

			<div class="stack meter-col">
				<div class="between-sm">
					<span class="semi">Disk</span><span class="sm num">
						{diskUsed} of {c.disk_total_gib} GB
					</span>
				</div>
				<Meter
					label="Disk on the host"
					total={c.disk_total_gib}
					valueText="{diskUsed} of {c.disk_total_gib} GB used"
					segments={[{ value: diskUsed, kind: meterKind(diskUsed, c.disk_total_gib) }]}
				/>
				<span class="sm muted">
					{c.disk_free_gib} GB free for machines, snapshots and images.
				</span>
			</div>
		</div>
		<StorageSection storage={c.storage ?? []} />
		{#if nodes.length > 0}
			<div class="stack nodes-section">
				<div>
					<h3 class="nodes-title">Remote nodes</h3>
					<p class="sm muted nodes-sub">
						Connected compute nodes (e.g. Apple Silicon Macs running macOS VMs via Tart).
					</p>
				</div>
				<ul class="nodes-list" aria-label="Remote compute nodes">
					{#each nodes as node (node.id)}
						<RemoteNodeCard
							{node}
							pending={pendingMibFor(machines.data ?? [], node.provider)}
							detailed
						/>
					{/each}
				</ul>
			</div>
		{/if}
	{:else if cap.isPending}
		<div class="cap-grid" aria-busy="true">
			{#each [1, 2, 3] as i (i)}<div class="stack skel-col">
					<Skeleton w="60%" /><Skeleton h="10px" r="9999px" /><Skeleton w="80%" h="12px" />
				</div>{/each}
		</div>
	{:else}
		<ErrorNote
			error={cap.error}
			context="Couldn’t load the host’s capacity"
			onretry={() => cap.refetch()}
		/>
	{/if}
</section>

<style>
	.cap-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
		gap: 20px 32px;
	}
	.meter-col {
		gap: 7px;
	}
	.skel-col {
		gap: 9px;
	}
	.reserve-form {
		align-items: flex-end;
	}
	.reserve-input {
		max-width: 120px;
	}
	.reserve-help {
		flex-basis: 100%;
	}
	.nodes-section {
		gap: 10px;
	}
	.nodes-title {
		font-size: 15px;
		font-weight: 600;
		font-family: var(--font-sans);
		letter-spacing: 0;
	}
	.nodes-sub {
		margin-top: 2px;
	}
	.nodes-list {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		border: 1px solid var(--border);
		border-radius: 10px;
	}
	.nodes-list :global(.node-row + .node-row) {
		border-top: 1px solid var(--border);
	}
</style>
