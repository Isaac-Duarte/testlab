import { describe, expect, it } from 'vitest';
import { retentionText } from './format.js';

describe('retentionText', () => {
	it('says years when it is whole years, days otherwise', () => {
		expect(retentionText(365)).toBe('1 year');
		expect(retentionText(730)).toBe('2 years');
		expect(retentionText(180)).toBe('180 days');
	});
});
