<script lang="ts">
	// Full-schema install-time options editor (supports os_only, enum values, default, help_md, defer_start).
	import type { InstallOptionDef } from '#lib/api/types/InstallOptionDef.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import { PACK_OSES } from '#lib/domain/packs.js';
	import Icon from '#lib/ui/Icon.svelte';
	import { formatCsvList, parseCsvList } from './pack-manifest.js';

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
			default: false,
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

	function toggleOsOnly(opt: InstallOptionDef, os: OsFamily, checked: boolean) {
		const prev = opt.os_only ?? [];
		const next = checked
			? prev.includes(os)
				? prev
				: [...prev, os]
			: prev.filter((item) => item !== os);
		opt.os_only = next.length > 0 ? next : undefined;
		manifest = { ...manifest, install_options: [...(manifest.install_options ?? [])] };
	}
</script>

<section class="card pad stack g-14" aria-labelledby="pk-opts-h">
	<div class="between">
		<div>
			<h2 id="pk-opts-h" class="sec-title">
				Install-time options ({manifest.install_options?.length ?? 0})
			</h2>
			<p class="xs muted">
				Shown per install on the Machine Software tab and exported as LAB_OPT_*.
			</p>
		</div>
		{#if !readOnly}
			<button type="button" class="btn btn-sec btn-sm" onclick={addOption}>
				<Icon name="plus" size={14} />Add option
			</button>
		{/if}
	</div>

	{#each manifest.install_options ?? [] as opt, idx (idx)}
		<div class="subcard stack g-10">
			<div class="between">
				<span class="xs muted semi">{opt.label || `Option #${idx + 1}`}</span>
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
						placeholder="Start on first boot"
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

			{#if opt.kind === 'enum'}
				<div class="two-col">
					<div class="field">
						<label class="label" for="o-vals-{idx}">Allowed values (comma-separated)</label>
						<input
							id="o-vals-{idx}"
							class="input sm mono"
							disabled={readOnly}
							value={formatCsvList(opt.values)}
							oninput={(e) => {
								const list = parseCsvList(e.currentTarget.value);
								opt.values = list.length > 0 ? list : undefined;
							}}
							placeholder="standard, minimal"
						/>
					</div>
					<div class="field">
						<label class="label" for="o-def-{idx}">Default value</label>
						<input
							id="o-def-{idx}"
							class="input sm mono"
							disabled={readOnly}
							value={typeof opt.default === 'string' ? opt.default : ''}
							oninput={(e) => (opt.default = e.currentTarget.value || undefined)}
						/>
					</div>
				</div>
			{/if}

			<div class="field">
				<label class="label" for="o-help-{idx}">
					Help text (Markdown) <span class="opt">(optional)</span>
				</label>
				<textarea
					id="o-help-{idx}"
					class="input"
					rows="2"
					disabled={readOnly}
					value={opt.help_md ?? ''}
					oninput={(e) => (opt.help_md = e.currentTarget.value || undefined)}
					placeholder="Shown below this option when installing onto a machine."></textarea>
			</div>

			<div class="row g-16">
				<span class="xs muted semi">Restrict to OS:</span>
				{#each PACK_OSES as item (item.os)}
					<label class="check">
						<input
							type="checkbox"
							disabled={readOnly}
							checked={opt.os_only?.includes(item.os) ?? false}
							onchange={(e) => toggleOsOnly(opt, item.os, e.currentTarget.checked)}
						/>
						<span class="xs">{item.label}</span>
					</label>
				{/each}
			</div>

			<div class="row g-16">
				{#if opt.kind === 'bool'}
					<label class="check">
						<input
							type="checkbox"
							disabled={readOnly}
							checked={Boolean(opt.default)}
							onchange={(e) => (opt.default = e.currentTarget.checked)}
						/>
						<span class="xs">Enabled by default</span>
					</label>
				{/if}
				<label class="check">
					<input type="checkbox" disabled={readOnly} bind:checked={opt.defer_start} />
					<span class="xs">Waits until next boot before starting service</span>
				</label>
			</div>
		</div>
	{:else}
		<p class="sm muted">No install-time options.</p>
	{/each}
</section>

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(200px, 100%), 1fr));
		gap: 12px;
	}
	.three-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(150px, 100%), 1fr));
		gap: 12px;
	}
	.subcard {
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
</style>
