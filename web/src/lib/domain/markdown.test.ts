import { describe, expect, it } from 'vitest';
import { escapeHtml, inline, renderMarkdown } from './markdown.js';

describe('renderMarkdown (admin help text)', () => {
	it('escapes all HTML', () => {
		expect(renderMarkdown('<script>alert(1)</script>')).toBe(
			'<p>&lt;script&gt;alert(1)&lt;/script&gt;</p>'
		);
		expect(renderMarkdown('<img src=x onerror=alert(1)>')).not.toContain('<img');
		expect(escapeHtml(`"'&`)).toBe('&quot;&#39;&amp;');
	});
	it('renders paragraphs, lists and inline code', () => {
		expect(renderMarkdown('One\nline\n\nTwo')).toBe('<p>One line</p>\n<p>Two</p>');
		expect(renderMarkdown('- a\n- `b`')).toBe('<ul><li>a</li><li><code>b</code></li></ul>');
		expect(renderMarkdown('1. a\n2. b')).toBe('<ol><li>a</li><li>b</li></ol>');
	});
	it('only links http(s) and mailto, and opens them safely', () => {
		expect(inline('[docs](https://example.com/a?b=1&c=2)')).toBe(
			'<a href="https://example.com/a?b=1&amp;c=2" target="_blank" rel="noopener noreferrer">docs</a>'
		);
		expect(inline('[x](javascript:alert(1))')).not.toContain('href');
		expect(inline('[x](" onmouseover="alert(1))')).not.toContain('onmouseover="');
	});
	it('keeps code spans literal', () => {
		expect(inline('`**not bold** <b>`')).toBe('<code>**not bold** &lt;b&gt;</code>');
		expect(inline('**bold** and *it*')).toBe('<strong>bold</strong> and <em>it</em>');
	});
});
