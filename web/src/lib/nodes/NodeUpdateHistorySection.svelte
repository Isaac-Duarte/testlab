<script lang="ts">
	// Rollout status and recent node update history table with expandable server-backed job logs.
	import { nodesApi } from '#lib/api/nodes.js';
	import type { Job } from '#lib/api/types/Job.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import type { NodeRolloutStatus } from '#lib/api/types/NodeRolloutStatus.js';
	import type { NodeUpdateRecord } from '#lib/api/types/NodeUpdateRecord.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { dateTime, plural, utcTitle } from '#lib/domain/format.js';
	import { drainModeLabel, rolloutStateLook, updateStateLook } from '#lib/domain/nodes.js';
	import Icon from '#lib/ui/Icon.svelte';
	import JobLogBox from '#lib/ui/JobLogBox.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		rollout,
		records,
		nodes
	}: {
		rollout: NodeRolloutStatus | undefined;
		records: NodeUpdateRecord[];
		nodes: NodeInfo[];
	} = $props();

	let expandedLogs = $state<Record<string, boolean>>({});
	let rolloutBusy = $state<'pause' | 'resume' | 'cancel' | null>(null);

	function nodeName(nodeId: string): string {
		return nodes.find((n) => n.id === nodeId)?.name ?? nodeId;
	}

	function triggerLabel(trigger: NodeUpdateRecord['trigger']): string {
		switch (trigger) {
			case 'manual':
				return 'Manual';
			case 'auto':
				return 'Automatic';
			case 'rollout':
				return 'Rollout';
		}
	}

	function jobForRecord(rec: NodeUpdateRecord): Job | undefined {
		if (!rec.job_id) return undefined;
		const existing = jobs.byId[rec.job_id];
		if (existing) return existing;
		return {
			id: rec.job_id,
			kind: 'update_node',
			state:
				rec.state === 'succeeded'
					? 'succeeded'
					: rec.state === 'cancelled'
						? 'cancelled'
						: rec.state === 'failed' || rec.state === 'rolled_back'
							? 'failed'
							: 'running',
			machine_id: null,
			message: `Update to v${rec.to_version}`,
			progress: null,
			eta_seconds: null,
			step_index: null,
			step_count: null,
			step_label: null,
			steps: [],
			error: rec.error ?? null,
			created_at: rec.started_at,
			updated_at: rec.updated_at
		};
	}

	async function runRolloutAction(action: 'pause' | 'resume' | 'cancel') {
		if (rolloutBusy) return;
		rolloutBusy = action;
		const fn =
			action === 'pause'
				? () => nodesApi.pauseNodeRollout()
				: action === 'resume'
					? () => nodesApi.resumeNodeRollout()
					: () => nodesApi.cancelNodeRollout();
		const res = await attempt(fn, `Couldn’t ${action} fleet rollout`);
		rolloutBusy = null;
		if (res) {
			toasts.success(
				action === 'pause'
					? 'Fleet rollout paused'
					: action === 'resume'
						? 'Fleet rollout resumed'
						: 'Fleet rollout cancelled'
			);
			void refresh(keys.nodeUpdatePolicy);
			void refresh(keys.nodes);
		}
	}

	const rolloutDone = $derived(
		rollout ? rollout.completed_node_ids.length + rollout.skipped_node_ids.length : 0
	);
	const rolloutTotal = $derived(rollout ? rollout.node_ids.length : 0);
	const rolloutRatio = $derived(rolloutTotal > 0 ? rolloutDone / rolloutTotal : null);
</script>

{#if rollout}
	<section class="card pad stack g-12" aria-labelledby="rollout-status-title">
		<div class="between">
			<div class="row g-8 min-0">
				<h2 id="rollout-status-title" class="sec-title">Latest rollout</h2>
				<StatusBadge look={rolloutStateLook(rollout.state)} />
				<span class="chip mono">v{rollout.target_version}</span>
				<span class="xs muted">
					{rollout.trigger === 'auto' ? 'Automatic' : 'Manual'} · {drainModeLabel(
						rollout.drain_mode
					)}
				</span>
			</div>
			{#if rollout.state === 'running' || rollout.state === 'paused'}
				<div class="row g-6">
					{#if rollout.state === 'running'}
						<button
							type="button"
							class="btn btn-sec btn-sm"
							disabled={rolloutBusy !== null}
							onclick={() => void runRolloutAction('pause')}
						>
							{rolloutBusy === 'pause' ? 'Pausing…' : 'Pause'}
						</button>
					{:else}
						<button
							type="button"
							class="btn btn-sec btn-sm"
							disabled={rolloutBusy !== null}
							onclick={() => void runRolloutAction('resume')}
						>
							{rolloutBusy === 'resume' ? 'Resuming…' : 'Resume'}
						</button>
					{/if}
					<button
						type="button"
						class="btn btn-red btn-sm"
						disabled={rolloutBusy !== null}
						onclick={() => void runRolloutAction('cancel')}
					>
						{rolloutBusy === 'cancel' ? 'Cancelling…' : 'Cancel'}
					</button>
				</div>
			{/if}
		</div>

		<Progress
			value={rolloutRatio}
			label="Fleet rollout progress ({rolloutDone} of {rolloutTotal})"
		/>

		<div class="row g-12 xs muted num">
			<span>
				{rollout.completed_node_ids.length} of {plural(rolloutTotal, 'node')} completed
			</span>
			{#if rollout.skipped_node_ids.length > 0}
				<span>· {rollout.skipped_node_ids.length} skipped</span>
			{/if}
			<span title={utcTitle(rollout.created_at)}>· Started {dateTime(rollout.created_at)}</span>
		</div>

		{#if rollout.state === 'paused' && (rollout.pause_reason || rollout.last_error)}
			<div class="note bad">
				<Icon name="warning" size={16} />
				<div class="stack g-2 min-0">
					<span class="semi">
						Rollout paused{rollout.failed_node_id ? ` on ${nodeName(rollout.failed_node_id)}` : ''}
					</span>
					<span class="wrap-any">
						{rollout.last_error?.message ?? rollout.pause_reason}
					</span>
				</div>
			</div>
		{/if}
	</section>
{/if}

<section class="card clip-card" aria-labelledby="recent-updates-title">
	<div class="pad" style="padding-bottom:12px">
		<h2 id="recent-updates-title" class="sec-title">Recent updates</h2>
		<p class="sm muted" style="margin-top:2px">
			Per-node update attempts, outcomes, and verification logs.
		</p>
	</div>

	{#if records.length === 0}
		<p class="sm muted pad" style="padding-top:0">No node updates recorded yet.</p>
	{:else}
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div class="scroll" tabindex="0" role="region" aria-label="Recent node updates table">
			<div role="table" aria-label="Recent node updates" style="min-width:720px">
				<div role="row" class="trow head hist-cols">
					<span role="columnheader">Node</span>
					<span role="columnheader">Version</span>
					<span role="columnheader">Status</span>
					<span role="columnheader">Trigger</span>
					<span role="columnheader">Started</span>
					<span role="columnheader"><span class="sr-only">Log</span></span>
				</div>
				{#each records as rec (rec.id)}
					{@const look = updateStateLook(rec.state)}
					{@const recJob = jobForRecord(rec)}
					<div role="row" class="trow hist-cols">
						<div role="cell" class="semi wrap-any min-0">{nodeName(rec.node_id)}</div>
						<div role="cell" class="mono xs">
							{rec.from_version ? `v${rec.from_version} → ` : ''}v{rec.to_version}
						</div>
						<div role="cell" class="stack g-2 min-0">
							<StatusBadge {look} dense />
							{#if rec.error}
								<span class="xs err-text wrap-any">{rec.error.message}</span>
							{/if}
						</div>
						<div role="cell" class="xs muted">
							{triggerLabel(rec.trigger)} · {drainModeLabel(rec.drain_mode)}
						</div>
						<div role="cell" class="xs muted" title={utcTitle(rec.started_at)}>
							{dateTime(rec.started_at)}
						</div>
						<div role="cell" class="r">
							{#if recJob}
								<button
									type="button"
									class="disclosure-btn"
									aria-expanded={!!expandedLogs[rec.id]}
									onclick={() => (expandedLogs[rec.id] = !expandedLogs[rec.id])}
								>
									<span>Log</span>
									<Icon name="chevronDown" size={14} />
								</button>
							{/if}
						</div>
					</div>
					{#if expandedLogs[rec.id] && recJob}
						<div role="row" class="hist-log-row tray-in">
							<div role="cell">
								<JobLogBox
									job={recJob}
									ariaLabel="Update log for {nodeName(rec.node_id)}"
									maxHeight="200px"
									fallbackLines={rec.job_id ? (jobs.log[rec.job_id] ?? []) : []}
								/>
							</div>
						</div>
					{/if}
				{/each}
			</div>
		</div>
	{/if}
</section>

<style>
	.hist-cols {
		grid-template-columns: minmax(130px, 1.1fr) 140px minmax(150px, 1.3fr) 150px 130px 76px;
	}
	.hist-log-row {
		padding: 0 16px 12px;
	}
</style>
