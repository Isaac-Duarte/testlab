<script lang="ts">
	// Inline live update progress tray inside a node card (`isNodeUpdating(node.update_state)`).
	import { api } from '#lib/api/client.js';
	import type { Job } from '#lib/api/types/Job.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { isNodeUpdateCancellable, updateStateLabel, updateStateLook } from '#lib/domain/nodes.js';
	import Icon from '#lib/ui/Icon.svelte';
	import JobLogBox from '#lib/ui/JobLogBox.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		node,
		controllerVersion
	}: {
		node: NodeInfo;
		controllerVersion?: string;
	} = $props();

	let logOpen = $state(false);
	let cancelBusy = $state(false);

	const jobId = $derived(node.active_update_job_id);
	const liveJob = $derived<Job | undefined>(jobId ? jobs.byId[jobId] : undefined);
	const logJob = $derived<Job | undefined>(
		liveJob ??
			(jobId
				? {
						id: jobId,
						kind: 'update_node',
						state: 'running',
						machine_id: null,
						message: node.update_state ? updateStateLabel(node.update_state) : 'Updating node',
						progress: null,
						eta_seconds: null,
						step_index: null,
						step_count: null,
						step_label: null,
						steps: [],
						error: null,
						created_at: node.last_seen_at ?? new Date().toISOString(),
						updated_at: node.last_seen_at ?? new Date().toISOString()
					}
				: undefined)
	);

	const targetVer = $derived(node.target_version ?? controllerVersion);
	const canCancel = $derived(!!jobId && isNodeUpdateCancellable(node.update_state));
	const stateLook = $derived(
		node.update_state
			? updateStateLook(node.update_state)
			: { tone: 'busy' as const, shape: 'ring' as const, label: 'Updating' }
	);
	const stepText = $derived.by(() => {
		if (liveJob?.step_index !== null && liveJob?.step_index !== undefined && liveJob.step_count) {
			const idx = Math.min(liveJob.step_count, liveJob.step_index + 1);
			const lbl = liveJob.step_label || liveJob.message;
			return `Step ${idx} of ${liveJob.step_count}${lbl ? ` · ${lbl}` : ''}`;
		}
		if (liveJob?.message) return liveJob.message;
		return node.update_state ? updateStateLabel(node.update_state) : 'Updating worker…';
	});

	async function cancelUpdate() {
		if (!jobId || cancelBusy) return;
		const id = jobId;
		const nodeName = node.name;
		cancelBusy = true;
		const res = await attempt(() => api.cancelJob(id), `Couldn’t cancel update on ${nodeName}`);
		cancelBusy = false;
		if (res) {
			toasts.success(`Cancelling update on ${nodeName}`);
			void refresh(keys.nodes);
			void refresh(keys.nodeUpdatePolicy);
		}
	}
</script>

<div
	class="update-tray divider-top stack g-10 tray-in"
	role="region"
	aria-labelledby="upd-title-{node.id}"
>
	<div class="between">
		<div class="row g-8 min-0">
			<h3 id="upd-title-{node.id}" class="sm semi">Update in progress</h3>
			<StatusBadge look={stateLook} dense />
			{#if node.version && targetVer}
				<span class="xs mono muted">v{node.version} → v{targetVer}</span>
			{:else if targetVer}
				<span class="xs mono muted">v{targetVer}</span>
			{/if}
		</div>
		<div class="row g-6">
			{#if canCancel}
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={cancelBusy}
					onclick={() => void cancelUpdate()}
				>
					{cancelBusy ? 'Cancelling…' : 'Cancel'}
				</button>
			{/if}
			{#if logJob}
				<button
					type="button"
					class="disclosure-btn"
					aria-expanded={logOpen}
					onclick={() => (logOpen = !logOpen)}
				>
					<span>Update log</span>
					<Icon name="chevronDown" size={14} />
				</button>
			{/if}
		</div>
	</div>

	<Progress value={liveJob?.progress ?? null} label="Update progress for {node.name}" />

	<div class="between-sm xs muted">
		<span class="wrap-any min-0">{stepText}</span>
		{#if liveJob?.progress !== null && liveJob?.progress !== undefined}
			<span class="num nowrap">{Math.round(liveJob.progress * 100)}%</span>
		{/if}
	</div>

	{#if !canCancel && node.update_state}
		<p class="xs muted">
			Update is past the point of no return and cannot be cancelled until verification finishes.
		</p>
	{/if}

	{#if logOpen && logJob}
		<JobLogBox
			job={logJob}
			ariaLabel="Update log for {node.name}"
			live="polite"
			autoScroll
			maxHeight="220px"
			fallbackLines={jobId ? (jobs.log[jobId] ?? []) : []}
		/>
	{/if}
</div>

<style>
	.update-tray {
		min-width: 0;
	}
</style>
