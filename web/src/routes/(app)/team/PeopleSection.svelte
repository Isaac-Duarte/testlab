<script lang="ts">
	// People and quotas table on the Team page, with inline role and quota editing.
	import type { Role } from '#lib/api/types/Role.js';
	import type { User } from '#lib/api/types/User.js';
	import { getSession, machinesQuery, usersQuery } from '#lib/data/queries.svelte.js';
	import { updateTeamUser } from '#lib/data/team-actions.js';
	import { quotaUse } from '#lib/domain/capacity.js';
	import { gb, initials } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	interface Draft {
		role: Role;
		vcpus: number;
		ramGb: number;
		diskGb: number;
		running: number;
	}

	const QUOTA_FIELDS: readonly [keyof Omit<Draft, 'role'>, string, number][] = [
		['vcpus', 'vCPU limit', 1],
		['ramGb', 'RAM limit in GB', 0.5],
		['diskGb', 'Disk limit in GB', 1],
		['running', 'Running machines limit', 1]
	];

	const session = getSession();
	const users = usersQuery();
	const machines = machinesQuery(session);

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
		const r = await updateTeamUser(
			u,
			{
				role: u.id === session.me.id ? undefined : draft.role,
				quota: {
					max_vcpus: Math.round(draft.vcpus),
					max_memory_mib: Math.round(draft.ramGb * 1024),
					max_disk_gib: Math.round(draft.diskGb),
					max_running: Math.round(draft.running)
				}
			},
			() => void save(u)
		);
		saving = false;
		if (r) editing = null;
	}

	const usage = (u: User) => quotaUse((machines.data ?? []).filter((m) => m.owner_id === u.id));
	const isNew = (u: User) => Date.now() - Date.parse(u.created_at) < 7 * 86_400_000;
	// Sum of column minimums plus gaps (6 × 12) and horizontal padding (2 × 16) so Edit never clips.
	const peopleMinWidth = 220 + 130 + 4 * 84 + 150 + 6 * 12 + 2 * 16;
</script>

<section class="card clip-card" aria-labelledby="people-t">
	<div class="pad section-head">
		<h2 id="people-t" class="sec-title">People and quotas</h2>
		<p class="sm muted sub-note">
			RAM and vCPU count running machines; disk counts all machines except archived ones. Admins
			have no quota.
		</p>
	</div>
	{#if users.isPending}
		<div class="pad stack g-12 body-pad" aria-busy="true">
			{#each [1, 2, 3] as i (i)}<Skeleton h="36px" />{/each}
		</div>
	{:else if users.isError}
		<div class="pad body-pad">
			<ErrorNote
				error={users.error}
				context="Couldn’t load the people"
				onretry={() => users.refetch()}
			/>
		</div>
	{:else}
		<div class="scroll">
			<div role="table" aria-label="People and quotas" style:min-width="{peopleMinWidth}px">
				<div role="row" class="trow head people-cols">
					<span role="columnheader">Person</span><span role="columnheader">Role</span><span
						role="columnheader"
						class="r"
					>
						vCPU
					</span><span role="columnheader" class="r">RAM</span><span role="columnheader" class="r">
						Disk
					</span><span role="columnheader" class="r">Running</span><span role="columnheader">
						<span class="sr-only">Actions</span>
					</span>
				</div>
				{#each users.data as u (u.id)}
					{@const use = usage(u)}
					{@const admin = u.role === 'admin'}
					{@const self = u.id === session.me.id}
					<div role="row" class="trow people-cols person-row" class:editing-row={editing === u.id}>
						<div role="cell" class="person-cell">
							<span class="avatar" aria-hidden="true">{initials(u.display_name)}</span>
							<div class="min-0">
								<div class="semi row">
									{u.display_name}{#if self}<span class="chip">You</span>{/if}{#if isNew(u)}<span
											class="chip accent"
										>
											New
										</span>{/if}
								</div>
								<div class="xs muted wrap-any">{u.login}</div>
							</div>
						</div>
						{#if editing === u.id}
							<div role="cell">
								<label class="sr-only" for="role-{u.id}">Role for {u.display_name}</label>
								<select id="role-{u.id}" class="input sm" bind:value={draft.role} disabled={self}>
									<option value="admin">Admin</option><option value="member">Member</option>
								</select>
							</div>
							{#each QUOTA_FIELDS as [k, label, stepv] (k)}
								<div role="cell" class="r">
									<input
										class="input sm num quota-input"
										type="number"
										min="0"
										step={stepv}
										aria-label="{label} for {u.display_name}"
										disabled={draft.role === 'admin'}
										bind:value={draft[k]}
									/>
								</div>
							{/each}
							<div role="cell" class="edit-actions">
								<button
									type="button"
									class="btn btn-pri btn-sm"
									disabled={saving}
									onclick={() => save(u)}
								>
									{saving ? 'Saving…' : 'Save'}
								</button>
								<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = null)}>
									Cancel
								</button>
							</div>
						{:else}
							<div role="cell">
								<span class="chip {admin ? 'accent' : ''}">{admin ? 'Admin' : 'Member'}</span>
							</div>
							{#each [[`${u.quota.max_vcpus}`, `${use.vcpus} in use`], [gb(u.quota.max_memory_mib), `${gb(use.memoryMib)} in use`], [`${u.quota.max_disk_gib} GB`, `${use.diskGib} GB in use`], [`${u.quota.max_running}`, `${use.running} running`]] as [limit, used], i (i)}
								<div role="cell" class="r num">
									<span class:muted={admin}>{admin ? 'No limit' : limit}</span>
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
		{#if editing === session.me.id}<p class="xs muted edit-hint">
				You can’t change your own role. Ask another admin.
			</p>
		{:else if editing && draft.role === 'admin'}<p class="xs muted edit-hint">
				Admins have no quota. Make this person a member to set limits.
			</p>{/if}
	{/if}
</section>

<style>
	.section-head {
		padding-bottom: 12px;
	}
	.sub-note {
		margin-top: 2px;
	}
	.body-pad {
		padding-top: 0;
	}
	.people-cols {
		grid-template-columns: minmax(220px, 2fr) 130px repeat(4, minmax(84px, 1fr)) 150px;
	}
	.person-row {
		min-height: 56px;
	}
	.editing-row {
		background: var(--muted);
	}
	.person-cell {
		display: flex;
		gap: 10px;
		align-items: center;
	}
	.quota-input {
		width: 80px;
		text-align: right;
	}
	.edit-actions {
		display: flex;
		gap: 6px;
		justify-content: flex-end;
	}
	.edit-hint {
		padding: 10px 20px 14px;
	}
</style>
