<script lang="ts">
	// Synced CUA trajectory timeline for the session recording player.
	// Collapses cleanly (renders nothing) when a recording has 0 trajectory events so
	// legacy recordings remain visually unchanged.
	import type { TrajectoryEvent } from '#lib/api/cua.js';
	import { formatPlaybackTime } from '#lib/console/recording-player.js';
	import { recordingTrajectoryQuery } from '#lib/data/queries.svelte.js';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import {
		dispatchTrajectorySeek,
		findActiveTrajectorySeq,
		formatChangedRatio,
		trajectoryStatusLook
	} from './trajectory.js';

	let {
		recordingId,
		currentMs = 0,
		onseek = undefined,
		initialEvents = undefined
	}: {
		recordingId: string;
		currentMs?: number;
		onseek?: (offsetMs: number, event: TrajectoryEvent) => void;
		initialEvents?: TrajectoryEvent[];
	} = $props();

	const trajectoryQuery = recordingTrajectoryQuery(
		() => recordingId,
		() => initialEvents === undefined && !!recordingId
	);

	const events = $derived(initialEvents ?? trajectoryQuery.data ?? []);
	const activeSeq = $derived(findActiveTrajectorySeq(events, currentMs));

	function handleSelect(ev: TrajectoryEvent) {
		dispatchTrajectorySeek(ev, onseek);
	}
</script>

{#if events.length > 0}
	<section class="traj-panel" aria-label="Automation trajectory timeline">
		<div class="between traj-head">
			<div class="row g-8 min-0">
				<h3 class="traj-title">Trajectory</h3>
				<span class="count num">{events.length}</span>
			</div>
			<span class="xs muted">Click a step to seek playback</span>
		</div>

		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<ol class="plain traj-list" tabindex="0" aria-label="Trajectory steps">
			{#each events as ev, i (`${ev.seq}-${ev.ts_ms}-${i}`)}
				{@const isActive = activeSeq === ev.seq}
				{@const look = trajectoryStatusLook(ev)}
				{@const changePct = formatChangedRatio(ev.changed_ratio)}
				{@const timeLabel =
					ev.guac_offset_ms !== undefined ? formatPlaybackTime(ev.guac_offset_ms) : '--:--'}
				<li class="traj-item">
					<button
						type="button"
						class="traj-step"
						class:active={isActive}
						aria-current={isActive ? 'step' : undefined}
						onclick={() => handleSelect(ev)}
					>
						<span class="traj-time mono num">{timeLabel}</span>
						<span class="traj-body grow min-0">
							<span class="row g-6 traj-meta">
								<span class="chip mono">{ev.tool}</span>
								<StatusBadge {look} dense />
								{#if changePct}
									<span class="xs muted num">{changePct} changed</span>
								{/if}
							</span>
							{#if ev.intent}
								<span class="sm wrap-any traj-intent">{ev.intent}</span>
							{/if}
							{#if ev.error}
								<span class="xs err-text wrap-any traj-error">{ev.error}</span>
							{/if}
						</span>
					</button>
				</li>
			{/each}
		</ol>
	</section>
{/if}

<style>
	.traj-panel {
		border-top: 1px solid var(--border);
		background: var(--card);
		display: flex;
		flex-direction: column;
	}
	.traj-head {
		padding: 10px 14px;
		border-bottom: 1px solid var(--border);
		background: var(--muted);
	}
	.traj-title {
		font-size: 13px;
		font-family: var(--font-sans);
		letter-spacing: 0;
	}
	.traj-list {
		max-height: 320px;
		overflow-y: auto;
	}
	.traj-list:focus-visible {
		outline: 2px solid var(--ring);
		outline-offset: -2px;
	}
	.traj-item + .traj-item {
		border-top: 1px solid var(--border);
	}
	.traj-step {
		width: 100%;
		border: 0;
		border-left: 3px solid transparent;
		background: transparent;
		color: var(--foreground);
		font: inherit;
		text-align: left;
		display: flex;
		align-items: flex-start;
		gap: 12px;
		padding: 10px 14px 10px 11px;
		cursor: pointer;
		transition:
			background var(--duration-instant) var(--ease-standard),
			border-color var(--duration-instant) var(--ease-standard);
	}
	.traj-step:hover {
		background: var(--hover);
	}
	.traj-step.active {
		background: var(--accent);
		border-left-color: var(--primary);
	}
	.traj-step:focus-visible {
		outline: 2px solid var(--ring);
		outline-offset: -2px;
	}
	.traj-time {
		flex: none;
		min-width: 44px;
		padding-top: 2px;
		font-size: 12px;
		color: var(--muted-foreground);
	}
	.traj-step.active .traj-time {
		color: var(--foreground);
		font-weight: 600;
	}
	.traj-body {
		display: flex;
		flex-direction: column;
		gap: 4px;
	}
	.traj-meta {
		align-items: center;
	}
	.traj-intent {
		color: var(--foreground);
		line-height: 1.4;
	}
	.traj-error {
		line-height: 1.35;
	}
</style>
