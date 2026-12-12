// Astro integration that registers a Sätteri HAST plugin to wrap every Markdown <table> in a
// keyboard-focusable scrollable region (<div class="tl-table-wrap" role="region" tabindex="0"
// aria-label="…">) at build time. Works before JS hydrates, passes WCAG 2.1 AA
// scrollable-region-focusable site-wide, and keeps native <table> layout & ARIA semantics intact.

function collectCells(node, tagName, out) {
	if (!node || typeof node !== 'object') return;
	if (node.type === 'element' && node.tagName === tagName) {
		out.push(node);
		return;
	}
	if (Array.isArray(node.children)) {
		for (const child of node.children) collectCells(child, tagName, out);
	}
}

function tableLabel(tableNode, ctx) {
	const headers = [];
	const thead = Array.isArray(tableNode.children)
		? tableNode.children.find((c) => c.type === 'element' && c.tagName === 'thead')
		: null;
	collectCells(thead ?? tableNode, 'th', headers);
	const names = headers
		.map((th) => ctx.textContent(th).replace(/\s+/g, ' ').trim())
		.filter(Boolean)
		.slice(0, 4);
	return names.length > 0 ? `Table: ${names.join(', ')}` : 'Data table';
}

function isTableWrap(node) {
	if (node?.type !== 'element' || node.tagName !== 'div') return false;
	const cls = node.properties?.class ?? node.properties?.className;
	if (Array.isArray(cls)) return cls.includes('tl-table-wrap');
	if (typeof cls === 'string') return cls.split(/\s+/).includes('tl-table-wrap');
	return false;
}

function createScrollableTablesHastPlugin() {
	return () => {
		const seenLabels = new Map();
		return {
			name: 'testlab-scrollable-tables',
			element: {
				filter: ['table'],
				visit(node, ctx) {
					if (isTableWrap(ctx.parent(node))) return;
					const base = tableLabel(node, ctx);
					const count = (seenLabels.get(base) ?? 0) + 1;
					seenLabels.set(base, count);
					const ariaLabel = count === 1 ? base : `${base} (${count})`;
					ctx.wrapNode(node, {
						type: 'element',
						tagName: 'div',
						properties: {
							class: 'tl-table-wrap',
							role: 'region',
							tabindex: '0',
							'aria-label': ariaLabel
						},
						children: []
					});
				}
			}
		};
	};
}

export default function scrollableTablesIntegration() {
	return {
		name: 'testlab-scrollable-tables',
		hooks: {
			'astro:config:setup': ({ config }) => {
				const hastPlugins = config.markdown?.processor?.options?.hastPlugins;
				if (!Array.isArray(hastPlugins)) {
					throw new Error(
						'testlab-scrollable-tables expected Astro Sätteri markdown processor with hastPlugins'
					);
				}
				hastPlugins.push(createScrollableTablesHastPlugin());
			}
		}
	};
}
