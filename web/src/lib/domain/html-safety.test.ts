// Security guard: every Svelte `{@html ...}` tag in the app MUST strictly wrap
// `renderMarkdown(...)` (from `#lib/domain/markdown.js`, which escapes HTML and
// allowlists safe link schemes) so accidental XSS sinks cannot slip into reviews.
import { readdirSync, readFileSync } from 'node:fs';
import { dirname, join, relative, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';

const SRC_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../..');

function collectSvelteFiles(dir: string): string[] {
	const out: string[] = [];
	for (const entry of readdirSync(dir, { withFileTypes: true })) {
		const full = join(dir, entry.name);
		if (entry.isDirectory()) out.push(...collectSvelteFiles(full));
		else if (entry.isFile() && entry.name.endsWith('.svelte')) out.push(full);
	}
	return out.sort();
}

/** Extract the inner expression of every `{@html ...}` tag in a Svelte source file. */
function extractHtmlTags(source: string): string[] {
	const found: string[] = [];
	const needle = '{@html';
	let idx = 0;
	while ((idx = source.indexOf(needle, idx)) !== -1) {
		let depth = 1;
		let pos = idx + needle.length;
		while (pos < source.length && depth > 0) {
			const ch = source[pos];
			if (ch === '{') depth += 1;
			else if (ch === '}') depth -= 1;
			pos += 1;
		}
		if (depth !== 0) {
			found.push(source.slice(idx));
			break;
		}
		found.push(source.slice(idx + needle.length, pos - 1).trim());
		idx = pos;
	}
	return found;
}

const SAFE_HTML_EXPR = /^renderMarkdown\([^()]*\)$/;
const MARKDOWN_IMPORT =
	/import\s+\{[^}]*\brenderMarkdown\b[^}]*\}\s+from\s+['"](?:#lib\/domain\/markdown(?:\.js)?|\.\.?\/[^'"]*markdown(?:\.js)?)['"]/;

describe('Svelte {@html} XSS safety guard', () => {
	it('only allows {@html renderMarkdown(...)} across all web/src/**/*.svelte files', () => {
		const files = collectSvelteFiles(SRC_ROOT);
		expect(files.length).toBeGreaterThan(20);

		const violations: string[] = [];
		let checkedTags = 0;

		for (const file of files) {
			const rel = relative(SRC_ROOT, file);
			const content = readFileSync(file, 'utf8');
			const tags = extractHtmlTags(content);
			if (tags.length === 0) continue;

			if (!MARKDOWN_IMPORT.test(content)) {
				violations.push(`${rel}: uses {@html} without importing renderMarkdown from markdown.js`);
			}
			for (const expr of tags) {
				checkedTags += 1;
				if (!SAFE_HTML_EXPR.test(expr)) {
					violations.push(
						`${rel}: unsafe {@html ${expr}} — must strictly wrap renderMarkdown(...)`
					);
				}
			}
		}

		// All Markdown rendering is centralized in Markdown.svelte, leaving a single {@html} sink.
		expect(checkedTags).toBe(1);
		expect(violations).toEqual([]);
	});
});
