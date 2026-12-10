<script lang="ts">
	// Table footer with item range, rows-per-page selector, page counter, and Previous/Next.
	import { PAGE_SIZES } from '#lib/domain/pagination.js';

	let {
		id,
		label,
		page,
		pageCount,
		pageSize,
		pageSizes = PAGE_SIZES,
		start,
		end,
		total,
		hasPrev = page > 1,
		hasNext = page < pageCount,
		busy = false,
		onpage,
		onpagesize
	}: {
		id: string;
		label: string;
		page: number;
		pageCount: number;
		pageSize: number;
		pageSizes?: readonly number[];
		start: number;
		end: number;
		total: number;
		hasPrev?: boolean;
		hasNext?: boolean;
		busy?: boolean;
		onpage: (next: number) => void;
		onpagesize: (size: number) => void;
	} = $props();

	function handlePageSizeChange(e: Event) {
		onpagesize(Number((e.currentTarget as HTMLSelectElement).value));
	}
</script>

<div class="pager-foot">
	<span class="sm muted num">
		{#if total > 0 && start > 0}
			Showing {start}–{end} of {total}
		{:else}
			Showing 0 of {total}
		{/if}
	</span>
	<nav class="row g-12" aria-label={label}>
		<label class="row g-6 sm muted" for="{id}-page-size">
			<span>Rows</span>
			<select
				id="{id}-page-size"
				class="input sm num page-size"
				value={String(pageSize)}
				onchange={handlePageSizeChange}
			>
				{#each pageSizes as size (size)}
					<option value={String(size)}>{size}</option>
				{/each}
			</select>
		</label>
		<span class="sm muted num">Page {page} of {pageCount}</span>
		<div class="row g-4">
			<button
				type="button"
				class="btn btn-gh btn-sm"
				disabled={!hasPrev || busy}
				onclick={() => onpage(page - 1)}
			>
				Previous
			</button>
			<button
				type="button"
				class="btn btn-gh btn-sm"
				disabled={!hasNext || busy}
				onclick={() => onpage(page + 1)}
			>
				Next
			</button>
		</div>
	</nav>
</div>

<style>
	.pager-foot {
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
