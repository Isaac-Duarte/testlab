<script lang="ts">
	// Everything done to a machine: its jobs (who, what, how it went) and, for admins, the
	// audit log rows about it. Server-paginated, newest first, local time with UTC on hover.
	import { createQuery } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import { sentence } from '#lib/api/errors.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { describeAudit } from '#lib/domain/audit.js';
	import { auditTime, utcTitle } from '#lib/domain/format.js';
	import { clampPage, PAGE_SIZES, pageOffset, serverPageMeta } from '#lib/domain/pagination.js';
	import { JOB_NAMES, jobStatus } from '#lib/domain/status.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import TablePager from '#lib/ui/TablePager.svelte';

	let { m }: { m: Machine } = $props();
	const session = getSession();

	type ActivityView = 'jobs' | 'audit';
	let view = $state<ActivityView>('jobs');
	const activeView = $derived<ActivityView>(session.isAdmin ? view : 'jobs');

	let jobsPage = $state(1);
	let jobsPageSize = $state<number>(PAGE_SIZES[0]);
	let jobsScrollEl = $state<HTMLDivElement>();

	let auditPage = $state(1);
	let auditPageSize = $state<number>(PAGE_SIZES[0]);
	let auditScrollEl = $state<HTMLDivElement>();

	const jobsOffset = $derived(pageOffset(jobsPage, jobsPageSize));
	const auditOffset = $derived(pageOffset(auditPage, auditPageSize));

	const jobsQ = createQuery(() => ({
		queryKey: keys.machineJobsPage(m.id, jobsPageSize, jobsOffset),
		queryFn: ({ signal }) =>
			api.machineJobs(m.id, { limit: jobsPageSize, offset: jobsOffset }, signal),
		placeholderData: (prev, prevQuery) => (prevQuery?.queryKey[1] === m.id ? prev : undefined)
	}));

	const auditQ = createQuery(() => ({
		queryKey: keys.machineAuditPage(m.id, auditPageSize, auditOffset),
		queryFn: ({ signal }) =>
			api.machineAudit(m.id, { limit: auditPageSize, offset: auditOffset }, signal),
		enabled: session.isAdmin,
		placeholderData: (prev, prevQuery) => (prevQuery?.queryKey[1] === m.id ? prev : undefined)
	}));

	const jobsMeta = $derived(jobsQ.data ? serverPageMeta(jobsQ.data) : null);
	const auditMeta = $derived(auditQ.data ? serverPageMeta(auditQ.data) : null);

	function scrollTop(el: HTMLDivElement | undefined) {
		if (el) el.scrollTop = 0;
	}

	function setJobsPage(next: number) {
		const max = jobsMeta?.pageCount ?? 1;
		const clamped = Math.min(Math.max(1, next), max);
		if (clamped === jobsPage) return;
		jobsPage = clamped;
		scrollTop(jobsScrollEl);
	}

	function setJobsPageSize(size: number) {
		jobsPageSize = size;
		jobsPage = 1;
		scrollTop(jobsScrollEl);
	}

	function setAuditPage(next: number) {
		const max = auditMeta?.pageCount ?? 1;
		const clamped = Math.min(Math.max(1, next), max);
		if (clamped === auditPage) return;
		auditPage = clamped;
		scrollTop(auditScrollEl);
	}

	function setAuditPageSize(size: number) {
		auditPageSize = size;
		auditPage = 1;
		scrollTop(auditScrollEl);
	}

	// Reset both pagers when navigating directly to another machine.
	let lastMachineId: string | null = null;
	$effect(() => {
		const id = m.id;
		if (lastMachineId !== null && lastMachineId !== id) {
			view = 'jobs';
			jobsPage = 1;
			auditPage = 1;
			scrollTop(jobsScrollEl);
			scrollTop(auditScrollEl);
		}
		lastMachineId = id;
	});

	// Clamp back to the last valid page if total rows shrink below the current page.
	$effect(() => {
		if (!jobsQ.data || jobsQ.isPlaceholderData) return;
		const clamped = clampPage(jobsPage, jobsQ.data.total, jobsPageSize);
		if (clamped !== jobsPage) {
			jobsPage = clamped;
			scrollTop(jobsScrollEl);
		}
	});

	$effect(() => {
		if (!auditQ.data || auditQ.isPlaceholderData) return;
		const clamped = clampPage(auditPage, auditQ.data.total, auditPageSize);
		if (clamped !== auditPage) {
			auditPage = clamped;
			scrollTop(auditScrollEl);
		}
	});

	const cols = 'grid-template-columns:150px 120px minmax(200px,2fr) minmax(200px,1.6fr)';
	// The columns' minimum widths, gaps and padding: narrower and the last column sticks out.
	const minWidth = 150 + 120 + 200 + 200 + 3 * 12 + 2 * 16;
</script>

<section class="card clip-card" aria-labelledby="act-t">
	<div class="pad head-pad between">
		<div>
			<h2 id="act-t" class="sec-title">Activity</h2>
			<p class="sm muted sub-note">
				{#if activeView === 'audit'}
					Admins only. Every requested change, including refused ones.
				{:else}
					Jobs on this machine, in local time (hover for UTC).
				{/if}
			</p>
		</div>
		{#if session.isAdmin}
			<Segmented
				bind:value={view}
				label="Activity view"
				options={[
					{ value: 'jobs', label: 'Jobs', count: jobsQ.data?.total },
					{ value: 'audit', label: 'Audit log', count: auditQ.data?.total }
				]}
			/>
		{/if}
	</div>
	{#if activeView === 'jobs'}
		<div class="tray-in">
			{#if jobsQ.isPending}
				<div class="pad stack g-12 body-pad" aria-busy="true">
					{#each [1, 2, 3, 4] as i (i)}<Skeleton h="18px" />{/each}
				</div>
			{:else if jobsQ.isError}
				<div class="pad body-pad">
					<ErrorNote
						error={jobsQ.error}
						context="Couldn’t load the activity"
						onretry={() => jobsQ.refetch()}
					/>
				</div>
			{:else if jobsQ.data.total === 0}
				<p class="pad sm muted body-pad">No activity yet.</p>
			{:else if jobsMeta}
				<!-- Focusable so keyboard users can scroll vertically and sideways (it has no controls). -->
				<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
				<div
					class="scroll activity-scroll"
					class:is-fetching={jobsQ.isPlaceholderData}
					bind:this={jobsScrollEl}
					tabindex="0"
					role="region"
					aria-label="Activity, scrolls horizontally and vertically"
					aria-busy={jobsQ.isPlaceholderData ? 'true' : undefined}
				>
					<div
						role="table"
						aria-label="Activity"
						class="activity-table"
						style="min-width:{minWidth}px"
					>
						<div role="row" class="trow head" style={cols}>
							<span role="columnheader">When</span><span role="columnheader">Who</span><span
								role="columnheader"
							>
								What
							</span><span role="columnheader">Result</span>
						</div>
						{#each jobsQ.data.items as j (j.id)}
							{@const look = jobStatus(j)}
							<div role="row" class="trow" style={cols}>
								<span role="cell" class="num" title={utcTitle(j.created_at)}>
									{auditTime(j.created_at)}
								</span>
								<span role="cell">{session.nameOf(j.user_id)}</span>
								<span role="cell">
									{JOB_NAMES[j.kind]}<span class="xs muted msg-line">{j.message}</span>
								</span>
								<span role="cell" class="stack" style="gap:2px">
									<StatusBadge {look} dense />
									{#if j.error}<span class="xs err-text">
											{sentence(j.error.message)}
										</span>{#if j.error.hint}<span class="xs muted">
												{sentence(j.error.hint)}
											</span>{/if}{/if}
								</span>
							</div>
						{/each}
					</div>
				</div>
				<TablePager
					id="activity"
					label="Activity pagination"
					page={jobsMeta.page}
					pageCount={jobsMeta.pageCount}
					pageSize={jobsPageSize}
					start={jobsMeta.start}
					end={jobsMeta.end}
					total={jobsMeta.total}
					hasPrev={jobsMeta.hasPrev}
					hasNext={jobsMeta.hasNext}
					busy={jobsQ.isPlaceholderData}
					onpage={setJobsPage}
					onpagesize={setJobsPageSize}
				/>
			{/if}
		</div>
	{:else}
		<div class="tray-in" role="region" aria-label="Audit log for this machine">
			{#if auditQ.isPending}
				<div class="pad stack g-12 body-pad" aria-busy="true">
					{#each [1, 2, 3] as i (i)}<Skeleton h="18px" />{/each}
				</div>
			{:else if auditQ.isError}
				<div class="pad body-pad">
					<ErrorNote
						error={auditQ.error}
						context="Couldn’t load the audit log"
						onretry={() => auditQ.refetch()}
					/>
				</div>
			{:else if auditQ.data.total === 0}
				<p class="pad sm muted body-pad">No audit entries for this machine.</p>
			{:else if auditMeta}
				<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
				<div
					class="scroll activity-scroll"
					class:is-fetching={auditQ.isPlaceholderData}
					bind:this={auditScrollEl}
					tabindex="0"
					role="region"
					aria-label="Audit log for {m.name}, scrolls horizontally and vertically"
					aria-busy={auditQ.isPlaceholderData ? 'true' : undefined}
				>
					<div
						role="table"
						aria-label="Audit log for {m.name}"
						class="activity-table"
						style="min-width:{minWidth}px"
					>
						<div role="row" class="trow head" style={cols}>
							<span role="columnheader">When</span><span role="columnheader">Who</span><span
								role="columnheader"
							>
								What
							</span><span role="columnheader">Details</span>
						</div>
						{#each auditQ.data.items as a (a.id)}
							{@const line = describeAudit(a)}
							<div role="row" class="trow" style={cols}>
								<span role="cell" class="num" title={utcTitle(a.at)}>{auditTime(a.at)}</span>
								<span role="cell">
									{a.user_id ? session.nameOf(a.user_id, a.user_login) : 'Testlab'}
								</span>
								<span role="cell">{line.what}</span>
								<span role="cell" class="muted wrap-any">{line.details}</span>
							</div>
						{/each}
					</div>
				</div>
				<TablePager
					id="machine-audit"
					label="Machine audit log pagination"
					page={auditMeta.page}
					pageCount={auditMeta.pageCount}
					pageSize={auditPageSize}
					start={auditMeta.start}
					end={auditMeta.end}
					total={auditMeta.total}
					hasPrev={auditMeta.hasPrev}
					hasNext={auditMeta.hasNext}
					busy={auditQ.isPlaceholderData}
					onpage={setAuditPage}
					onpagesize={setAuditPageSize}
				/>
			{/if}
		</div>
	{/if}
</section>

<style>
	.head-pad {
		padding-bottom: 12px;
	}
	.sub-note {
		margin-top: 2px;
	}
	.body-pad {
		padding-top: 0;
	}
	.msg-line {
		display: block;
	}
	.activity-scroll {
		max-height: min(60vh, 520px);
		overflow: auto;
		transition: opacity 120ms ease;
	}
	.activity-scroll.is-fetching {
		opacity: 0.6;
	}
	.activity-table .trow.head {
		position: sticky;
		top: 0;
		z-index: 1;
		background: var(--muted);
		border-bottom: 1px solid var(--border);
	}
	.activity-table .trow.head + .trow {
		border-top: 0;
	}
</style>
