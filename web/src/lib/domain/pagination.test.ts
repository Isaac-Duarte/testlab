import { describe, expect, it } from 'vitest';
import { pageOutOfRange, paginate } from './pagination.js';

const range = (n: number) => Array.from({ length: n }, (_, i) => i + 1);

describe('paginate', () => {
	it('returns an empty first page for empty input', () => {
		expect(paginate([], 1, 25)).toEqual({
			items: [],
			page: 1,
			pageCount: 1,
			start: 0,
			end: 0,
			total: 0
		});
		expect(paginate([], 4, 25).page).toBe(1);
	});

	it('returns a single page when items fit within pageSize', () => {
		expect(paginate(range(12), 1, 25)).toEqual({
			items: range(12),
			page: 1,
			pageCount: 1,
			start: 1,
			end: 12,
			total: 12
		});
	});

	it('slices exact and partial pages with 1-based bounds', () => {
		const rows = range(60);
		expect(paginate(rows, 1, 25)).toEqual({
			items: range(25),
			page: 1,
			pageCount: 3,
			start: 1,
			end: 25,
			total: 60
		});
		expect(paginate(rows, 2, 25)).toMatchObject({
			page: 2,
			pageCount: 3,
			start: 26,
			end: 50,
			total: 60
		});
		expect(paginate(rows, 2, 25).items[0]).toBe(26);
		expect(paginate(rows, 2, 25).items.at(-1)).toBe(50);

		const last = paginate(rows, 3, 25);
		expect(last).toMatchObject({ page: 3, pageCount: 3, start: 51, end: 60, total: 60 });
		expect(last.items).toHaveLength(10);
	});

	it('clamps out-of-bounds and fractional page/pageSize values', () => {
		const rows = range(50);
		expect(paginate(rows, 0, 25).page).toBe(1);
		expect(paginate(rows, -3, 25).page).toBe(1);
		expect(paginate(rows, 99, 25)).toMatchObject({ page: 2, pageCount: 2, start: 26, end: 50 });
		expect(paginate(rows, 1.9, 0)).toMatchObject({ page: 1, pageCount: 50, start: 1, end: 1 });
	});
});

describe('pageOutOfRange', () => {
	it('is false on page 1 even when empty', () => {
		expect(pageOutOfRange(0, 1, 25)).toBe(false);
		expect(pageOutOfRange(10, 1, 25)).toBe(false);
	});

	it('detects when total shrinks below the current page start', () => {
		// Page 2 with pageSize 25 starts at index 25 (item 26).
		expect(pageOutOfRange(26, 2, 25)).toBe(false);
		expect(pageOutOfRange(25, 2, 25)).toBe(true);
		expect(pageOutOfRange(0, 2, 25)).toBe(true);
		// Page 3 starts at index 50 (item 51).
		expect(pageOutOfRange(51, 3, 25)).toBe(false);
		expect(pageOutOfRange(50, 3, 25)).toBe(true);
	});
});
