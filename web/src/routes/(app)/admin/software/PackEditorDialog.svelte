<script lang="ts">
	// Visual editor for a Software Pack manifest (create, edit, or read-only GitOps inspect).
	// Supports metadata, params, install options, per-OS modes/hooks/artifacts/logs/guided steps, and Day-2 actions.
	import { packsApi, uploadPackOrProfileArtifact } from '#lib/api/packs.js';
	import type { ArtifactSource } from '#lib/api/types/ArtifactSource.js';
	import type { InstallOptionDef } from '#lib/api/types/InstallOptionDef.js';
	import type { MagicCheck } from '#lib/api/types/MagicCheck.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { OsPackSpec } from '#lib/api/types/OsPackSpec.js';
	import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { PackMode } from '#lib/api/types/PackMode.js';
	import type { PackShell } from '#lib/api/types/PackShell.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import type { UploadProgress } from '#lib/api/uploads.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import { emptyPackManifest, PACK_OSES } from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';

	let {
		open = $bindable(false),
		pack = null,
		onsaved
	}: {
		open?: boolean;
		pack?: SoftwarePack | null;
		onsaved?: (saved: SoftwarePack) => void;
	} = $props();

	type Section = 'general' | 'params' | 'options' | 'os' | 'actions';
	let section = $state<Section>('general');
	let osTab = $state<OsFamily>('windows');
	let manifest = $state<PackManifest>(emptyPackManifest());
	let busy = $state(false);
	let error = $state<unknown>(null);

	// Artifact acquisition state for an existing saved pack
	let artBusy = $state(false);
	let artProgress = $state<UploadProgress | null>(null);
	let artError = $state<unknown>(null);
	let artAbort = $state<AbortController | null>(null);

	const readOnly = $derived(pack?.source === 'gitops');
	const isNew = $derived(!pack);

	function cloneManifest(src: PackManifest): PackManifest {
		const c = JSON.parse(JSON.stringify(src)) as PackManifest;
		c.params ??= [];
		c.install_options ??= [];
		c.actions ??= [];
		c.os ??= {};
		return c;
	}

	$effect(() => {
		if (open) {
			section = 'general';
			osTab = 'windows';
			manifest = pack ? cloneManifest(pack.manifest) : emptyPackManifest();
			error = null;
			artError = null;
			artProgress = null;
		}
	});

	function ensureOsSpec(os: OsFamily): OsPackSpec {
		const existing = manifest.os[os];
		if (existing) return existing;
		const created: OsPackSpec = {
			mode: 'off',
			shell: os === 'windows' ? 'powershell' : 'bash'
		};
		manifest.os[os] = created;
		return created;
	}

	const curOsSpec = $derived.by((): OsPackSpec => {
		return (
			manifest.os[osTab] ?? {
				mode: 'off',
				shell: osTab === 'windows' ? 'powershell' : 'bash'
			}
		);
	});

	function setOsMode(mode: PackMode) {
		const spec = ensureOsSpec(osTab);
		spec.mode = mode;
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setOsShell(shell: PackShell) {
		const spec = ensureOsSpec(osTab);
		spec.shell = shell;
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setOsHookScript(
		hook: 'install' | 'health_check' | 'uninstall' | 'pre_image_generalize',
		script: string
	) {
		const spec = ensureOsSpec(osTab);
		if (!script.trim()) {
			delete spec[hook];
		} else {
			spec[hook] = {
				needs_artifact: spec[hook]?.needs_artifact ?? hook === 'install',
				timeout_secs: spec[hook]?.timeout_secs,
				post_check_wait_secs: spec[hook]?.post_check_wait_secs,
				script
			};
		}
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setOsNeedsArtifact(
		hook: 'install' | 'health_check' | 'uninstall' | 'pre_image_generalize',
		needs: boolean
	) {
		const spec = ensureOsSpec(osTab);
		const existing = spec[hook] ?? { needs_artifact: needs, script: '' };
		spec[hook] = { ...existing, needs_artifact: needs };
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setOsArtifact(patch: {
		default_source?: ArtifactSource;
		default_url?: string;
		magic_check?: MagicCheck;
		fallback_filename?: string;
		sha256_pin?: string;
	}) {
		const spec = ensureOsSpec(osTab);
		const prev = spec.artifact ?? {
			default_source: 'none' as ArtifactSource,
			cache_ttl_hours: 24,
			magic_check: 'auto' as MagicCheck,
			max_bytes: 512 * 1024 * 1024,
			guest_cleanup: true
		};
		const next = { ...prev, ...patch };
		if (!next.default_url) delete next.default_url;
		if (!next.fallback_filename) delete next.fallback_filename;
		if (!next.sha256_pin) delete next.sha256_pin;
		spec.artifact = next;
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setGuidedStepsText(raw: string) {
		const spec = ensureOsSpec(osTab);
		const lines = raw
			.split(/\n---\n/)
			.map((s) => s.trim())
			.filter(Boolean);
		if (lines.length === 0) delete spec.guided;
		else spec.guided = { steps: lines };
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

	function setLogsPathsText(raw: string) {
		const spec = ensureOsSpec(osTab);
		const roots = raw
			.split('\n')
			.map((s) => s.trim())
			.filter(Boolean);
		if (roots.length === 0 && !spec.logs?.script) {
			delete spec.logs;
		} else {
			spec.logs = {
				...(spec.logs ?? {}),
				paths: roots.map((root) => ({ root, include_rotated: true }))
			};
		}
		manifest = { ...manifest, os: { ...manifest.os, [osTab]: { ...spec } } };
	}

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

	async function save(e: SubmitEvent) {
		e.preventDefault();
		if (busy || readOnly) return;
		busy = true;
		error = null;
		try {
			const cleanManifest = cloneManifest(manifest);
			const saved = pack
				? await packsApi.updatePack(pack.id, { manifest: cleanManifest })
				: await packsApi.createPack({ manifest: cleanManifest });
			toasts.success(pack ? `Updated ${saved.name}` : `Created ${saved.name}`);
			void refresh(keys.packs);
			void refresh(keys.pack(saved.id));
			onsaved?.(saved);
			open = false;
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	async function downloadArtifact() {
		if (!pack || artBusy) return;
		artBusy = true;
		artError = null;
		try {
			const url = curOsSpec.artifact?.default_url;
			const info = await packsApi.downloadPackArtifact(pack.id, osTab, url ? { url } : {});
			toasts.success(`Cached ${info.file_name} (${fileSize(info.size_bytes)})`);
			void refresh(keys.pack(pack.id));
		} catch (err) {
			artError = err;
		} finally {
			artBusy = false;
		}
	}

	async function handleFileUpload(e: Event & { currentTarget: HTMLInputElement }) {
		const file = e.currentTarget.files?.[0];
		e.currentTarget.value = '';
		if (!file || !pack || artBusy) return;
		artBusy = true;
		artError = null;
		artProgress = null;
		const ac = new AbortController();
		artAbort = ac;
		try {
			const info = await uploadPackOrProfileArtifact({
				packId: pack.id,
				os: osTab,
				file,
				onProgress: (p) => (artProgress = p),
				signal: ac.signal
			});
			toasts.success(`Uploaded ${info.file_name} (${fileSize(info.size_bytes)})`);
			void refresh(keys.pack(pack.id));
		} catch (err) {
			if (!(err instanceof DOMException && err.name === 'AbortError')) artError = err;
		} finally {
			artBusy = false;
			artAbort = null;
			artProgress = null;
		}
	}

	const existingArtifact = $derived(pack?.artifacts.find((a) => a.os === osTab));
</script>

<Dialog
	bind:open
	wide
	title={isNew ? 'New software pack' : readOnly ? `Inspect ${pack?.name}` : `Edit ${pack?.name}`}
	description={readOnly
		? 'Managed by packs_dir GitOps (read-only). Edit the .pack.toml file and run Sync.'
		: 'Reusable vendor-neutral software pack manifest (zero secrets).'}
>
	<div class="seg wrap" role="group" aria-label="Pack editor sections">
		{#each [['general', 'General'], ['params', `Params (${manifest.params?.length ?? 0})`], ['options', `Options (${manifest.install_options?.length ?? 0})`], ['os', 'OS hooks'], ['actions', `Actions (${manifest.actions?.length ?? 0})`]] as [id, label] (id)}
			<button type="button" aria-pressed={section === id} onclick={() => (section = id as Section)}>
				{label}
			</button>
		{/each}
	</div>

	<form id="pack-editor-form" class="stack g-14 editor-body" onsubmit={save}>
		{#if section === 'general'}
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
		{:else if section === 'params'}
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
							<input
								id="p-pat-{idx}"
								class="input sm mono"
								disabled={readOnly}
								bind:value={p.pattern}
							/>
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
		{:else if section === 'options'}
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
		{:else if section === 'os'}
			<div class="seg" role="group" aria-label="Operating system">
				{#each PACK_OSES as item (item.os)}
					<button type="button" aria-pressed={osTab === item.os} onclick={() => (osTab = item.os)}>
						{item.label}
					</button>
				{/each}
			</div>

			<div class="two-col">
				<div class="field">
					<label class="label" for="os-mode">Mode</label>
					<select
						id="os-mode"
						class="input sm"
						disabled={readOnly}
						value={curOsSpec.mode}
						onchange={(e) => setOsMode(e.currentTarget.value as PackMode)}
					>
						<option value="off">Off</option>
						<option value="automatic">Automatic</option>
						<option value="guided">Guided checklist</option>
					</select>
				</div>
				<div class="field">
					<label class="label" for="os-shell">Shell</label>
					<select
						id="os-shell"
						class="input sm"
						disabled={readOnly}
						value={curOsSpec.shell ?? (osTab === 'windows' ? 'powershell' : 'bash')}
						onchange={(e) => setOsShell(e.currentTarget.value as PackShell)}
					>
						<option value="powershell">powershell</option>
						<option value="pwsh">pwsh</option>
						<option value="bash">bash</option>
						<option value="sh">sh</option>
					</select>
				</div>
			</div>

			{#if curOsSpec.mode === 'automatic'}
				<div class="subcard stack g-10">
					<span class="label">Installer artifact</span>
					<div class="three-col">
						<div class="field">
							<label class="label" for="art-src">Source</label>
							<select
								id="art-src"
								class="input sm"
								disabled={readOnly}
								value={curOsSpec.artifact?.default_source ?? 'none'}
								onchange={(e) =>
									setOsArtifact({ default_source: e.currentTarget.value as ArtifactSource })}
							>
								<option value="none">None</option>
								<option value="download">Download URL</option>
								<option value="upload">Uploaded file</option>
							</select>
						</div>
						<div class="field">
							<label class="label" for="art-magic">Magic check</label>
							<select
								id="art-magic"
								class="input sm"
								disabled={readOnly}
								value={curOsSpec.artifact?.magic_check ?? 'auto'}
								onchange={(e) =>
									setOsArtifact({ magic_check: e.currentTarget.value as MagicCheck })}
							>
								<option value="auto">auto</option>
								<option value="msi">msi</option>
								<option value="pkg_xar">pkg_xar</option>
								<option value="elf_or_script">elf_or_script</option>
								<option value="zip">zip</option>
								<option value="tar_gz">tar_gz</option>
								<option value="any_non_html">any_non_html</option>
								<option value="none">none</option>
							</select>
						</div>
						<div class="field">
							<label class="label" for="art-fn">Fallback filename</label>
							<input
								id="art-fn"
								class="input sm mono"
								disabled={readOnly}
								value={curOsSpec.artifact?.fallback_filename ?? ''}
								oninput={(e) => setOsArtifact({ fallback_filename: e.currentTarget.value })}
							/>
						</div>
					</div>
					{#if curOsSpec.artifact?.default_source === 'download'}
						<div class="field">
							<label class="label" for="art-url">Default HTTPS URL</label>
							<input
								id="art-url"
								class="input sm mono"
								type="url"
								disabled={readOnly}
								value={curOsSpec.artifact?.default_url ?? ''}
								oninput={(e) => setOsArtifact({ default_url: e.currentTarget.value })}
								placeholder="https://downloads.example.com/installer.msi"
							/>
						</div>
					{/if}
					{#if pack && !readOnly && curOsSpec.artifact?.default_source && curOsSpec.artifact.default_source !== 'none'}
						<div class="row g-8">
							{#if curOsSpec.artifact.default_source === 'download'}
								<button
									type="button"
									class="btn btn-sec btn-sm"
									disabled={artBusy}
									onclick={() => void downloadArtifact()}
								>
									<Icon name="download" size={14} />{artBusy ? 'Downloading…' : 'Download now'}
								</button>
							{/if}
							<label class="btn btn-sec btn-sm" style="cursor:pointer">
								<Icon name="upload" size={14} />Upload file
								<input
									type="file"
									style="display:none"
									disabled={artBusy}
									onchange={handleFileUpload}
								/>
							</label>
							{#if artAbort}
								<button type="button" class="btn btn-gh btn-sm" onclick={() => artAbort?.abort()}>
									Cancel
								</button>
							{/if}
							{#if existingArtifact}
								<span class="xs muted">
									Cached: <code class="mono">{existingArtifact.file_name}</code> ({fileSize(
										existingArtifact.size_bytes
									)})
								</span>
							{/if}
						</div>
						{#if artProgress}
							<div class="stack g-4">
								<Progress
									size="hair"
									value={artProgress.total > 0 ? artProgress.loaded / artProgress.total : null}
									label="Uploading artifact"
								/>
								<span class="xs muted">
									Part {artProgress.part} of {artProgress.totalParts} ({fileSize(
										artProgress.loaded
									)} / {fileSize(artProgress.total)})
								</span>
							</div>
						{/if}
						{#if artError}
							<ErrorNote error={artError} context="Artifact transfer failed" />
						{/if}
					{/if}
				</div>

				<div class="field">
					<div class="between">
						<label class="label" for="hk-install">Install script</label>
						<label class="check">
							<input
								type="checkbox"
								disabled={readOnly}
								checked={curOsSpec.install?.needs_artifact ?? false}
								onchange={(e) => setOsNeedsArtifact('install', e.currentTarget.checked)}
							/>
							<span class="xs">Stage $LAB_ARTIFACT</span>
						</label>
					</div>
					<textarea
						id="hk-install"
						class="input mono"
						rows="4"
						disabled={readOnly}
						value={curOsSpec.install?.script ?? ''}
						oninput={(e) => setOsHookScript('install', e.currentTarget.value)}></textarea>
				</div>

				<div class="field">
					<label class="label" for="hk-health">Health check script</label>
					<textarea
						id="hk-health"
						class="input mono"
						rows="3"
						disabled={readOnly}
						value={curOsSpec.health_check?.script ?? ''}
						oninput={(e) => setOsHookScript('health_check', e.currentTarget.value)}></textarea>
				</div>

				<div class="field">
					<label class="label" for="hk-uninst">Uninstall script</label>
					<textarea
						id="hk-uninst"
						class="input mono"
						rows="3"
						disabled={readOnly}
						value={curOsSpec.uninstall?.script ?? ''}
						oninput={(e) => setOsHookScript('uninstall', e.currentTarget.value)}></textarea>
				</div>

				<div class="field">
					<label class="label" for="hk-gen">
						Pre-image generalize script <span class="opt">(optional)</span>
					</label>
					<textarea
						id="hk-gen"
						class="input mono"
						rows="2"
						disabled={readOnly}
						value={curOsSpec.pre_image_generalize?.script ?? ''}
						oninput={(e) => setOsHookScript('pre_image_generalize', e.currentTarget.value)}
					></textarea>
				</div>

				<div class="field">
					<label class="label" for="hk-logs">
						Log root directories <span class="opt">(one per line)</span>
					</label>
					<textarea
						id="hk-logs"
						class="input mono"
						rows="2"
						disabled={readOnly}
						value={(curOsSpec.logs?.paths ?? []).map((p) => p.root).join('\n')}
						oninput={(e) => setLogsPathsText(e.currentTarget.value)}
						placeholder="/var/log/my-agent"></textarea>
				</div>
			{:else if curOsSpec.mode === 'guided'}
				<div class="field">
					<label class="label" for="hk-guided">
						Guided Markdown steps <span class="opt">
							(separate steps with a line containing ---)
						</span>
					</label>
					<textarea
						id="hk-guided"
						class="input mono"
						rows="6"
						disabled={readOnly}
						value={(curOsSpec.guided?.steps ?? []).join('\n---\n')}
						oninput={(e) => setGuidedStepsText(e.currentTarget.value)}
						placeholder="Download the installer from the portal.\n---\nRun the package and verify the service."
					></textarea>
				</div>
			{/if}
		{:else if section === 'actions'}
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
						<input
							id="a-desc-{idx}"
							class="input sm"
							disabled={readOnly}
							bind:value={act.description}
						/>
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
		{/if}

		{#if error}
			<ErrorNote {error} context="Couldn’t save software pack" />
		{/if}
	</form>

	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			{readOnly ? 'Close' : 'Cancel'}
		</button>
		{#if !readOnly}
			<button type="submit" form="pack-editor-form" class="btn btn-pri" disabled={busy}>
				{busy ? 'Saving…' : isNew ? 'Create pack' : 'Save pack'}
			</button>
		{/if}
	{/snippet}
</Dialog>

<style>
	.editor-body {
		max-height: 58vh;
		overflow-y: auto;
		padding: 4px 6px 4px 4px;
		margin: -4px -6px -4px -4px;
	}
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
