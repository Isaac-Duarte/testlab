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

<div class="auth-backdrop" aria-hidden="true">
	<div class="auth-grid"></div>
	<div class="auth-vignette"></div>
	<div class="auth-sheen"></div>
</div>

<main class="auth-shell" class:wide>
	<div class="auth-brand"><Logo animated /></div>
	<section class="card pad stack g-16 auth-card" aria-labelledby={titleId}>
		{@render children()}
	</section>
</main>

<style>
	.auth-backdrop {
		position: fixed;
		inset: 0;
		z-index: 0;
		overflow: hidden;
		pointer-events: none;
	}
	.auth-grid {
		position: absolute;
		inset: 0;
		background-image: radial-gradient(
			color-mix(in srgb, var(--foreground) 17%, transparent) 1px,
			transparent 1px
		);
		background-size: 24px 24px;
		background-position: center top;
		-webkit-mask-image: radial-gradient(ellipse 76% 66% at 50% 38%, #000 18%, transparent 82%);
		mask-image: radial-gradient(ellipse 76% 66% at 50% 38%, #000 18%, transparent 82%);
	}
	.auth-vignette {
		position: absolute;
		inset: 0;
		background:
			radial-gradient(
				ellipse 62% 44% at 50% 18%,
				color-mix(in srgb, var(--foreground) 5.5%, transparent),
				transparent 72%
			),
			radial-gradient(
				ellipse 90% 80% at 50% 50%,
				transparent 48%,
				color-mix(in srgb, var(--background) 85%, transparent) 100%
			);
	}
	.auth-sheen {
		position: absolute;
		inset: -20% -50%;
		background: linear-gradient(
			112deg,
			transparent 38%,
			color-mix(in srgb, var(--foreground) 3.5%, transparent) 46%,
			color-mix(in srgb, var(--foreground) 6.5%, transparent) 50%,
			color-mix(in srgb, var(--foreground) 3.5%, transparent) 54%,
			transparent 62%
		);
		transform: translateX(-28%);
		animation: auth-sheen-sweep 16s var(--ease-standard) infinite alternate;
		will-change: transform;
	}

	.auth-shell {
		position: relative;
		z-index: 1;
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
		animation: auth-rise 380ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) both;
	}
	.auth-card {
		box-shadow: var(--shadow-md);
		animation: auth-card-rise 440ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)) 50ms both;
	}
	.auth-shell :global(.auth-heading) {
		font-size: var(--text-xl);
		line-height: 30px;
	}

	@keyframes auth-sheen-sweep {
		from {
			transform: translateX(-26%);
		}
		to {
			transform: translateX(26%);
		}
	}

	@keyframes auth-rise {
		from {
			opacity: 0;
			transform: translateY(8px);
		}
		to {
			opacity: 1;
			transform: translateY(0);
		}
	}

	@keyframes auth-card-rise {
		from {
			opacity: 0;
			transform: translateY(14px) scale(0.985);
		}
		to {
			opacity: 1;
			transform: translateY(0) scale(1);
		}
	}

	@media (prefers-reduced-motion: reduce) {
		.auth-sheen {
			animation: none;
			opacity: 0;
		}
		.auth-brand,
		.auth-card {
			animation: none;
		}
	}
</style>
