// After `astro build`: every link (`href`) and asset (`src`) pointing to /docs/… in the built
// pages must resolve to a file or page that exists, and every #anchor to an id on it.
// Run by `npm run build`.
import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

const dist = new URL('../dist/', import.meta.url).pathname;
const pages = [];
(function walk(dir) {
	for (const e of readdirSync(dir, { withFileTypes: true })) {
		const p = join(dir, e.name);
		if (e.isDirectory()) walk(p);
		else if (e.name.endsWith('.html')) pages.push(p);
	}
})(dist);

const ids = new Map();
function idsOf(file) {
	if (!ids.has(file))
		ids.set(
			file,
			new Set([...readFileSync(file, 'utf8').matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]))
		);
	return ids.get(file);
}

const bad = [];
for (const page of pages) {
	const html = readFileSync(page, 'utf8');
	for (const [, href] of html.matchAll(/(?:href|src)="(\/docs\/[^"]*)"/g)) {
		const [path, hash] = href.split('#');
		const rel = path.replace(/^\/docs\//, '');
		if (/\.[a-z0-9]+$/i.test(rel)) {
			if (!existsSync(join(dist, rel)))
				bad.push(`${page.slice(dist.length)}: ${href} (no such file)`);
			continue;
		}
		const target = join(dist, rel, 'index.html');
		if (!existsSync(target)) bad.push(`${page.slice(dist.length)}: ${href} (no such page)`);
		else if (hash && !idsOf(target).has(decodeURIComponent(hash)))
			bad.push(`${page.slice(dist.length)}: ${href} (no such anchor)`);
	}
}
if (bad.length) {
	console.error(`Broken docs links:\n  ${[...new Set(bad)].join('\n  ')}`);
	process.exit(1);
}
console.log(`docs links OK (${pages.length} pages)`);
