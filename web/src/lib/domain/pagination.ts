// Pure pagination math for long tables (client-side slices and server-paginated endpoints).

export const PAGE_SIZES = [25, 50, 100] as const;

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

export interface ServerPageMeta {
	/** Current 1-based page number derived from offset and limit. */
	page: number;
	/** Total number of pages (at least 1). */
	pageCount: number;
	/** 1-based index of the first shown item, or 0 when empty. */
	start: number;
	/** 1-based index of the last shown item, or 0 when empty. */
	end: number;
	/** Total number of items across all pages. */
	total: number;
	/** Whether a previous page exists. */
	hasPrev: boolean;
	/** Whether a next page exists. */
	hasNext: boolean;
}

/** Total number of pages for `total` items at `pageSize` per page (always at least 1). */
export function pageCountFor(total: number, pageSize: number): number {
	const size = Math.max(1, Math.floor(pageSize));
	return Math.max(1, Math.ceil(Math.max(0, total) / size));
}

/** 0-based row offset for a 1-based `page` and `pageSize`. */
export function pageOffset(page: number, pageSize: number): number {
	const size = Math.max(1, Math.floor(pageSize));
	const p = Math.max(1, Math.floor(page));
	return (p - 1) * size;
}

/** Clamp a 1-based `page` into `[1, pageCountFor(total, pageSize)]`. */
export function clampPage(page: number, total: number, pageSize: number): number {
	const count = pageCountFor(total, pageSize);
	return Math.min(Math.max(1, Math.floor(page)), count);
}

/** Compute display bounds and navigation flags from a server-paginated page response. */
export function serverPageMeta(res: {
	items: readonly unknown[];
	total: number;
	limit: number;
	offset: number;
	has_more?: boolean;
}): ServerPageMeta {
	const size = Math.max(1, Math.floor(res.limit));
	const total = Math.max(0, res.total);
	const offset = Math.max(0, res.offset);
	const pageCount = pageCountFor(total, size);
	const page = Math.min(Math.floor(offset / size) + 1, pageCount);
	const shown = res.items.length;
	const start = total > 0 && shown > 0 ? offset + 1 : 0;
	const end = total > 0 && shown > 0 ? offset + shown : 0;
	return {
		page,
		pageCount,
		start,
		end,
		total,
		hasPrev: page > 1,
		hasNext: res.has_more !== undefined ? res.has_more : page < pageCount
	};
}

/**
 * Slice `items` for a 1-based `page` of `pageSize` rows.
 * Clamps `page` into `[1, pageCount]` and computes 1-based `start`/`end` bounds (0 when empty).
 */
export function paginate<T>(items: readonly T[], page: number, pageSize: number): PageSlice<T> {
	const size = Math.max(1, Math.floor(pageSize));
	const total = items.length;
	const pageCount = pageCountFor(total, size);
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
