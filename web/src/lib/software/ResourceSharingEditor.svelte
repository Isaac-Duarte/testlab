<script lang="ts">
	// Reusable scope & visibility sharing editor for Software Packs, Profiles, and Runbooks.
	import type { ResourceScope } from '#lib/api/types/ResourceScope.js';
	import type { ResourceVisibility } from '#lib/api/types/ResourceVisibility.js';
	import type { Role } from '#lib/api/types/Role.js';
	import { getSession, groupsQuery, userDirectoryQuery } from '#lib/data/queries.svelte.js';
	import {
		ALL_ROLES,
		resourceScopeLabel,
		resourceVisibilityLabel,
		roleLabel
	} from '#lib/domain/roles.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	let {
		scope = $bindable<ResourceScope>('global'),
		canChooseScope = false,
		ownerName,
		visibility = $bindable<ResourceVisibility>('everyone'),
		allowedRoles = $bindable<Role[]>([]),
		allowedGroupIds = $bindable<string[]>([]),
		sharedUserIds = $bindable<string[]>([]),
		disabled = false,
		resourceLabel = 'item'
	}: {
		scope?: ResourceScope;
		canChooseScope?: boolean;
		ownerName?: string;
		visibility?: ResourceVisibility;
		allowedRoles?: Role[];
		allowedGroupIds?: string[];
		sharedUserIds?: string[];
		disabled?: boolean;
		resourceLabel?: string;
	} = $props();

	const session = getSession();
	const showScopePicker = $derived(canChooseScope && session.canManageInfra && !disabled);
	const needDirectory = $derived(visibility === 'scoped');

	const groups = groupsQuery(() => needDirectory);
	const directory = userDirectoryQuery(() => needDirectory);

	let peopleSearch = $state('');

	const otherUsers = $derived((directory.data ?? []).filter((u) => u.id !== session.me.id));

	const filteredUsers = $derived.by(() => {
		const q = peopleSearch.trim().toLowerCase();
		if (!q) return otherUsers;
		return otherUsers.filter(
			(u) =>
				u.display_name.toLowerCase().includes(q) ||
				u.login.toLowerCase().includes(q) ||
				roleLabel(u.role).toLowerCase().includes(q)
		);
	});

	const scopedCount = $derived(allowedRoles.length + allowedGroupIds.length + sharedUserIds.length);

	const visibilityHelp = $derived.by(() => {
		switch (visibility) {
			case 'private':
				return scope === 'global'
					? `Only admins and operators can see or use this ${resourceLabel}.`
					: `Only you (and admins) can see or use this ${resourceLabel}.`;
			case 'scoped':
				return `Visible to the roles, groups, and people selected below.`;
			case 'everyone':
				return `Every signed-in user can see and use this ${resourceLabel}.`;
		}
	});

	function handleScopeChange(next: ResourceScope) {
		scope = next;
		visibility = next === 'global' ? 'everyone' : 'private';
	}

	function toggleRole(role: Role, checked: boolean) {
		if (checked) {
			if (!allowedRoles.includes(role)) allowedRoles = [...allowedRoles, role];
		} else {
			allowedRoles = allowedRoles.filter((r) => r !== role);
		}
	}

	function toggleGroup(groupId: string, checked: boolean) {
		if (checked) {
			if (!allowedGroupIds.includes(groupId)) allowedGroupIds = [...allowedGroupIds, groupId];
		} else {
			allowedGroupIds = allowedGroupIds.filter((id) => id !== groupId);
		}
	}

	function toggleUser(userId: string, checked: boolean) {
		if (checked) {
			if (!sharedUserIds.includes(userId)) sharedUserIds = [...sharedUserIds, userId];
		} else {
			sharedUserIds = sharedUserIds.filter((id) => id !== userId);
		}
	}

	function groupName(id: string): string {
		return groups.data?.find((g) => g.id === id)?.name ?? id;
	}

	function userLabel(id: string): string {
		const found = directory.data?.find((u) => u.id === id);
		if (found) return found.display_name || found.login;
		return session.nameOf(id);
	}
</script>

<div class="stack g-14 min-0">
	{#if disabled}
		<div class="row g-8">
			<span class="chip">{resourceScopeLabel(scope, ownerName)}</span>
			<span class="chip">{resourceVisibilityLabel(visibility)}</span>
		</div>
		<p class="xs muted">{visibilityHelp}</p>
		{#if visibility === 'scoped' && scopedCount > 0}
			<div class="row g-6">
				{#each allowedRoles as role (role)}
					<span class="chip">Role: {roleLabel(role)}</span>
				{/each}
				{#each allowedGroupIds as gid (gid)}
					<span class="chip">Group: {groupName(gid)}</span>
				{/each}
				{#each sharedUserIds as uid (uid)}
					<span class="chip">{userLabel(uid)}</span>
				{/each}
			</div>
		{/if}
	{:else}
		<div class="controls-row">
			<div class="field">
				<span class="label">Scope</span>
				{#if showScopePicker}
					<Segmented
						value={scope}
						label="Resource scope"
						options={[
							{ value: 'global', label: 'Global' },
							{ value: 'user', label: 'Personal' }
						]}
						onchange={handleScopeChange}
					/>
				{:else}
					<div class="row g-8" style="min-height:var(--control-height-sm)">
						<span class="chip">{resourceScopeLabel(scope, ownerName)}</span>
					</div>
				{/if}
			</div>

			<div class="field">
				<span class="label">Visibility</span>
				<Segmented
					bind:value={visibility}
					label="Resource visibility"
					wrap
					options={[
						{ value: 'private', label: 'Private' },
						{ value: 'scoped', label: 'Selected' },
						{ value: 'everyone', label: 'Everyone' }
					]}
				/>
			</div>
		</div>

		<p class="xs muted">{visibilityHelp}</p>

		{#if visibility === 'scoped'}
			<div class="scoped-grid tray-in">
				<!-- Roles -->
				<div class="scope-box stack g-8 min-0">
					<div class="between">
						<span class="label">Roles</span>
						{#if allowedRoles.length > 0}
							<span class="count">{allowedRoles.length}</span>
						{/if}
					</div>
					<div class="stack g-6">
						{#each ALL_ROLES as role (role)}
							<label class="check compact-check">
								<input
									type="checkbox"
									checked={allowedRoles.includes(role)}
									onchange={(e) => toggleRole(role, e.currentTarget.checked)}
								/>
								<span class="sm">{roleLabel(role)}</span>
							</label>
						{/each}
					</div>
				</div>

				<!-- Groups -->
				<div class="scope-box stack g-8 min-0">
					<div class="between">
						<span class="label">Groups</span>
						{#if allowedGroupIds.length > 0}
							<span class="count">{allowedGroupIds.length}</span>
						{/if}
					</div>
					{#if groups.isPending}
						<Skeleton h="72px" r="6px" />
					{:else if groups.isError}
						<ErrorNote
							error={groups.error}
							context="Couldn’t load groups"
							onretry={() => groups.refetch()}
						/>
					{:else if !groups.data || groups.data.length === 0}
						<p class="xs muted">No groups available.</p>
					{:else}
						<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
						<div class="picker-list stack g-6" tabindex="0" role="region" aria-label="Groups">
							{#each groups.data as g (g.id)}
								<label class="check compact-check">
									<input
										type="checkbox"
										checked={allowedGroupIds.includes(g.id)}
										onchange={(e) => toggleGroup(g.id, e.currentTarget.checked)}
									/>
									<span class="stack g-2 min-0">
										<span class="sm wrap-any">{g.name}</span>
										<span class="xs muted">
											{g.member_count}
											{g.member_count === 1 ? 'member' : 'members'}
										</span>
									</span>
								</label>
							{/each}
						</div>
					{/if}
				</div>

				<!-- People -->
				<div class="scope-box stack g-8 min-0">
					<div class="between">
						<span class="label">People</span>
						{#if sharedUserIds.length > 0}
							<span class="count">{sharedUserIds.length}</span>
						{/if}
					</div>
					{#if directory.isPending}
						<Skeleton h="72px" r="6px" />
					{:else if directory.isError}
						<ErrorNote
							error={directory.error}
							context="Couldn’t load people"
							onretry={() => directory.refetch()}
						/>
					{:else if otherUsers.length === 0}
						<p class="xs muted">No other users to share with yet.</p>
					{:else}
						{#if otherUsers.length > 5}
							<SearchBox
								bind:value={peopleSearch}
								label="Filter people"
								placeholder="Filter people…"
							/>
						{/if}
						{#if filteredUsers.length === 0}
							<p class="xs muted">No people match your filter.</p>
						{:else}
							<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
							<div class="picker-list stack g-6" tabindex="0" role="region" aria-label="People">
								{#each filteredUsers as u (u.id)}
									<label class="check compact-check">
										<input
											type="checkbox"
											checked={sharedUserIds.includes(u.id)}
											onchange={(e) => toggleUser(u.id, e.currentTarget.checked)}
										/>
										<span class="stack g-2 min-0">
											<span class="sm wrap-any">{u.display_name || u.login}</span>
											<span class="xs muted wrap-any">
												@{u.login} · {roleLabel(u.role)}
											</span>
										</span>
									</label>
								{/each}
							</div>
						{/if}
					{/if}
				</div>
			</div>

			{#if scopedCount === 0}
				<p class="xs muted">
					Select at least one role, group, or person, or switch visibility to Private.
				</p>
			{/if}
		{/if}
	{/if}
</div>

<style>
	.controls-row {
		display: flex;
		flex-wrap: wrap;
		gap: 14px 20px;
		align-items: flex-start;
	}
	.scoped-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(210px, 100%), 1fr));
		gap: 12px;
	}
	.scope-box {
		padding: 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.compact-check {
		gap: 8px;
		align-items: flex-start;
	}
	.compact-check input {
		width: 16px;
		height: 16px;
		margin-top: 2px;
	}
	.picker-list {
		max-height: 180px;
		overflow-y: auto;
		padding-right: 4px;
	}
	.picker-list:focus-visible {
		outline: 2px solid var(--ring);
		outline-offset: 2px;
		border-radius: var(--radius-sm);
	}
</style>
