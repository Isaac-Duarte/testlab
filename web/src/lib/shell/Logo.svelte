<script lang="ts">
	let { animated = false }: { animated?: boolean } = $props();
	const clipId = $props.id();
</script>

<span class="logo-lockup" class:animated>
	<svg class="logo-mark" width="22" height="22" viewBox="0 0 32 32" aria-hidden="true">
		<defs>
			<clipPath id={clipId}>
				<rect x="4.25" y="4.75" width="23.5" height="19.5" rx="4.75" />
			</clipPath>
		</defs>
		<g clip-path="url(#{clipId})">
			<path
				class="wave-back"
				d="M4.25 16.2C8.1 18.1 12 18.1 16 16.2S23.9 14.3 27.75 16.2C31.6 18.1 35.5 18.1 39.5 16.2S47.4 14.3 51.25 16.2V25H4.25Z"
				fill="var(--primary)"
			/>
			<path
				class="wave-front"
				d="M4.25 16.6C8.1 14.6 12 14.6 16 16.6S23.9 18.6 27.75 16.6C31.6 14.6 35.5 14.6 39.5 16.6S47.4 18.6 51.25 16.6V25H4.25Z"
				fill="var(--primary)"
			/>
			<circle class="bubble b1" cx="20.5" cy="20.4" r="1.4" fill="var(--card)" />
			<circle class="bubble b2" cx="11" cy="21" r="0.9" fill="var(--card)" />
			<circle class="bubble b3" cx="15.8" cy="22.4" r="0.7" fill="var(--card)" />
		</g>
		<rect
			x="3"
			y="3.5"
			width="26"
			height="22"
			rx="6"
			fill="none"
			stroke="var(--foreground)"
			stroke-width="2.5"
		/>
		<path
			d="M11.5 29.25H20.5"
			stroke="var(--foreground)"
			stroke-width="2.5"
			stroke-linecap="round"
		/>
	</svg><span class="logo-word">testlab</span>
</span>

<style>
	.logo-lockup {
		display: inline-flex;
		align-items: center;
		gap: 8px;
	}
	.logo-mark {
		flex: none;
		display: block;
		pointer-events: none;
	}
	.logo-word {
		font-family: var(--font-display);
		font-weight: 650;
		font-stretch: 90%;
		font-size: 23px;
		line-height: 1;
		letter-spacing: -0.035em;
	}
	.wave-back {
		opacity: 0;
		transition: opacity var(--duration-base) var(--ease-snappy);
	}
	.bubble {
		transform-box: fill-box;
		transform-origin: center;
	}
	.b3 {
		opacity: 0;
	}
	.logo-lockup.animated .wave-front,
	.logo-lockup:hover .wave-front {
		animation: logo-wave 3.4s linear infinite;
	}
	.logo-lockup.animated .wave-back,
	.logo-lockup:hover .wave-back {
		opacity: 0.28;
		animation: logo-wave 4.8s linear infinite reverse;
	}
	.logo-lockup.animated .b1,
	.logo-lockup:hover .b1 {
		animation: logo-bubble-lg 2.8s ease-in-out infinite;
	}
	.logo-lockup.animated .b2,
	.logo-lockup:hover .b2 {
		animation: logo-bubble-sm 2.4s ease-in-out -1.1s infinite;
	}
	.logo-lockup.animated .b3,
	.logo-lockup:hover .b3 {
		animation: logo-bubble-xs 2.2s ease-in-out -0.6s infinite;
	}
	@keyframes logo-wave {
		from {
			transform: translateX(0);
		}
		to {
			transform: translateX(-23.5px);
		}
	}
	@keyframes logo-bubble-lg {
		0% {
			transform: translateY(1.8px) scale(0.85);
			opacity: 0;
		}
		20% {
			opacity: 1;
		}
		75% {
			opacity: 0.9;
		}
		100% {
			transform: translateY(-4.4px) scale(1.05);
			opacity: 0;
		}
	}
	@keyframes logo-bubble-sm {
		0% {
			transform: translateY(1.6px) scale(0.8);
			opacity: 0;
		}
		22% {
			opacity: 1;
		}
		75% {
			opacity: 0.85;
		}
		100% {
			transform: translateY(-4.8px) scale(1.05);
			opacity: 0;
		}
	}
	@keyframes logo-bubble-xs {
		0% {
			transform: translateY(0.8px) scale(0.7);
			opacity: 0;
		}
		25% {
			opacity: 0.85;
		}
		80% {
			opacity: 0.6;
		}
		100% {
			transform: translateY(-5.4px) scale(1);
			opacity: 0;
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.wave-front,
		.wave-back,
		.bubble {
			animation: none !important;
			transition: none;
		}
		.wave-back,
		.b3 {
			opacity: 0 !important;
		}
	}
</style>
