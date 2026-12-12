import { existsSync, readFileSync } from 'node:fs';
import { describe, expect, it } from 'vitest';
import { DOCS, docsUrl } from './docs.js';

const CONTENT = new URL('../../../../docs-site/src/content/docs/', import.meta.url);

function slugs(md: string): Set<string> {
	// Headings as Starlight slugs them (lower case, words joined with dashes), plus {#id}s.
	const out = new Set<string>();
	for (const line of md.split('\n')) {
		const m = /^#{2,6}\s+(.*)$/.exec(line);
		const heading = m?.[1];
		if (!heading) continue;
		const custom = /\{#([\w-]+)\}\s*$/.exec(heading);
		if (custom?.[1]) out.add(custom[1]);
		out.add(
			heading
				.toLowerCase()
				.replace(/`/g, '')
				.replace(/[^\p{L}\p{N}\s-]/gu, '')
				.trim()
				.replace(/\s+/g, '-')
		);
	}
	return out;
}

describe('docs links', () => {
	for (const [name, path] of Object.entries(DOCS)) {
		it(`${name} → /docs/${path} exists`, () => {
			const [page = '', hash] = path.split('#');
			const file = new URL(page === '' ? 'index.md' : `${page.replace(/\/$/, '')}.md`, CONTENT);
			expect(existsSync(file), file.pathname).toBe(true);
			if (hash) expect([...slugs(readFileSync(file, 'utf8'))]).toContain(hash);
		});
	}

	it('builds /docs/ URLs', () => {
		expect(docsUrl('archive')).toBe('/docs/machines/archive/');
		expect(docsUrl('home')).toBe('/docs/');
		expect(docsUrl('packsInstall')).toBe('/docs/packs/install/');
		expect(docsUrl('packsProfiles')).toBe('/docs/packs/profiles/');
		expect(docsUrl('packsRunbooks')).toBe('/docs/packs/runbooks/');
		expect(docsUrl('nodes')).toBe('/docs/admin/nodes/');
	});
});
