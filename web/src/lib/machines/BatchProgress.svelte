<script lang="ts">
	// WP-15: several machines created at once (`/?batch=id,id,…` after the wizard): how far
	// the whole batch is, from their create jobs and states.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';

	let { ids, machines, ondismiss }: { ids: string[]; machines: Machine[]; ondismiss: () => void } =
		$props();

	const rows = $derived(
		ids.map((id) => {
			const m = machines.find((x) => x.id === id);
			const job = jobs.activeFor(id);
			const ready = !!m && m.state !== 'creating' && m.state !== 'error' && !job;
			const failed = !m || m.state === 'error';
			const progress = ready ? 1 : failed ? 1 : (job?.progress ?? 0);
			return { id, m, ready, failed, progress, queued: job?.state === 'queued' };
		})
	);
	const ready = $derived(rows.filter((r) => r.ready).length);
	const failed = $derived(rows.filter((r) => r.failed).length);
	const queued = $derived(rows.filter((r) => r.queued).length);
	const done = $derived(ready + failed === rows.length);
	const overall = $derived(rows.reduce((a, r) => a + r.progress, 0) / Math.max(1, rows.length));
	const first = $derived(rows[0]?.m?.name.replace(/-\d+$/, ''));
</script>

<section
	class="card"
	style="padding:12px 16px;display:flex;flex-direction:column;gap:8px"
	aria-labelledby="batch-t"
	data-testid="batch-progress"
>
	<div
		style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap"
	>
		<h2
			id="batch-t"
			class="sm"
			style="font-family:var(--font-sans);letter-spacing:0;font-weight:600"
		>
			{#if done}
				{failed ? `${ready} of ${rows.length} created` : `All ${rows.length} ready`}{first
					? `: ${first}-1 to ${first}-${rows.length}`
					: ''}
			{:else}
				Creating {rows.length} machines{first ? `: ${first}-1 to ${first}-${rows.length}` : ''}
			{/if}
		</h2>
		{#if done}<button type="button" class="btn btn-gh btn-sm" onclick={ondismiss}>
				<Icon name="x" size={14} />Dismiss
			</button>{/if}
	</div>
	<Progress value={done ? 1 : overall} label="Creating {rows.length} machines" />
	<p class="sm muted" role="status">
		{ready} ready{failed ? `, ${failed} failed` : ''}{!done && queued
			? `, ${queued} waiting for their turn`
			: ''}.
		{#if !done}A few at a time, so other jobs keep running. Safe to leave this page.{:else if failed}See
			each failed machine for what happened.{/if}
	</p>
</section>
