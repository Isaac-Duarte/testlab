// A deliberately tiny Markdown renderer for admin-written help text (ADR-0002 #12).
// Everything is HTML-escaped first; the only markup produced is <p>, <ul>/<ol>/<li>,
// <code>, <strong>, <em> and <a> with http(s)/mailto links. Nothing else gets through.

const ESC: Record<string, string> = {
	'&': '&amp;',
	'<': '&lt;',
	'>': '&gt;',
	'"': '&quot;',
	"'": '&#39;'
};
export function escapeHtml(s: string): string {
	return s.replace(/[&<>"']/g, (c) => ESC[c] ?? c);
}

function safeHref(raw: string): string | null {
	const url = raw.trim();
	if (/^(https?:\/\/|mailto:)/i.test(url)) return url;
	return null;
}

/** Inline: `code`, **bold**, *italic*, [text](url). Input is raw text; output is safe HTML. */
export function inline(text: string): string {
	// Split out code spans first so nothing inside them is formatted.
	const parts = text.split(/(`[^`\n]+`)/g);
	return parts
		.map((part) => {
			if (/^`[^`\n]+`$/.test(part)) return `<code>${escapeHtml(part.slice(1, -1))}</code>`;
			let out = '';
			let rest = part;
			const link = /\[([^\]\n]+)\]\(([^)\s]+)\)/;
			let m: RegExpExecArray | null;
			while ((m = link.exec(rest))) {
				out += emphasis(escapeHtml(rest.slice(0, m.index)));
				const href = safeHref(m[2] ?? '');
				const label = emphasis(escapeHtml(m[1] ?? ''));
				out += href
					? `<a href="${escapeHtml(href)}" target="_blank" rel="noopener noreferrer">${label}</a>`
					: label;
				rest = rest.slice(m.index + m[0].length);
			}
			return out + emphasis(escapeHtml(rest));
		})
		.join('');
}

function emphasis(escaped: string): string {
	return escaped
		.replace(/\*\*([^*\n]+)\*\*/g, '<strong>$1</strong>')
		.replace(/(^|[^*\w])\*([^*\n]+)\*(?!\w)/g, '$1<em>$2</em>');
}

/** Block level: paragraphs separated by blank lines, "- " / "* " bullets, "1. " numbered lists. */
export function renderMarkdown(src: string): string {
	const lines = src.replace(/\r\n?/g, '\n').split('\n');
	const html: string[] = [];
	let para: string[] = [];
	let list: { tag: 'ul' | 'ol'; items: string[] } | null = null;

	const flushPara = () => {
		if (para.length) html.push(`<p>${inline(para.join(' '))}</p>`);
		para = [];
	};
	const flushList = () => {
		if (list)
			html.push(
				`<${list.tag}>${list.items.map((i) => `<li>${inline(i)}</li>`).join('')}</${list.tag}>`
			);
		list = null;
	};

	for (const raw of lines) {
		const line = raw.trimEnd();
		const bullet = /^\s*[-*]\s+(.*)$/.exec(line);
		const num = /^\s*\d+[.)]\s+(.*)$/.exec(line);
		const match = bullet ?? num;
		if (match) {
			flushPara();
			const tag = bullet ? 'ul' : 'ol';
			if (list && list.tag !== tag) flushList();
			list ??= { tag, items: [] };
			list.items.push(match[1] ?? '');
		} else if (line.trim() === '') {
			flushPara();
			flushList();
		} else if (list && /^\s{2,}\S/.test(raw)) {
			// Indented continuation of the last list item.
			list.items[list.items.length - 1] += ' ' + line.trim();
		} else {
			flushList();
			para.push(line.trim());
		}
	}
	flushPara();
	flushList();
	return html.join('\n');
}
