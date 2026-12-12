<script lang="ts">
	// Server-backed job log viewer shared by CreatingView and JobProgress.
	// Refetches under a stable query key whenever `job.updated_at` advances.
	import type { Job } from '#lib/api/types/Job.js';
	import { jobLogQuery } from '#lib/data/queries.svelte.js';

	let {
		job,
		fetchLimit = 50,
		maxLines = 12,
		maxHeight = '200px',
		live = 'off',
		ariaLabel,
		labelledBy,
		fallbackLines = [],
		autoScroll = false
	}: {
		job: Job | undefined;
		fetchLimit?: number;
		maxLines?: number;
		maxHeight?: string;
		live?: 'polite' | 'off';
		ariaLabel?: string;
		labelledBy?: string;
		fallbackLines?: readonly { at: string; message: string }[];
		autoScroll?: boolean;
	} = $props();

	const log = jobLogQuery(
		() => job?.id,
		() => fetchLimit,
		() => !!job
	);

	let lastLogJobId: string | undefined;
	let lastLogTick: string | undefined;
	$effect(() => {
		const jid = job?.id;
		const tick = job?.updated_at;
		if (jid !== lastLogJobId) {
			lastLogJobId = jid;
			lastLogTick = tick;
			return;
		}
		if (tick && lastLogTick !== undefined && tick !== lastLogTick) {
			void log.refetch();
		}
		lastLogTick = tick;
	});

	const lines = $derived((log.data ?? fallbackLines).slice(-maxLines));

	const clock = (iso: string) =>
		new Date(iso).toLocaleTimeString(undefined, {
			hour: '2-digit',
			minute: '2-digit',
			second: '2-digit',
			hour12: false
		});

	let logEl = $state<HTMLElement>();
	$effect(() => {
		if (!autoScroll) return;
		void lines.length;
		if (logEl) logEl.scrollTop = logEl.scrollHeight;
	});
</script>

<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div
	bind:this={logEl}
	class="cmd job-log-box"
	role="log"
	aria-live={live}
	tabindex="0"
	aria-label={ariaLabel}
	aria-labelledby={labelledBy}
	style:max-height={maxHeight}
>
	{#each lines as l, i (i)}<div class="job-log-line">
			<span class="job-log-time">{clock(l.at)}</span><span>{l.message}</span>
		</div>{:else}<span class="job-log-empty">Waiting for the first update…</span>{/each}
</div>

<style>
	.job-log-box {
		white-space: pre-wrap;
		overflow: auto;
	}
	.job-log-line {
		display: flex;
		gap: 14px;
	}
	.job-log-time,
	.job-log-empty {
		opacity: 0.6;
	}
	.job-log-time {
		flex: none;
	}
</style>
