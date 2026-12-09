<script lang="ts">
	// Resize a machine's CPU, RAM, and/or (grow-only) disk size.
	// Enforces OS catalog minimums and grow-only disk rules inline; labd checks quota & host RAM.
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Resources } from '#lib/api/types/Resources.js';
	import { resizeMachine } from '#lib/data/actions.js';
	import { catalogQuery } from '#lib/data/queries.svelte.js';
	import {
		belowMinimum,
		CUSTOM_LIMITS,
		minimumText,
		osLabel,
		PRESETS,
		presetResources
	} from '#lib/domain/catalog.js';
	import { gb, sizeFull } from '#lib/domain/format.js';
	import {
		buildResizeRequest,
		draftFromResources,
		hasResizeChanges,
		matchingPreset,
		presetForResize,
		resourcesFromDraft,
		validateResize
	} from '#lib/domain/resize.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false), m }: { open?: boolean; m: Machine } = $props();

	const cat = catalogQuery();
	const osName = $derived(osLabel(m));
	const osMin = $derived(cat.data?.os.find((o) => o.id === m.os_variant)?.min ?? undefined);
	const minimum = $derived(minimumText(osName, osMin));

	let draft = $state(untrack(() => draftFromResources(m.resources)));
	let busy = $state(false);

	$effect(() => {
		if (open) {
			// Snapshot current resources once on open so live SSE stats updates don't reset edits.
			draft = untrack(() => draftFromResources(m.resources));
			busy = false;
		}
	});

	const presets = $derived(
		PRESETS.map((p) => {
			const base = presetResources(p.id, m.os, cat.data?.presets) as Resources;
			const resources = presetForResize(base, m.resources);
			return {
				id: p.id,
				name: p.name,
				resources,
				disabled: belowMinimum(resources, osMin)
			};
		})
	);

	const nextResources = $derived(resourcesFromDraft(draft));
	const activePreset = $derived(
		matchingPreset(nextResources, m.resources, m.os, cat.data?.presets)
	);
	const validation = $derived(validateResize(draft, m.resources, osName, osMin));
	const changed = $derived(hasResizeChanges(m.resources, nextResources));
	const running = $derived(m.state === 'running');
	const diskGrew = $derived(Number.isInteger(draft.diskGb) && draft.diskGb > m.resources.disk_gib);
	const canSubmit = $derived(!busy && changed && !validation.problem);

	function applyPreset(r: Resources) {
		draft = draftFromResources(r);
	}

	async function confirm() {
		if (!canSubmit) return;
		const req = buildResizeRequest(m.resources, nextResources, running);
		if (!req) return;
		busy = true;
		const job = await resizeMachine(m, req);
		busy = false;
		if (job) open = false;
	}
</script>

<Dialog bind:open title="Resize {m.name}" description="Current size: {sizeFull(m.resources)}.">
	<form
		id="resize-form"
		class="stack"
		style="gap:16px"
		onsubmit={(e) => {
			e.preventDefault();
			void confirm();
		}}
	>
		<div class="stack" style="gap:8px">
			<span class="label">Quick presets</span>
			<div class="preset-grid" role="group" aria-label="Size presets">
				{#each presets as p (p.id)}
					<button
						type="button"
						class="tile preset-tile"
						aria-pressed={activePreset === p.id}
						disabled={p.disabled}
						onclick={() => applyPreset(p.resources)}
					>
						<span class="preset-name">{p.name}</span>
						<span class="preset-ram num">{gb(p.resources.memory_mib)}</span>
						<span class="xs muted num">
							{p.resources.vcpus} vCPU · {p.resources.disk_gib} GB
						</span>
					</button>
				{/each}
			</div>
		</div>

		<fieldset class="stack custom-box" style="gap:10px">
			<legend class="label custom-legend">Resources</legend>
			<div class="custom-fields">
				<div class="field">
					<label class="label" for="resize-cpu">vCPU</label>
					<input
						id="resize-cpu"
						class="input num {validation.field === 'vcpus' ? 'bad' : ''}"
						type="number"
						step="1"
						min={CUSTOM_LIMITS.vcpus[0]}
						max={CUSTOM_LIMITS.vcpus[1]}
						aria-invalid={validation.field === 'vcpus' || undefined}
						bind:value={draft.vcpus}
					/>
				</div>
				<div class="field">
					<label class="label" for="resize-ram">RAM (GB)</label>
					<input
						id="resize-ram"
						class="input num {validation.field === 'memoryGb' ? 'bad' : ''}"
						type="number"
						step="0.5"
						min={CUSTOM_LIMITS.memoryGb[0]}
						max={CUSTOM_LIMITS.memoryGb[1]}
						aria-invalid={validation.field === 'memoryGb' || undefined}
						bind:value={draft.memoryGb}
					/>
				</div>
				<div class="field">
					<label class="label" for="resize-disk">Disk (GB)</label>
					<input
						id="resize-disk"
						class="input num {validation.field === 'diskGb' ? 'bad' : ''}"
						type="number"
						step="1"
						min={m.resources.disk_gib}
						max={CUSTOM_LIMITS.diskGb[1]}
						aria-invalid={validation.field === 'diskGb' || undefined}
						bind:value={draft.diskGb}
					/>
				</div>
			</div>
			{#if validation.problem}
				<p class="help err" role="alert">{validation.problem}</p>
			{:else}
				<p class="help">
					Disk can only grow; the guest partition expands automatically.{minimum
						? ` ${minimum}`
						: ''}
				</p>
			{/if}
		</fieldset>

		{#if running}
			<div class="note warn" role="note">
				<Icon name="warning" />
				<span>
					Resizing requires powering off {m.name}. Testlab will stop it, apply the new size, and
					start it again — save any open work first.{diskGrew
						? ' The guest partition expands automatically as it boots.'
						: ''}
				</span>
			</div>
		{:else if diskGrew}
			<div class="note info" role="note">
				<Icon name="info" />
				<span>The guest partition will expand automatically the next time it starts.</span>
			</div>
		{/if}
	</form>

	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button type="submit" form="resize-form" class="btn btn-pri" disabled={!canSubmit}>
			{busy ? 'Starting…' : running ? 'Stop, resize & start' : 'Resize machine'}
		</button>
	{/snippet}
</Dialog>

<style>
	.preset-grid {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: 8px;
	}
	.preset-tile {
		gap: 4px;
		padding: 10px 12px;
	}
	.preset-tile[aria-pressed='true'] {
		padding: 9px 11px;
	}
	.preset-name {
		font-size: 13px;
		font-weight: 600;
	}
	.preset-ram {
		font-family: var(--font-display);
		font-size: 18px;
		font-weight: 600;
		letter-spacing: -0.02em;
		line-height: 1.2;
	}
	.custom-box {
		border: 1px solid var(--border);
		border-radius: 10px;
		padding: 12px 14px 14px;
		margin: 0;
	}
	.custom-legend {
		padding: 0 6px;
	}
	.custom-fields {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: 10px;
	}
	@media (max-width: 460px) {
		.preset-grid,
		.custom-fields {
			grid-template-columns: 1fr;
		}
	}
</style>
