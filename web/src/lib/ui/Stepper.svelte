<script lang="ts">
	// Wizard header. Completed steps are links back; steps ahead aren't clickable until the
	// current one is valid. On a phone it's one row: numbered dots, and only the current
	// step's label with "Step n of N" (the other labels stay for screen readers).
	import Icon from './Icon.svelte';

	let {
		steps,
		current,
		ongo
	}: { steps: { label: string; sub: string }[]; current: number; ongo: (n: number) => void } =
		$props();
</script>

<ol aria-label="Steps" class="plain stepper">
	{#each steps as s, i (s.label)}
		{@const n = i + 1}
		{@const done = n < current}
		{@const cur = n === current}
		<li aria-current={cur ? 'step' : undefined}>
			{#if i > 0}<span aria-hidden="true" class="line" class:filled={n <= current}>
					<span class="line-fill"></span>
				</span>{/if}
			<button
				type="button"
				disabled={!done}
				onclick={() => ongo(n)}
				class="step {done ? 'done' : cur ? 'cur' : ''}"
			>
				<span class="dot">
					{#if done}<span class="dot-check"><Icon name="check" size={15} stroke={2.6} /></span><span
							class="sr-only"
						>
							Done:
						</span>{:else}{n}{/if}
				</span>
				<span class="stack step-text" style="line-height:1.3">
					<span
						class="step-label"
						style="color:{n <= current ? 'var(--foreground)' : 'var(--muted-foreground)'}"
					>
						{s.label}
					</span>
					<span class="xs muted wide">{done ? s.sub : cur ? 'In progress' : 'Not started'}</span>
					{#if cur}<span class="xs muted narrow">Step {n} of {steps.length}</span>{/if}
				</span>
			</button>
		</li>
	{/each}
</ol>

<style>
	.stepper {
		display: flex;
		gap: 10px;
		align-items: center;
		flex-wrap: wrap;
	}
	li {
		display: flex;
		gap: 10px;
		align-items: center;
		flex: 1 1 180px;
	}
	.line {
		position: relative;
		flex: 0 1 36px;
		height: 2px;
		border-radius: 2px;
		background: var(--border);
		overflow: hidden;
	}
	.line-fill {
		display: block;
		width: 100%;
		height: 100%;
		background: var(--primary);
		transform: scaleX(0);
		transform-origin: left center;
		transition: transform var(--t-slow) var(--ease-spring);
	}
	.line.filled .line-fill {
		transform: scaleX(1);
	}
	.step {
		display: flex;
		gap: 10px;
		align-items: center;
		border: 0;
		background: none;
		padding: 4px;
		border-radius: 8px;
		font: inherit;
		color: inherit;
		text-align: left;
		cursor: default;
		transition:
			background var(--duration-fast) var(--ease-snappy),
			transform var(--duration-instant) var(--ease-snappy);
	}
	.step.done {
		cursor: pointer;
	}
	.step.done:hover {
		background: var(--hover);
	}
	.step.done:active {
		transform: scale(0.985);
	}
	.step-label {
		font-weight: 600;
		font-size: 14px;
		transition: color var(--duration-fast) var(--ease-snappy);
	}
	.dot {
		width: 28px;
		height: 28px;
		border-radius: 9999px;
		display: grid;
		place-items: center;
		flex: none;
		font-weight: 700;
		font-size: 13px;
		background: var(--card);
		color: var(--muted-foreground);
		border: 1.5px solid var(--input);
		transition:
			background var(--t-mid) var(--ease-spring),
			color var(--duration-fast) var(--ease-snappy),
			border-color var(--t-mid) var(--ease-spring),
			box-shadow var(--t-mid) var(--ease-spring);
	}
	.dot-check {
		display: grid;
		place-items: center;
		animation: step-check-in var(--t-mid) var(--ease-spring) both;
	}
	.done .dot {
		background: var(--primary);
		color: var(--primary-foreground);
		border: 0;
	}
	.cur .dot {
		color: var(--primary);
		border: 2px solid var(--primary);
		box-shadow: 0 0 0 4px var(--accent);
		animation: step-halo 2.4s ease-in-out infinite;
	}
	@keyframes step-check-in {
		from {
			opacity: 0;
			transform: scale(0.55);
		}
		to {
			opacity: 1;
			transform: scale(1);
		}
	}
	@keyframes step-halo {
		0%,
		100% {
			box-shadow: 0 0 0 4px var(--accent);
		}
		50% {
			box-shadow: 0 0 0 6px color-mix(in srgb, var(--primary) 16%, transparent);
		}
	}
	.narrow {
		display: none;
	}
	@media (prefers-reduced-motion: reduce) {
		.line-fill,
		.step,
		.step-label,
		.dot {
			transition: none;
		}
		.dot-check,
		.cur .dot {
			animation: none;
		}
		.step.done:active {
			transform: none;
		}
	}
	@media (max-width: 640px) {
		.stepper {
			flex-wrap: nowrap;
			gap: 6px;
		}
		li {
			flex: none;
			gap: 6px;
		}
		li[aria-current='step'] {
			flex: 1 1 auto;
			min-width: 0;
		}
		.line {
			flex: 0 0 14px;
		}
		.wide {
			display: none;
		}
		.narrow {
			display: inline;
		}
		/* Other steps: the dot only (the label stays for screen readers). */
		li:not([aria-current='step']) .step-text {
			position: absolute;
			width: 1px;
			height: 1px;
			overflow: hidden;
			clip: rect(0 0 0 0);
			white-space: nowrap;
		}
	}
</style>
