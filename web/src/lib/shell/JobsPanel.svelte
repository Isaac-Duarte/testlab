<script lang="ts">
	// Active background activity: server jobs ("Jobs on the server") and browser ISO uploads.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import {
		isoUploads,
		uploadPhaseLabel,
		uploadProgressRatio
	} from '#lib/data/iso-uploads.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { utcTitle } from '#lib/domain/format.js';
	import { activeJobsSummary, jobTitle, waitingLabel } from '#lib/domain/status.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';

	let { machines, bare = false }: { machines: Machine[] | undefined; bare?: boolean } = $props();

	const names = $derived(new Map((machines ?? []).map((m) => [m.id, m.name])));
	const active = $derived(jobs.active);
	const uploads = $derived(isoUploads.active);
	const panelLabel = $derived(
		active.length && uploads.length
			? 'Active jobs and ISO uploads'
			: uploads.length
				? 'ISO uploads'
				: 'Jobs on the server'
	);
</script>

{#if active.length || uploads.length}
	<section
		aria-label={panelLabel}
		style={bare
			? 'display:flex;flex-direction:column;gap:10px'
			: 'border:1px solid var(--border);border-radius:10px;padding:12px;display:flex;flex-direction:column;gap:10px'}
	>
		{#if active.length}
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
								style="color:inherit;text-decoration:none;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0"
								title={j.message}
							>
								{title}
							</a>
						{:else if j.kind === 'build_golden'}
							<a
								href="/images"
								style="color:inherit;text-decoration:none;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0"
								title={j.message}
							>
								{title}
							</a>
						{:else if j.kind === 'update_node'}
							<a
								href="/admin/nodes"
								style="color:inherit;text-decoration:none;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0"
								title={j.message}
							>
								{title}
							</a>
						{:else}
							<span
								style="overflow:hidden;text-overflow:ellipsis;white-space:nowrap;min-width:0"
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
		{/if}

		{#if active.length && uploads.length}
			<hr class="rule" />
		{/if}

		{#if uploads.length}
			<div style="display:flex;justify-content:space-between;align-items:center">
				<span class="xs" style="font-weight:600">ISO uploads</span>
				<span class="xs muted">{uploads.length} uploading</span>
			</div>
			{#each uploads as u (u.catalogId)}
				{@const ratio = uploadProgressRatio(u.progress)}
				{@const pct = ratio !== null ? Math.round(ratio * 100) : null}
				<div style="display:flex;flex-direction:column;gap:5px">
					<div class="xs" style="display:flex;align-items:center;gap:6px">
						<a
							href="/images"
							class="grow"
							style="color:inherit;text-decoration:none;overflow:hidden;text-overflow:ellipsis;white-space:nowrap"
							title="{u.name}: {u.fileName} ({uploadPhaseLabel(u.progress)})"
						>
							Uploading {u.name}
						</a>
						<span class="muted num nowrap">
							{pct !== null
								? `${pct}%`
								: u.progress?.phase === 'completing'
									? 'Finalizing…'
									: 'Starting…'}
						</span>
						<button
							type="button"
							class="btn btn-gh btn-icon upload-cancel"
							aria-label="Cancel upload of {u.name}"
							title="Cancel upload"
							onclick={() => isoUploads.cancel(u.catalogId)}
						>
							<Icon name="x" size={12} />
						</button>
					</div>
					<Progress size="hair" value={ratio} label="Uploading {u.name}" />
				</div>
			{/each}
		{/if}
	</section>
{/if}

<style>
	.upload-cancel {
		width: 20px;
		height: 20px;
		border-radius: var(--radius-sm);
		flex: none;
		color: var(--muted-foreground);
	}
	.upload-cancel:hover {
		color: var(--status-error-text);
		background: var(--status-error-soft);
	}
</style>
