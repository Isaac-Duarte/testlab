<script lang="ts">
	// Everything done to a machine: its jobs (who, what, how it went) and, for admins, the
	// audit log rows about it. Local time, UTC on hover (ADR-0002 #10).
	import { createQuery } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import { sentence } from '#lib/api/errors.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { describeAudit } from '#lib/domain/audit.js';
	import { auditTime, utcTitle } from '#lib/domain/format.js';
	import { JOB_NAMES, jobStatus } from '#lib/domain/status.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let { m }: { m: Machine } = $props();
	const session = getSession();

	const jobsQ = createQuery(() => ({ queryKey: keys.machineJobs(m.id), queryFn: () => api.jobs({ machine_id: m.id, limit: 100 }) }));
	const auditQ = createQuery(() => ({
		queryKey: keys.audit(m.id),
		queryFn: () => api.audit({ target_id: m.id, limit: 200 }),
		enabled: session.isAdmin
	}));

	const cols = 'grid-template-columns:150px 120px minmax(200px,2fr) minmax(200px,1.6fr)';
</script>

<section class="card" style="overflow:hidden" aria-labelledby="act-t">
	<div class="pad" style="padding-bottom:12px">
		<h2 id="act-t" class="sec-title">Activity</h2>
		<p class="sm muted" style="margin-top:2px">Everything done to this machine, by whom, and how it went. Times are your local time; hover for UTC.</p>
	</div>
	{#if jobsQ.isPending}
		<div class="pad stack" style="gap:12px" aria-busy="true">{#each [1, 2, 3, 4] as i (i)}<Skeleton h="18px" />{/each}</div>
	{:else if jobsQ.isError}
		<div class="pad"><ErrorNote error={jobsQ.error} context="Couldn’t load the activity" onretry={() => jobsQ.refetch()} /></div>
	{:else if jobsQ.data.length === 0}
		<p class="pad sm muted" style="padding-top:0">Nothing has happened to this machine yet.</p>
	{:else}
		<div class="scroll">
			<div role="table" aria-label="Activity" style="min-width:720px">
				<div role="row" class="trow head" style={cols}>
					<span role="columnheader">When</span><span role="columnheader">Who</span><span role="columnheader">What</span><span role="columnheader">Result</span>
				</div>
				{#each jobsQ.data as j (j.id)}
					{@const look = jobStatus(j)}
					<div role="row" class="trow" style={cols}>
						<span role="cell" class="num" title={utcTitle(j.created_at)}>{auditTime(j.created_at)}</span>
						<span role="cell">{session.nameOf(j.user_id)}</span>
						<span role="cell">{JOB_NAMES[j.kind]}<span class="xs muted" style="display:block">{j.message}</span></span>
						<span role="cell" class="stack" style="gap:2px">
							<StatusBadge {look} dense />
							{#if j.error}<span class="xs err-text">{sentence(j.error.message)}</span>{#if j.error.hint}<span class="xs muted">{sentence(j.error.hint)}</span>{/if}{/if}
						</span>
					</div>
				{/each}
			</div>
		</div>
	{/if}
</section>

{#if session.isAdmin}
	<section class="card" style="overflow:hidden" aria-labelledby="aud-t">
		<div class="pad" style="padding-bottom:12px">
			<h2 id="aud-t" class="sec-title">Audit log for this machine</h2>
			<p class="sm muted" style="margin-top:2px">Admins only. Every change anyone asked for, including ones that were refused before they started.</p>
		</div>
		{#if auditQ.isPending}
			<div class="pad stack" style="gap:12px" aria-busy="true">{#each [1, 2, 3] as i (i)}<Skeleton h="18px" />{/each}</div>
		{:else if auditQ.isError}
			<div class="pad"><ErrorNote error={auditQ.error} context="Couldn’t load the audit log" onretry={() => auditQ.refetch()} /></div>
		{:else if auditQ.data.length === 0}
			<p class="pad sm muted" style="padding-top:0">No audit entries for this machine.</p>
		{:else}
			<div class="scroll">
				<div role="table" aria-label="Audit log for {m.name}" style="min-width:720px">
					<div role="row" class="trow head" style={cols}>
						<span role="columnheader">When</span><span role="columnheader">Who</span><span role="columnheader">What</span><span role="columnheader">Details</span>
					</div>
					{#each auditQ.data as a (a.id)}
						{@const line = describeAudit(a)}
						<div role="row" class="trow" style={cols}>
							<span role="cell" class="num" title={utcTitle(a.at)}>{auditTime(a.at)}</span>
							<span role="cell">{a.user_id ? session.nameOf(a.user_id, a.user_login) : 'Testlab'}</span>
							<span role="cell">{line.what}</span>
							<span role="cell" class="muted" style="overflow-wrap:anywhere">{line.details}</span>
						</div>
					{/each}
				</div>
			</div>
		{/if}
	</section>
{/if}
