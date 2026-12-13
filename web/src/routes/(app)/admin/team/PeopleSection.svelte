<script lang="ts">
	// People and quotas table on the Admin Team page: inline role/quota editing,
	// offboarding (disable/enable), admin TOTP reset, and one-time password-reset link issuance.
	import { authApi } from '#lib/api/auth.js';
	import type { CreateInviteResponse } from '#lib/api/types/CreateInviteResponse.js';
	import type { Role } from '#lib/api/types/Role.js';
	import type { User } from '#lib/api/types/User.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { getSession, machinesQuery, usersQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { updateTeamUser } from '#lib/data/team-actions.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { resolveInviteUrl } from '#lib/domain/auth.js';
	import { quotaUse } from '#lib/domain/capacity.js';
	import { dateTime, gb, initials } from '#lib/domain/format.js';
	import { ALL_ROLES, roleDescription, roleLabel } from '#lib/domain/roles.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';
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
	const machines = machinesQuery();

	let editing = $state<string | null>(null);
	let draft = $state<Draft>({ role: 'member', vcpus: 0, ramGb: 0, diskGb: 0, running: 0 });
	let saving = $state(false);

	let confirmDisable = $state<User | null>(null);
	let confirmResetTotp = $state<User | null>(null);
	let actionBusy = $state(false);
	let resetLink = $state<CreateInviteResponse | null>(null);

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

	async function saveRequest(u: User, req: Parameters<typeof updateTeamUser>[1]) {
		saving = true;
		const r = await updateTeamUser(u, req, () => void saveRequest(u, req));
		saving = false;
		if (r && editing === u.id) editing = null;
	}

	function save(u: User) {
		const req = {
			role: u.id === session.me.id ? undefined : draft.role,
			quota: {
				max_vcpus: Math.round(draft.vcpus),
				max_memory_mib: Math.round(draft.ramGb * 1024),
				max_disk_gib: Math.round(draft.diskGb),
				max_running: Math.round(draft.running)
			}
		};
		void saveRequest(u, req);
	}

	async function doDisable(u: User) {
		actionBusy = true;
		const res = await attempt(
			() => authApi.disableUser(u.id),
			`Couldn’t disable ${u.display_name}`
		);
		actionBusy = false;
		if (res) {
			confirmDisable = null;
			toasts.success(`${u.display_name} disabled`, 'Sessions and API tokens were revoked.');
			void refresh(keys.users);
			void refresh(['audit']);
		}
	}

	async function doEnable(u: User) {
		const res = await attempt(() => authApi.enableUser(u.id), `Couldn’t enable ${u.display_name}`);
		if (res) {
			toasts.success(`${u.display_name} enabled`);
			void refresh(keys.users);
			void refresh(['audit']);
		}
	}

	async function doResetTotp(u: User) {
		actionBusy = true;
		const res = await attempt(
			() => authApi.adminResetTotp(u.id),
			`Couldn’t reset 2FA for ${u.display_name}`
		);
		actionBusy = false;
		if (res) {
			confirmResetTotp = null;
			toasts.success(`2FA reset for ${u.display_name}`);
			void refresh(['audit']);
		}
	}

	async function issuePasswordReset(u: User) {
		const res = await attempt(
			() => authApi.adminResetPassword(u.id),
			`Couldn’t create password reset link for ${u.display_name}`
		);
		if (res) {
			resetLink = res;
			toasts.success(`Password reset link created for ${u.display_name}`);
			void refresh(keys.invites);
			void refresh(['audit']);
		}
	}

	function userMenu(u: User): MenuItem[] {
		const self = u.id === session.me.id;
		const items: MenuItem[] = [
			{ label: 'Edit role and quota', run: () => edit(u) },
			{ label: 'Create password reset link', run: () => void issuePasswordReset(u) },
			{ label: 'Reset 2FA…', run: () => (confirmResetTotp = u) }
		];
		if (!self) {
			if (u.disabled) {
				items.push({
					label: 'Enable account',
					sep: true,
					run: () => void doEnable(u)
				});
			} else {
				items.push({
					label: 'Disable account…',
					aside: 'revokes sessions',
					red: true,
					sep: true,
					run: () => (confirmDisable = u)
				});
			}
		}
		return items;
	}

	const usage = (u: User) => quotaUse((machines.data ?? []).filter((m) => m.owner_id === u.id));
	const isNew = (u: User) => Date.now() - Date.parse(u.created_at) < 7 * 86_400_000;
	const peopleMinWidth = 220 + 130 + 4 * 84 + 160 + 6 * 12 + 2 * 16;
</script>

<section class="card clip-card" aria-labelledby="people-t">
	<div class="pad section-head">
		<h2 id="people-t" class="sec-title">People and quotas</h2>
		<p class="sm muted sub-note">
			RAM and vCPU count running machines; disk counts non-archived machines. Admins have no quota.
		</p>
	</div>

	{#if resetLink}
		{@const fullUrl = resolveInviteUrl(resetLink.invite_url)}
		<div class="pad stack g-10 body-pad tray-in">
			<div class="note warn">
				<Icon name="warning" />
				<span>
					Single-use password reset link for <b class="semi">{resetLink.invite.email}</b>. Expires
					{dateTime(resetLink.invite.expires_at)}.
				</span>
			</div>
			<div class="cmdbox">
				<div class="cmdbox-head">
					<span class="xs muted">Password reset link</span>
					<div class="row g-6">
						<CopyButton
							text={fullUrl}
							toastLabel="Link"
							label="Copy link"
							class="btn btn-sm cmdbox-copy"
						/>
						<button type="button" class="btn btn-gh btn-sm" onclick={() => (resetLink = null)}>
							Dismiss
						</button>
					</div>
				</div>
				<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
				<pre
					class="cmd reset-pre"
					tabindex="0"
					role="region"
					aria-label="Password reset link">{fullUrl}</pre>
			</div>
		</div>
	{/if}

	{#if users.isPending}
		<div class="pad stack g-12 body-pad" aria-busy="true">
			{#each [1, 2, 3] as i (i)}<Skeleton h="36px" />{/each}
		</div>
	{:else if users.isError}
		<div class="pad body-pad">
			<ErrorNote
				error={users.error}
				context="Couldn’t load people"
				onretry={() => users.refetch()}
			/>
		</div>
	{:else}
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div class="scroll" tabindex="0" role="region" aria-label="People and quotas table">
			<div role="table" aria-label="People and quotas" style:min-width="{peopleMinWidth}px">
				<div role="row" class="trow head people-cols">
					<span role="columnheader">Person</span>
					<span role="columnheader">Role</span>
					<span role="columnheader" class="r">vCPU</span>
					<span role="columnheader" class="r">RAM</span>
					<span role="columnheader" class="r">Disk</span>
					<span role="columnheader" class="r">Running</span>
					<span role="columnheader"><span class="sr-only">Actions</span></span>
				</div>
				{#each users.data as u (u.id)}
					{@const use = usage(u)}
					{@const admin = u.role === 'admin'}
					{@const self = u.id === session.me.id}
					<div role="row" class="trow people-cols person-row" class:editing-row={editing === u.id}>
						<div role="cell" class="person-cell">
							<span class="avatar" aria-hidden="true">{initials(u.display_name)}</span>
							<div class="min-0">
								<div class="semi row g-6">
									{u.display_name}
									{#if self}<span class="chip">You</span>{/if}
									{#if u.disabled}<span class="chip warn">Disabled</span>{/if}
									{#if isNew(u) && !u.disabled}<span class="chip accent">New</span>{/if}
								</div>
								<div class="xs muted wrap-any">{u.login}</div>
								{#if u.groups.length > 0}
									<div class="row g-4" style="flex-wrap:wrap;margin-top:3px">
										{#each u.groups as g (g.group_id)}
											<span class="chip xs">{g.group_name}</span>
										{/each}
									</div>
								{/if}
							</div>
						</div>
						{#if editing === u.id}
							<div role="cell">
								<label class="sr-only" for="role-{u.id}">Role for {u.display_name}</label>
								<select id="role-{u.id}" class="input sm" bind:value={draft.role} disabled={self}>
									{#each ALL_ROLES as r (r)}
										<option value={r}>{roleLabel(r)}</option>
									{/each}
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
										disabled={draft.role === 'admin' || draft.role === 'viewer'}
										bind:value={draft[k]}
									/>
								</div>
							{/each}
							<div role="cell" class="edit-actions">
								<button
									type="button"
									class="btn btn-pri btn-sm"
									disabled={saving}
									onclick={() => void save(u)}
								>
									{saving ? 'Saving…' : 'Save'}
								</button>
								<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = null)}>
									Cancel
								</button>
							</div>
						{:else}
							<div role="cell">
								<span class="chip {admin ? 'accent' : ''}" title={roleDescription(u.role)}>
									{roleLabel(u.role)}
								</span>
							</div>
							{#each [[`${u.quota.max_vcpus}`, `${use.vcpus} in use`], [gb(u.quota.max_memory_mib), `${gb(use.memoryMib)} in use`], [`${u.quota.max_disk_gib} GB`, `${use.diskGib} GB in use`], [`${u.quota.max_running}`, `${use.running} running`]] as [limit, used], i (i)}
								<div role="cell" class="r num">
									<span class:muted={admin || u.role === 'viewer'}>
										{admin ? 'No limit' : u.role === 'viewer' ? 'Read-only' : limit}
									</span>
									<div class="xs muted">{used}</div>
								</div>
							{/each}
							<div role="cell" class="r row g-4" style="justify-content:flex-end">
								<button
									type="button"
									class="btn btn-gh btn-sm"
									aria-label="Edit {u.display_name}’s role and quota"
									onclick={() => edit(u)}
								>
									Edit
								</button>
								<Menu label="Actions for {u.display_name}" items={userMenu(u)} />
							</div>
						{/if}
					</div>
				{/each}
			</div>
		</div>
		{#if editing === session.me.id}
			<p class="xs muted edit-hint">You can’t change your own role. Ask another admin.</p>
		{:else if editing && draft.role === 'admin'}
			<p class="xs muted edit-hint">
				Admins have no quota. Change the role to Operator or Member to set limits.
			</p>
		{:else if editing && draft.role === 'viewer'}
			<p class="xs muted edit-hint">
				Viewers have read-only access and can’t create or control machines.
			</p>
		{:else if editing}
			<p class="xs muted edit-hint">
				{roleLabel(draft.role)}: {roleDescription(draft.role)}
			</p>
		{/if}
	{/if}
</section>

<Dialog
	bind:open={
		() => !!confirmDisable,
		(v) => {
			if (!v && !actionBusy) confirmDisable = null;
		}
	}
	alert
	title={confirmDisable ? `Disable ${confirmDisable.display_name}?` : 'Disable account?'}
	description="Blocks sign-in immediately, revokes all active browser sessions, closes open consoles, and invalidates API tokens."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={actionBusy}
			onclick={() => (confirmDisable = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={actionBusy}
			onclick={() => confirmDisable && void doDisable(confirmDisable)}
		>
			{actionBusy ? 'Disabling…' : 'Disable account'}
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={
		() => !!confirmResetTotp,
		(v) => {
			if (!v && !actionBusy) confirmResetTotp = null;
		}
	}
	alert
	title={confirmResetTotp ? `Reset 2FA for ${confirmResetTotp.display_name}?` : 'Reset 2FA?'}
	description="Clears their authenticator secret and recovery codes so they can sign in with password only and re-enroll."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={actionBusy}
			onclick={() => (confirmResetTotp = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={actionBusy}
			onclick={() => confirmResetTotp && void doResetTotp(confirmResetTotp)}
		>
			{actionBusy ? 'Resetting…' : 'Reset 2FA'}
		</button>
	{/snippet}
</Dialog>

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
	.reset-pre {
		user-select: all;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.people-cols {
		grid-template-columns: minmax(220px, 2fr) 130px repeat(4, minmax(84px, 1fr)) 160px;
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
