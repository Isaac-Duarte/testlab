<script lang="ts">
	// Install-time options editor for a Software Pack manifest.
	import type { InstallOptionDef } from '#lib/api/types/InstallOptionDef.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		manifest = $bindable(),
		readOnly
	}: {
		manifest: PackManifest;
		readOnly: boolean;
	} = $props();

	function addOption() {
		const next: InstallOptionDef = {
			key: '',
			label: '',
			kind: 'bool',
			defer_start: false
		};
		manifest = { ...manifest, install_options: [...(manifest.install_options ?? []), next] };
	}

	function removeOption(idx: number) {
		manifest = {
			...manifest,
			install_options: (manifest.install_options ?? []).filter((_, i) => i !== idx)
		};
	}
</script>

<div class="between">
	<span class="sm muted">Install-time options passed when installing onto a machine.</span>
	{#if !readOnly}
		<button type="button" class="btn btn-sec btn-sm" onclick={addOption}>
			<Icon name="plus" size={14} />Add option
		</button>
	{/if}
</div>
{#each manifest.install_options ?? [] as opt, idx (idx)}
	<div class="subcard stack g-10">
		<div class="between">
			<span class="xs muted mono">Option #{idx + 1}</span>
			{#if !readOnly}
				<button type="button" class="btn btn-red btn-sm" onclick={() => removeOption(idx)}>
					Remove
				</button>
			{/if}
		</div>
		<div class="three-col">
			<div class="field">
				<label class="label" for="o-key-{idx}">Key</label>
				<input
					id="o-key-{idx}"
					class="input sm mono"
					required
					disabled={readOnly}
					bind:value={opt.key}
					placeholder="start_on_first_boot"
				/>
			</div>
			<div class="field">
				<label class="label" for="o-lbl-{idx}">Label</label>
				<input
					id="o-lbl-{idx}"
					class="input sm"
					required
					disabled={readOnly}
					bind:value={opt.label}
					placeholder="Start on next boot"
				/>
			</div>
			<div class="field">
				<label class="label" for="o-kind-{idx}">Kind</label>
				<select id="o-kind-{idx}" class="input sm" disabled={readOnly} bind:value={opt.kind}>
					<option value="bool">bool</option>
					<option value="enum">enum</option>
				</select>
			</div>
		</div>
		<label class="check">
			<input type="checkbox" disabled={readOnly} bind:checked={opt.defer_start} />
			<span class="xs">Defer service start until next boot</span>
		</label>
	</div>
{:else}
	<p class="sm muted">No install-time options.</p>
{/each}

<style>
	.three-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(130px, 1fr));
		gap: 10px;
	}
	.subcard {
		padding: 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
</style>
