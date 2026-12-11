<script lang="ts">
	// Sign-in page: built-in local email/password login, pre-2FA TOTP/recovery challenge,
	// and optional OIDC SSO button driven by `GET /api/auth/status`.
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { authApi, OIDC_LOGIN_URL } from '#lib/api/auth.js';
	import { authStatusQuery } from '#lib/data/queries.svelte.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { normalizeOtpInput } from '#lib/domain/auth.js';
	import Logo from '#lib/shell/Logo.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const status = authStatusQuery();

	let email = $state('');
	let password = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	// Pre-2FA challenge state returned when TOTP is enabled on the account.
	let challengeToken = $state<string | null>(null);
	let otpCode = $state('');

	const nextTarget = $derived.by(() => {
		const raw = page.url.searchParams.get('next');
		if (raw && raw.startsWith('/') && !raw.startsWith('//')) return raw;
		return '/';
	});

	async function completeLogin() {
		await queryClient.invalidateQueries({ queryKey: keys.me });
		await queryClient.invalidateQueries({ queryKey: keys.authStatus });
		await goto(nextTarget, { replaceState: true });
	}

	async function submitPassword(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		busy = true;
		error = null;
		try {
			const res = await authApi.login({ email: email.trim(), password });
			if (res.totp_required && res.challenge_token) {
				challengeToken = res.challenge_token;
				otpCode = '';
				password = '';
				return;
			}
			await completeLogin();
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	async function submitTotp(e: SubmitEvent) {
		e.preventDefault();
		if (busy || !challengeToken) return;
		busy = true;
		error = null;
		try {
			await authApi.verifyTotp({
				challenge_token: challengeToken,
				code: normalizeOtpInput(otpCode)
			});
			await completeLogin();
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	function backToPassword() {
		challengeToken = null;
		otpCode = '';
		error = null;
	}
</script>

<svelte:head><title>Sign in · Testlab</title></svelte:head>

<main class="auth-shell">
	<div class="auth-brand">
		<Logo />
	</div>

	<section class="card pad stack g-16" aria-labelledby="login-title">
		{#if status.isPending}
			<div class="stack g-12" aria-busy="true">
				<Skeleton w="160px" h="28px" />
				<Skeleton h="40px" />
				<Skeleton h="40px" />
			</div>
		{:else if status.isError}
			<h1 id="login-title" class="auth-heading">Sign in</h1>
			<ErrorNote
				error={status.error}
				context="Couldn’t check sign-in options"
				onretry={() => status.refetch()}
			/>
		{:else if status.data}
			{@const cfg = status.data}
			{#if cfg.bootstrap_required}
				<h1 id="login-title" class="auth-heading">Initial setup required</h1>
				<p class="sm muted">
					No accounts exist yet. Open the one-time bootstrap link printed at server startup to
					create the first admin account.
				</p>
				<div class="row g-8">
					<a class="btn btn-pri" href="/bootstrap">Open setup</a>
				</div>
			{:else if challengeToken}
				<div class="stack g-4">
					<h1 id="login-title" class="auth-heading">Two-factor verification</h1>
					<p class="sm muted">
						Enter the 6-digit code from your authenticator app or a recovery code.
					</p>
				</div>

				<form class="stack g-14" onsubmit={submitTotp}>
					<div class="field">
						<label class="label" for="totp-code">Verification code</label>
						<input
							id="totp-code"
							class="input mono"
							type="text"
							inputmode="text"
							autocomplete="one-time-code"
							required
							bind:value={otpCode}
							placeholder="123456 or recovery code"
						/>
					</div>

					{#if error}
						<ErrorNote {error} context="Verification failed" />
					{/if}

					<div class="row g-8">
						<button type="submit" class="btn btn-pri" disabled={busy || !otpCode.trim()}>
							{busy ? 'Verifying…' : 'Verify and sign in'}
						</button>
						<button type="button" class="btn btn-gh" disabled={busy} onclick={backToPassword}>
							Back
						</button>
					</div>
				</form>
			{:else}
				<div class="stack g-4">
					<h1 id="login-title" class="auth-heading">Sign in</h1>
					<p class="sm muted">Invite-only access. Ask an admin if you need an account.</p>
				</div>

				{#if cfg.local_enabled}
					<form class="stack g-14" onsubmit={submitPassword}>
						<div class="field">
							<label class="label" for="login-email">Email</label>
							<input
								id="login-email"
								class="input"
								type="email"
								autocomplete="username"
								required
								bind:value={email}
								placeholder="name@example.com"
							/>
						</div>

						<div class="field">
							<label class="label" for="login-password">Password</label>
							<input
								id="login-password"
								class="input"
								type="password"
								autocomplete="current-password"
								required
								bind:value={password}
							/>
						</div>

						{#if error}
							<ErrorNote {error} context="Couldn’t sign in" />
						{/if}

						<button type="submit" class="btn btn-pri" disabled={busy || !email.trim() || !password}>
							{busy ? 'Signing in…' : 'Sign in'}
						</button>
					</form>
				{/if}

				{#if cfg.oidc_enabled}
					{#if cfg.local_enabled}
						<div class="auth-divider"><span class="xs muted">or</span></div>
					{/if}
					<a class="btn {cfg.local_enabled ? 'btn-sec' : 'btn-pri'}" href={OIDC_LOGIN_URL}>
						<Icon name="lock" size={16} />
						Sign in with {cfg.oidc_provider_name || 'SSO'}
					</a>
				{/if}

				{#if !cfg.local_enabled && !cfg.oidc_enabled && cfg.cloudflare_access_enabled}
					<p class="sm muted">
						Sign in required. Open Testlab through Cloudflare Access, or reload to sign in again.
					</p>
					<button type="button" class="btn btn-pri" onclick={() => window.location.reload()}>
						Reload to sign in
					</button>
				{/if}
			{/if}
		{/if}
	</section>
</main>

<style>
	.auth-shell {
		max-width: 440px;
		margin: 10vh auto;
		padding: 0 16px;
		display: flex;
		flex-direction: column;
		gap: 20px;
	}
	.auth-brand {
		display: flex;
		align-items: center;
		gap: 8px;
	}
	.auth-heading {
		font-size: var(--text-xl);
		line-height: 30px;
	}
	.auth-divider {
		display: flex;
		align-items: center;
		gap: 12px;
	}
	.auth-divider::before,
	.auth-divider::after {
		content: '';
		flex: 1;
		height: 1px;
		background: var(--border);
	}
</style>
