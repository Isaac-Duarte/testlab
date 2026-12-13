<script lang="ts">
	// Reusable CodeMirror 6 code editor themed with Testlab monochrome design tokens.
	// Supports TOML, PowerShell, and sh/bash highlighting, read-only GitOps inspection,
	// optional expand/collapse height, and click-to-insert env-var chips.
	import { defaultKeymap, history, historyKeymap, indentWithTab } from '@codemirror/commands';
	import { HighlightStyle, StreamLanguage, syntaxHighlighting } from '@codemirror/language';
	import { powerShell } from '@codemirror/legacy-modes/mode/powershell';
	import { shell } from '@codemirror/legacy-modes/mode/shell';
	import { toml } from '@codemirror/legacy-modes/mode/toml';
	import { Compartment, EditorState, type Extension } from '@codemirror/state';
	import {
		drawSelection,
		EditorView,
		highlightActiveLine,
		highlightActiveLineGutter,
		keymap,
		lineNumbers,
		placeholder as cmPlaceholder
	} from '@codemirror/view';
	import { tags } from '@lezer/highlight';
	import { untrack } from 'svelte';
	import type { CodeLanguage, EnvChip } from './code-editor.js';

	let {
		value = $bindable(''),
		language = 'plain',
		readOnly = false,
		label,
		placeholder = '',
		headerLabel = '',
		headerMeta = '',
		expandable = true,
		minHeight = '220px',
		maxHeight = '420px',
		envChips = [],
		onchange
	}: {
		value?: string;
		language?: CodeLanguage;
		readOnly?: boolean;
		label: string;
		placeholder?: string;
		headerLabel?: string;
		headerMeta?: string;
		expandable?: boolean;
		minHeight?: string;
		maxHeight?: string;
		envChips?: EnvChip[];
		onchange?: (next: string) => void;
	} = $props();

	let hostEl = $state.raw<HTMLDivElement | null>(null);
	let view = $state.raw<EditorView | null>(null);
	let expanded = $state(false);

	const langCompartment = new Compartment();
	const readOnlyCompartment = new Compartment();
	const placeholderCompartment = new Compartment();
	const ariaCompartment = new Compartment();

	const testlabHighlight = HighlightStyle.define([
		{
			tag: [tags.comment, tags.lineComment, tags.blockComment],
			color: 'var(--muted-foreground)',
			fontStyle: 'italic'
		},
		{
			tag: [tags.keyword, tags.controlKeyword, tags.operatorKeyword],
			color: 'var(--foreground)',
			fontWeight: '600'
		},
		{ tag: [tags.string, tags.special(tags.string)], color: 'var(--status-running-text)' },
		{ tag: [tags.number, tags.bool, tags.atom], color: 'var(--status-busy-text)' },
		{
			tag: [tags.variableName, tags.propertyName, tags.attributeName],
			color: 'var(--status-paused-text)'
		},
		{
			tag: [tags.heading, tags.meta, tags.tagName],
			color: 'var(--foreground)',
			fontWeight: '600'
		},
		{ tag: [tags.invalid], color: 'var(--status-error-text)', textDecoration: 'underline' }
	]);

	const testlabTheme = EditorView.theme({
		'&': {
			backgroundColor: 'var(--background)',
			color: 'var(--foreground)',
			fontFamily: 'var(--font-mono)',
			fontSize: '12.5px',
			lineHeight: '1.55'
		},
		'&.cm-focused': {
			outline: 'none'
		},
		'.cm-scroller': {
			fontFamily: 'var(--font-mono)',
			lineHeight: '20px',
			overflow: 'auto',
			padding: '10px 0',
			minHeight: 'var(--cm-min-h, 220px)',
			maxHeight: 'var(--cm-max-h, 420px)'
		},
		'.cm-content': {
			padding: '0 12px',
			caretColor: 'var(--foreground)'
		},
		'.cm-line': {
			lineHeight: '20px',
			minHeight: '20px'
		},
		'.cm-gutters': {
			backgroundColor: 'var(--background)',
			color: 'var(--muted-foreground)',
			borderRight: '1px solid var(--border)',
			userSelect: 'none',
			minWidth: '38px',
			minHeight: '100%'
		},
		'.cm-lineNumbers .cm-gutterElement': {
			padding: '0 8px 0 6px',
			lineHeight: '20px'
		},
		'.cm-lineNumbers .cm-gutterElement:not([style*="height: 0"])': {
			minHeight: '20px'
		},
		'.cm-activeLine': {
			backgroundColor: 'color-mix(in srgb, var(--foreground) 4%, transparent)'
		},
		'.cm-activeLineGutter': {
			backgroundColor: 'color-mix(in srgb, var(--foreground) 6%, transparent)',
			color: 'var(--foreground)'
		},
		'.cm-selectionBackground, &.cm-focused .cm-selectionBackground, ::selection': {
			backgroundColor: 'color-mix(in srgb, var(--ring) 26%, transparent)'
		},
		'.cm-cursor, .cm-dropCursor': {
			borderLeftColor: 'var(--foreground)'
		},
		'.cm-placeholder': {
			color: 'var(--muted-foreground)',
			fontStyle: 'italic'
		}
	});

	function languageExtension(lang: CodeLanguage): Extension {
		switch (lang) {
			case 'toml':
				return StreamLanguage.define(toml);
			case 'powershell':
				return StreamLanguage.define(powerShell);
			case 'shell':
				return StreamLanguage.define(shell);
			case 'plain':
				return [];
		}
	}

	function readOnlyExtensions(ro: boolean): Extension {
		return [
			EditorState.readOnly.of(ro),
			EditorView.editable.of(!ro),
			...(ro ? [] : [highlightActiveLine(), highlightActiveLineGutter()])
		];
	}

	function ariaExtensions(ariaLabel: string, ro: boolean): Extension {
		return [
			EditorView.contentAttributes.of({
				'aria-label': ariaLabel,
				...(ro ? {} : { 'aria-description': 'Press Escape then Tab to move focus out of editor' })
			}),
			...(ro
				? [
						EditorView.editorAttributes.of({
							role: 'region',
							'aria-label': ariaLabel
						})
					]
				: [])
		];
	}

	const lineCount = $derived.by(() => {
		if (!value.trim()) return 0;
		return value.replace(/\r?\n$/, '').split(/\r?\n/).length;
	});
	const resolvedMeta = $derived(
		headerMeta || `${lineCount} ${lineCount === 1 ? 'line' : 'lines'} · UTF-8`
	);

	// Mount CodeMirror once per host element; reconfigure reactively via compartments.
	$effect(() => {
		const el = hostEl;
		if (!el) return;

		const initialDoc = untrack(() => value);
		const initialLang = untrack(() => language);
		const initialRo = untrack(() => readOnly);
		const initialPh = untrack(() => placeholder);
		const initialLabel = untrack(() => label);

		const state = EditorState.create({
			doc: initialDoc,
			extensions: [
				lineNumbers(),
				history(),
				drawSelection(),
				keymap.of([...defaultKeymap, ...historyKeymap, indentWithTab]),
				testlabTheme,
				syntaxHighlighting(testlabHighlight),
				langCompartment.of(languageExtension(initialLang)),
				readOnlyCompartment.of(readOnlyExtensions(initialRo)),
				placeholderCompartment.of(initialPh ? cmPlaceholder(initialPh) : []),
				ariaCompartment.of(ariaExtensions(initialLabel, initialRo)),
				EditorView.updateListener.of((update) => {
					if (!update.docChanged) return;
					const next = update.state.doc.toString();
					if (next !== value) {
						value = next;
						onchange?.(next);
					}
				})
			]
		});

		const nextView = new EditorView({ state, parent: el });
		// Ensure scrollable region is always keyboard-focusable with an accessible name (axe scrollable-region-focusable).
		nextView.scrollDOM.setAttribute('tabindex', '0');
		nextView.scrollDOM.setAttribute('role', 'region');
		nextView.scrollDOM.setAttribute('aria-label', initialLabel);
		view = nextView;

		let alive = true;
		const rafId = requestAnimationFrame(() => {
			if (alive) nextView.requestMeasure();
		});
		if (typeof document !== 'undefined' && 'fonts' in document) {
			void document.fonts.ready.then(() => {
				if (alive) nextView.requestMeasure();
			});
		}

		return () => {
			alive = false;
			cancelAnimationFrame(rafId);
			nextView.destroy();
			view = null;
		};
	});

	// Sync external value changes into CodeMirror without resetting cursor when equal.
	$effect(() => {
		const v = view;
		const next = value;
		if (!v) return;
		const cur = v.state.doc.toString();
		if (cur !== next) {
			v.dispatch({
				changes: { from: 0, to: cur.length, insert: next }
			});
		}
	});

	$effect(() => {
		const v = view;
		const lang = language;
		if (!v) return;
		v.dispatch({ effects: langCompartment.reconfigure(languageExtension(lang)) });
	});

	$effect(() => {
		const v = view;
		const ro = readOnly;
		const lbl = label;
		if (!v) return;
		v.dispatch({
			effects: [
				readOnlyCompartment.reconfigure(readOnlyExtensions(ro)),
				ariaCompartment.reconfigure(ariaExtensions(lbl, ro))
			]
		});
		v.scrollDOM.setAttribute('tabindex', '0');
		v.scrollDOM.setAttribute('role', 'region');
		v.scrollDOM.setAttribute('aria-label', lbl);
	});

	$effect(() => {
		const v = view;
		const ph = placeholder;
		if (!v) return;
		v.dispatch({
			effects: placeholderCompartment.reconfigure(ph ? cmPlaceholder(ph) : [])
		});
	});

	export function insertSnippet(snippet: string) {
		const v = view;
		if (!v || readOnly) return;
		const sel = v.state.selection.main;
		v.dispatch({
			changes: { from: sel.from, to: sel.to, insert: snippet },
			selection: { anchor: sel.from + snippet.length }
		});
		v.focus();
	}
</script>

<div class="stack g-8 min-0">
	{#if envChips.length > 0 && !readOnly}
		<div class="env-strip" role="group" aria-label="Insert environment variable">
			<span class="xs muted env-lbl">Insert env:</span>
			{#each envChips as chip (chip.label)}
				<button
					type="button"
					class="env-chip"
					title="Insert {chip.insert}"
					onclick={() => insertSnippet(chip.insert)}
				>
					{chip.insert}
				</button>
			{/each}
		</div>
	{/if}

	<div class="cm-frame" style="--cm-min-h:{minHeight};--cm-max-h:{expanded ? '68vh' : maxHeight}">
		{#if headerLabel || expandable}
			<div class="cm-head">
				<span class="mono">{headerLabel || label}</span>
				<div class="row g-8">
					<span>{resolvedMeta}</span>
					{#if expandable}
						<button
							type="button"
							class="btn btn-gh btn-sm cm-toggle"
							onclick={() => (expanded = !expanded)}
						>
							{expanded ? 'Collapse' : 'Expand'}
						</button>
					{/if}
				</div>
			</div>
		{/if}
		<div bind:this={hostEl} class="cm-host"></div>
	</div>
</div>

<style>
	.env-strip {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 5px;
	}
	.env-lbl {
		margin-right: 2px;
		white-space: nowrap;
	}
	.env-chip {
		appearance: none;
		font: 500 11.5px/1.2 var(--font-mono);
		padding: 4px 8px;
		border-radius: var(--radius-sm);
		border: 1px solid var(--border);
		background: var(--card);
		color: var(--foreground);
		cursor: pointer;
		white-space: nowrap;
		transition:
			border-color var(--duration-fast) var(--ease-snappy),
			background var(--duration-fast) var(--ease-snappy),
			transform var(--duration-instant) var(--ease-snappy);
	}
	.env-chip:hover {
		border-color: var(--ring);
		background: var(--muted);
	}
	.env-chip:active {
		transform: scale(0.97);
	}
	.env-chip:focus-visible {
		outline: 2px solid var(--ring);
		outline-offset: 1px;
	}
	@media (max-width: 600px) {
		.env-strip {
			flex-wrap: nowrap;
			overflow-x: auto;
			scrollbar-width: none;
			padding-bottom: 2px;
			padding-right: 20px;
			mask-image: linear-gradient(to right, #000 calc(100% - 24px), transparent);
			-webkit-mask-image: linear-gradient(to right, #000 calc(100% - 24px), transparent);
		}
		.env-strip::-webkit-scrollbar {
			display: none;
		}
		.env-strip > * {
			flex: none;
		}
	}
	.cm-frame {
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		overflow: hidden;
		background: var(--background);
		transition: border-color var(--duration-fast) var(--ease-snappy);
	}
	.cm-frame:focus-within {
		border-color: var(--ring);
		box-shadow: 0 0 0 3px color-mix(in srgb, var(--ring) 22%, transparent);
	}
	.cm-head {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		justify-content: space-between;
		gap: 8px;
		padding: 6px 12px;
		border-bottom: 1px solid var(--border);
		background: var(--muted);
		font-size: 12px;
		color: var(--muted-foreground);
	}
	.cm-toggle {
		height: 24px;
		padding: 0 8px;
		font-size: 11.5px;
	}
	.cm-host {
		min-width: 0;
	}
</style>
