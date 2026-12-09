<script lang="ts">
	// Admins: the host's capacity and storage, people and their quotas (edited inline), and the
	// audit log.
	import { createQuery } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
	import type { Role } from '#lib/api/types/Role.js';
	import type { User } from '#lib/api/types/User.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import {
		capacityQuery,
		getSession,
		machinesQuery,
		teamSettingsQuery,
		usersQuery
	} from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { describeAudit, type AuditGroup } from '#lib/domain/audit.js';
	import { isActive, quotaUse } from '#lib/domain/capacity.js';
	import { auditTime, gb, initials, retentionText, utcTitle } from '#lib/domain/format.js';
	import LifecycleSettings from '#lib/host/LifecycleSettings.svelte';
	import TeamDefaults from '#lib/host/TeamDefaults.svelte';
	import StorageSection from '#lib/host/StorageSection.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const session = getSession();
	const users = usersQuery();
	const cap = capacityQuery();
	const machines = machinesQuery(session);
	const audit = createQuery(() => ({
		queryKey: keys.audit(),
		queryFn: () => api.audit({ limit: 500 }),
		enabled: session.isAdmin
	}));
	const team = teamSettingsQuery();

	// ---- Host ----
	const c = $derived(cap.data);
	const machinesMib = $derived(
		(machines.data ?? []).filter((m) => isActive(m)).reduce((s, m) => s + m.resources.memory_mib, 0)
	);
	const vcpus = $derived(
		(machines.data ?? []).filter((m) => isActive(m)).reduce((s, m) => s + m.resources.vcpus, 0)
	);
	const diskUsed = $derived(c ? c.disk_total_gib - c.disk_free_gib : 0);

	// The RAM held back for other services (PATCH /api/host; kept by labd, beats its config).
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
		const r = await attempt(
			() => api.updateHost({ memory_reserve_mib: Math.round(reserveGb * 1024) }),
			'Couldn’t change the RAM held back',
			() => void saveReserve()
		);
		reserveSaving = false;
		if (r) {
			reserveEditing = false;
			toasts.success(
				`${gb(r.memory_reserved_mib)} of RAM is now held back`,
				'Running machines aren’t affected.'
			);
			void refresh(keys.capacity);
			void refresh(['audit']);
		}
	}

	// ---- People ----
	interface Draft {
		role: Role;
		vcpus: number;
		ramGb: number;
		diskGb: number;
		running: number;
	}
	let editing = $state<string | null>(null);
	let draft = $state<Draft>({ role: 'member', vcpus: 0, ramGb: 0, diskGb: 0, running: 0 });
	let saving = $state(false);
	function edit(u: User) {
		editing = u.id;
		draft = {
			role: u.role,
			vcpus: u.quota.max_vcpus,
			ramGb: u.quota.max_memory_mib / 1024,
			diskGb: u.quota.max_disk_gib,
			running: u.quota.max_running
		};
	}
	async function save(u: User) {
		saving = true;
		const r = await attempt(
			() =>
				api.updateUser(u.id, {
					role: u.id === session.me.id ? undefined : draft.role,
					quota: {
						max_vcpus: Math.round(draft.vcpus),
						max_memory_mib: Math.round(draft.ramGb * 1024),
						max_disk_gib: Math.round(draft.diskGb),
						max_running: Math.round(draft.running)
					}
				}),
			`Couldn’t save ${u.display_name}’s role and quota`,
			() => void save(u)
		);
		saving = false;
		if (r) {
			editing = null;
			toasts.success(`Saved ${u.display_name}’s role and quota`);
			void refresh(keys.users);
			void refresh(['audit']);
		}
	}
	const usage = (u: User) => quotaUse((machines.data ?? []).filter((m) => m.owner_id === u.id));
	const isNew = (u: User) => Date.now() - Date.parse(u.created_at) < 7 * 86_400_000;
	const cols = 'grid-template-columns:minmax(220px,2fr) 130px repeat(4,minmax(84px,1fr)) 150px';
	// The columns' minimum widths plus gaps (6 × 12) and padding (2 × 16): narrower and the
	// last column (Edit) sticks out of its row.
	const peopleMinWidth = 220 + 130 + 4 * 84 + 150 + 6 * 12 + 2 * 16;

	// ---- Audit ----
	let filter = $state<'all' | AuditGroup>('all');
	// Every machine entry carries the machine's name in its detail, deleted machines too.
	const rows = $derived(
		(audit.data ?? [])
			.map((a) => ({ a, line: describeAudit(a) }))
			.filter((r) => filter === 'all' || r.line.group === filter)
	);
	const acols =
		'grid-template-columns:130px 120px minmax(190px,1.3fr) minmax(140px,1fr) minmax(220px,2fr)';
	const who = (a: AuditEntry) => (a.user_id ? session.nameOf(a.user_id, a.user_login) : 'Testlab');

	function exportCsv() {
		const q = (s: string) => `"${s.replace(/"/g, '""')}"`;
		const lines = [['When (UTC)', 'Who', 'What', 'On', 'Details'].map(q).join(',')].concat(
			rows.map(({ a, line }) => [a.at, who(a), line.what, line.on, line.details].map(q).join(','))
		);
		const url = URL.createObjectURL(new Blob([lines.join('\n')], { type: 'text/csv' }));
		const link = Object.assign(document.createElement('a'), {
			href: url,
			download: `testlab-audit-${new Date().toISOString().slice(0, 10)}.csv`
		});
		link.click();
		URL.revokeObjectURL(url);
	}
</script>

<svelte:head><title>Team and capacity · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Team and capacity</h1>
			<p class="lead">
				Host capacity, quotas and the audit log. People appear here after their first visit.
			</p>
		</div>
	</div>

	{#if !session.isAdmin}
		<div class="note info">
			<span>Admins only. Ask an admin for more quota or a different role.</span>
		</div>
	{:else}
		<section class="card pad stack" aria-labelledby="host-t" style="gap:18px">
			<div
				style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap"
			>
				<div class="row">
					<h2 id="host-t" class="sec-title">
						The host{#if c}: <span class="mono" style="font-weight:600">{c.hostname}</span>{/if}
					</h2>
					{#if c}<span class="badge s-run">
							<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
								<circle cx="5" cy="5" r="4" fill="currentColor" />
							</svg>Answering
						</span>{/if}
				</div>
				{#if c}<span class="xs muted">
						{gb(c.memory_total_mib)} RAM, {c.cpu_threads} CPU threads, {c.disk_total_gib} GB disk{c.gpu
							? `, ${c.gpu.name.replace(/^NVIDIA\s+/, '')}`
							: ''}
					</span>{/if}
			</div>
			{#if c}
				<div
					style="display:grid;grid-template-columns:repeat(auto-fit,minmax(240px,1fr));gap:20px 32px"
				>
					<div class="stack" style="gap:7px">
						<div style="display:flex;justify-content:space-between;gap:8px">
							<span style="font-weight:600">RAM</span><span class="sm num">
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
						<div class="xs muted row" style="gap:12px">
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
								class="row sm"
								style="gap:8px;align-items:flex-end"
								onsubmit={(e) => {
									e.preventDefault();
									void saveReserve();
								}}
							>
								<div class="field" style="gap:4px">
									<label class="label" for="reserve">RAM held back for other services (GB)</label>
									<input
										id="reserve"
										class="input num sm"
										type="number"
										min="0"
										step="1"
										style="max-width:120px"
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
								<span
									id="reserve-help"
									class="xs {reserveProblem ? 'err-text' : 'muted'}"
									style="flex-basis:100%"
								>
									{reserveProblem ||
										'Never given to machines. Starts that would use it are refused; running machines aren’t affected.'}
								</span>
							</form>
						{:else}
							<div class="row sm" style="gap:8px">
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
					{#if c.gpu}
						{@const g = c.gpu}
						<div class="stack" style="gap:7px">
							<div style="display:flex;justify-content:space-between;gap:8px">
								<span style="font-weight:600">Graphics card memory</span><span class="sm num">
									{gb(g.memory_used_mib).replace(' GB', '')} of {gb(g.memory_total_mib)}
								</span>
							</div>
							<Meter
								label="Graphics card memory"
								total={g.memory_total_mib}
								valueText="{gb(g.memory_used_mib)} used"
								segments={[{ value: g.memory_used_mib, kind: 'used' }]}
							/>
							<span class="sm muted">
								{g.name}. Busy {g.utilization_pct}%. {g.encoder_sessions === 1
									? '1 video stream'
									: `${g.encoder_sessions} video streams`} running.
							</span>
						</div>
					{/if}
					<div class="stack" style="gap:7px">
						<div style="display:flex;justify-content:space-between;gap:8px">
							<span style="font-weight:600">CPU threads</span><span class="sm num">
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
					<div class="stack" style="gap:7px">
						<div style="display:flex;justify-content:space-between;gap:8px">
							<span style="font-weight:600">Disk</span><span class="sm num">
								{diskUsed} of {c.disk_total_gib} GB
							</span>
						</div>
						<Meter
							label="Disk on the host"
							total={c.disk_total_gib}
							valueText="{diskUsed} of {c.disk_total_gib} GB used"
							segments={[{ value: diskUsed, kind: 'used' }]}
						/>
						<span class="sm muted">
							{c.disk_free_gib} GB free for machines, snapshots and images.
						</span>
					</div>
				</div>
				<StorageSection storage={c.storage ?? []} />
			{:else if cap.isPending}
				<div
					style="display:grid;grid-template-columns:repeat(auto-fit,minmax(240px,1fr));gap:20px 32px"
					aria-busy="true"
				>
					{#each [1, 2, 3, 4] as i (i)}<div class="stack" style="gap:9px">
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

		<LifecycleSettings />

		<TeamDefaults />

		<section class="card" style="overflow:hidden" aria-labelledby="people-t">
			<div class="pad" style="padding-bottom:12px">
				<h2 id="people-t" class="sec-title">People and quotas</h2>
				<p class="sm muted" style="margin-top:2px">
					RAM and vCPU count running machines; disk counts all machines except archived ones. Admins
					have no quota.
				</p>
			</div>
			{#if users.isPending}
				<div class="pad stack" style="gap:12px;padding-top:0" aria-busy="true">
					{#each [1, 2, 3] as i (i)}<Skeleton h="36px" />{/each}
				</div>
			{:else if users.isError}
				<div class="pad" style="padding-top:0">
					<ErrorNote
						error={users.error}
						context="Couldn’t load the people"
						onretry={() => users.refetch()}
					/>
				</div>
			{:else}
				<div class="scroll">
					<div role="table" aria-label="People and quotas" style="min-width:{peopleMinWidth}px">
						<div role="row" class="trow head" style={cols}>
							<span role="columnheader">Person</span><span role="columnheader">Role</span><span
								role="columnheader"
								class="r"
							>
								vCPU
							</span><span role="columnheader" class="r">RAM</span><span
								role="columnheader"
								class="r"
							>
								Disk
							</span><span role="columnheader" class="r">Running</span><span role="columnheader">
								<span class="sr-only">Actions</span>
							</span>
						</div>
						{#each users.data as u (u.id)}
							{@const use = usage(u)}
							{@const admin = u.role === 'admin'}
							{@const self = u.id === session.me.id}
							<div
								role="row"
								class="trow"
								style="{cols};min-height:56px;{editing === u.id ? 'background:var(--muted)' : ''}"
							>
								<div role="cell" style="display:flex;gap:10px;align-items:center">
									<span class="avatar" aria-hidden="true">{initials(u.display_name)}</span>
									<div style="min-width:0">
										<div style="font-weight:600" class="row">
											{u.display_name}{#if self}<span class="chip">
													You
												</span>{/if}{#if isNew(u)}<span class="chip accent">New</span>{/if}
										</div>
										<div class="xs muted" style="overflow-wrap:anywhere">{u.login}</div>
									</div>
								</div>
								{#if editing === u.id}
									<div role="cell">
										<label class="sr-only" for="role-{u.id}">Role for {u.display_name}</label>
										<select
											id="role-{u.id}"
											class="input sm"
											bind:value={draft.role}
											disabled={self}
										>
											<option value="admin">Admin</option><option value="member">Member</option>
										</select>
									</div>
									{#each [['vcpus', 'vCPU limit', 1], ['ramGb', 'RAM limit in GB', 0.5], ['diskGb', 'Disk limit in GB', 1], ['running', 'Running machines limit', 1]] as [k, label, stepv] (k)}
										<div role="cell" class="r">
											<input
												class="input sm num"
												type="number"
												min="0"
												step={stepv}
												aria-label="{label} for {u.display_name}"
												disabled={draft.role === 'admin'}
												bind:value={draft[k as keyof Omit<Draft, 'role'>]}
												style="width:80px;text-align:right"
											/>
										</div>
									{/each}
									<div role="cell" style="display:flex;gap:6px;justify-content:flex-end">
										<button
											type="button"
											class="btn btn-pri btn-sm"
											disabled={saving}
											onclick={() => save(u)}
										>
											{saving ? 'Saving…' : 'Save'}
										</button>
										<button
											type="button"
											class="btn btn-gh btn-sm"
											onclick={() => (editing = null)}
										>
											Cancel
										</button>
									</div>
								{:else}
									<div role="cell">
										<span class="chip {admin ? 'accent' : ''}">{admin ? 'Admin' : 'Member'}</span>
									</div>
									{#each [[`${u.quota.max_vcpus}`, `${use.vcpus} in use`], [gb(u.quota.max_memory_mib), `${gb(use.memoryMib)} in use`], [`${u.quota.max_disk_gib} GB`, `${use.diskGib} GB in use`], [`${u.quota.max_running}`, `${use.running} running`]] as [limit, used], i (i)}
										<div role="cell" class="r num">
											<span style={admin ? 'color:var(--muted-foreground)' : ''}>
												{admin ? 'No limit' : limit}
											</span>
											<div class="xs muted">{used}</div>
										</div>
									{/each}
									<div role="cell" class="r">
										<button
											type="button"
											class="btn btn-gh btn-sm"
											aria-label="Edit {u.display_name}’s role and quota"
											onclick={() => edit(u)}
										>
											Edit
										</button>
									</div>
								{/if}
							</div>
						{/each}
					</div>
				</div>
				{#if editing === session.me.id}<p class="xs muted" style="padding:10px 20px 14px">
						You can’t change your own role. Ask another admin.
					</p>
				{:else if editing && draft.role === 'admin'}<p
						class="xs muted"
						style="padding:10px 20px 14px"
					>
						Admins have no quota. Make this person a member to set limits.
					</p>{/if}
			{/if}
		</section>

		<section class="card" style="overflow:hidden" aria-labelledby="audit-t">
			<div
				class="pad"
				style="padding-bottom:12px;display:flex;justify-content:space-between;align-items:flex-end;gap:12px;flex-wrap:wrap"
			>
				<div>
					<h2 id="audit-t" class="sec-title">Audit log</h2>
					<p class="sm muted" style="margin-top:2px">
						Newest first, in local time (hover for UTC). {#if team.data}Kept for {retentionText(
								team.data.audit_retention_days
							)}.{/if}
					</p>
				</div>
				<div class="row">
					<Segmented
						label="Filter audit log"
						bind:value={filter}
						options={[
							{ value: 'all', label: 'All' },
							{ value: 'machines', label: 'Machines' },
							{ value: 'admin', label: 'People' }
						]}
					/>
					<button
						type="button"
						class="btn btn-gh btn-sm"
						disabled={!rows.length}
						onclick={exportCsv}
					>
						Export CSV
					</button>
				</div>
			</div>
			{#if audit.isPending}
				<div class="pad stack" style="gap:12px;padding-top:0" aria-busy="true">
					{#each [1, 2, 3, 4] as i (i)}<Skeleton h="18px" />{/each}
				</div>
			{:else if audit.isError}
				<div class="pad" style="padding-top:0">
					<ErrorNote
						error={audit.error}
						context="Couldn’t load the audit log"
						onretry={() => audit.refetch()}
					/>
				</div>
			{:else if rows.length === 0}
				<p class="pad sm muted" style="padding-top:0">Nothing here yet.</p>
			{:else}
				<!-- Focusable so keyboard users can scroll it sideways on narrow screens (it has no controls). -->
				<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
				<div class="scroll" tabindex="0" role="region" aria-label="Audit log, scrolls sideways">
					<div role="table" aria-label="Audit log" style="min-width:880px">
						<div role="row" class="trow head" style={acols}>
							<span role="columnheader">When</span><span role="columnheader">Who</span><span
								role="columnheader"
							>
								What
							</span><span role="columnheader">On</span><span role="columnheader">Details</span>
						</div>
						{#each rows as { a, line } (a.id)}
							<div role="row" class="trow" style={acols}>
								<span role="cell" class="num" title={utcTitle(a.at)}>{auditTime(a.at)}</span>
								<span role="cell">{who(a)}</span>
								<span role="cell" style="font-weight:500">{line.what}</span>
								<span role="cell" class="mono" style="overflow-wrap:anywhere">{line.on}</span>
								<span role="cell" class="muted" style="overflow-wrap:anywhere">{line.details}</span>
							</div>
						{/each}
					</div>
				</div>
			{/if}
		</section>
	{/if}
</div>
