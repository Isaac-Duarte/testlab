<script lang="ts">
	// Admin project/team groups section (`/admin/team?tab=groups`):
	// CRUD for groups (name, slug, description, optional group quotas) and expandable member trays.
	import { groupsApi } from '#lib/api/groups.js';
	import type { Group } from '#lib/api/types/Group.js';
	import type { GroupQuota } from '#lib/api/types/GroupQuota.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { groupsQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { gb, plural } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import GroupMembersTray from './GroupMembersTray.svelte';

	const groups = groupsQuery();

	let composerOpen = $state(false);
	let editing = $state<Group | null>(null);
	let name = $state('');
	let slug = $state('');
	let slugTouched = $state(false);
	let description = $state('');
	let hasQuota = $state(false);
	let maxVcpus = $state(32);
	let maxRamGb = $state(64);
	let maxDiskGb = $state(500);
	let maxRunning = $state(10);
	let saving = $state(false);
	let formError = $state<unknown>(null);

	let expandedId = $state<string | null>(null);
	let toDelete = $state<Group | null>(null);
	let deleting = $state(false);

	function slugify(raw: string): string {
		return raw
			.toLowerCase()
			.replace(/[^a-z0-9]+/g, '-')
			.replace(/^-+|-+$/g, '')
			.slice(0, 48);
	}

	function openCreate() {
		editing = null;
		name = '';
		slug = '';
		slugTouched = false;
		description = '';
		hasQuota = false;
		maxVcpus = 32;
		maxRamGb = 64;
		maxDiskGb = 500;
		maxRunning = 10;
		formError = null;
		composerOpen = true;
	}

	function openEdit(g: Group) {
		editing = g;
		name = g.name;
		slug = g.slug;
		slugTouched = true;
		description = g.description;
		const q = g.quota;
		hasQuota = !!(
			q &&
			(q.max_vcpus !== undefined ||
				q.max_memory_mib !== undefined ||
				q.max_disk_gib !== undefined ||
				q.max_running !== undefined)
		);
		maxVcpus = q?.max_vcpus ?? 32;
		maxRamGb = q?.max_memory_mib !== undefined ? Math.round(q.max_memory_mib / 1024) : 64;
		maxDiskGb = q?.max_disk_gib ?? 500;
		maxRunning = q?.max_running ?? 10;
		formError = null;
		composerOpen = true;
	}

	function closeComposer() {
		composerOpen = false;
		editing = null;
		formError = null;
	}

	const trimmedName = $derived(name.trim());
	const trimmedSlug = $derived((slugTouched ? slug : slugify(name)).trim().toLowerCase());
	const slugProblem = $derived(
		trimmedSlug.length === 0
			? 'Enter a slug.'
			: !/^[a-z0-9][a-z0-9_-]{0,47}$/.test(trimmedSlug)
				? 'Use lowercase letters, digits, hyphens, or underscores.'
				: ''
	);
	const canSubmit = $derived(!saving && trimmedName.length > 0 && !slugProblem);

	function buildQuota(): GroupQuota | undefined {
		if (!hasQuota) return undefined;
		return {
			max_vcpus: Math.max(0, Math.round(maxVcpus)),
			max_memory_mib: Math.max(0, Math.round(maxRamGb * 1024)),
			max_disk_gib: Math.max(0, Math.round(maxDiskGb)),
			max_running: Math.max(0, Math.round(maxRunning))
		};
	}

	function quotaSummary(q: GroupQuota | undefined): string {
		if (!q) return '';
		const parts: string[] = [];
		if (q.max_vcpus !== undefined) parts.push(`${q.max_vcpus} vCPU`);
		if (q.max_memory_mib !== undefined) parts.push(`${gb(q.max_memory_mib)} RAM`);
		if (q.max_disk_gib !== undefined) parts.push(`${q.max_disk_gib} GB disk`);
		if (q.max_running !== undefined) parts.push(`${q.max_running} running`);
		return parts.join(' · ');
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (!canSubmit) return;
		saving = true;
		formError = null;
		const quota = buildQuota();
		try {
			if (editing) {
				await groupsApi.update(editing.id, {
					name: trimmedName,
					slug: trimmedSlug,
					description: description.trim(),
					...(quota ? { quota } : { clear_quota: true })
				});
				toasts.success(`Updated group ${trimmedName}`);
			} else {
				const created = await groupsApi.create({
					name: trimmedName,
					slug: trimmedSlug,
					description: description.trim(),
					...(quota ? { quota } : {})
				});
				expandedId = created.id;
				toasts.success(`Created group ${trimmedName}`);
			}
			closeComposer();
			void refresh(keys.groups);
			void refresh(keys.users);
			void refresh(['audit']);
		} catch (err) {
			formError = err;
		} finally {
			saving = false;
		}
	}

	async function confirmDelete() {
		if (!toDelete || deleting) return;
		const target = toDelete;
		deleting = true;
		const ok = await attempt(async () => {
			await groupsApi.delete(target.id);
			return true;
		}, `Couldn’t delete group ${target.name}`);
		deleting = false;
		if (ok) {
			if (expandedId === target.id) expandedId = null;
			toDelete = null;
			toasts.success(`Deleted group ${target.name}`);
			void refresh(keys.groups);
			void refresh(keys.users);
			void refresh(['audit']);
		}
	}
</script>

<section class="card pad stack g-16" aria-labelledby="groups-t">
	<div class="between">
		<div class="min-0">
			<h2 id="groups-t" class="sec-title">Project groups</h2>
			<p class="sm muted" style="margin-top:2px">
				Organize people into teams to share machines, software packs, and optional group resource
				quotas.
			</p>
		</div>
		{#if !composerOpen}
			<button type="button" class="btn btn-pri btn-sm" onclick={openCreate}>
				<Icon name="plus" size={15} />New group
			</button>
		{/if}
	</div>

	{#if composerOpen}
		<form class="composer stack g-14 tray-in" onsubmit={submit} novalidate>
			<div class="between-sm">
				<span class="semi">{editing ? `Edit ${editing.name}` : 'New group'}</span>
				<button
					type="button"
					class="btn btn-gh btn-icon btn-sm"
					aria-label="Close group form"
					disabled={saving}
					onclick={closeComposer}
				>
					<Icon name="x" size={16} />
				</button>
			</div>

			<div class="form-grid">
				<div class="field min-0">
					<label class="label" for="grp-name">Name</label>
					<input
						id="grp-name"
						class="input"
						maxlength="64"
						required
						bind:value={name}
						placeholder="QA Engineering"
						autocomplete="off"
					/>
				</div>
				<div class="field min-0">
					<label class="label" for="grp-slug">Slug</label>
					<input
						id="grp-slug"
						class="input mono {slugTouched && slugProblem ? 'bad' : ''}"
						maxlength="48"
						required
						value={trimmedSlug}
						oninput={(e: Event & { currentTarget: HTMLInputElement }) => {
							slugTouched = true;
							slug = e.currentTarget.value;
						}}
						placeholder="qa-engineering"
						spellcheck="false"
						autocomplete="off"
					/>
					{#if slugTouched && slugProblem}
						<span class="help err">{slugProblem}</span>
					{/if}
				</div>
				<div class="field min-0 span-full">
					<label class="label" for="grp-desc">
						Description <span class="opt">(optional)</span>
					</label>
					<input
						id="grp-desc"
						class="input"
						maxlength="240"
						bind:value={description}
						placeholder="What this group owns or tests"
					/>
				</div>
			</div>

			<label class="check">
				<input type="checkbox" bind:checked={hasQuota} />
				<span class="sm">Set optional group resource quota caps</span>
			</label>

			{#if hasQuota}
				<div class="quota-grid tray-in">
					<div class="field">
						<label class="label" for="gq-vcpu">Max vCPU</label>
						<input id="gq-vcpu" class="input num sm" type="number" min="0" bind:value={maxVcpus} />
					</div>
					<div class="field">
						<label class="label" for="gq-ram">Max RAM (GB)</label>
						<input id="gq-ram" class="input num sm" type="number" min="0" bind:value={maxRamGb} />
					</div>
					<div class="field">
						<label class="label" for="gq-disk">Max disk (GB)</label>
						<input id="gq-disk" class="input num sm" type="number" min="0" bind:value={maxDiskGb} />
					</div>
					<div class="field">
						<label class="label" for="gq-run">Max running</label>
						<input id="gq-run" class="input num sm" type="number" min="0" bind:value={maxRunning} />
					</div>
				</div>
			{/if}

			{#if formError}
				<ErrorNote error={formError} context="Couldn’t save group" />
			{/if}

			<div class="row g-8">
				<button type="submit" class="btn btn-pri btn-sm" disabled={!canSubmit}>
					{saving ? 'Saving…' : editing ? 'Save changes' : 'Create group'}
				</button>
				<button type="button" class="btn btn-gh btn-sm" disabled={saving} onclick={closeComposer}>
					Cancel
				</button>
			</div>
		</form>
	{/if}

	{#if groups.isPending}
		<div class="stack g-10" aria-busy="true">
			<Skeleton h="64px" r="8px" />
			<Skeleton h="64px" r="8px" />
		</div>
	{:else if groups.isError}
		<ErrorNote
			error={groups.error}
			context="Couldn’t load groups"
			onretry={() => groups.refetch()}
		/>
	{:else if !groups.data || groups.data.length === 0}
		<p class="sm muted">
			No groups yet. Create a group to share machines and software packs with a specific team.
		</p>
	{:else}
		<ul class="plain group-list">
			{#each groups.data as g (g.id)}
				{@const expanded = expandedId === g.id}
				{@const qText = quotaSummary(g.quota)}
				<li class="group-row">
					<div class="group-main">
						<div class="stack g-4 min-0">
							<div class="row g-8" style="flex-wrap:wrap">
								<span class="semi wrap-any">{g.name}</span>
								<span class="chip mono xs">{g.slug}</span>
							</div>
							{#if g.description}
								<span class="sm muted wrap-any">{g.description}</span>
							{/if}
							<div class="row g-10 xs muted num" style="flex-wrap:wrap">
								<span>{plural(g.member_count, 'member')}</span>
								<span>{plural(g.machine_count, 'machine')}</span>
								{#if qText}<span>Quota: {qText}</span>{/if}
							</div>
						</div>
						<div class="row g-6 group-actions">
							<button
								type="button"
								class="disclosure-btn"
								aria-expanded={expanded}
								onclick={() => (expandedId = expanded ? null : g.id)}
							>
								Members
								<span class="chev" class:open={expanded}>
									<Icon name="chevronDown" size={14} />
								</span>
							</button>
							<button type="button" class="btn btn-gh btn-sm" onclick={() => openEdit(g)}>
								Edit
							</button>
							<button
								type="button"
								class="btn btn-gh btn-icon btn-sm"
								aria-label="Delete {g.name}"
								title="Delete group"
								onclick={() => (toDelete = g)}
							>
								<Icon name="trash" />
							</button>
						</div>
					</div>

					{#if expanded}
						<GroupMembersTray group={g} />
					{/if}
				</li>
			{/each}
		</ul>
	{/if}
</section>

<Dialog
	bind:open={
		() => !!toDelete,
		(v) => {
			if (!v && !deleting) toDelete = null;
		}
	}
	alert
	title={toDelete ? `Delete group “${toDelete.name}”?` : 'Delete group?'}
	description="Removes this group and its memberships. Machines currently scoped to this group become private to their owners."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={deleting} onclick={() => (toDelete = null)}>
			Cancel
		</button>
		<button type="button" class="btn btn-des" disabled={deleting} onclick={confirmDelete}>
			{deleting ? 'Deleting…' : 'Delete group'}
		</button>
	{/snippet}
</Dialog>

<style>
	.composer {
		padding: 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.form-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 12px 16px;
	}
	.span-full {
		grid-column: 1 / -1;
	}
	.quota-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(120px, 100%), 1fr));
		gap: 10px 12px;
	}
	.group-list {
		display: flex;
		flex-direction: column;
	}
	.group-row {
		padding: 14px 0;
		border-top: 1px solid var(--border);
	}
	.group-row:first-child {
		padding-top: 0;
		border-top: 0;
	}
	.group-main {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		flex-wrap: wrap;
		gap: 12px;
	}
	.group-actions {
		flex: none;
	}
	.chev {
		display: inline-flex;
		transition: transform 140ms ease;
	}
	.chev.open {
		transform: rotate(180deg);
	}
	@media (prefers-reduced-motion: reduce) {
		.chev {
			transition: none;
		}
	}
</style>
