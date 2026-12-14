<script lang="ts">
	// Visual preview thumbnail on MachineCard: live screenshot or clean state illustration.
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
		<div class="fill" style:height="{pct ?? 30}%"></div>
		{#if pct !== null}<span class="num pct">{pct}%</span>{/if}
	{:else if tone === 'run'}
		{#if screenshot.url}
			<img class="pv-img" src={screenshot.url} alt="" />
		{:else if terminal}
			<div class="term">
				<span style="width:48%"></span>
				<span style="width:74%"></span>
				<span style="width:60%"></span>
				<span style="width:36%" class="prompt"></span>
			</div>
		{:else}
			<div class="win">
				<div class="bar"></div>
				<div class="line" style="width:62%"></div>
				<div class="line" style="width:44%"></div>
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
	}
	.pv-run-linux {
		background: var(--os-linux-soft);
	}
	.pv-run-mac {
		background: var(--os-macos-soft);
	}
	.pv-run-term {
		background: var(--console-background);
	}
	.pv-busy {
		background: var(--status-busy-soft);
	}
	.fill {
		position: absolute;
		inset: auto 0 0 0;
		background: color-mix(in srgb, var(--status-busy) 24%, transparent);
		border-top: 2px solid var(--status-busy);
		transition: height 280ms var(--ease-standard);
	}
	.pct {
		position: relative;
		font-size: 20px;
		font-weight: 600;
		color: var(--status-busy-text);
	}
	.term {
		width: 78%;
		display: flex;
		flex-direction: column;
		gap: 8px;
	}
	.term span {
		height: 5px;
		border-radius: 2px;
		background: color-mix(in srgb, var(--console-foreground) 32%, transparent);
	}
	.term .prompt {
		background: var(--console-status-running);
		opacity: 0.85;
	}
	.win,
	.win2 {
		position: absolute;
		border-radius: 5px;
		background: var(--card);
		border: 1px solid var(--border);
	}
	.win {
		left: 14px;
		top: 14px;
		width: 48%;
		height: 60px;
		padding: 16px 8px 8px;
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
	.win .bar {
		position: absolute;
		inset: 0 0 auto 0;
		height: 11px;
		border-bottom: 1px solid var(--border);
		background: var(--muted);
		border-radius: 4px 4px 0 0;
	}
	.win .line {
		height: 5px;
		border-radius: 2px;
		background: var(--muted);
	}
	.win2 {
		right: 14px;
		top: 28px;
		width: 34%;
		height: 52px;
		opacity: 0.72;
	}
	.task {
		position: absolute;
		inset: auto 0 0 0;
		height: 14px;
		background: color-mix(in srgb, var(--card) 85%, transparent);
		border-top: 1px solid var(--border);
	}
	@media (prefers-reduced-motion: reduce) {
		.fill {
			transition: none;
		}
	}
</style>
