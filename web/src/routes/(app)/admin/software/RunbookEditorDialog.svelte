<script lang="ts">
	// Visual editor for a standalone Runbook Script (create, edit, or read-only GitOps inspect).
	import { packsApi } from '#lib/api/packs.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackShell } from '#lib/api/types/PackShell.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import type { RunbookManifest } from '#lib/api/types/RunbookManifest.js';
	import type { RunbookScript } from '#lib/api/types/RunbookScript.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { emptyRunbookManifest, PACK_OSES } from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		runbook = null
	}: {
		open?: boolean;
		runbook?: RunbookScript | null;
	} = $props();

	let manifest = $state<RunbookManifest>(emptyRunbookManifest());
	let secrets = $state<Record<string, string>>({});
	let clearSecrets = $state<Record<string, boolean>>({});
	let osTab = $state<OsFamily>('windows');
	let busy = $state(false);
	let error = $state<unknown>(null);

	const readOnly = $derived(runbook?.source === 'gitops');
	const isNew = $derived(!runbook);

	function cloneManifest(src: RunbookManifest): RunbookManifest {
		const c = JSON.parse(JSON.stringify(src)) as RunbookManifest;
		c.params ??= [];
		c.os ??= {};
		return c;
	}

	$effect(() => {
		if (open) {
			manifest = runbook ? cloneManifest(runbook.manifest) : emptyRunbookManifest();
			secrets = {};
			clearSecrets = {};
			osTab = 'windows';
			error = null;
		}
	});

	function addParam() {
		const next: ParamDef = {
			key: '',
			label: '',
			kind: 'string',
			required: false,
			scrub: false,
			member_visible: true
		};
		manifest = { ...manifest, params: [...(manifest.params ?? []), next] };
	}

	function removeParam(idx: number) {
		manifest = { ...manifest, params: (manifest.params ?? []).filter((_, i) => i !== idx) };
	}

	function setOsScript(os: OsFamily, script: string) {
		const nextOs = { ...manifest.os };
		if (!script.trim()) {
			delete nextOs[os];
		} else {
			nextOs[os] = {
				shell: nextOs[os]?.shell ?? (os === 'windows' ? 'powershell' : 'bash'),
				needs_artifact: false,
				timeout_secs: nextOs[os]?.timeout_secs,
				script
			};
		}
		manifest = { ...manifest, os: nextOs };
	}

	function setOsShell(os: OsFamily, shell: PackShell) {
		const cur = manifest.os[os];
		if (!cur) return;
		manifest = { ...manifest, os: { ...manifest.os, [os]: { ...cur, shell } } };
	}

	async function save(e: SubmitEvent) {
		e.preventDefault();
		if (busy || readOnly) return;
		busy = true;
		error = null;
		const cleanSecrets: Record<string, string> = {};
		for (const [k, v] of Object.entries(secrets)) {
			if (v.length > 0) cleanSecrets[k] = v;
		}
		const toClear = Object.entries(clearSecrets)
			.filter(([, on]) => on)
			.map(([k]) => k);
		try {
			const body = cloneManifest(manifest);
			const saved = runbook
				? await packsApi.updateRunbook(runbook.id, {
						manifest: body,
						...(Object.keys(cleanSecrets).length > 0 ? { secrets: cleanSecrets } : {}),
						...(toClear.length > 0 ? { clear_secrets: toClear } : {})
					})
				: await packsApi.createRunbook({ manifest: body, secrets: cleanSecrets });
			toasts.success(
				runbook ? `Updated runbook “${saved.name}”` : `Created runbook “${saved.name}”`
			);
			void refresh(keys.runbooks);
			open = false;
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	wide
	title={isNew ? 'New runbook' : readOnly ? `Inspect ${runbook?.name}` : `Edit ${runbook?.name}`}
	description={readOnly
		? 'Managed by packs_dir GitOps (read-only).'
		: 'Admin-authored diagnostic or maintenance script executable on running machines.'}
>
	<form id="runbook-editor-form" class="stack g-14 editor-body" onsubmit={save}>
		<div class="two-col">
			<div class="field">
				<label class="label" for="rb-name">Name</label>
				<input
					id="rb-name"
					class="input"
					required
					disabled={readOnly}
					bind:value={manifest.name}
					placeholder="Network diagnostics"
				/>
			</div>
			<div class="field">
				<label class="label" for="rb-slug">Slug</label>
				<input
					id="rb-slug"
					class="input mono"
					required
					disabled={readOnly || !isNew}
					bind:value={manifest.slug}
					placeholder="net-diag"
				/>
			</div>
		</div>
		<div class="two-col">
			<div class="field">
				<label class="label" for="rb-cat">Category</label>
				<input
					id="rb-cat"
					class="input"
					required
					disabled={readOnly}
					bind:value={manifest.category}
				/>
			</div>
			<div class="field">
				<label class="label" for="rb-ver">Version</label>
				<input
					id="rb-ver"
					class="input mono"
					required
					disabled={readOnly}
					bind:value={manifest.version}
				/>
			</div>
		</div>
		<div class="field">
			<label class="label" for="rb-desc">Description</label>
			<textarea
				id="rb-desc"
				class="input"
				rows="2"
				disabled={readOnly}
				bind:value={manifest.description}></textarea>
		</div>
		<div class="row g-14">
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={manifest.safety_snapshot} />
				<span class="xs">Safety snapshot</span>
			</label>
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={manifest.confirm} />
				<span class="xs">Confirm before running</span>
			</label>
			<label class="check">
				<input type="checkbox" disabled={readOnly} bind:checked={manifest.collect_bundle} />
				<span class="xs">Capture $LAB_BUNDLE_DIR zip</span>
			</label>
		</div>

		<div class="stack g-8">
			<div class="between">
				<span class="label">Parameters ({manifest.params?.length ?? 0})</span>
				{#if !readOnly}
					<button type="button" class="btn btn-sec btn-sm" onclick={addParam}>
						<Icon name="plus" size={14} />Add param
					</button>
				{/if}
			</div>
			{#each manifest.params ?? [] as p, idx (idx)}
				{@const isSet = !!runbook?.secret_keys_set.includes(p.key)}
				<div class="subcard stack g-8">
					<div class="three-col">
						<input
							class="input sm mono"
							required
							disabled={readOnly}
							bind:value={p.key}
							placeholder="param_key"
							aria-label="Parameter key"
						/>
						<input
							class="input sm"
							required
							disabled={readOnly}
							bind:value={p.label}
							placeholder="Label"
							aria-label="Parameter label"
						/>
						<div class="kind-cell">
							<select
								class="input sm"
								disabled={readOnly}
								bind:value={p.kind}
								aria-label="Parameter kind"
							>
								<option value="string">string</option>
								<option value="secret">secret</option>
								<option value="bool">bool</option>
								<option value="int">int</option>
								<option value="enum">enum</option>
							</select>
							{#if !readOnly}
								<button
									type="button"
									class="btn btn-red btn-sm"
									aria-label="Remove parameter"
									onclick={() => removeParam(idx)}
								>
									×
								</button>
							{/if}
						</div>
					</div>
					{#if p.kind === 'secret' && p.key}
						<div class="field">
							<input
								class="input sm mono"
								type="password"
								autocomplete="off"
								value={secrets[p.key] ?? ''}
								oninput={(e) => (secrets = { ...secrets, [p.key]: e.currentTarget.value })}
								placeholder={isSet ? 'Stored sealed (leave blank to keep)' : 'Enter secret value'}
								aria-label="Secret value for {p.key}"
							/>
							{#if isSet}
								<label class="check">
									<input
										type="checkbox"
										checked={!!clearSecrets[p.key]}
										onchange={(e) =>
											(clearSecrets = { ...clearSecrets, [p.key]: e.currentTarget.checked })}
									/>
									<span class="xs muted">Clear stored secret</span>
								</label>
							{/if}
						</div>
					{/if}
				</div>
			{/each}
		</div>

		<div class="stack g-10">
			<span class="label">Per-OS scripts</span>
			<div class="seg" role="group" aria-label="Runbook OS scripts">
				{#each PACK_OSES as item (item.os)}
					<button type="button" aria-pressed={osTab === item.os} onclick={() => (osTab = item.os)}>
						{item.label}{manifest.os[item.os]?.script ? ' ✓' : ''}
					</button>
				{/each}
			</div>
			{#if manifest.os[osTab]}
				<div class="field">
					<label class="label" for="rb-shell">Shell</label>
					<select
						id="rb-shell"
						class="input sm"
						disabled={readOnly}
						value={manifest.os[osTab]?.shell ?? (osTab === 'windows' ? 'powershell' : 'bash')}
						onchange={(e) => setOsShell(osTab, e.currentTarget.value as PackShell)}
					>
						<option value="powershell">powershell</option>
						<option value="pwsh">pwsh</option>
						<option value="bash">bash</option>
						<option value="sh">sh</option>
					</select>
				</div>
			{/if}
			<div class="field">
				<label class="label" for="rb-script">Script body</label>
				<textarea
					id="rb-script"
					class="input mono"
					rows="6"
					disabled={readOnly}
					value={manifest.os[osTab]?.script ?? ''}
					oninput={(e) => setOsScript(osTab, e.currentTarget.value)}
					placeholder="Write structured JSON to $LAB_RESULT_FILE or bundle files to $LAB_BUNDLE_DIR"
				></textarea>
			</div>
		</div>

		{#if error}
			<ErrorNote {error} context="Couldn’t save runbook" />
		{/if}
	</form>

	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			{readOnly ? 'Close' : 'Cancel'}
		</button>
		{#if !readOnly}
			<button type="submit" form="runbook-editor-form" class="btn btn-pri" disabled={busy}>
				{busy ? 'Saving…' : isNew ? 'Create runbook' : 'Save runbook'}
			</button>
		{/if}
	{/snippet}
</Dialog>

<style>
	.editor-body {
		max-height: 60vh;
		overflow-y: auto;
		padding: 4px 6px 4px 4px;
		margin: -4px -6px -4px -4px;
	}
	.kind-cell {
		display: flex;
		align-items: center;
		gap: 6px;
		flex-wrap: nowrap;
	}
	.kind-cell select {
		flex: 1 1 0%;
		min-width: 0;
	}
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(180px, 1fr));
		gap: 12px;
	}
	.three-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(120px, 1fr));
		gap: 8px;
	}
	.subcard {
		padding: 10px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
</style>
