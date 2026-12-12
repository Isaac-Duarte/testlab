<script lang="ts">
	// Admin invites & password-reset links (GET/POST/DELETE /api/auth/invites).
	// Raw tokens are displayed once in a copyable `#token=...` fragment link.
	import { authApi } from '#lib/api/auth.js';
	import type { CreateInviteResponse } from '#lib/api/types/CreateInviteResponse.js';
	import type { InvitePurpose } from '#lib/api/types/InvitePurpose.js';
	import type { Role } from '#lib/api/types/Role.js';
	import type { UserInvite } from '#lib/api/types/UserInvite.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { invitesQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { resolveInviteUrl } from '#lib/domain/auth.js';
	import { dateTime, utcTitle } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	const invites = invitesQuery();

	let showForm = $state(false);
	let email = $state('');
	let role = $state<Role>('member');
	let purpose = $state<InvitePurpose>('invite');
	let expiresHours = $state(72);
	let creating = $state(false);
	let createError = $state<unknown>(null);
	let created = $state<CreateInviteResponse | null>(null);
	let revokingId = $state<string | null>(null);

	function statusOf(inv: UserInvite): 'active' | 'used' | 'expired' {
		if (inv.used_at) return 'used';
		if (Date.parse(inv.expires_at) <= Date.now()) return 'expired';
		return 'active';
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (creating || !email.trim()) return;
		creating = true;
		createError = null;
		try {
			created = await authApi.createInvite({
				email: email.trim(),
				role,
				purpose,
				expires_in_hours: Math.max(1, Math.min(720, Math.round(expiresHours)))
			});
			showForm = false;
			email = '';
			toasts.success(purpose === 'invite' ? 'Invite link created' : 'Password reset link created');
			void refresh(keys.invites);
			void refresh(['audit']);
		} catch (err) {
			createError = err;
		} finally {
			creating = false;
		}
	}

	async function revoke(inv: UserInvite) {
		revokingId = inv.id;
		const ok = await attempt(async () => {
			await authApi.revokeInvite(inv.id);
			return true;
		}, `Couldn’t revoke link for ${inv.email}`);
		revokingId = null;
		if (ok) {
			toasts.success('Link revoked');
			void refresh(keys.invites);
			void refresh(['audit']);
		}
	}

	async function copyLink(url: string) {
		try {
			await navigator.clipboard.writeText(url);
			toasts.success('Link copied');
		} catch {
			toasts.error(
				'Couldn’t copy link',
				'The browser blocked clipboard access.',
				'Select and copy the URL manually.'
			);
		}
	}
</script>

<section class="card clip-card" aria-labelledby="invites-t">
	<div class="pad between" style="padding-bottom:12px">
		<div>
			<h2 id="invites-t" class="sec-title">Invites and password resets</h2>
			<p class="sm muted" style="margin-top:2px">
				Single-use links with <code class="mono">#token=…</code> fragments.
			</p>
		</div>
		{#if !showForm}
			<button type="button" class="btn btn-pri btn-sm" onclick={() => (showForm = true)}>
				<Icon name="plus" size={15} />Create invite
			</button>
		{/if}
	</div>

	{#if created}
		{@const fullUrl = resolveInviteUrl(created.invite_url)}
		<div class="pad stack g-10" style="padding-top:0">
			<div class="note warn">
				<Icon name="warning" />
				<span>
					Shown once for <b class="semi">{created.invite.email}</b>. Share this link directly; it
					expires {dateTime(created.invite.expires_at)}.
				</span>
			</div>
			<div class="cmdbox">
				<div class="cmdbox-head">
					<span class="xs muted">
						{created.invite.purpose === 'invite' ? 'Invite link' : 'Password reset link'}
					</span>
					<div class="row g-6">
						<button
							type="button"
							class="btn btn-sm cmdbox-copy"
							onclick={() => void copyLink(fullUrl)}
						>
							<Icon name="clipboard" size={14} />Copy link
						</button>
						<button type="button" class="btn btn-gh btn-sm" onclick={() => (created = null)}>
							Dismiss
						</button>
					</div>
				</div>
				<pre class="cmd link-pre">{fullUrl}</pre>
			</div>
		</div>
	{/if}

	{#if showForm}
		<form class="pad stack g-12 invite-form" onsubmit={submit}>
			<div class="form-grid">
				<div class="field">
					<label class="label" for="inv-email">Email</label>
					<input
						id="inv-email"
						class="input"
						type="email"
						required
						bind:value={email}
						placeholder="person@example.com"
					/>
				</div>
				<div class="field">
					<label class="label" for="inv-purpose">Purpose</label>
					<select id="inv-purpose" class="input" bind:value={purpose}>
						<option value="invite">New account invite</option>
						<option value="password_reset">Password reset</option>
					</select>
				</div>
				<div class="field">
					<label class="label" for="inv-role">Role</label>
					<select
						id="inv-role"
						class="input"
						bind:value={role}
						disabled={purpose === 'password_reset'}
					>
						<option value="member">Member</option>
						<option value="admin">Admin</option>
					</select>
				</div>
				<div class="field">
					<label class="label" for="inv-hours">Expires in (hours)</label>
					<input
						id="inv-hours"
						class="input num"
						type="number"
						min="1"
						max="720"
						step="1"
						bind:value={expiresHours}
					/>
				</div>
			</div>
			{#if createError}
				<ErrorNote error={createError} context="Couldn’t create link" />
			{/if}
			<div class="row g-8">
				<button type="submit" class="btn btn-pri btn-sm" disabled={creating || !email.trim()}>
					{creating ? 'Creating…' : 'Create link'}
				</button>
				<button
					type="button"
					class="btn btn-gh btn-sm"
					disabled={creating}
					onclick={() => ((showForm = false), (createError = null))}
				>
					Cancel
				</button>
			</div>
		</form>
	{/if}

	{#if invites.isPending}
		<div class="pad stack g-10" style="padding-top:0" aria-busy="true">
			<Skeleton h="36px" />
		</div>
	{:else if invites.isError}
		<div class="pad" style="padding-top:0">
			<ErrorNote
				error={invites.error}
				context="Couldn’t load invites"
				onretry={() => invites.refetch()}
			/>
		</div>
	{:else if !invites.data || invites.data.length === 0}
		<p class="sm muted pad" style="padding-top:0">No invites yet. Create one to add people.</p>
	{:else}
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div class="scroll" tabindex="0" role="region" aria-label="Invites and password resets table">
			<div role="table" aria-label="Invites and password resets" style="min-width:640px">
				<div role="row" class="trow head inv-cols">
					<span role="columnheader">Email</span>
					<span role="columnheader">Type</span>
					<span role="columnheader">Status</span>
					<span role="columnheader">Expires</span>
					<span role="columnheader"><span class="sr-only">Actions</span></span>
				</div>
				{#each invites.data as inv (inv.id)}
					{@const st = statusOf(inv)}
					<div role="row" class="trow inv-cols">
						<div role="cell" class="min-0">
							<span class="semi wrap-any">{inv.email}</span>
						</div>
						<div role="cell" class="row g-6">
							<span class="chip">
								{inv.purpose === 'invite' ? 'Invite' : 'Password reset'}
							</span>
							{#if inv.purpose === 'invite'}
								<span class="chip {inv.role === 'admin' ? 'accent' : ''}">
									{inv.role === 'admin' ? 'Admin' : 'Member'}
								</span>
							{/if}
						</div>
						<div role="cell">
							{#if st === 'active'}
								<span class="chip ok"><StatusShape shape="circle" size={8} />Active</span>
							{:else if st === 'used'}
								<span class="chip"><StatusShape shape="square" size={8} />Used</span>
							{:else}
								<span class="chip warn"><StatusShape shape="triangle" size={8} />Expired</span>
							{/if}
						</div>
						<div role="cell" class="xs muted" title={utcTitle(inv.expires_at)}>
							{dateTime(inv.expires_at)}
						</div>
						<div role="cell" class="r">
							{#if st === 'active'}
								<button
									type="button"
									class="btn btn-red btn-sm"
									disabled={revokingId === inv.id}
									onclick={() => void revoke(inv)}
								>
									{revokingId === inv.id ? 'Revoking…' : 'Revoke'}
								</button>
							{/if}
						</div>
					</div>
				{/each}
			</div>
		</div>
	{/if}
</section>

<style>
	.invite-form {
		padding-top: 0;
		border-bottom: 1px solid var(--border);
	}
	.form-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
		gap: 12px;
	}
	.link-pre {
		user-select: all;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.inv-cols {
		grid-template-columns: minmax(190px, 1.8fr) 170px 100px 150px 90px;
	}
</style>
