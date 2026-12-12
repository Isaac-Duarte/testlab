<script lang="ts">
	// In-browser `.guac` session recording player built on guacamole-common-js's
	// `Guacamole.SessionRecording`. Supports play/pause, timeline scrubbing, custom playback
	// speeds (0.5x, 1x, 2x, 4x), responsive canvas scaling, and `.guac` download.
	import { api } from '#lib/api/client.js';
	import type { ConsoleRecording } from '#lib/api/types/ConsoleRecording.js';
	import TrajectoryTimeline from '#lib/components/cua/TrajectoryTimeline.svelte';
	import Guacamole, { type SessionRecording } from '#lib/console/guacamole.js';
	import {
		advancePlaybackPosition,
		clampSeekPosition,
		computeFitScale,
		formatPlaybackTime,
		PLAYBACK_SPEEDS,
		type PlaybackSpeed
	} from '#lib/console/recording-player.js';
	import { dateTime, diskSize, utcTitle } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Spinner from '#lib/ui/Spinner.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';

	let {
		recording,
		onclose
	}: {
		recording: ConsoleRecording;
		onclose: () => void;
	} = $props();

	let stage = $state<HTMLDivElement>();
	let loading = $state(true);
	let error = $state<unknown>(null);
	let playing = $state(false);
	let positionMs = $state(0);
	let durationMs = $state(0);
	let speed = $state<PlaybackSpeed>(1);

	let player: SessionRecording | null = null;
	let speedTimer: ReturnType<typeof setInterval> | undefined;
	let lastSpeedTick = 0;
	let seeking = false;
	let speedGen = 0;

	function stopSpeedLoop() {
		speedGen += 1;
		seeking = false;
		if (speedTimer !== undefined) {
			clearInterval(speedTimer);
			speedTimer = undefined;
		}
	}

	function scaleDisplay() {
		if (!player || !stage) return;
		const display = player.getDisplay();
		const w = display.getWidth();
		const h = display.getHeight();
		if (!w || !h) return;
		display.scale(computeFitScale(stage.clientWidth, stage.clientHeight, w, h));
	}

	function startCustomSpeedLoop() {
		stopSpeedLoop();
		const p = player;
		if (!p || durationMs <= 0) return;
		p.pause();
		playing = true;
		lastSpeedTick = Date.now();
		const gen = ++speedGen;
		seeking = false;
		speedTimer = setInterval(() => {
			if (!player || !playing || gen !== speedGen) {
				stopSpeedLoop();
				return;
			}
			if (seeking) return;
			const now = Date.now();
			const elapsed = now - lastSpeedTick;
			lastSpeedTick = now;
			const next = advancePlaybackPosition(positionMs, elapsed, speed, durationMs);
			positionMs = next.position;
			seeking = true;
			player.seek(next.position, () => {
				if (gen === speedGen) seeking = false;
			});
			if (next.ended) {
				playing = false;
				stopSpeedLoop();
			}
		}, 100);
	}

	function togglePlay() {
		const p = player;
		if (!p || loading || error) return;
		if (playing) {
			stopSpeedLoop();
			p.pause();
			playing = false;
			return;
		}
		if (positionMs >= durationMs && durationMs > 0) {
			positionMs = 0;
			p.seek(0);
		}
		if (speed === 1) {
			p.play();
		} else {
			startCustomSpeedLoop();
		}
	}

	function setSpeed(next: PlaybackSpeed) {
		speed = next;
		const p = player;
		if (!p || !playing) return;
		if (next === 1) {
			stopSpeedLoop();
			p.play();
		} else {
			startCustomSpeedLoop();
		}
	}

	function scrub(raw: number) {
		const p = player;
		if (!p) return;
		const target = clampSeekPosition(raw, durationMs);
		positionMs = target;
		if (playing && speed !== 1) {
			lastSpeedTick = Date.now();
		}
		p.seek(target);
	}

	function seekToOffset(raw: number) {
		if (player && durationMs > 0) {
			scrub(raw);
			return;
		}
		const target = Math.max(0, Math.round(Number.isFinite(raw) ? raw : 0));
		positionMs = target;
		player?.seek(target);
	}

	function handleKeydown(e: KeyboardEvent) {
		if (
			e.target instanceof HTMLInputElement ||
			e.target instanceof HTMLButtonElement ||
			e.target instanceof HTMLAnchorElement
		)
			return;
		if (e.code === 'Space') {
			e.preventDefault();
			togglePlay();
		}
	}

	$effect(() => {
		const host = stage;
		const recId = recording.id;
		if (!host || !recId) return;

		const ac = new AbortController();
		let disposed = false;
		let localPlayer: SessionRecording | null = null;
		let ro: ResizeObserver | undefined;

		loading = true;
		error = null;
		playing = false;
		positionMs = 0;
		durationMs = 0;
		stopSpeedLoop();

		void (async () => {
			try {
				const blob = await api.recordingBlob(recId, ac.signal);
				if (disposed) return;

				const sr = new Guacamole.SessionRecording(blob, 100);
				localPlayer = sr;
				player = sr;

				const display = sr.getDisplay();
				const el = display.getElement();
				host.replaceChildren(el);
				display.onresize = () => scaleDisplay();

				sr.onprogress = (dur) => {
					if (disposed) return;
					durationMs = dur;
				};
				sr.onload = () => {
					if (disposed) return;
					durationMs = sr.getDuration();
					loading = false;
					// Render the opening frame immediately so the player isn't blank while paused.
					sr.seek(0, () => {
						if (!disposed) scaleDisplay();
					});
				};
				sr.onerror = (msg) => {
					if (disposed) return;
					loading = false;
					error = new Error(msg || 'Recording data could not be decoded.');
				};
				sr.onplay = () => {
					if (!disposed) playing = true;
				};
				sr.onpause = () => {
					if (!disposed && speedTimer === undefined) playing = false;
				};
				sr.onseek = (pos) => {
					if (!disposed && speedTimer === undefined) positionMs = pos;
				};

				if (typeof ResizeObserver !== 'undefined') {
					ro = new ResizeObserver(() => scaleDisplay());
					ro.observe(host);
				}
			} catch (e) {
				if (disposed || ac.signal.aborted) return;
				loading = false;
				error = e;
			}
		})();

		return () => {
			disposed = true;
			ac.abort();
			stopSpeedLoop();
			ro?.disconnect();
			if (localPlayer) {
				localPlayer.pause();
				localPlayer.abort();
				localPlayer.onload = null;
				localPlayer.onerror = null;
				localPlayer.onplay = null;
				localPlayer.onpause = null;
				localPlayer.onseek = null;
				localPlayer.onprogress = null;
				localPlayer.getDisplay().getElement().remove();
			}
			if (player === localPlayer) player = null;
		};
	});
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions, a11y_no_noninteractive_tabindex -->
<section
	class="card player-card"
	aria-label="Session recording player"
	tabindex="0"
	onkeydown={handleKeydown}
>
	<div class="player-head">
		<div class="row g-8 min-0">
			<span class="chip">{recording.protocol.toUpperCase()}</span>
			<span class="sm" title={utcTitle(recording.started_at)}>
				{dateTime(recording.started_at)}
			</span>
			<span class="sm muted num">{diskSize(recording.size_bytes)}</span>
			{#if recording.capped}<span class="chip warn">
					<StatusShape shape="triangle" size={8} />Size limit reached
				</span>{/if}
		</div>
		<div class="row g-6">
			<a class="btn btn-gh btn-sm" href={api.recordingStreamUrl(recording.id, true)} download>
				<Icon name="download" size={14} />Download .guac
			</a>
			<button type="button" class="btn btn-gh btn-sm" onclick={onclose} aria-label="Close player">
				<Icon name="x" size={15} />Close
			</button>
		</div>
	</div>

	<div class="player-stage">
		<div class="canvas-host" bind:this={stage}></div>
		{#if loading}
			<div class="stage-overlay" role="status">
				<Spinner size={22} />
				<span class="sm">Loading recording…</span>
			</div>
		{:else if error}
			<div class="stage-overlay">
				<div style="max-width:440px">
					<ErrorNote {error} context="Couldn’t load recording" />
				</div>
			</div>
		{/if}
	</div>

	<div class="controls" role="toolbar" aria-label="Playback controls">
		<button
			type="button"
			class="btn btn-pri btn-sm"
			disabled={loading || !!error}
			onclick={togglePlay}
			aria-label={playing ? 'Pause recording' : 'Play recording'}
		>
			<Icon name={playing ? 'pause' : 'play'} size={14} />{playing ? 'Pause' : 'Play'}
		</button>

		<span class="time mono num">
			{formatPlaybackTime(positionMs)} / {formatPlaybackTime(durationMs)}
		</span>

		<input
			type="range"
			class="scrubber"
			min={0}
			max={Math.max(durationMs, 1)}
			value={positionMs}
			disabled={loading || !!error || durationMs <= 0}
			aria-label="Recording timeline"
			oninput={(e) => scrub(Number(e.currentTarget.value))}
		/>

		<div class="speeds" role="group" aria-label="Playback speed">
			{#each PLAYBACK_SPEEDS as s (s)}
				<button
					type="button"
					class="btn btn-gh btn-sm speed-btn"
					class:active={speed === s}
					aria-pressed={speed === s}
					disabled={loading || !!error}
					onclick={() => setSpeed(s)}
				>
					{s}×
				</button>
			{/each}
		</div>
	</div>

	<TrajectoryTimeline recordingId={recording.id} currentMs={positionMs} onseek={seekToOffset} />
</section>

<style>
	.player-card {
		overflow: hidden;
		display: flex;
		flex-direction: column;
	}
	.player-head {
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 12px;
		flex-wrap: wrap;
		padding: 10px 14px;
		border-bottom: 1px solid var(--border);
	}
	.player-stage {
		position: relative;
		background: var(--console-background);
		min-height: 360px;
		height: 460px;
		display: flex;
		align-items: center;
		justify-content: center;
		overflow: hidden;
	}
	@media (max-width: 760px) {
		.player-stage {
			min-height: 220px;
			height: clamp(220px, 45dvh, 340px);
		}
	}
	.canvas-host {
		position: absolute;
		inset: 0;
		display: flex;
		align-items: center;
		justify-content: center;
	}
	.stage-overlay {
		position: relative;
		z-index: 2;
		display: flex;
		align-items: center;
		gap: 10px;
		color: var(--console-foreground);
		padding: 16px;
	}
	.controls {
		display: flex;
		align-items: center;
		gap: 10px;
		flex-wrap: wrap;
		padding: 10px 14px;
		border-top: 1px solid var(--border);
		background: var(--card);
	}
	.time {
		font-size: 12.5px;
		color: var(--muted-foreground);
		white-space: nowrap;
	}
	.scrubber {
		flex: 1;
		min-width: 160px;
		accent-color: var(--primary);
		cursor: pointer;
	}
	.speeds {
		display: inline-flex;
		align-items: center;
		gap: 2px;
	}
	.speed-btn {
		padding: 3px 7px;
		font-size: 12px;
		font-variant-numeric: tabular-nums;
	}
	.speed-btn.active {
		background: var(--accent);
		color: var(--accent-foreground);
		font-weight: 600;
	}
</style>
