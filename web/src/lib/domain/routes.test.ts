import { describe, expect, it } from 'vitest';
import { aliasFor } from './routes.js';

describe('aliasFor', () => {
	it('sends guessed paths to the real route', () => {
		expect(aliasFor('/agent-profiles')).toBe('/agents');
		expect(aliasFor('/Agent-Profiles/')).toBe('/agents');
		expect(aliasFor('/new-machine', '?os=win11-24h2')).toBe('/machines/new?os=win11-24h2');
		expect(aliasFor('/machines')).toBe('/');
		expect(aliasFor('/settings', '', '#storage')).toBe('/team#storage');
		expect(aliasFor('/api-tokens')).toBe('/tokens');
		expect(aliasFor('/account')).toBe('/tokens');
	});
	it('keeps a machine id from the singular path', () => {
		expect(aliasFor('/machine/abc-123')).toBe('/machines/abc-123');
		expect(aliasFor('/machine/abc-123/console')).toBe('/machines/abc-123/console');
		expect(aliasFor('/machine/new')).toBe('/machines/new');
	});
	it('leaves everything else to the not-found page', () => {
		expect(aliasFor('/no-such-page')).toBeNull();
		expect(aliasFor('/agents/extra')).toBeNull();
	});
});
