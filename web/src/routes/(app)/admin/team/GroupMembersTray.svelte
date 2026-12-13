<script lang="ts">
	// Expandable member management tray for one project/team group.
	import { groupsApi } from '#lib/api/groups.js';
	import type { Group } from '#lib/api/types/Group.js';
	import type { GroupMember } from '#lib/api/types/GroupMember.js';
	import type { GroupRole } from '#lib/api/types/GroupRole.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { groupMembersQuery, usersQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { initials } from '#lib/domain/format.js';
	import { groupRoleLabel, roleLabel } from '#lib/domain/roles.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	let { group }: { group: Group } = $props();

	const members = groupMembersQuery(() => group.id);
	const users = usersQuery();

	let addUserId = $state('');
	let addRole = $state<GroupRole>('member');
	let adding = $state(false);
	let busyUserId = $state<string | null>(null);

	const memberIds = $derived((members.data ?? []).map((m) => m.user_id));
	const addableUsers = $derived(
		(users.data ?? []).filter((u) => !u.disabled && !memberIds.includes(u.id))
	);

	$effect(() => {
		if (addUserId && !addableUsers.some((u) => u.id === addUserId)) {
			addUserId = addableUsers[0]?.id ?? '';
		} else if (!addUserId && addableUsers.length > 0) {
			addUserId = addableUsers[0]!.id;
		}
	});

	async function addMember(e: SubmitEvent) {
		e.preventDefault();
		if (adding || !addUserId) return;
		const uid = addUserId;
		const role = addRole;
		const target = addableUsers.find((u) => u.id === uid);
		adding = true;
		const res = await attempt(
			() => groupsApi.addMember(group.id, { user_id: uid, group_role: role }),
			`Couldn’t add ${target?.display_name ?? 'member'} to ${group.name}`
		);
		adding = false;
		if (res) {
			toasts.success(`Added ${target?.display_name ?? 'member'} to ${group.name}`);
			void refresh(keys.groupMembers(group.id));
			void refresh(keys.groups);
			void refresh(keys.users);
			void refresh(['audit']);
		}
	}

	async function changeRole(m: GroupMember, next: GroupRole) {
		if (next === m.group_role || busyUserId) return;
		busyUserId = m.user_id;
		const res = await attempt(
			() => groupsApi.updateMember(group.id, m.user_id, { group_role: next }),
			`Couldn’t update ${m.user_display_name}’s group role`
		);
		busyUserId = null;
		if (res) {
			toasts.success(
				`${m.user_display_name} is now a ${groupRoleLabel(next).toLowerCase()} of ${group.name}`
			);
			void refresh(keys.groupMembers(group.id));
			void refresh(keys.users);
			void refresh(['audit']);
		}
	}

	async function removeMember(m: GroupMember) {
		if (busyUserId) return;
		busyUserId = m.user_id;
		const ok = await attempt(async () => {
			await groupsApi.removeMember(group.id, m.user_id);
			return true;
		}, `Couldn’t remove ${m.user_display_name} from ${group.name}`);
		busyUserId = null;
		if (ok) {
			toasts.success(`Removed ${m.user_display_name} from ${group.name}`);
			void refresh(keys.groupMembers(group.id));
			void refresh(keys.groups);
			void refresh(keys.users);
			void refresh(['audit']);
		}
	}
</script>

<div class="members-tray stack g-12 tray-in">
	{#if addableUsers.length > 0}
		<form class="add-row" onsubmit={addMember}>
			<div class="field member-pick min-0">
				<label class="sr-only" for="add-member-{group.id}">Person to add to {group.name}</label>
				<select id="add-member-{group.id}" class="input sm" bind:value={addUserId}>
					{#each addableUsers as u (u.id)}
						<option value={u.id}>{u.display_name} ({u.login})</option>
					{/each}
				</select>
			</div>
			<div class="field role-pick">
				<label class="sr-only" for="add-role-{group.id}">Group role</label>
				<select id="add-role-{group.id}" class="input sm" bind:value={addRole}>
					<option value="member">Member</option>
					<option value="manager">Manager</option>
				</select>
			</div>
			<button type="submit" class="btn btn-sec btn-sm" disabled={adding || !addUserId}>
				<Icon name="plus" size={14} />{adding ? 'Adding…' : 'Add member'}
			</button>
		</form>
	{/if}

	{#if members.isPending}
		<div class="stack g-8" aria-busy="true">
			<Skeleton h="34px" />
			<Skeleton h="34px" />
		</div>
	{:else if members.isError}
		<ErrorNote
			error={members.error}
			context="Couldn’t load group members"
			onretry={() => members.refetch()}
		/>
	{:else if !members.data || members.data.length === 0}
		<p class="sm muted">
			No members yet. Add someone above to grant access to this group’s machines.
		</p>
	{:else}
		<ul class="plain member-list" aria-label="Members of {group.name}">
			{#each members.data as m (m.user_id)}
				<li class="member-row">
					<div class="row g-10 min-0">
						<span class="avatar sm-av" aria-hidden="true">{initials(m.user_display_name)}</span>
						<div class="min-0">
							<div class="sm semi wrap-any row g-6">
								<span>{m.user_display_name}</span>
								<span class="chip xs">{roleLabel(m.user_role)}</span>
							</div>
							<div class="xs muted wrap-any">{m.user_login}</div>
						</div>
					</div>
					<div class="row g-8 member-actions">
						<label class="sr-only" for="mrole-{group.id}-{m.user_id}">
							Group role for {m.user_display_name}
						</label>
						<select
							id="mrole-{group.id}-{m.user_id}"
							class="input sm role-select"
							value={m.group_role}
							disabled={busyUserId === m.user_id}
							onchange={(e: Event & { currentTarget: HTMLSelectElement }) =>
								void changeRole(m, e.currentTarget.value as GroupRole)}
						>
							<option value="member">Member</option>
							<option value="manager">Manager</option>
						</select>
						<button
							type="button"
							class="btn btn-gh btn-sm"
							disabled={busyUserId === m.user_id}
							onclick={() => void removeMember(m)}
						>
							Remove
						</button>
					</div>
				</li>
			{/each}
		</ul>
	{/if}
</div>

<style>
	.members-tray {
		margin-top: 10px;
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.add-row {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
		align-items: center;
	}
	.member-pick {
		flex: 1 1 180px;
	}
	.role-pick {
		width: 124px;
		flex: none;
	}
	.member-list {
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	.member-row {
		display: flex;
		justify-content: space-between;
		align-items: center;
		flex-wrap: wrap;
		gap: 10px;
		padding-top: 8px;
		border-top: 1px solid var(--border);
	}
	.member-row:first-child {
		padding-top: 0;
		border-top: 0;
	}
	.sm-av {
		width: 28px;
		height: 28px;
		font-size: 11px;
		flex: none;
	}
	.member-actions {
		flex: none;
	}
	.role-select {
		width: 116px;
	}
</style>
