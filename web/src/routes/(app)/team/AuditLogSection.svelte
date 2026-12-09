<script lang="ts">
	// Audit log section on the Team page: filterable event table with CSV export.
	import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
	import { auditQuery, getSession, teamSettingsQuery } from '#lib/data/queries.svelte.js';
	import { describeAudit, type AuditGroup } from '#lib/domain/audit.js';
	import { auditTime, retentionText, utcTitle } from '#lib/domain/format.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const session = getSession();
	const audit = auditQuery(() => session.isAdmin);
	const team = teamSettingsQuery();

	let filter = $state<'all' | AuditGroup>('all');
	// Every machine entry carries the machine's name in its detail, deleted machines too.
	const rows = $derived(
		(audit.data ?? [])
			.map((a) => ({ a, line: describeAudit(a) }))
			.filter((r) => filter === 'all' || r.line.group === filter)
	);
	const who = (a: AuditEntry) => (a.user_id ? session.nameOf(a.user_id, a.user_login) : 'Testlab');

	function exportCsv() {
		const q = (s: string) => `"${s.replace(/"/g, '""')}"`;
		const lines = [['When (UTC)', 'Who', 'What', 'On', 'Details'].map(q).join(',')].concat(
			rows.map(({ a, line }) => [a.at, who(a), line.what, line.on, line.details].map(q).join(','))
		);
		const url = URL.createObjectURL(new Blob([lines.join('\n')], { type: 'text/csv' }));
		const link = Object.assign(document.createElement('a'), {
			href: url,
			download: `testlab-audit-${new Date().toISOString().slice(0, 10)}.csv`
		});
		link.click();
		URL.revokeObjectURL(url);
	}
</script>

<section class="card clip-card" aria-labelledby="audit-t">
	<div class="pad audit-head">
		<div>
			<h2 id="audit-t" class="sec-title">Audit log</h2>
			<p class="sm muted sub-note">
				Newest first, in local time (hover for UTC). {#if team.data}Kept for {retentionText(
						team.data.audit_retention_days
					)}.{/if}
			</p>
		</div>
		<div class="row">
			<Segmented
				label="Filter audit log"
				bind:value={filter}
				options={[
					{ value: 'all', label: 'All' },
					{ value: 'machines', label: 'Machines' },
					{ value: 'admin', label: 'People' }
				]}
			/>
			<button type="button" class="btn btn-gh btn-sm" disabled={!rows.length} onclick={exportCsv}>
				Export CSV
			</button>
		</div>
	</div>

	{#if audit.isPending}
		<div class="pad stack g-12 body-pad" aria-busy="true">
			{#each [1, 2, 3, 4] as i (i)}<Skeleton h="18px" />{/each}
		</div>
	{:else if audit.isError}
		<div class="pad body-pad">
			<ErrorNote
				error={audit.error}
				context="Couldn’t load the audit log"
				onretry={() => audit.refetch()}
			/>
		</div>
	{:else if rows.length === 0}
		<p class="pad sm muted body-pad">Nothing here yet.</p>
	{:else}
		<!-- Focusable so keyboard users can scroll it sideways on narrow screens (it has no controls). -->
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div class="scroll" tabindex="0" role="region" aria-label="Audit log, scrolls sideways">
			<div role="table" aria-label="Audit log" class="audit-table">
				<div role="row" class="trow head audit-cols">
					<span role="columnheader">When</span><span role="columnheader">Who</span><span
						role="columnheader"
					>
						What
					</span><span role="columnheader">On</span><span role="columnheader">Details</span>
				</div>
				{#each rows as { a, line } (a.id)}
					<div role="row" class="trow audit-cols">
						<span role="cell" class="num" title={utcTitle(a.at)}>{auditTime(a.at)}</span>
						<span role="cell">{who(a)}</span>
						<span role="cell" class="medium">{line.what}</span>
						<span role="cell" class="mono wrap-any">{line.on}</span>
						<span role="cell" class="muted wrap-any">{line.details}</span>
					</div>
				{/each}
			</div>
		</div>
	{/if}
</section>

<style>
	.audit-head {
		padding-bottom: 12px;
		display: flex;
		justify-content: space-between;
		align-items: flex-end;
		gap: 12px;
		flex-wrap: wrap;
	}
	.sub-note {
		margin-top: 2px;
	}
	.body-pad {
		padding-top: 0;
	}
	.audit-table {
		min-width: 880px;
	}
	.audit-cols {
		grid-template-columns: 130px 120px minmax(190px, 1.3fr) minmax(140px, 1fr) minmax(220px, 2fr);
	}
</style>
