<script lang="ts">
	// First-boot admin bootstrap flow (`/bootstrap#token=...`).
	// Reads the single-use token from `window.location.hash` (never path segments) and posts JSON.
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { authApi } from '#lib/api/auth.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import {
		clearFragmentToken,
		MIN_PASSWORD_LEN,
		parseFragmentToken,
		passwordProblem
	} from '#lib/domain/auth.js';
	import Logo from '#lib/shell/Logo.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';

	let token = $state('');
	let hasFragmentToken = $state(false);
	let email = $state('');
	let displayName = $state('');
	let password = $state('');
	let confirmPassword = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	onMount(() => {
		const fromHash = parseFragmentToken(window.location.hash);
		if (fromHash) {
			token = fromHash;
			hasFragmentToken = true;
			clearFragmentToken();
		}
	});

	const pwErr = $derived(password ? passwordProblem(password) : '');
	const matchErr = $derived(
		confirmPassword && confirmPassword !== password ? 'Passwords do not match.' : ''
	);
	const canSubmit = $derived(
		!busy &&
			token.trim().length > 0 &&
			email.trim().length > 0 &&
			password.length >= MIN_PASSWORD_LEN &&
			password === confirmPassword
	);

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (!canSubmit) return;
		busy = true;
		error = null;
		try {
			await authApi.bootstrap({
				token: token.trim(),
				email: email.trim(),
				...(displayName.trim() ? { display_name: displayName.trim() } : {}),
				password
			});
			await queryClient.invalidateQueries({ queryKey: keys.me });
			await queryClient.invalidateQueries({ queryKey: keys.authStatus });
			await goto('/', { replaceState: true });
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<svelte:head><title>Initial setup · Testlab</title></svelte:head>

<main class="auth-shell">
	<div class="auth-brand"><Logo /></div>

	<section class="card pad stack g-16" aria-labelledby="bootstrap-title">
		<div class="stack g-4">
			<h1 id="bootstrap-title" class="auth-heading">Create the initial admin account</h1>
			<p class="sm muted">Uses the one-time startup token printed by the server.</p>
		</div>

		<form class="stack g-14" onsubmit={submit}>
			{#if !hasFragmentToken}
				<div class="field">
					<label class="label" for="bs-token">Bootstrap token</label>
					<input
						id="bs-token"
						class="input mono"
						type="password"
						autocomplete="off"
						required
						bind:value={token}
						placeholder="Paste the one-time token"
					/>
					<span class="help">Open the startup link directly to fill this automatically.</span>
				</div>
			{/if}

			<div class="field">
				<label class="label" for="bs-email">Admin email</label>
				<input
					id="bs-email"
					class="input"
					type="email"
					autocomplete="username"
					required
					bind:value={email}
					placeholder="admin@example.com"
				/>
			</div>

			<div class="field">
				<label class="label" for="bs-name">Display name <span class="opt">(optional)</span></label>
				<input
					id="bs-name"
					class="input"
					type="text"
					autocomplete="name"
					bind:value={displayName}
					placeholder="Alex Rivera"
				/>
			</div>

			<div class="field">
				<label class="label" for="bs-password">Password</label>
				<input
					id="bs-password"
					class="input {pwErr ? 'bad' : ''}"
					type="password"
					autocomplete="new-password"
					required
					minlength={MIN_PASSWORD_LEN}
					bind:value={password}
				/>
				<span class="help {pwErr ? 'err' : ''}">
					{pwErr || `At least ${MIN_PASSWORD_LEN} characters.`}
				</span>
			</div>

			<div class="field">
				<label class="label" for="bs-confirm">Confirm password</label>
				<input
					id="bs-confirm"
					class="input {matchErr ? 'bad' : ''}"
					type="password"
					autocomplete="new-password"
					required
					bind:value={confirmPassword}
				/>
				{#if matchErr}<span class="help err">{matchErr}</span>{/if}
			</div>

			{#if error}
				<ErrorNote {error} context="Bootstrap failed" />
			{/if}

			<div class="row g-8">
				<button type="submit" class="btn btn-pri" disabled={!canSubmit}>
					{busy ? 'Creating admin…' : 'Create admin account'}
				</button>
				<a class="btn btn-gh" href="/login">Sign in instead</a>
			</div>
		</form>
	</section>
</main>

<style>
	.auth-shell {
		max-width: 460px;
		margin: 8vh auto;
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
</style>
