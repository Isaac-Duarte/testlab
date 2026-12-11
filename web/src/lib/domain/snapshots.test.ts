import { describe, expect, it } from 'vitest';
import { CLEAN_MEANS, CLEAN_MEANS_WITH_PACKS, nowLines, snapshotMeta } from './snapshots.js';

describe('nowLines', () => {
	it('never says the same thing twice', () => {
		for (const [current, count] of [
			[undefined, 0],
			[undefined, 2],
			[{ name: 'clean' }, 1]
		] as const) {
			const { line, sub } = nowLines(current, count);
			expect(line).not.toBe(sub);
			expect(line?.replace(/\.$/, '')).not.toBe(sub);
		}
		expect(nowLines(undefined, 0)).toEqual({ line: null, sub: 'The machine as it is right now' });
		expect(nowLines({ name: 'clean' }, 1).line).toBe(
			'Started from “clean”. Later changes aren’t in any snapshot.'
		);
		expect(nowLines(undefined, 3).line).toBe('Not saved in any snapshot.');
	});
});

describe('snapshotMeta', () => {
	const names: Record<string, string> = { 'dana@example.com': 'Dana Kim' };
	const nameOf = (l: string) => names[l] ?? l;
	it('shows display names, "you", and the login when the person is unknown', () => {
		expect(
			snapshotMeta(
				{ created_by: 'dana@example.com', size_bytes: 512 * 1048576 },
				'me@example.com',
				nameOf
			)
		).toBe('by Dana Kim, 512 MB');
		expect(
			snapshotMeta({ created_by: 'me@example.com', size_bytes: null }, 'me@example.com', nameOf)
		).toBe('by you');
		expect(
			snapshotMeta({ created_by: 'gone@example.com', size_bytes: null }, 'me@example.com', nameOf)
		).toBe('by gone@example.com');
		expect(snapshotMeta({ created_by: null, size_bytes: null }, 'me@example.com', nameOf)).toBe('');
	});
	it('provides clean snapshot explanations for both fresh and pack-baked machines', () => {
		expect(CLEAN_MEANS).toContain('Clean');
		expect(CLEAN_MEANS_WITH_PACKS).toContain('software baked into its base image');
	});
});
