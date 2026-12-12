<script lang="ts">
	// Paired new-password + confirm-password fields with live length and match validation.
	import { MIN_PASSWORD_LEN, passwordProblem } from '#lib/domain/auth.js';

	let {
		idPrefix,
		password = $bindable(''),
		confirmPassword = $bindable(''),
		passwordLabel = 'Password',
		confirmLabel = 'Confirm password'
	}: {
		idPrefix: string;
		password?: string;
		confirmPassword?: string;
		passwordLabel?: string;
		confirmLabel?: string;
	} = $props();

	const pwErr = $derived(password ? passwordProblem(password) : '');
	const matchErr = $derived(
		confirmPassword && confirmPassword !== password ? 'Passwords do not match.' : ''
	);
</script>

<div class="field">
	<label class="label" for="{idPrefix}-password">{passwordLabel}</label>
	<input
		id="{idPrefix}-password"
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
	<label class="label" for="{idPrefix}-confirm">{confirmLabel}</label>
	<input
		id="{idPrefix}-confirm"
		class="input {matchErr ? 'bad' : ''}"
		type="password"
		autocomplete="new-password"
		required
		bind:value={confirmPassword}
	/>
	{#if matchErr}<span class="help err">{matchErr}</span>{/if}
</div>
