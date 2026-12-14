<script lang="ts">
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { transferMachine } from '#lib/data/actions.js';
	import { groupsQuery, userDirectoryQuery } from '#lib/data/queries.svelte.js';
	import { roleLabel } from '#lib/domain/roles.js';
	import ActionDialog from '#lib/ui/ActionDialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), m }: { open?: boolean; m: Machine } = $props();

	const directory = userDirectoryQuery();
	const groups = groupsQuery();
	const eligibleOwners = $derived(
		(directory.data ?? []).filter((u) => u.id !== m.owner_id && u.role !== 'viewer')
	);

	let ownerId = $state('');
	let groupChoice = $state('__keep__');
	let overrideQuota = $state(false);

	$effect(() => {
		if (!open) return;
		const list = eligibleOwners;
		if (!list.some((u) => u.id === untrack(() => ownerId))) ownerId = list[0]?.id ?? '';
		groupChoice = '__keep__';
		overrideQuota = false;
	});

	const targetUser = $derived(eligibleOwners.find((u) => u.id === ownerId));
</script>

<ActionDialog
	bind:open
	title="Transfer {m.name} to another owner"
	description="Moves ownership and quota accounting for this machine to another account."
	confirmLabel="Transfer owner"
	busyLabel="Transferring…"
	confirmDisabled={!targetUser}
	errorContext="Couldn’t transfer {m.name}"
	onconfirm={async () => {
		if (!targetUser) return false;
		await transferMachine(
			m,
			{
				owner_id: targetUser.id,
				...(groupChoice === '__clear__'
					? { clear_group: true }
					: groupChoice !== '__keep__'
						? { group_id: groupChoice }
						: {}),
				...(overrideQuota ? { override_quota: true } : {})
			},
			targetUser.display_name
		);
	}}
>
	{#if eligibleOwners.length === 0}
		<div class="note info" role="status">
			<Icon name="info" />
			<span>No other active accounts can own machines right now.</span>
		</div>
	{:else}
		<div class="field">
			<label class="label" for="xfer-owner">New owner</label>
			<select id="xfer-owner" class="input" bind:value={ownerId}>
				{#each eligibleOwners as u (u.id)}
					<option value={u.id}>
						{u.display_name} ({u.login} · {roleLabel(u.role)})
					</option>
				{/each}
			</select>
		</div>
		<div class="field">
			<label class="label" for="xfer-group">Group assignment</label>
			<select id="xfer-group" class="input" bind:value={groupChoice}>
				<option value="__keep__">Keep current ({m.group_name ?? 'No group'})</option>
				{#if m.group_id}<option value="__clear__">Clear group (make private)</option>{/if}
				{#each groups.data ?? [] as g (g.id)}
					{#if g.id !== m.group_id}<option value={g.id}>Assign to {g.name}</option>{/if}
				{/each}
			</select>
		</div>
		<label class="check boxed">
			<input type="checkbox" bind:checked={overrideQuota} />
			<span>
				<span class="label">Override target user’s quota</span>
				<span class="help" style="display:block;margin-top:2px">
					Allows transfer even if this machine would exceed the new owner’s CPU, RAM, disk, or
					running limit.
				</span>
			</span>
		</label>
	{/if}
</ActionDialog>
