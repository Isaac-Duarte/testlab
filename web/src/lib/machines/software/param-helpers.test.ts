import { describe, expect, it } from 'vitest';
import type { ParamDef } from '#lib/api/types/ParamDef.js';
import { asText, visibleParams } from './param-helpers.js';

function param(overrides: Partial<ParamDef> & Pick<ParamDef, 'key'>): ParamDef {
	return {
		label: overrides.key,
		kind: 'string',
		required: false,
		scrub: false,
		member_visible: true,
		...overrides
	};
}

describe('param-helpers', () => {
	describe('visibleParams', () => {
		const allParams: ParamDef[] = [
			param({ key: 'enrollment_key', kind: 'secret', scrub: true, member_visible: false }),
			param({ key: 'tenant', kind: 'string', default: 'acme' }),
			param({ key: 'retries', kind: 'int', default: 3, os_only: [] }),
			param({ key: 'msi_flags', kind: 'string', os_only: ['windows'] }),
			param({ key: 'systemd_unit', kind: 'string', os_only: ['linux'] }),
			param({ key: 'unix_socket', kind: 'string', os_only: ['linux', 'mac_os'] }),
			param({
				key: 'win_secret',
				kind: 'secret',
				scrub: true,
				member_visible: false,
				os_only: ['windows']
			})
		];

		it('always excludes secret parameters regardless of OS restriction', () => {
			for (const os of ['windows', 'linux', 'mac_os'] as const) {
				const keys = visibleParams(allParams, os).map((p) => p.key);
				expect(keys).not.toContain('enrollment_key');
				expect(keys).not.toContain('win_secret');
			}
		});

		it('filters non-secret parameters by os_only while keeping unrestricted ones', () => {
			expect(visibleParams(allParams, 'windows').map((p) => p.key)).toEqual([
				'tenant',
				'retries',
				'msi_flags'
			]);
			expect(visibleParams(allParams, 'linux').map((p) => p.key)).toEqual([
				'tenant',
				'retries',
				'systemd_unit',
				'unix_socket'
			]);
			expect(visibleParams(allParams, 'mac_os').map((p) => p.key)).toEqual([
				'tenant',
				'retries',
				'unix_socket'
			]);
		});

		it('returns an empty list for undefined or empty params and preserves default metadata', () => {
			expect(visibleParams(undefined, 'linux')).toEqual([]);
			expect(visibleParams([], 'windows')).toEqual([]);

			const res = visibleParams(allParams, 'linux');
			expect(res[0]).toMatchObject({ key: 'tenant', default: 'acme' });
			expect(res[1]).toMatchObject({ key: 'retries', default: 3 });
		});
	});

	describe('asText', () => {
		it('stringifies strings, numbers, and booleans faithfully', () => {
			expect(asText('hello')).toBe('hello');
			expect(asText('')).toBe('');
			expect(asText(0)).toBe('0');
			expect(asText(-42)).toBe('-42');
			expect(asText(3.14)).toBe('3.14');
			expect(asText(true)).toBe('true');
			expect(asText(false)).toBe('false');
		});

		it('returns empty string for nullish and non-scalar values', () => {
			expect(asText(null)).toBe('');
			expect(asText(undefined)).toBe('');
			expect(asText({})).toBe('');
			expect(asText(['a', 'b'])).toBe('');
			expect(asText(Symbol('x'))).toBe('');
			expect(asText(() => 'fn')).toBe('');
		});
	});
});
