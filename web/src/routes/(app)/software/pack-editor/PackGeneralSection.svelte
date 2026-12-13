<script lang="ts">
	// General metadata, required node placement labels, and health-recheck settings for a Software Pack manifest.
	import { untrack } from 'svelte';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import { capacityQuery } from '#lib/data/queries.svelte.js';
	import { parseNodeLabels } from '#lib/domain/nodes.js';
	import { availableNodeLabels } from '#lib/domain/packs.js';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		manifest = $bindable(),
		readOnly,
		isNew
	}: {
		manifest: PackManifest;
		readOnly: boolean;
		isNew: boolean;
	} = $props();

	const capacity = capacityQuery();
	const knownNodeLabels = $derived(availableNodeLabels(capacity.data?.nodes));
	const currentLabels = $derived(manifest.required_node_labels ?? []);

	let labelsDraft = $state(untrack(() => (manifest.required_node_labels ?? []).join(', ')));

	// Keep the text input synchronized when the manifest resets (discard, pack switch, or TOML edit)
	// without clobbering trailing separators while the user is typing.
	$effect(() => {
		const target = manifest.required_node_labels ?? [];
		untrack(() => {
			if (parseNodeLabels(labelsDraft).join('\0') !== target.join('\0')) {
				labelsDraft = target.join(', ');
			}
		});
	});

	function updateLabelsInput(raw: string) {
		labelsDraft = raw;
		manifest.required_node_labels = parseNodeLabels(raw);
	}

	function toggleKnownLabel(label: string) {
		if (readOnly) return;
		const exists = currentLabels.includes(label);
		const next = exists ? currentLabels.filter((l) => l !== label) : [...currentLabels, label];
		manifest.required_node_labels = next;
		labelsDraft = next.join(', ');
	}
</script>

<div class="two-col">
	<div class="field">
		<label class="label" for="pk-name">Name</label>
		<input
			id="pk-name"
			class="input"
			required
			disabled={readOnly}
			bind:value={manifest.name}
			placeholder="Sysmon"
		/>
	</div>
	<div class="field">
		<label class="label" for="pk-slug">Slug</label>
		<input
			id="pk-slug"
			class="input mono"
			required
			disabled={readOnly || !isNew}
			bind:value={manifest.slug}
			placeholder="sysmon"
		/>
		<span class="help">Lowercase letters, digits, hyphens.</span>
	</div>
</div>
<div class="two-col">
	<div class="field">
		<label class="label" for="pk-ver">Version</label>
		<input
			id="pk-ver"
			class="input mono"
			required
			disabled={readOnly}
			bind:value={manifest.version}
		/>
	</div>
	<div class="field">
		<label class="label" for="pk-cat">Category</label>
		<input
			id="pk-cat"
			class="input"
			required
			disabled={readOnly}
			bind:value={manifest.category}
			placeholder="endpoint-agent, diagnostics, general"
		/>
	</div>
</div>
<div class="field">
	<label class="label" for="pk-desc">Description</label>
	<textarea
		id="pk-desc"
		class="input"
		rows="2"
		disabled={readOnly}
		bind:value={manifest.description}></textarea>
</div>
<div class="field">
	<label class="label" for="pk-node-labels">
		Required node labels <span class="opt">(optional)</span>
	</label>
	<input
		id="pk-node-labels"
		class="input sm mono"
		disabled={readOnly}
		value={labelsDraft}
		oninput={(e) => updateLabelsInput(e.currentTarget.value)}
		placeholder="gpu, lab-dmz"
	/>
	<span class="help">
		Comma- or space-separated compute node labels required when placing machines that install this
		pack.
	</span>
	{#if knownNodeLabels.length > 0}
		<div class="row g-6 label-picker" role="group" aria-label="Available compute node labels">
			<span class="xs muted">Node labels:</span>
			{#each knownNodeLabels as lbl (lbl)}
				{@const active = currentLabels.includes(lbl)}
				<button
					type="button"
					class="label-chip mono"
					aria-pressed={active}
					disabled={readOnly}
					onclick={() => toggleKnownLabel(lbl)}
				>
					<Icon name={active ? 'check' : 'nodes'} size={11} />{lbl}
				</button>
			{/each}
		</div>
	{/if}
</div>
<div class="row g-16">
	<label class="check">
		<input type="checkbox" disabled={readOnly} bind:checked={manifest.health.on_revert} />
		<span class="sm">Recheck health after snapshot revert</span>
	</label>
	<label class="check">
		<input type="checkbox" disabled={readOnly} bind:checked={manifest.health.on_boot} />
		<span class="sm">Recheck health after boot</span>
	</label>
</div>

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(180px, 100%), 1fr));
		gap: 12px;
	}
	.label-picker {
		margin-top: 2px;
	}
	.label-chip {
		appearance: none;
		display: inline-flex;
		align-items: center;
		gap: 5px;
		height: 24px;
		padding: 0 8px;
		border-radius: 9999px;
		border: 1px solid var(--border);
		background: var(--muted);
		color: var(--foreground);
		font-size: 12px;
		font-weight: 500;
		cursor: pointer;
		transition:
			background var(--duration-fast) var(--ease-standard),
			border-color var(--duration-fast) var(--ease-standard);
	}
	.label-chip:hover:not([disabled]) {
		background: var(--hover);
		border-color: var(--input);
	}
	.label-chip[aria-pressed='true'] {
		background: var(--secondary);
		border-color: var(--ring);
		font-weight: 600;
	}
	.label-chip:focus-visible {
		outline: 2px solid var(--ring);
		outline-offset: 2px;
	}
	.label-chip[disabled] {
		opacity: 0.6;
		cursor: not-allowed;
	}
	@media (prefers-reduced-motion: reduce) {
		.label-chip {
			transition: none;
		}
	}
</style>
