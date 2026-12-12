<script lang="ts">
	// Single-use invite acceptance flow (`/invite#token=...`).
	// Reads `#token=...` from `window.location.hash` and submits via POST JSON.
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { authApi } from '#lib/api/auth.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { clearFragmentToken, MIN_PASSWORD_LEN, parseFragmentToken } from '#lib/domain/auth.js';
	import AuthShell from '#lib/ui/AuthShell.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import PasswordPairFields from '#lib/ui/PasswordPairFields.svelte';

	let token = $state('');
	let hasFragmentToken = $state(false);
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

	const canSubmit = $derived(
		!busy &&
			token.trim().length > 0 &&
			password.length >= MIN_PASSWORD_LEN &&
			password === confirmPassword
	);

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (!canSubmit) return;
		busy = true;
		error = null;
		try {
			await authApi.acceptInvite({
				token: token.trim(),
				...(displayName.trim() ? { display_name: displayName.trim() } : {}),
				password
			});
			await queryClient.invalidateQueries({ queryKey: keys.me });
			await goto('/', { replaceState: true });
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<svelte:head><title>Accept invite · Testlab</title></svelte:head>

<AuthShell titleId="invite-title" wide>
	<div class="stack g-4">
		<h1 id="invite-title" class="auth-heading">Set up your account</h1>
		<p class="sm muted">Set a password to accept this single-use invite.</p>
	</div>

	<form class="stack g-14" onsubmit={submit}>
		{#if !hasFragmentToken}
			<div class="field">
				<label class="label" for="inv-token">Invite token</label>
				<input
					id="inv-token"
					class="input mono"
					type="password"
					autocomplete="off"
					required
					bind:value={token}
					placeholder="Paste the single-use invite token"
				/>
				<span class="help">Open the invite link directly to fill this automatically.</span>
			</div>
		{/if}

		<div class="field">
			<label class="label" for="inv-name">Display name <span class="opt">(optional)</span></label>
			<input
				id="inv-name"
				class="input"
				type="text"
				autocomplete="name"
				bind:value={displayName}
				placeholder="Dana Kim"
			/>
		</div>

		<PasswordPairFields idPrefix="inv" bind:password bind:confirmPassword />

		{#if error}
			<ErrorNote {error} context="Couldn’t accept invite" />
		{/if}

		<div class="row g-8">
			<button type="submit" class="btn btn-pri" disabled={!canSubmit}>
				{busy ? 'Creating account…' : 'Create account'}
			</button>
			<a class="btn btn-gh" href="/login">Sign in</a>
		</div>
	</form>
</AuthShell>
