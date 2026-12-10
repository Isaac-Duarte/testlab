<script lang="ts">
	// "Jobs on the server": everything queued or running that this user can see.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import { utcTitle } from '#lib/domain/format.js';
	import { activeJobsSummary, jobTitle, waitingLabel } from '#lib/domain/status.js';
	import Progress from '#lib/ui/Progress.svelte';

	let { machines, bare = false }: { machines: Machine[] | undefined; bare?: boolean } = $props();

	const names = $derived(new Map((machines ?? []).map((m) => [m.id, m.name])));
	const active = $derived(jobs.active);
</script>

{#if active.length}
	<section
		aria-label="Jobs on the server"
		style={bare
			? 'display:flex;flex-direction:column;gap:10px'
			: 'border:1px solid var(--border);border-radius:10px;padding:12px;display:flex;flex-direction:column;gap:10px'}
	>
		<div style="display:flex;justify-content:space-between;align-items:center">
			<span class="xs" style="font-weight:600">Jobs on the server</span>
			<span class="xs muted">{activeJobsSummary(active)}</span>
		</div>
		{#each active.slice(0, 5) as j (j.id)}
			{@const title = jobTitle(j, j.machine_id ? names.get(j.machine_id) : undefined)}
			{@const pct = j.progress !== null ? Math.round(j.progress * 100) : null}
			<div style="display:flex;flex-direction:column;gap:5px">
				<div class="xs" style="display:flex;justify-content:space-between;gap:8px">
					{#if j.machine_id && names.has(j.machine_id)}
						<a
							href="/machines/{j.machine_id}"
							style="color:inherit;text-decoration:none;overflow:hidden;text-overflow:ellipsis;white-space:nowrap"
							title={j.message}
						>
							{title}
						</a>
					{:else}
						<span
							style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap"
							title={j.message}
						>
							{title}
						</span>
					{/if}
					{#if j.state === 'queued'}
						<span
							class="muted num nowrap"
							title="Queued at {utcTitle(j.created_at)}. It starts when a job slot is free."
						>
							{waitingLabel(j, clock.now.getTime())}
						</span>
					{:else}
						<span class="muted num">{pct !== null ? `${pct}%` : ''}</span>
					{/if}
				</div>
				<Progress size="hair" value={j.state === 'queued' ? null : j.progress} label={title} />
			</div>
		{/each}
		{#if active.length > 5}<span class="xs muted">and {active.length - 5} more</span>{/if}
	</section>
{/if}
