<script lang="ts">
	// Inline Visibility, Group, Direct Shares, and Tags manager on Machine → Overview.
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachineShareAccess } from '#lib/api/types/MachineShareAccess.js';
	import type { MachineShareInput } from '#lib/api/types/MachineShareInput.js';
	import type { MachineVisibility } from '#lib/api/types/MachineVisibility.js';
	import { updateMachineSettings } from '#lib/data/actions.js';
	import { getSession, groupsQuery, userDirectoryQuery } from '#lib/data/queries.svelte.js';
	import { machineVisibilityLabel, parseMachineTags, validateTagList } from '#lib/domain/roles.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		m,
		canManage,
		ontransfer
	}: {
		m: Machine;
		canManage: boolean;
		ontransfer?: () => void;
	} = $props();

	const session = getSession();
	const groups = groupsQuery(() => canManage);
	const directory = userDirectoryQuery(() => canManage);

	let editing = $state(false);
	let visibility = $state<MachineVisibility>('private');
	let groupId = $state('');
	let shares = $state<MachineShareInput[]>([]);
	let addUserId = $state('');
	let addAccess = $state<MachineShareAccess>('control');
	let tagsRaw = $state('');
	let saving = $state(false);
	let error = $state<unknown>(null);

	const availableGroups = $derived(groups.data ?? []);
	const allPeople = $derived(directory.data ?? []);
	const shareablePeople = $derived(
		allPeople.filter((u) => u.id !== m.owner_id && !shares.some((s) => s.user_id === u.id))
	);
	const parsedTags = $derived(parseMachineTags(tagsRaw));
	const tagsProblem = $derived(validateTagList(tagsRaw));
	const visibilityProblem = $derived(
		visibility === 'group' && !groupId ? 'Pick a group for group visibility.' : ''
	);

	function startEdit() {
		visibility = m.visibility;
		groupId = m.group_id ?? availableGroups[0]?.id ?? '';
		shares = m.shares.map((s) => ({ user_id: s.user_id, access: s.access }));
		tagsRaw = m.tags.join(', ');
		addUserId = '';
		addAccess = 'control';
		error = null;
		editing = true;
	}

	// Keep addUserId synced with the first unshared person when opening or changing shares.
	$effect(() => {
		if (!editing) return;
		const list = shareablePeople;
		const cur = untrack(() => addUserId);
		if (!list.some((u) => u.id === cur)) {
			addUserId = list[0]?.id ?? '';
		}
	});

	$effect(() => {
		if (editing && visibility === 'group' && !groupId && availableGroups.length > 0) {
			groupId = availableGroups[0]!.id;
		}
	});

	function addDirectShare() {
		if (!addUserId || shares.some((s) => s.user_id === addUserId)) return;
		shares = [...shares, { user_id: addUserId, access: addAccess }];
	}

	function setShareAccess(userId: string, access: MachineShareAccess) {
		shares = shares.map((s) => (s.user_id === userId ? { ...s, access } : s));
	}

	function removeShare(userId: string) {
		shares = shares.filter((s) => s.user_id !== userId);
	}

	function personLabel(userId: string): string {
		const fromShare = m.shares.find((s) => s.user_id === userId);
		if (fromShare) return `${fromShare.user_display_name} (${fromShare.user_login})`;
		const fromDir = allPeople.find((u) => u.id === userId);
		if (fromDir) return `${fromDir.display_name} (${fromDir.login})`;
		return session.nameOf(userId);
	}

	async function save(e: SubmitEvent) {
		e.preventDefault();
		if (saving || tagsProblem || visibilityProblem) return;
		saving = true;
		error = null;
		try {
			await updateMachineSettings(
				m,
				{
					visibility,
					...(visibility === 'group'
						? { group_id: groupId }
						: m.group_id
							? { clear_group: true }
							: {}),
					shares: $state.snapshot(shares),
					tags: [...parsedTags]
				},
				'Sharing and tags updated'
			);
			editing = false;
		} catch (err) {
			error = err;
		} finally {
			saving = false;
		}
	}
</script>

<div class="sharing-block stack g-10">
	<div class="sharing-head">
		<span class="label nowrap">Access &amp; tags</span>
		<div class="row g-6" style="flex-wrap:wrap">
			{#if canManage && !editing}
				<button type="button" class="btn btn-gh btn-sm" onclick={startEdit}>Edit</button>
			{/if}
			{#if ontransfer}
				<button type="button" class="btn btn-gh btn-sm" onclick={ontransfer}>
					Transfer owner…
				</button>
			{/if}
		</div>
	</div>

	{#if editing && canManage}
		<form class="stack g-12 edit-box tray-in" onsubmit={save} novalidate>
			<div class="field">
				<label class="label" for="ms-vis">Visibility</label>
				<select id="ms-vis" class="input sm" bind:value={visibility}>
					<option value="private">Private (owner &amp; direct shares)</option>
					{#if availableGroups.length > 0 || m.group_id}
						<option value="group">Group</option>
					{/if}
					<option value="everyone">Everyone</option>
				</select>
				{#if visibility === 'group'}
					<select
						id="ms-grp"
						class="input sm grp-select {visibilityProblem ? 'bad' : ''}"
						bind:value={groupId}
						aria-label="Project group"
					>
						{#each availableGroups as g (g.id)}
							<option value={g.id}>{g.name}</option>
						{/each}
					</select>
				{/if}
				{#if visibilityProblem}
					<span class="help err">{visibilityProblem}</span>
				{/if}
			</div>

			<div class="stack g-6">
				<span class="label">Direct shares</span>
				{#if shares.length > 0}
					<ul class="plain stack g-8">
						{#each shares as s (s.user_id)}
							<li class="share-item stack g-4">
								<span class="xs wrap-any">{personLabel(s.user_id)}</span>
								<div class="row g-6">
									<select
										class="input sm access-select"
										aria-label="Access level for {personLabel(s.user_id)}"
										value={s.access}
										onchange={(e: Event & { currentTarget: HTMLSelectElement }) =>
											setShareAccess(s.user_id, e.currentTarget.value as MachineShareAccess)}
									>
										<option value="view">View</option>
										<option value="control">Control</option>
									</select>
									<button
										type="button"
										class="btn btn-gh btn-sm"
										aria-label="Remove share for {personLabel(s.user_id)}"
										onclick={() => removeShare(s.user_id)}
									>
										<Icon name="x" size={14} />Remove
									</button>
								</div>
							</li>
						{/each}
					</ul>
				{:else}
					<span class="xs muted">No direct user shares.</span>
				{/if}

				{#if shareablePeople.length > 0}
					<div class="stack g-6 add-share-box">
						<select class="input sm" aria-label="Share with person" bind:value={addUserId}>
							{#each shareablePeople as u (u.id)}
								<option value={u.id}>{u.display_name} ({u.login})</option>
							{/each}
						</select>
						<div class="row g-6">
							<select
								class="input sm access-select"
								aria-label="Direct share access level"
								bind:value={addAccess}
							>
								<option value="control">Control</option>
								<option value="view">View</option>
							</select>
							<button
								type="button"
								class="btn btn-sec btn-sm"
								disabled={!addUserId}
								onclick={addDirectShare}
							>
								Add
							</button>
						</div>
					</div>
				{/if}
			</div>

			<div class="field">
				<label class="label" for="ms-tags">Tags</label>
				<input
					id="ms-tags"
					class="input sm mono {tagsProblem ? 'bad' : ''}"
					bind:value={tagsRaw}
					placeholder="qa, release-2.4, edr"
					spellcheck="false"
					aria-invalid={!!tagsProblem || undefined}
				/>
				<span class="help {tagsProblem ? 'err' : ''}">
					{tagsProblem || 'Comma-separated lowercase tags (up to 16).'}
				</span>
			</div>

			{#if error}
				<ErrorNote {error} context="Couldn’t save access and tags" />
			{/if}

			<div class="row g-8">
				<button
					type="submit"
					class="btn btn-pri btn-sm"
					disabled={saving || !!tagsProblem || !!visibilityProblem}
				>
					{saving ? 'Saving…' : 'Save'}
				</button>
				<button
					type="button"
					class="btn btn-gh btn-sm"
					disabled={saving}
					onclick={() => (editing = false)}
				>
					Cancel
				</button>
			</div>
		</form>
	{:else}
		<div class="stack g-6 xs muted">
			<div>
				<span class="semi" style="color:var(--foreground)">
					{machineVisibilityLabel(m.visibility, m.group_name)}
				</span>
				{#if m.shares.length > 0}
					<span>
						· Direct shares: {m.shares
							.map((s) => `${s.user_display_name} (${s.access === 'control' ? 'Control' : 'View'})`)
							.join(', ')}
					</span>
				{/if}
			</div>
			{#if m.tags.length > 0}
				<div class="row g-4" style="flex-wrap:wrap">
					{#each m.tags as tag (tag)}
						<span class="chip mono xs">#{tag}</span>
					{/each}
				</div>
			{:else}
				<span>No tags set.</span>
			{/if}
		</div>
	{/if}
</div>

<style>
	.sharing-block {
		padding-top: 12px;
		border-top: 1px solid var(--border);
	}
	.sharing-head {
		display: flex;
		justify-content: space-between;
		align-items: center;
		flex-wrap: wrap;
		gap: 6px 10px;
	}
	.edit-box {
		padding: 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.grp-select {
		margin-top: 6px;
	}
	.share-item {
		padding-top: 6px;
		border-top: 1px solid var(--border);
	}
	.share-item:first-child {
		padding-top: 0;
		border-top: 0;
	}
	.add-share-box {
		padding-top: 6px;
		border-top: 1px solid var(--border);
	}
	.access-select {
		width: 104px;
		flex: none;
	}
</style>
