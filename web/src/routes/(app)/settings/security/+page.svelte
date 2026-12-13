<script lang="ts">
	// User Security settings: password change, TOTP 2FA enrollment with client-side QR SVG,
	// single-use recovery codes, TOTP disable, and active session management.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { Tabs } from 'bits-ui';
	import { authApi } from '#lib/api/auth.js';
	import type { AuthSessionInfo } from '#lib/api/types/AuthSessionInfo.js';
	import type { TotpSetupResponse } from '#lib/api/types/TotpSetupResponse.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import { mySecurityQuery, sessionsQuery } from '#lib/data/queries.svelte.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { formatBase32Groups, MIN_PASSWORD_LEN, normalizeOtpInput } from '#lib/domain/auth.js';
	import { ago, dateTime, utcTitle } from '#lib/domain/format.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import PasswordPairFields from '#lib/ui/PasswordPairFields.svelte';
	import QrSvg from '#lib/ui/QrSvg.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	const security = mySecurityQuery();
	const sessions = sessionsQuery();

	type SecurityTab = 'account' | 'sessions';
	const TABS: readonly SecurityTab[] = ['account', 'sessions'];

	const activeTab = $derived.by<SecurityTab>(() => {
		const raw = page.url.searchParams.get('tab') as SecurityTab | null;
		return raw && TABS.includes(raw) ? raw : 'account';
	});

	function switchTab(next: string) {
		const t = next as SecurityTab;
		if (t === activeTab) return;
		const u = new URL(page.url.href);
		if (t === 'account') u.searchParams.delete('tab');
		else u.searchParams.set('tab', t);
		void goto(u, { replace: true, reset: false });
	}

	const sessionCount = $derived((sessions.data ?? []).length);

	// Password change state
	let currentPassword = $state('');
	let newPassword = $state('');
	let confirmPassword = $state('');
	let pwBusy = $state(false);
	let pwError = $state<unknown>(null);

	const canChangePw = $derived(
		!pwBusy &&
			currentPassword.length > 0 &&
			newPassword.length >= MIN_PASSWORD_LEN &&
			newPassword === confirmPassword
	);

	async function submitPassword(e: SubmitEvent) {
		e.preventDefault();
		if (!canChangePw) return;
		pwBusy = true;
		pwError = null;
		try {
			await authApi.changePassword({
				current_password: currentPassword,
				new_password: newPassword
			});
			currentPassword = '';
			newPassword = '';
			confirmPassword = '';
			toasts.success('Password updated', 'Other browser sessions were signed out.');
			void refresh(keys.sessions);
			void refresh(keys.security);
		} catch (err) {
			pwError = err;
		} finally {
			pwBusy = false;
		}
	}

	// TOTP enrollment state
	let setup = $state<TotpSetupResponse | null>(null);
	let setupBusy = $state(false);
	let confirmCode = $state('');
	let confirmBusy = $state(false);
	let totpError = $state<unknown>(null);
	let recoveryCodes = $state<string[] | null>(null);

	// TOTP disable dialog state
	let disableOpen = $state(false);
	let disablePassword = $state('');
	let disableCode = $state('');
	let disableBusy = $state(false);
	let disableError = $state<unknown>(null);

	async function startTotpSetup() {
		setupBusy = true;
		totpError = null;
		try {
			setup = await authApi.totpSetup();
			confirmCode = '';
		} catch (err) {
			totpError = err;
		} finally {
			setupBusy = false;
		}
	}

	async function confirmTotp(e: SubmitEvent) {
		e.preventDefault();
		if (confirmBusy || !confirmCode.trim()) return;
		confirmBusy = true;
		totpError = null;
		try {
			const res = await authApi.totpConfirm({ code: normalizeOtpInput(confirmCode) });
			recoveryCodes = res.recovery_codes;
			setup = null;
			confirmCode = '';
			toasts.success('Two-factor authentication enabled');
			void refresh(keys.security);
			void refresh(keys.sessions);
		} catch (err) {
			totpError = err;
		} finally {
			confirmBusy = false;
		}
	}

	async function disableTotp(e: SubmitEvent) {
		e.preventDefault();
		if (disableBusy || !disablePassword || !disableCode.trim()) return;
		disableBusy = true;
		disableError = null;
		try {
			await authApi.totpDisable({
				password: disablePassword,
				code: normalizeOtpInput(disableCode)
			});
			disableOpen = false;
			disablePassword = '';
			disableCode = '';
			recoveryCodes = null;
			toasts.success('Two-factor authentication disabled');
			void refresh(keys.security);
			void refresh(keys.sessions);
		} catch (err) {
			disableError = err;
		} finally {
			disableBusy = false;
		}
	}

	// Session revocation
	let revokingId = $state<string | null>(null);
	let revokingAll = $state(false);

	async function revokeOne(s: AuthSessionInfo) {
		revokingId = s.id;
		const ok = await attempt(async () => {
			await authApi.revokeSession(s.id);
			return true;
		}, 'Couldn’t revoke session');
		revokingId = null;
		if (ok) {
			if (s.current) {
				queryClient.clear();
				await goto('/login', { replaceState: true });
				return;
			}
			toasts.success('Session revoked');
			void refresh(keys.sessions);
		}
	}

	async function signOutOthers() {
		const others = (sessions.data ?? []).filter((s) => !s.current);
		if (others.length === 0) return;
		revokingAll = true;
		try {
			const ok = await attempt(async () => {
				const results = await Promise.allSettled(others.map((s) => authApi.revokeSession(s.id)));
				const failed = results.find((r): r is PromiseRejectedResult => r.status === 'rejected');
				if (failed) throw failed.reason;
				return true;
			}, 'Couldn’t sign out other sessions');
			if (ok) toasts.success('Other sessions signed out');
		} finally {
			revokingAll = false;
			void refresh(keys.sessions);
		}
	}

	async function signOutCurrent() {
		await attempt(() => authApi.logout(), 'Couldn’t sign out');
		queryClient.clear();
		await goto('/login', { replaceState: true });
	}
</script>

<svelte:head><title>Security · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<h1>Security</h1>
			<p class="lead">Password, two-factor authentication, and active browser sessions.</p>
		</div>
		<button type="button" class="btn btn-sec" onclick={() => void signOutCurrent()}>
			<Icon name="logout" size={16} />Sign out
		</button>
	</div>

	<div class="sec-tabs">
		<Tabs.Root value={activeTab} onValueChange={switchTab}>
			<Tabs.List class="tabs" aria-label="Security sections">
				<Tabs.Trigger class="tab" value="account">Account &amp; 2FA</Tabs.Trigger>
				<Tabs.Trigger class="tab" value="sessions">
					Active sessions
					{#if sessions.data && sessionCount > 0}
						<span class="count">{sessionCount}</span>
					{/if}
				</Tabs.Trigger>
			</Tabs.List>

			<Tabs.Content value="account" class="tab-panel stack g-20">
				{#if security.isPending}
					<div class="stack g-16" aria-busy="true">
						<Skeleton h="180px" r="10px" />
						<Skeleton h="180px" r="10px" />
					</div>
				{:else if security.isError}
					<ErrorNote
						error={security.error}
						context="Couldn’t load security settings"
						onretry={() => security.refetch()}
					/>
				{:else if security.data}
					{@const sec = security.data}

					{#if sec.has_password}
						<section
							class="card pad stack g-16 reveal-rise"
							style="--i:0"
							aria-labelledby="pw-heading"
						>
							<div class="stack g-4">
								<h2 id="pw-heading" class="sec-title">Password</h2>
								<p class="sm muted">Changing your password signs out all other browser sessions.</p>
							</div>

							<form class="stack g-12 narrow-form" onsubmit={submitPassword}>
								<div class="field">
									<label class="label" for="cur-pw">Current password</label>
									<input
										id="cur-pw"
										class="input"
										type="password"
										autocomplete="current-password"
										required
										bind:value={currentPassword}
									/>
								</div>
								<PasswordPairFields
									idPrefix="sec-pw"
									bind:password={newPassword}
									bind:confirmPassword
									passwordLabel="New password"
									confirmLabel="Confirm new password"
								/>
								{#if pwError}
									<ErrorNote error={pwError} context="Couldn’t change password" />
								{/if}
								<div class="row g-8">
									<button
										type="submit"
										class="btn {setup ? 'btn-sec' : 'btn-pri'}"
										disabled={!canChangePw}
									>
										{pwBusy ? 'Updating…' : 'Update password'}
									</button>
								</div>
							</form>
						</section>
					{/if}

					<section
						class="card pad stack g-16 reveal-rise"
						style="--i:{sec.has_password ? 1 : 0}"
						aria-labelledby="totp-heading"
					>
						<div class="between">
							<div class="stack g-4">
								<div class="row g-8">
									<h2 id="totp-heading" class="sec-title">Two-factor authentication</h2>
									<StatusBadge
										look={sec.totp_enabled
											? { tone: 'run', shape: 'circle', label: 'Enabled' }
											: { tone: 'stop', shape: 'square', label: 'Not enabled' }}
									/>
								</div>
								<p class="sm muted">
									{#if sec.totp_enabled}
										Authenticator app required on sign-in. {sec.recovery_codes_remaining} single-use recovery
										{sec.recovery_codes_remaining === 1 ? 'code' : 'codes'} remaining.
									{:else}
										Add a TOTP authenticator app for a second sign-in factor.
									{/if}
								</p>
							</div>
							{#if sec.totp_enabled}
								<button
									type="button"
									class="btn btn-red outlined btn-sm"
									onclick={() => {
										disableError = null;
										disablePassword = '';
										disableCode = '';
										disableOpen = true;
									}}
								>
									Disable 2FA…
								</button>
							{:else if !setup && sec.has_password}
								<button
									type="button"
									class="btn btn-sec"
									disabled={setupBusy}
									onclick={() => void startTotpSetup()}
								>
									<Icon name="shield" size={16} />{setupBusy ? 'Preparing…' : 'Set up 2FA'}
								</button>
							{/if}
						</div>

						{#if !sec.has_password && !sec.totp_enabled}
							<p class="sm muted">Two-factor authentication applies to local password accounts.</p>
						{/if}

						{#if totpError}
							<ErrorNote error={totpError} context="Two-factor setup failed" />
						{/if}

						{#if setup}
							<div class="totp-setup tray-in">
								<QrSvg value={setup.otpauth_uri} size={192} label="Authenticator setup QR code" />
								<div class="stack g-12 min-0 grow">
									<p class="sm">
										Scan this QR code in your authenticator app, or enter the secret manually:
									</p>
									<div class="cmdbox">
										<div class="cmdbox-head">
											<span class="xs muted">Manual key</span>
											<CopyButton
												text={setup.secret_base32}
												toastLabel="Secret key"
												class="btn btn-sm cmdbox-copy"
											/>
										</div>
										<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
										<pre
											class="cmd"
											tabindex="0"
											role="region"
											aria-label="Manual authenticator key">{formatBase32Groups(
												setup.secret_base32
											)}</pre>
									</div>

									<form class="row g-8 align-end" onsubmit={confirmTotp}>
										<div class="field" style="flex:1 1 180px">
											<label class="label" for="confirm-totp">6-digit code</label>
											<input
												id="confirm-totp"
												class="input mono"
												type="text"
												inputmode="numeric"
												autocomplete="one-time-code"
												required
												bind:value={confirmCode}
												placeholder="123456"
											/>
										</div>
										<button
											type="submit"
											class="btn btn-pri"
											disabled={confirmBusy || !confirmCode.trim()}
										>
											{confirmBusy ? 'Confirming…' : 'Confirm'}
										</button>
										<button
											type="button"
											class="btn btn-gh"
											disabled={confirmBusy}
											onclick={() => ((setup = null), (totpError = null))}
										>
											Cancel
										</button>
									</form>
								</div>
							</div>
						{/if}

						{#if recoveryCodes}
							<div class="stack g-12 recovery-box tray-in">
								<div class="between">
									<span class="semi">Save these recovery codes</span>
									<div class="row g-6">
										<CopyButton
											text={recoveryCodes.join('\n')}
											toastLabel="Recovery codes"
											label="Copy all"
											class="btn btn-sec btn-sm"
										/>
										<button
											type="button"
											class="btn btn-gh btn-sm"
											onclick={() => (recoveryCodes = null)}
										>
											Done
										</button>
									</div>
								</div>
								<div class="note warn">
									<Icon name="warning" />
									<span>
										Shown once. Each code works a single time if you lose your authenticator app.
									</span>
								</div>
								<div class="recovery-grid">
									{#each recoveryCodes as code (code)}
										<code class="mono recovery-code">{code}</code>
									{/each}
								</div>
							</div>
						{/if}
					</section>
				{/if}
			</Tabs.Content>

			<Tabs.Content value="sessions" class="tab-panel">
				<section
					class="card clip-card reveal-rise"
					style="--i:0"
					aria-labelledby="sessions-heading"
				>
					<div class="pad between" style="padding-bottom:12px">
						<div>
							<h2 id="sessions-heading" class="sec-title">Active sessions</h2>
							<p class="sm muted" style="margin-top:2px">
								Signed-in browsers. Revoking a session closes open consoles immediately.
							</p>
						</div>
						{#if (sessions.data?.filter((s) => !s.current).length ?? 0) > 0}
							<button
								type="button"
								class="btn btn-sec btn-sm"
								disabled={revokingAll}
								onclick={() => void signOutOthers()}
							>
								{revokingAll ? 'Signing out…' : 'Sign out other sessions'}
							</button>
						{/if}
					</div>

					{#if sessions.isPending}
						<div class="pad stack g-10" style="padding-top:0" aria-busy="true">
							<Skeleton h="40px" />
							<Skeleton h="40px" />
						</div>
					{:else if sessions.isError}
						<div class="pad" style="padding-top:0">
							<ErrorNote
								error={sessions.error}
								context="Couldn’t load sessions"
								onretry={() => sessions.refetch()}
							/>
						</div>
					{:else if !sessions.data || sessions.data.length === 0}
						<p class="sm muted pad" style="padding-top:0">No local browser sessions.</p>
					{:else}
						<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
						<div class="scroll" tabindex="0" role="region" aria-label="Active sessions table">
							<div role="table" aria-label="Active sessions" style="min-width:560px">
								<div role="row" class="trow head session-cols">
									<span role="columnheader">Session</span>
									<span role="columnheader">Last active</span>
									<span role="columnheader">Expires</span>
									<span role="columnheader"><span class="sr-only">Action</span></span>
								</div>
								{#each sessions.data as s (s.id)}
									<div role="row" class="trow session-cols">
										<div role="cell" class="row g-8">
											<span class="mono sm">{s.id.slice(0, 8)}</span>
											{#if s.current}<span class="chip ok">Current</span>{/if}
										</div>
										<div role="cell" class="sm muted" title={utcTitle(s.last_seen_at)}>
											{ago(s.last_seen_at, clock.now.getTime())}
										</div>
										<div role="cell" class="sm muted" title={utcTitle(s.expires_at)}>
											{dateTime(s.expires_at)}
										</div>
										<div role="cell" class="r">
											<button
												type="button"
												class="btn btn-red btn-sm"
												disabled={revokingId === s.id}
												onclick={() => void revokeOne(s)}
											>
												{revokingId === s.id ? 'Revoking…' : s.current ? 'Sign out' : 'Revoke'}
											</button>
										</div>
									</div>
								{/each}
							</div>
						</div>
					{/if}
				</section>
			</Tabs.Content>
		</Tabs.Root>
	</div>
</div>

<Dialog
	bind:open={disableOpen}
	alert
	title="Disable two-factor authentication?"
	description="Enter your password and a valid authenticator or recovery code to turn off 2FA."
>
	<form id="disable-totp-form" class="stack g-12" onsubmit={disableTotp}>
		<div class="field">
			<label class="label" for="dis-pw">Password</label>
			<input
				id="dis-pw"
				class="input"
				type="password"
				autocomplete="current-password"
				required
				bind:value={disablePassword}
			/>
		</div>
		<div class="field">
			<label class="label" for="dis-code">6-digit code or recovery code</label>
			<input
				id="dis-code"
				class="input mono"
				type="text"
				autocomplete="one-time-code"
				required
				bind:value={disableCode}
			/>
		</div>
		{#if disableError}
			<ErrorNote error={disableError} context="Couldn’t disable 2FA" />
		{/if}
	</form>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={disableBusy}
			onclick={() => (disableOpen = false)}
		>
			Cancel
		</button>
		<button
			type="submit"
			form="disable-totp-form"
			class="btn btn-des"
			disabled={disableBusy || !disablePassword || !disableCode.trim()}
		>
			{disableBusy ? 'Disabling…' : 'Disable 2FA'}
		</button>
	{/snippet}
</Dialog>

<style>
	.sec-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
	.narrow-form {
		max-width: 420px;
	}
	.totp-setup {
		display: flex;
		flex-wrap: wrap;
		gap: 20px;
		align-items: flex-start;
		padding: 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.align-end {
		align-items: flex-end;
	}
	.recovery-box {
		padding: 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
	}
	.recovery-grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(140px, 1fr));
		gap: 8px;
	}
	.recovery-code {
		padding: 6px 10px;
		border-radius: var(--radius-sm);
		background: var(--muted);
		text-align: center;
		font-size: 13px;
		user-select: all;
	}
	.session-cols {
		grid-template-columns: minmax(160px, 1.3fr) 130px 180px 100px;
	}
</style>
