<script lang="ts">
	// Audit log section on the Team page: filterable, paginated event table with CSV export.
	import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
	import { auditQuery, getSession, teamSettingsQuery } from '#lib/data/queries.svelte.js';
	import { describeAudit, type AuditGroup } from '#lib/domain/audit.js';
	import { auditTime, retentionText, utcTitle } from '#lib/domain/format.js';
	import { pageOutOfRange, paginate } from '#lib/domain/pagination.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import SearchBox from '#lib/ui/SearchBox.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';

	const PAGE_SIZES = [25, 50, 100] as const;

	const session = getSession();
	const audit = auditQuery(() => session.isAdmin);
	const team = teamSettingsQuery();

	let filter = $state<'all' | AuditGroup>('all');
	let q = $state('');
	let hideConsole = $state(false);
	let page = $state(1);
	let pageSize = $state<number>(PAGE_SIZES[0]);
	let scrollEl = $state<HTMLDivElement>();

	const who = (a: AuditEntry) => (a.user_id ? session.nameOf(a.user_id, a.user_login) : 'Testlab');
	const totalCount = $derived((audit.data ?? []).length);
	// Every machine entry carries the machine's name in its detail, deleted machines too.
	const rows = $derived.by(() => {
		const needle = q.trim().toLowerCase();
		return (audit.data ?? [])
			.map((a) => ({ a, line: describeAudit(a) }))
			.filter(({ a, line }) => {
				if (filter !== 'all' && line.group !== filter) return false;
				if (hideConsole && (a.action === 'console.open' || a.action === 'console.close'))
					return false;
				if (!needle) return true;
				return [who(a), line.what, line.on, line.details].some((s) =>
					s.toLowerCase().includes(needle)
				);
			});
	});
	const paged = $derived(paginate(rows, page, pageSize));

	function scrollTop() {
		if (scrollEl) scrollEl.scrollTop = 0;
	}

	function setPage(next: number) {
		const clamped = Math.min(Math.max(1, next), paged.pageCount);
		if (clamped === page) return;
		page = clamped;
		scrollTop();
	}

	function onPageSizeChange(e: Event) {
		pageSize = Number((e.currentTarget as HTMLSelectElement).value);
		page = 1;
		scrollTop();
	}

	// Reset to page 1 when filters change or rows shrink below the current page start.
	let lastFilterKey = 'all|false|';
	$effect(() => {
		const key = `${filter}|${hideConsole}|${q.trim().toLowerCase()}`;
		if (key !== lastFilterKey) {
			lastFilterKey = key;
			page = 1;
			scrollTop();
			return;
		}
		if (pageOutOfRange(rows.length, page, pageSize)) {
			page = 1;
			scrollTop();
		}
	});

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
		<div class="row audit-controls">
			<SearchBox
				bind:value={q}
				label="Search audit log"
				placeholder="Person, action or machine"
				width="230px"
			/>
			<label class="row g-6 sm muted hide-console">
				<input type="checkbox" bind:checked={hideConsole} />
				<span>Hide console sessions</span>
			</label>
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
		<p class="pad sm muted body-pad">
			{totalCount > 0 ? 'No audit entries match the current filters.' : 'Nothing here yet.'}
		</p>
	{:else}
		<!-- Focusable so keyboard users can scroll vertically and sideways (it has no controls). -->
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div
			class="scroll audit-scroll"
			bind:this={scrollEl}
			tabindex="0"
			role="region"
			aria-label="Audit log, scrolls horizontally and vertically"
		>
			<div role="table" aria-label="Audit log" class="audit-table">
				<div role="row" class="trow head audit-cols">
					<span role="columnheader">When</span><span role="columnheader">Who</span><span
						role="columnheader"
					>
						What
					</span><span role="columnheader">On</span><span role="columnheader">Details</span>
				</div>
				{#each paged.items as { a, line } (a.id)}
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
		<div class="audit-foot">
			<span class="sm muted num">Showing {paged.start}–{paged.end} of {paged.total}</span>
			<nav class="row g-12" aria-label="Audit log pagination">
				<label class="row g-6 sm muted" for="audit-page-size">
					<span>Rows</span>
					<select
						id="audit-page-size"
						class="input sm num page-size"
						value={String(pageSize)}
						onchange={onPageSizeChange}
					>
						{#each PAGE_SIZES as size (size)}
							<option value={String(size)}>{size}</option>
						{/each}
					</select>
				</label>
				<span class="sm muted num">Page {paged.page} of {paged.pageCount}</span>
				<div class="row g-4">
					<button
						type="button"
						class="btn btn-gh btn-sm"
						disabled={paged.page <= 1}
						onclick={() => setPage(paged.page - 1)}
					>
						Previous
					</button>
					<button
						type="button"
						class="btn btn-gh btn-sm"
						disabled={paged.page >= paged.pageCount}
						onclick={() => setPage(paged.page + 1)}
					>
						Next
					</button>
				</div>
			</nav>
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
	.audit-controls {
		gap: 10px;
		flex-wrap: wrap;
	}
	.hide-console {
		cursor: pointer;
		user-select: none;
		white-space: nowrap;
	}
	.sub-note {
		margin-top: 2px;
	}
	.body-pad {
		padding-top: 0;
	}
	.audit-scroll {
		max-height: min(60vh, 520px);
		overflow: auto;
	}
	.audit-table {
		min-width: 880px;
	}
	.audit-table .trow.head {
		position: sticky;
		top: 0;
		z-index: 1;
		background: var(--muted);
		border-bottom: 1px solid var(--border);
	}
	.audit-table .trow.head + .trow {
		border-top: 0;
	}
	.audit-cols {
		grid-template-columns: 130px 120px minmax(190px, 1.3fr) minmax(140px, 1fr) minmax(220px, 2fr);
	}
	.audit-foot {
		display: flex;
		justify-content: space-between;
		align-items: center;
		gap: 12px;
		flex-wrap: wrap;
		padding: 10px 16px;
		border-top: 1px solid var(--border);
	}
	.page-size {
		width: auto;
		padding: 0 8px;
		font-size: 13px;
	}
</style>
