<script lang="ts">
	// Full-schema profile parameter editor with secret guardrails (`scrub` locked for secrets,
	// `member_visible` and `default` hidden for secrets, `allow_type_secret` explicit opt-in).
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import { PACK_OSES } from '#lib/domain/packs.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import { formatCsvList, parseCsvList } from './pack-manifest.js';

	let {
		manifest = $bindable(),
		readOnly
	}: {
		manifest: PackManifest;
		readOnly: boolean;
	} = $props();

	let expandedIdx = $state<number | null>(0);

	function addParam() {
		const next: ParamDef = {
			key: '',
			label: '',
			kind: 'string',
			required: false,
			scrub: false,
			member_visible: false
		};
		const nextIdx = (manifest.params ?? []).length;
		manifest = { ...manifest, params: [...(manifest.params ?? []), next] };
		expandedIdx = nextIdx;
	}

	function removeParam(idx: number) {
		manifest = {
			...manifest,
			params: (manifest.params ?? []).filter((_, i) => i !== idx)
		};
		if (expandedIdx === idx) expandedIdx = null;
	}

	function toggleOsOnly(p: ParamDef, os: OsFamily, checked: boolean) {
		const prev = p.os_only ?? [];
		const next = checked
			? prev.includes(os)
				? prev
				: [...prev, os]
			: prev.filter((item) => item !== os);
		p.os_only = next.length > 0 ? next : undefined;
		manifest = { ...manifest, params: [...(manifest.params ?? [])] };
	}

	function asDefaultText(v: unknown): string {
		return typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean'
			? String(v)
			: '';
	}
</script>

<section class="card pad stack g-14" aria-labelledby="pk-params-h">
	<div class="between">
		<div>
			<h2 id="pk-params-h" class="sec-title">
				Profile parameters ({manifest.params?.length ?? 0})
			</h2>
			<p class="xs muted">
				Bound in profiles. Secrets are encrypted at rest and never written to TOML.
			</p>
		</div>
		{#if !readOnly}
			<button type="button" class="btn btn-sec btn-sm" onclick={addParam}>
				<Icon name="plus" size={14} />Add parameter
			</button>
		{/if}
	</div>

	{#each manifest.params ?? [] as p, idx (idx)}
		{@const isSecret = p.kind === 'secret'}
		{@const open = expandedIdx === idx || !p.key}
		<div class="subcard stack g-10">
			<div class="between">
				<div class="row g-8 min-0">
					<span class="semi">{p.label || `Parameter #${idx + 1}`}</span>
					{#if p.key}
						<span class="xs muted mono">{p.key}</span>
					{/if}
					{#if isSecret}
						<span class="chip">Secret</span>
					{:else}
						<span class="xs muted mono">{p.kind}</span>
					{/if}
					{#if p.required}
						<span class="xs muted">Required</span>
					{/if}
					{#if p.os_only && p.os_only.length > 0}
						<span class="chip">
							{p.os_only.map((o) => PACK_OSES.find((x) => x.os === o)?.label ?? o).join(', ')} only
						</span>
					{/if}
					{#if p.requires_param}
						<span class="xs muted">Requires: <code class="mono">{p.requires_param}</code></span>
					{/if}
				</div>
				<div class="row g-6">
					<button
						type="button"
						class="btn btn-sec btn-sm"
						aria-expanded={open}
						onclick={() => (expandedIdx = open ? null : idx)}
					>
						{open ? 'Collapse' : readOnly ? 'Details' : 'Edit'}
					</button>
					{#if !readOnly}
						<button type="button" class="btn btn-red btn-sm" onclick={() => removeParam(idx)}>
							Remove
						</button>
					{/if}
				</div>
			</div>

			{#if open}
				<div class="three-col">
					<div class="field">
						<label class="label" for="p-key-{idx}">Key</label>
						<input
							id="p-key-{idx}"
							class="input sm mono"
							required
							disabled={readOnly}
							bind:value={p.key}
							placeholder="reg_code"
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
							placeholder="Device registration code"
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
								if (p.kind === 'secret') {
									p.scrub = true;
									p.member_visible = false;
									delete p.default;
								} else {
									delete p.allow_type_secret;
								}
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

				{#if p.kind === 'enum'}
					<div class="field">
						<label class="label" for="p-vals-{idx}">Allowed values (comma-separated)</label>
						<input
							id="p-vals-{idx}"
							class="input sm mono"
							disabled={readOnly}
							value={formatCsvList(p.values)}
							oninput={(e) => {
								const list = parseCsvList(e.currentTarget.value);
								p.values = list.length > 0 ? list : undefined;
							}}
							placeholder="info, debug"
						/>
					</div>
				{/if}

				<div class="three-col">
					{#if !isSecret}
						<div class="field">
							<label class="label" for="p-def-{idx}">
								Default <span class="opt">(optional)</span>
							</label>
							<input
								id="p-def-{idx}"
								class="input sm mono"
								disabled={readOnly}
								value={asDefaultText(p.default)}
								oninput={(e) => {
									const raw = e.currentTarget.value;
									if (raw === '') delete p.default;
									else if (p.kind === 'bool') p.default = raw === 'true';
									else if (p.kind === 'int' && Number.isFinite(Number(raw)))
										p.default = Number(raw);
									else p.default = raw;
								}}
							/>
						</div>
					{/if}
					<div class="field">
						<label class="label" for="p-pat-{idx}">
							Regex pattern <span class="opt">(optional)</span>
						</label>
						<input
							id="p-pat-{idx}"
							class="input sm mono"
							disabled={readOnly}
							bind:value={p.pattern}
						/>
					</div>
					<div class="field">
						<label class="label" for="p-reqp-{idx}">
							Requires parameter <span class="opt">(optional)</span>
						</label>
						<input
							id="p-reqp-{idx}"
							class="input sm mono"
							disabled={readOnly}
							bind:value={p.requires_param}
							placeholder="proxy"
						/>
					</div>
				</div>

				<div class="field">
					<label class="label" for="p-help-{idx}">
						Help text (Markdown) <span class="opt">(optional)</span>
					</label>
					<textarea
						id="p-help-{idx}"
						class="input"
						rows="2"
						disabled={readOnly}
						value={p.help_md ?? ''}
						oninput={(e) => (p.help_md = e.currentTarget.value || undefined)}
						placeholder="Instructions displayed below this field when admins configure a profile."
					></textarea>
				</div>

				<div class="row g-16">
					<span class="xs muted semi">Restrict to OS:</span>
					{#each PACK_OSES as item (item.os)}
						<label class="check">
							<input
								type="checkbox"
								disabled={readOnly}
								checked={p.os_only?.includes(item.os) ?? false}
								onchange={(e) => toggleOsOnly(p, item.os, e.currentTarget.checked)}
							/>
							<span class="xs">{item.label}</span>
						</label>
					{/each}
				</div>

				<div class="row g-16">
					<label class="check">
						<input type="checkbox" disabled={readOnly} bind:checked={p.required} />
						<span class="xs">Required</span>
					</label>
					<label class="check">
						<input
							type="checkbox"
							disabled={readOnly || isSecret}
							checked={isSecret ? true : p.scrub}
							onchange={(e) => (p.scrub = e.currentTarget.checked)}
						/>
						<span class="xs">
							{isSecret ? 'Scrub from logs (enforced for secrets)' : 'Scrub from logs'}
						</span>
					</label>
					{#if isSecret}
						<label class="check">
							<input
								type="checkbox"
								disabled={readOnly}
								checked={Boolean(p.allow_type_secret)}
								onchange={(e) => (p.allow_type_secret = e.currentTarget.checked || undefined)}
							/>
							<span class="xs">Allow typing this secret into a guest console</span>
						</label>
					{:else}
						<label class="check">
							<input type="checkbox" disabled={readOnly} bind:checked={p.member_visible} />
							<span class="xs">Visible to non-admin members</span>
						</label>
					{/if}
				</div>
			{:else if p.help_md}
				<Markdown text={p.help_md} class="xs muted" />
			{/if}
		</div>
	{:else}
		<p class="sm muted">No parameters. This pack can install statelessly without a profile.</p>
	{/each}
</section>

<style>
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
