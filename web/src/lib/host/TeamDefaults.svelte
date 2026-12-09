<script lang="ts">
	// WP-23, Team page (admins): the quota people get on their first visit and how long the
	// audit log is kept (GET/PATCH /api/team/settings; changes are audited as team.settings).
	import { api } from '#lib/api/client.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { teamSettingsQuery } from '#lib/data/queries.svelte.js';
	import { keys, queryClient } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { gb, retentionText } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const q = teamSettingsQuery();
	const s = $derived(q.data);

	let editing = $state(false);
	let draft = $state({ vcpus: 0, ramGb: 0, diskGb: 0, running: 0, days: 365 });
	let saving = $state(false);
	const whole = (n: number) => Number.isFinite(n) && n >= 0;
	const problem = $derived(
		![draft.vcpus, draft.ramGb, draft.diskGb, draft.running].every(whole)
			? 'Enter limits of 0 or more.'
			: !Number.isInteger(draft.days) || draft.days < 30 || draft.days > 3650
				? 'Keep the audit log from 30 to 3650 days.'
				: ''
	);

	function edit() {
		if (!s) return;
		const d = s.default_quota;
		draft = {
			vcpus: d.max_vcpus,
			ramGb: d.max_memory_mib / 1024,
			diskGb: d.max_disk_gib,
			running: d.max_running,
			days: s.audit_retention_days
		};
		editing = true;
	}

	async function save() {
		if (problem) return;
		saving = true;
		const r = await attempt(
			() =>
				api.updateTeamSettings({
					default_quota: {
						max_vcpus: Math.round(draft.vcpus),
						max_memory_mib: Math.round(draft.ramGb * 1024),
						max_disk_gib: Math.round(draft.diskGb),
						max_running: Math.round(draft.running)
					},
					audit_retention_days: draft.days
				}),
			'Couldn’t change the team defaults',
			() => void save()
		);
		saving = false;
		if (r) {
			editing = false;
			queryClient.setQueryData(keys.teamSettings, r);
			toasts.success('Team defaults saved', 'People who already have a quota keep it.');
			void refresh(['audit']);
		}
	}
</script>

<section class="card pad stack" style="gap:12px" aria-labelledby="defaults-t">
	<div>
		<h2 id="defaults-t" class="sec-title">Team defaults</h2>
		<p class="sm muted" style="margin-top:2px">
			The quota people get on their first visit, and how long the audit log is kept.
		</p>
	</div>
	{#if s && editing}
		<form
			class="stack"
			style="gap:14px"
			onsubmit={(e) => {
				e.preventDefault();
				void save();
			}}
		>
			<fieldset class="stack" style="border:0;padding:0;margin:0;gap:8px">
				<legend class="label" style="padding:0;margin-bottom:8px">Quota for new members</legend>
				<div class="grid">
					{#each [['vcpus', 'vCPU', 1], ['ramGb', 'RAM (GB)', 0.5], ['diskGb', 'Disk (GB)', 1], ['running', 'Running machines', 1]] as [k, label, stepv] (k)}
						<div class="field" style="gap:4px">
							<label class="label" for="def-{k}">{label}</label>
							<input
								id="def-{k}"
								class="input num sm"
								type="number"
								min="0"
								step={stepv}
								bind:value={draft[k as 'vcpus' | 'ramGb' | 'diskGb' | 'running']}
							/>
						</div>
					{/each}
				</div>
			</fieldset>
			<div class="field" style="gap:4px">
				<label class="label" for="audit-days">Keep the audit log for (days)</label>
				<input
					id="audit-days"
					class="input num sm"
					type="number"
					min="30"
					max="3650"
					step="1"
					style="max-width:120px"
					bind:value={draft.days}
					aria-invalid={!!problem}
					aria-describedby="defaults-help"
				/>
				<span id="defaults-help" class="xs {problem ? 'err-text' : 'muted'}">
					{problem ||
						'Older entries are deleted. 365 = a year. People who already have a quota keep it.'}
				</span>
			</div>
			<div class="row" style="gap:8px">
				<button type="submit" class="btn btn-pri btn-sm" disabled={saving || !!problem}>
					{saving ? 'Saving…' : 'Save'}
				</button>
				<button type="button" class="btn btn-gh btn-sm" onclick={() => (editing = false)}>
					Cancel
				</button>
			</div>
		</form>
	{:else if s}
		{@const d = s.default_quota}
		<div class="row sm" style="gap:8px 16px;justify-content:space-between">
			<dl class="stack" style="gap:4px;margin:0">
				<div class="row" style="gap:6px">
					<dt class="muted">New members get:</dt>
					<dd style="margin:0">
						{d.max_vcpus} vCPU, {gb(d.max_memory_mib)} RAM, {d.max_disk_gib} GB disk, {d.max_running}
						running
					</dd>
				</div>
				<div class="row" style="gap:6px">
					<dt class="muted">Audit log kept:</dt>
					<dd style="margin:0">{retentionText(s.audit_retention_days)}</dd>
				</div>
			</dl>
			<button
				type="button"
				class="btn btn-gh btn-sm"
				aria-label="Change team defaults"
				onclick={edit}
			>
				Change
			</button>
		</div>
	{:else if q.isPending}
		<div class="stack" style="gap:8px" aria-busy="true">
			<Skeleton w="50%" /><Skeleton w="40%" />
		</div>
	{:else}
		<ErrorNote
			error={q.error}
			context="Couldn’t load the team defaults"
			onretry={() => q.refetch()}
		/>
	{/if}
</section>

<style>
	.grid {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(130px, 1fr));
		gap: 12px;
	}
</style>
