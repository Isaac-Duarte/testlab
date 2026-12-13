<script lang="ts">
	// Admin data retention and orphan artifact GC section (`GET/PATCH /api/host/retention`
	// plus audit log retention from `GET/PATCH /api/team/settings`).
	import { api } from '#lib/api/client.js';
	import { retentionApi } from '#lib/api/retention.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { getSession, retentionQuery, teamSettingsQuery } from '#lib/data/queries.svelte.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { retentionText } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const session = getSession();
	const q = retentionQuery(() => session.canManageInfra);
	const teamQ = teamSettingsQuery(() => session.isAdmin);
	const s = $derived(q.data);
	const auditRetention = $derived(session.isAdmin ? teamQ.data?.audit_retention_days : undefined);

	let editing = $state(false);
	let auditDays = $state(365);
	let jobDays = $state(90);
	let recordingDays = $state(30);
	let trajectoryDays = $state(30);
	let hitlDays = $state(90);
	let orphanGc = $state(true);
	let saving = $state(false);
	let runningNow = $state(false);

	function validDays(n: number): boolean {
		return Number.isInteger(n) && n >= 0 && n <= 3650;
	}

	const problem = $derived(
		session.isAdmin &&
			auditRetention !== undefined &&
			(!Number.isInteger(auditDays) || auditDays < 30 || auditDays > 3650)
			? 'Keep the audit log from 30 to 3650 days.'
			: !validDays(jobDays) ||
				  !validDays(recordingDays) ||
				  !validDays(trajectoryDays) ||
				  !validDays(hitlDays)
				? 'Enter whole days from 0 to 3650 (0 keeps forever).'
				: ''
	);

	function daysLabel(days: number): string {
		return days === 0 ? 'Kept forever' : retentionText(days);
	}

	function startEdit() {
		if (!s) return;
		auditDays = auditRetention ?? 365;
		jobDays = s.job_retention_days;
		recordingDays = s.recording_retention_days;
		trajectoryDays = s.trajectory_retention_days;
		hitlDays = s.hitl_retention_days;
		orphanGc = s.orphan_gc_enabled;
		editing = true;
	}

	async function save() {
		if (problem || saving) return;
		saving = true;
		const payload = {
			job_retention_days: jobDays,
			recording_retention_days: recordingDays,
			trajectory_retention_days: trajectoryDays,
			hitl_retention_days: hitlDays,
			orphan_gc_enabled: orphanGc
		};
		const nextAuditDays = auditDays;
		const prevAuditDays = auditRetention;
		const r = await attempt(async () => {
			const ret = await retentionApi.update(payload);
			let updatedTeam = teamQ.data;
			if (session.isAdmin && prevAuditDays !== undefined && nextAuditDays !== prevAuditDays) {
				updatedTeam = await api.updateTeamSettings({ audit_retention_days: nextAuditDays });
			}
			return { ret, updatedTeam };
		}, 'Couldn’t update retention settings');
		saving = false;
		if (r) {
			editing = false;
			queryClient.setQueryData(keys.retention, r.ret);
			if (r.updatedTeam) queryClient.setQueryData(keys.teamSettings, r.updatedTeam);
			toasts.success('Retention settings saved');
			void refresh(['audit']);
		}
	}

	async function runPruneNow() {
		if (runningNow) return;
		runningNow = true;
		const r = await attempt(() => retentionApi.runNow(), 'Couldn’t run retention cleanup');
		runningNow = false;
		if (r) {
			const total =
				(r.jobs_pruned ?? 0) +
				(r.recordings_pruned ?? 0) +
				(r.trajectories_pruned ?? 0) +
				(r.hitl_pruned ?? 0) +
				(r.webhook_deliveries_pruned ?? 0) +
				(r.orphan_blobs_pruned ?? 0);
			toasts.success(
				'Retention cleanup finished',
				total === 0
					? 'Nothing expired to prune.'
					: `Pruned ${total} expired ${total === 1 ? 'record' : 'records'}.`
			);
			void refresh(['audit']);
		}
	}
</script>

<section class="card pad stack g-12" aria-labelledby="retention-t">
	<div>
		<h2 id="retention-t" class="sec-title">Data retention &amp; cleanup</h2>
		<p class="sm muted" style="margin-top:2px">
			Prunes older audit entries, finished jobs, recordings, trajectories, resolved approvals, and
			unreferenced storage artifacts.
		</p>
	</div>

	{#if s && editing}
		<form
			class="stack g-14 tray-in"
			onsubmit={(e) => {
				e.preventDefault();
				void save();
			}}
		>
			<div class="ret-grid">
				{#if auditRetention !== undefined}
					<div class="field g-4">
						<label class="label" for="ret-audit">Audit log (days)</label>
						<input
							id="ret-audit"
							class="input num sm"
							type="number"
							min="30"
							max="3650"
							step="1"
							bind:value={auditDays}
						/>
					</div>
				{/if}
				<div class="field g-4">
					<label class="label" for="ret-jobs">Finished jobs (days)</label>
					<input
						id="ret-jobs"
						class="input num sm"
						type="number"
						min="0"
						max="3650"
						step="1"
						bind:value={jobDays}
					/>
				</div>
				<div class="field g-4">
					<label class="label" for="ret-rec">Console recordings (days)</label>
					<input
						id="ret-rec"
						class="input num sm"
						type="number"
						min="0"
						max="3650"
						step="1"
						bind:value={recordingDays}
					/>
				</div>
				<div class="field g-4">
					<label class="label" for="ret-traj">Agent trajectories (days)</label>
					<input
						id="ret-traj"
						class="input num sm"
						type="number"
						min="0"
						max="3650"
						step="1"
						bind:value={trajectoryDays}
					/>
				</div>
				<div class="field g-4">
					<label class="label" for="ret-hitl">Resolved approvals (days)</label>
					<input
						id="ret-hitl"
						class="input num sm"
						type="number"
						min="0"
						max="3650"
						step="1"
						bind:value={hitlDays}
					/>
				</div>
			</div>

			<span class="xs {problem ? 'err-text' : 'muted'}">
				{problem ||
					'Audit log requires 30–3650 days. Set other periods to 0 to keep records indefinitely.'}
			</span>

			<label class="check">
				<input type="checkbox" bind:checked={orphanGc} />
				<span>
					<span class="label">Delete orphan storage artifacts</span>
					<span class="help" style="display:block;margin-top:2px">
						Removes unreferenced staging blobs older than 24 hours. Active images and uploads are
						never touched.
					</span>
				</span>
			</label>

			<div class="row g-8">
				<button type="submit" class="btn btn-pri btn-sm" disabled={saving || !!problem}>
					{saving ? 'Saving…' : 'Save'}
				</button>
				<button
					type="button"
					class="btn btn-gh btn-sm"
					disabled={saving}
					onclick={() => (editing = false)}
				>
					Cancel
				</button>
			</div>
		</form>
	{:else if s}
		<div class="between" style="align-items:flex-start">
			<dl class="stack g-6 sm" style="margin:0">
				{#if auditRetention !== undefined}
					<div class="row g-6">
						<dt class="muted">Audit log:</dt>
						<dd class="num" style="margin:0">{retentionText(auditRetention)}</dd>
					</div>
				{/if}
				<div class="row g-6">
					<dt class="muted">Finished jobs:</dt>
					<dd class="num" style="margin:0">{daysLabel(s.job_retention_days)}</dd>
				</div>
				<div class="row g-6">
					<dt class="muted">Console recordings:</dt>
					<dd class="num" style="margin:0">{daysLabel(s.recording_retention_days)}</dd>
				</div>
				<div class="row g-6">
					<dt class="muted">Agent trajectories:</dt>
					<dd class="num" style="margin:0">{daysLabel(s.trajectory_retention_days)}</dd>
				</div>
				<div class="row g-6">
					<dt class="muted">Resolved approvals:</dt>
					<dd class="num" style="margin:0">{daysLabel(s.hitl_retention_days)}</dd>
				</div>
				<div class="row g-6">
					<dt class="muted">Orphan artifact GC:</dt>
					<dd style="margin:0">{s.orphan_gc_enabled ? 'Enabled' : 'Off'}</dd>
				</div>
			</dl>
			<div class="row g-8">
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={runningNow}
					onclick={() => void runPruneNow()}
				>
					{runningNow ? 'Running…' : 'Run cleanup now'}
				</button>
				<button
					type="button"
					class="btn btn-gh btn-sm"
					aria-label="Change data retention"
					onclick={startEdit}
				>
					Change
				</button>
			</div>
		</div>
	{:else if q.isPending}
		<div class="stack g-8" aria-busy="true">
			<Skeleton w="45%" />
			<Skeleton w="55%" />
			<Skeleton w="40%" />
		</div>
	{:else}
		<ErrorNote
			error={q.error}
			context="Couldn’t load retention settings"
			onretry={() => q.refetch()}
		/>
	{/if}
</section>

<style>
	.ret-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(180px, 100%), 1fr));
		gap: 12px 16px;
	}
</style>
