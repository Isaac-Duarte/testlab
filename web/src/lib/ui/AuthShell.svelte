<script lang="ts">
	// Centered single-card shell shared by auth routes (/login, /bootstrap, /invite, /reset-password).
	import type { Snippet } from 'svelte';
	import Logo from '#lib/shell/Logo.svelte';

	let {
		titleId,
		wide = false,
		children
	}: {
		titleId: string;
		wide?: boolean;
		children: Snippet;
	} = $props();
</script>

<main class="auth-shell" class:wide>
	<div class="auth-brand"><Logo /></div>
	<section class="card pad stack g-16" aria-labelledby={titleId}>
		{@render children()}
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
	.auth-shell.wide {
		max-width: 460px;
		margin: 8vh auto;
	}
	.auth-brand {
		display: flex;
		align-items: center;
		gap: 8px;
	}
	.auth-shell :global(.auth-heading) {
		font-size: var(--text-xl);
		line-height: 30px;
	}
</style>
