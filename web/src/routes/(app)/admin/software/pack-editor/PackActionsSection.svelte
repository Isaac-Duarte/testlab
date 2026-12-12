<script lang="ts">
	// Day-2 actions editor for a Software Pack manifest.
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import { PACK_OSES } from '#lib/domain/packs.js';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		manifest = $bindable(),
		readOnly
	}: {
		manifest: PackManifest;
		readOnly: boolean;
	} = $props();

	function addAction() {
		const next: PackActionDef = {
			slug: '',
			label: '',
			description: '',
			confirm: false,
			requires_installed: true,
			recheck_health: true,
			os: {}
		};
		manifest = { ...manifest, actions: [...(manifest.actions ?? []), next] };
	}

	function removeAction(idx: number) {
		manifest = {
			...manifest,
			actions: (manifest.actions ?? []).filter((_, i) => i !== idx)
		};
	}

	function setActionScript(idx: number, os: OsFamily, script: string) {
		const actions = [...(manifest.actions ?? [])];
		const act = actions[idx];
		if (!act) return;
		const nextOs = { ...act.os };
		if (!script.trim()) {
			delete nextOs[os];
		} else {
			nextOs[os] = {
				shell: os === 'windows' ? 'powershell' : 'bash',
				needs_artifact: false,
				script
			};
		}
		actions[idx] = { ...act, os: nextOs };
		manifest = { ...manifest, actions };
	}
</script>

<div class="between">
	<span class="sm muted">Day-2 actions shown as buttons on the Machine Software tab.</span>
	{#if !readOnly}
		<button type="button" class="btn btn-sec btn-sm" onclick={addAction}>
			<Icon name="plus" size={14} />Add action
		</button>
	{/if}
</div>
{#each manifest.actions ?? [] as act, idx (idx)}
	<div class="subcard stack g-10">
		<div class="between">
			<span class="xs muted mono">Action #{idx + 1}</span>
			{#if !readOnly}
				<button type="button" class="btn btn-red btn-sm" onclick={() => removeAction(idx)}>
					Remove
				</button>
			{/if}
		</div>
		<div class="two-col">
			<div class="field">
				<label class="label" for="a-slug-{idx}">Slug</label>
				<input
					id="a-slug-{idx}"
					class="input sm mono"
					required
					disabled={readOnly}
					bind:value={act.slug}
					placeholder="restart-service"
				/>
			</div>
			<div class="field">
				<label class="label" for="a-lbl-{idx}">Label</label>
				<input
					id="a-lbl-{idx}"
					class="input sm"
					required
					disabled={readOnly}
					bind:value={act.label}
					placeholder="Restart service"
				/>
			</div>
		</div>
		<div class="field">
			<label class="label" for="a-desc-{idx}">Description</label>
			<input id="a-desc-{idx}" class="input sm" disabled={readOnly} bind:value={act.description} />
		</div>
		<div class="row g-14">
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={act.confirm} />
				<span class="xs">Confirm before running</span>
			</label>
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={act.requires_installed} />
				<span class="xs">Requires installed</span>
			</label>
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={act.recheck_health} />
				<span class="xs">Recheck health</span>
			</label>
		</div>
		{#each PACK_OSES as item (item.os)}
			<div class="field">
				<label class="label" for="a-sc-{idx}-{item.os}">{item.label} script</label>
				<textarea
					id="a-sc-{idx}-{item.os}"
					class="input mono"
					rows="2"
					disabled={readOnly}
					value={act.os[item.os]?.script ?? ''}
					oninput={(e) => setActionScript(idx, item.os, e.currentTarget.value)}></textarea>
			</div>
		{/each}
	</div>
{:else}
	<p class="sm muted">No Day-2 actions defined.</p>
{/each}

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
		gap: 12px;
	}
	.subcard {
		padding: 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
</style>
