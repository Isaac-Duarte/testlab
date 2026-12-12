<script lang="ts">
	// Profile parameter schema editor for a Software Pack manifest.
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		manifest = $bindable(),
		readOnly
	}: {
		manifest: PackManifest;
		readOnly: boolean;
	} = $props();

	function addParam() {
		const next: ParamDef = {
			key: '',
			label: '',
			kind: 'string',
			required: false,
			scrub: false,
			member_visible: false
		};
		manifest = { ...manifest, params: [...(manifest.params ?? []), next] };
	}

	function removeParam(idx: number) {
		manifest = {
			...manifest,
			params: (manifest.params ?? []).filter((_, i) => i !== idx)
		};
	}
</script>

<div class="between">
	<span class="sm muted">Parameters bound in profiles (never stored in TOML).</span>
	{#if !readOnly}
		<button type="button" class="btn btn-sec btn-sm" onclick={addParam}>
			<Icon name="plus" size={14} />Add param
		</button>
	{/if}
</div>
{#each manifest.params ?? [] as p, idx (idx)}
	<div class="subcard stack g-10">
		<div class="between">
			<span class="xs muted mono">Param #{idx + 1}</span>
			{#if !readOnly}
				<button type="button" class="btn btn-red btn-sm" onclick={() => removeParam(idx)}>
					Remove
				</button>
			{/if}
		</div>
		<div class="three-col">
			<div class="field">
				<label class="label" for="p-key-{idx}">Key</label>
				<input
					id="p-key-{idx}"
					class="input sm mono"
					required
					disabled={readOnly}
					bind:value={p.key}
					placeholder="api_token"
				/>
			</div>
			<div class="field">
				<label class="label" for="p-lbl-{idx}">Label</label>
				<input
					id="p-lbl-{idx}"
					class="input sm"
					required
					disabled={readOnly}
					bind:value={p.label}
					placeholder="API token"
				/>
			</div>
			<div class="field">
				<label class="label" for="p-kind-{idx}">Kind</label>
				<select
					id="p-kind-{idx}"
					class="input sm"
					disabled={readOnly}
					bind:value={p.kind}
					onchange={() => {
						if (p.kind === 'secret') p.scrub = true;
					}}
				>
					<option value="string">string</option>
					<option value="secret">secret</option>
					<option value="bool">bool</option>
					<option value="int">int</option>
					<option value="enum">enum</option>
				</select>
			</div>
		</div>
		<div class="two-col">
			<div class="field">
				<label class="label" for="p-pat-{idx}">
					Regex pattern <span class="opt">(optional)</span>
				</label>
				<input id="p-pat-{idx}" class="input sm mono" disabled={readOnly} bind:value={p.pattern} />
			</div>
			<div class="field">
				<label class="label" for="p-reqp-{idx}">
					Requires param <span class="opt">(optional)</span>
				</label>
				<input
					id="p-reqp-{idx}"
					class="input sm mono"
					disabled={readOnly}
					bind:value={p.requires_param}
				/>
			</div>
		</div>
		<div class="row g-14">
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={p.required} />
				<span class="xs">Required</span>
			</label>
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={p.scrub} />
				<span class="xs">Scrub from logs</span>
			</label>
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={p.member_visible} />
				<span class="xs">Visible to members</span>
			</label>
		</div>
	</div>
{:else}
	<p class="sm muted">No parameters. Pack can install statelessly without a profile.</p>
{/each}

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
		gap: 12px;
	}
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
