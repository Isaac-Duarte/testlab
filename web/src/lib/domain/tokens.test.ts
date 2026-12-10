import { describe, expect, it } from 'vitest';
import type { ApiToken } from '#lib/api/types/ApiToken.js';
import {
	DEFAULT_EXPIRES_DAYS,
	hasTokenDraftErrors,
	tokenStatus,
	validateTokenDraft
} from './tokens.js';

const baseToken = (overrides: Partial<ApiToken> = {}): ApiToken => ({
	id: 'tok-1',
	user_id: 'u-1',
	name: 'work-laptop-claude',
	token_prefix: 'lab_0123abcd',
	scopes: ['lab:read', 'lab:vm'],
	machine_prefix: 'ai-',
	created_at: '2026-12-01T10:00:00Z',
	expires_at: '2027-03-01T10:00:00Z',
	last_used_at: null,
	revoked_at: null,
	...overrides
});

describe('tokenStatus', () => {
	const now = Date.parse('2026-12-10T00:00:00Z');

	it('classifies active, expired, and revoked tokens', () => {
		expect(tokenStatus(baseToken(), now)).toBe('active');
		expect(tokenStatus(baseToken({ expires_at: null }), now)).toBe('active');
		expect(tokenStatus(baseToken({ expires_at: '2026-12-09T23:59:59Z' }), now)).toBe('expired');
		expect(
			tokenStatus(
				baseToken({
					expires_at: '2026-12-01T00:00:00Z',
					revoked_at: '2026-12-02T00:00:00Z'
				}),
				now
			)
		).toBe('revoked');
	});
});

describe('validateTokenDraft', () => {
	it('accepts a valid draft with optional prefix', () => {
		const ok = validateTokenDraft({
			name: 'work-laptop-claude-code',
			scopes: ['lab:read', 'lab:vm'],
			machinePrefix: 'ai-',
			expiresDays: DEFAULT_EXPIRES_DAYS
		});
		expect(hasTokenDraftErrors(ok)).toBe(false);

		const noPrefix = validateTokenDraft({
			name: 'cli',
			scopes: ['lab:read'],
			machinePrefix: '   ',
			expiresDays: 365
		});
		expect(hasTokenDraftErrors(noPrefix)).toBe(false);
	});

	it('rejects empty/too-long name, empty scopes, bad prefix, and out-of-range expiry', () => {
		const bad = validateTokenDraft({
			name: '   ',
			scopes: [],
			machinePrefix: 'ai/bad prefix',
			expiresDays: 400
		});
		expect(hasTokenDraftErrors(bad)).toBe(true);
		expect(bad.name).toBeTruthy();
		expect(bad.scopes).toBeTruthy();
		expect(bad.machinePrefix).toBeTruthy();
		expect(bad.expiresDays).toBeTruthy();

		const tooLong = validateTokenDraft({
			name: 'a'.repeat(65),
			scopes: ['lab:read'],
			machinePrefix: '',
			expiresDays: 0
		});
		expect(tooLong.name).toBeTruthy();
		expect(tooLong.expiresDays).toBeTruthy();
	});
});
