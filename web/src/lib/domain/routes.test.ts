import { describe, expect, it } from 'vitest';
import { aliasFor } from './routes.js';

describe('aliasFor', () => {
	it('sends guessed paths to the real route', () => {
		expect(aliasFor('/agent-profiles')).toBe('/software');
		expect(aliasFor('/Agent-Profiles/')).toBe('/software');
		expect(aliasFor('/admin/software')).toBe('/software');
		expect(aliasFor('/admin/software/packs/new')).toBe('/software/packs/new');
		expect(aliasFor('/nodes')).toBe('/admin/nodes');
		expect(aliasFor('/team')).toBe('/admin/team');
		expect(aliasFor('/system')).toBe('/admin/system');
		expect(aliasFor('/capacity')).toBe('/admin/system');
		expect(aliasFor('/new-machine', '?os=win11-24h2')).toBe('/machines/new?os=win11-24h2');
		expect(aliasFor('/machines')).toBe('/');
		expect(aliasFor('/settings', '', '#storage')).toBe('/settings/security#storage');
		expect(aliasFor('/api-tokens')).toBe('/tokens');
		expect(aliasFor('/account')).toBe('/settings/security');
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
