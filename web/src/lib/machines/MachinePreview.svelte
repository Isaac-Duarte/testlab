<script lang="ts">
	// Visual preview thumbnail on MachineCard: sketches a running desktop or terminal,
	// shows fill progress while busy, or an icon for stopped/archived/error states.
	import type { OsKind } from '#lib/domain/catalog.js';
	import type { Tone } from '#lib/domain/status.js';
	import Icon from '#lib/ui/Icon.svelte';
	import { createLiveScreenshot } from './screenshot.svelte.js';

	let {
		busy,
		archived,
		hibernated = false,
		tone,
		terminal,
		kind,
		pct,
		machineId = '',
		live = false
	}: {
		busy: boolean;
		archived: boolean;
		hibernated?: boolean;
		tone: Tone;
		terminal: boolean;
		kind: OsKind;
		pct: number | null;
		machineId?: string;
		live?: boolean;
	} = $props();

	let container = $state<HTMLDivElement | undefined>(undefined);
	const screenshot = createLiveScreenshot({
		machineId: () => machineId,
		enabled: () => live && !busy && tone === 'run',
		intervalMs: 30_000,
		element: () => container
	});

	const pvClass = $derived(
		busy
			? 'pv-busy'
			: archived
				? 'pv-arch'
				: tone === 'run'
					? `pv-run-${terminal ? 'term' : kind}`
					: `pv-${tone}`
	);
</script>

<div bind:this={container} aria-hidden="true" class="pv {pvClass}">
	{#if busy}
		<div class="fill" style:height="{pct ?? 30}%">
			<svg
				class="wave wave-back"
				viewBox="0 0 240 16"
				preserveAspectRatio="none"
				aria-hidden="true"
			>
				<path d="M0,8 Q30,3 60,8 T120,8 T180,8 T240,8 L240,16 L0,16 Z" />
			</svg>
			<svg
				class="wave wave-front"
				viewBox="0 0 240 16"
				preserveAspectRatio="none"
				aria-hidden="true"
			>
				<path d="M0,8 Q30,13 60,8 T120,8 T180,8 T240,8 L240,16 L0,16 Z" />
				<path class="wave-crest" d="M0,8 Q30,13 60,8 T120,8 T180,8 T240,8" fill="none" />
			</svg>
		</div>
		{#if pct !== null}<span class="num pct">{pct}%</span>{/if}
	{:else if tone === 'run'}
		{#if screenshot.url}
			<img class="pv-img" src={screenshot.url} alt="" />
		{:else if terminal}
			<div class="term-scan"></div>
			<div class="term">
				<span class="t1"></span><span class="t2"></span><span class="t3"></span><span class="t4"
				></span><span class="t5-row"><span class="t5"></span><span class="cursor"></span></span>
			</div>
		{:else}
			<div class="win">
				<div class="bar"></div>
				<div class="line l1"></div>
				<div class="line l2"></div>
			</div>
			<div class="win2"></div>
			<div class="task"></div>
		{/if}
	{:else if tone === 'err'}
		<Icon name="warning" size={24} />
	{:else if archived}
		<Icon name="archive" size={24} />
	{:else if hibernated}
		<Icon name="moon" size={24} />
	{:else}
		<Icon name="stop" size={22} />
	{/if}
</div>

<style>
	.pv {
		height: 124px;
		border-radius: 8px;
		position: relative;
		overflow: hidden;
		border: 1px solid var(--border);
		background: var(--muted);
		display: grid;
		place-items: center;
		color: var(--muted-foreground);
		pointer-events: none;
	}
	.pv-img {
		position: absolute;
		inset: 0;
		width: 100%;
		height: 100%;
		object-fit: cover;
		object-position: top center;
		display: block;
	}
	.pv-arch {
		background: repeating-linear-gradient(
			135deg,
			var(--muted) 0 10px,
			color-mix(in srgb, var(--muted) 70%, var(--card)) 10px 20px
		);
	}
	.pv-err {
		background: var(--status-error-soft);
		color: var(--status-error);
	}
	.pv-pause {
		background: var(--status-paused-soft);
		color: var(--status-paused-text);
	}
	.pv-run-win {
		background: var(--os-windows-soft);
		--tint: var(--os-windows);
	}
	.pv-run-linux {
		background: var(--os-linux-soft);
		--tint: var(--os-linux);
	}
	.pv-run-mac {
		background: var(--os-macos-soft);
		--tint: var(--os-macos);
	}
	.pv-run-term {
		background: var(--console-background);
	}
	.win {
		position: absolute;
		left: 14px;
		top: 14px;
		width: 46%;
		height: 58px;
		border-radius: 5px;
		background: var(--card);
		box-shadow: var(--shadow-sm);
		transition:
			transform 320ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)),
			box-shadow 320ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1));
	}
	.win .bar {
		height: 9px;
		border-radius: 5px 5px 0 0;
		background: var(--tint);
	}
	.win .line {
		margin: 8px 8px 0;
		height: 5px;
		border-radius: 3px;
		background: var(--muted);
	}
	.win .l1 {
		width: 60%;
	}
	.win .l2 {
		width: 40%;
	}
	.win2 {
		position: absolute;
		right: 16px;
		top: 32px;
		width: 34%;
		height: 48px;
		border-radius: 5px;
		background: var(--card);
		opacity: 0.85;
		box-shadow: var(--shadow-sm);
		transition:
			transform 340ms var(--ease-spring, cubic-bezier(0.22, 1, 0.36, 1)),
			opacity 240ms var(--ease-standard);
	}
	.task {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		height: 16px;
		background: color-mix(in srgb, var(--foreground) 14%, transparent);
		transition: background-color 240ms var(--ease-standard);
	}
	:global(.machine-card:hover) .win {
		transform: translate(-3px, -4px) scale(1.02);
		box-shadow: var(--shadow-md);
	}
	:global(.machine-card:hover) .win2 {
		transform: translate(4px, 2px) scale(0.985);
		opacity: 0.96;
	}
	:global(.machine-card:hover) .task {
		background: color-mix(in srgb, var(--foreground) 18%, transparent);
	}
	.term-scan {
		position: absolute;
		left: 0;
		right: 0;
		top: -32px;
		height: 32px;
		background: linear-gradient(
			180deg,
			transparent 0%,
			color-mix(in srgb, var(--console-status-running) 10%, transparent) 50%,
			transparent 100%
		);
		animation: term-scan 5.5s linear infinite;
	}
	.term {
		position: absolute;
		inset: 12px 14px;
		display: flex;
		flex-direction: column;
		gap: 7px;
	}
	.term > span:not(.t5-row),
	.term .t5 {
		height: 5px;
		border-radius: 2px;
		background: color-mix(in srgb, var(--console-foreground) 45%, transparent);
	}
	.term .t1 {
		width: 46%;
		background: var(--console-status-running);
	}
	.term .t2 {
		width: 72%;
		animation: term-shimmer 4.2s ease-in-out infinite;
	}
	.term .t3 {
		width: 64%;
		animation: term-shimmer 4.2s ease-in-out 0.9s infinite;
	}
	.term .t4 {
		width: 30%;
	}
	.term .t5-row {
		display: flex;
		align-items: center;
		gap: 5px;
	}
	.term .t5 {
		width: 48%;
		background: var(--console-status-running);
	}
	.term .cursor {
		width: 6px;
		height: 9px;
		border-radius: 1px;
		background: var(--console-foreground-strong);
		flex: none;
		animation: term-blink 1.1s steps(2, start) infinite;
	}
	.fill {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		background: color-mix(in srgb, var(--primary) 22%, var(--muted));
		transition: height var(--duration-slow) var(--ease-standard);
	}
	.wave {
		position: absolute;
		left: 0;
		bottom: calc(100% - 1px);
		width: 200%;
		height: 11px;
		display: block;
	}
	.wave-back {
		animation: pv-wave-rev 6.5s linear infinite;
	}
	.wave-back path {
		fill: color-mix(in srgb, var(--primary) 12%, transparent);
	}
	.wave-front {
		animation: pv-wave 4.2s linear infinite;
	}
	.wave-front path {
		fill: color-mix(in srgb, var(--primary) 22%, var(--muted));
	}
	.wave-front .wave-crest {
		fill: none;
		stroke: color-mix(in srgb, var(--primary) 34%, transparent);
		stroke-width: 1.25;
		vector-effect: non-scaling-stroke;
	}
	.pct {
		position: absolute;
		left: 12px;
		top: 10px;
		z-index: 2;
		font: 600 22px/1 var(--font-display);
		color: var(--foreground);
	}
	@keyframes term-blink {
		0%,
		49% {
			opacity: 1;
		}
		50%,
		100% {
			opacity: 0;
		}
	}
	@keyframes term-scan {
		from {
			transform: translateY(0);
		}
		to {
			transform: translateY(156px);
		}
	}
	@keyframes term-shimmer {
		0%,
		100% {
			opacity: 1;
		}
		50% {
			opacity: 0.65;
		}
	}
	@keyframes pv-wave {
		from {
			transform: translateX(0);
		}
		to {
			transform: translateX(-50%);
		}
	}
	@keyframes pv-wave-rev {
		from {
			transform: translateX(-50%);
		}
		to {
			transform: translateX(0);
		}
	}
	@media (prefers-reduced-motion: reduce) {
		.term-scan,
		.term .t2,
		.term .t3,
		.term .cursor,
		.wave-back,
		.wave-front {
			animation: none;
		}
		.term-scan {
			display: none;
		}
		.term .cursor {
			opacity: 1;
		}
		:global(.machine-card:hover) .win,
		:global(.machine-card:hover) .win2 {
			transform: none;
		}
	}
</style>
