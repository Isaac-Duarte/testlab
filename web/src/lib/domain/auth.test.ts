import { describe, expect, it } from 'vitest';
import {
	formatBase32Groups,
	MIN_PASSWORD_LEN,
	normalizeOtpInput,
	parseFragmentToken,
	passwordProblem,
	resolveInviteUrl
} from './auth.js';

describe('parseFragmentToken', () => {
	it('extracts a token from #token=... fragments', () => {
		expect(parseFragmentToken('#token=abc123_XYZ')).toBe('abc123_XYZ');
		expect(parseFragmentToken('token=plain-token')).toBe('plain-token');
		expect(parseFragmentToken('#foo=1&token=encoded%2Bval')).toBe('encoded+val');
	});

	it('returns null when fragment or token parameter is absent', () => {
		expect(parseFragmentToken('')).toBeNull();
		expect(parseFragmentToken('#')).toBeNull();
		expect(parseFragmentToken('#other=123')).toBeNull();
		expect(parseFragmentToken('#token=   ')).toBeNull();
	});
});

describe('resolveInviteUrl', () => {
	it('joins relative fragment paths with the current origin', () => {
		expect(resolveInviteUrl('/invite#token=secret1', 'https://lab.example.com/')).toBe(
			'https://lab.example.com/invite#token=secret1'
		);
		expect(resolveInviteUrl('reset-password#token=rst1', 'https://lab.example.com')).toBe(
			'https://lab.example.com/reset-password#token=rst1'
		);
	});

	it('preserves already-qualified URLs', () => {
		expect(
			resolveInviteUrl('https://custom.example.com/invite#token=t1', 'https://lab.example.com')
		).toBe('https://custom.example.com/invite#token=t1');
	});
});

describe('password & OTP helpers', () => {
	it('enforces the minimum password length', () => {
		expect(passwordProblem('short')).toContain(String(MIN_PASSWORD_LEN));
		expect(passwordProblem('a'.repeat(MIN_PASSWORD_LEN))).toBe('');
	});

	it('groups Base32 secrets in 4-character blocks and trims OTP input', () => {
		expect(formatBase32Groups('jbswy3dpehpk3pxp')).toBe('JBSW Y3DP EHPK 3PXP');
		expect(normalizeOtpInput(' 123456 ')).toBe('123456');
	});
});
