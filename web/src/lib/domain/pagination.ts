// Pure client-side pagination math for long tables (e.g. the Team audit log).

export interface PageSlice<T> {
	/** Items visible on the current page. */
	items: T[];
	/** Current 1-based page number, clamped to [1, pageCount]. */
	page: number;
	/** Total number of pages (at least 1). */
	pageCount: number;
	/** 1-based index of the first shown item, or 0 when empty. */
	start: number;
	/** 1-based index of the last shown item, or 0 when empty. */
	end: number;
	/** Total number of items across all pages. */
	total: number;
}

/**
 * Slice `items` for a 1-based `page` of `pageSize` rows.
 * Clamps `page` into `[1, pageCount]` and computes 1-based `start`/`end` bounds (0 when empty).
 */
export function paginate<T>(items: readonly T[], page: number, pageSize: number): PageSlice<T> {
	const size = Math.max(1, Math.floor(pageSize));
	const total = items.length;
	const pageCount = Math.max(1, Math.ceil(total / size));
	const current = Math.min(Math.max(1, Math.floor(page)), pageCount);
	if (total === 0) {
		return { items: [], page: 1, pageCount: 1, start: 0, end: 0, total: 0 };
	}
	const offset = (current - 1) * size;
	const slice = items.slice(offset, offset + size);
	return {
		items: slice,
		page: current,
		pageCount,
		start: offset + 1,
		end: offset + slice.length,
		total
	};
}

/** Whether `page` starts at or past `total` items and should reset to page 1. */
export function pageOutOfRange(total: number, page: number, pageSize: number): boolean {
	if (page <= 1) return false;
	const size = Math.max(1, Math.floor(pageSize));
	return total <= (page - 1) * size;
}
