import { describe, expect, it } from 'vitest';
import { LabApiError } from '#lib/api/client.js';
import { createQueryClient } from './query.js';

describe('createQueryClient', () => {
	it('re-renders on every result change (pages read several queries with short-circuits)', () => {
		expect(createQueryClient().getDefaultOptions().queries?.notifyOnChangeProps).toBe('all');
	});

	it('does not retry answers that will not change', () => {
		const retry = createQueryClient().getDefaultOptions().queries?.retry as (
			n: number,
			e: unknown
		) => boolean;
		expect(retry(0, new LabApiError(404, { code: 'not_found', message: 'x', hint: null }))).toBe(
			false
		);
		expect(retry(0, new LabApiError(502, { code: 'network', message: 'x', hint: null }))).toBe(
			true
		);
		expect(retry(2, new Error('x'))).toBe(false);
	});
});
