<script lang="ts">
	// Single-use password reset flow (`/reset-password#token=...`).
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
	let newPassword = $state('');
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
			newPassword.length >= MIN_PASSWORD_LEN &&
			newPassword === confirmPassword
	);

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (!canSubmit) return;
		busy = true;
		error = null;
		try {
			await authApi.confirmPasswordReset({
				token: token.trim(),
				new_password: newPassword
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

<svelte:head><title>Reset password · Testlab</title></svelte:head>

<AuthShell titleId="reset-title" wide>
	<div class="stack g-4">
		<h1 id="reset-title" class="auth-heading">Reset password</h1>
		<p class="sm muted">Choose a new password. Existing browser sessions will be signed out.</p>
	</div>

	<form class="stack g-14" onsubmit={submit}>
		{#if !hasFragmentToken}
			<div class="field">
				<label class="label" for="rp-token">Reset token</label>
				<input
					id="rp-token"
					class="input mono"
					type="password"
					autocomplete="off"
					required
					bind:value={token}
					placeholder="Paste the single-use reset token"
				/>
				<span class="help">Open the reset link directly to fill this automatically.</span>
			</div>
		{/if}

		<PasswordPairFields
			idPrefix="rp"
			bind:password={newPassword}
			bind:confirmPassword
			passwordLabel="New password"
			confirmLabel="Confirm new password"
		/>

		{#if error}
			<ErrorNote {error} context="Couldn’t reset password" />
		{/if}

		<div class="row g-8">
			<button type="submit" class="btn btn-pri" disabled={!canSubmit}>
				{busy ? 'Updating…' : 'Set new password'}
			</button>
			<a class="btn btn-gh" href="/login">Back to sign in</a>
		</div>
	</form>
</AuthShell>
