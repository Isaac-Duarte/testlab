<script lang="ts">
	// Full-page Runbook workspace: create (visual or TOML import), edit, or GitOps inspect
	// (with sealed runbook secrets remaining editable even on GitOps runbooks).
	import { Tabs } from 'bits-ui';
	import { untrack } from 'svelte';
	import { beforeNavigate, goto } from '$app/navigation';
	import { page } from '$app/state';
	import { packsApi } from '#lib/api/packs.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackShell } from '#lib/api/types/PackShell.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import type { ResourceScope } from '#lib/api/types/ResourceScope.js';
	import type { ResourceVisibility } from '#lib/api/types/ResourceVisibility.js';
	import type { Role } from '#lib/api/types/Role.js';
	import type { RunbookManifest } from '#lib/api/types/RunbookManifest.js';
	import type { RunbookScript } from '#lib/api/types/RunbookScript.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { copyToClipboard } from '#lib/data/clipboard.js';
	import { downloadTextFile } from '#lib/data/download.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { emptyRunbookManifest, PACK_OSES } from '#lib/domain/packs.js';
	import { resourceScopeLabel, resourceVisibilityLabel } from '#lib/domain/roles.js';
	import ResourceSharingEditor from '#lib/software/ResourceSharingEditor.svelte';
	import CodeEditor from '#lib/ui/CodeEditor.svelte';
	import type { CodeLanguage, EnvChip } from '#lib/ui/code-editor.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import AgentGuideTray from './AgentGuideTray.svelte';
	import {
		cloneRunbookManifest,
		defaultShellForOs,
		formatCsvList,
		formatEnvInsert,
		parseCsvList,
		scriptLineCount
	} from './pack-editor/pack-manifest.js';
	import {
		parseRunbookManifestToml,
		runbookManifestToToml,
		sanitizeRunbookManifest
	} from './pack-editor/toml-codec.js';

	let {
		runbook = null,
		initialMode = 'visual'
	}: {
		runbook?: RunbookScript | null;
		initialMode?: 'visual' | 'toml';
	} = $props();

	const session = getSession();
	const isNew = $derived(!runbook);
	const isGitOps = $derived(runbook?.source === 'gitops');
	const canEditManifest = $derived(isNew ? session.canWriteMachines : Boolean(runbook?.can_edit));
	const canEditSecrets = $derived(
		isNew
			? session.canWriteMachines
			: Boolean(
					runbook &&
					(runbook.owner_id === session.me.id ||
						(runbook.scope === 'global' && session.canManageInfra))
				)
	);
	const canEditSharing = $derived(
		isNew
			? session.canWriteMachines
			: Boolean(runbook && (runbook.can_edit || (isGitOps && session.canManageInfra)))
	);
	const canExport = $derived(
		!isNew && Boolean(runbook && (runbook.can_edit || (isGitOps && session.canManageInfra)))
	);
	const readOnlyManifest = $derived(!canEditManifest);
	const runbookOwnerName = $derived(
		runbook && runbook.scope === 'user'
			? (runbook.owner_name ?? (runbook.owner_id ? session.nameOf(runbook.owner_id) : undefined))
			: undefined
	);

	type RbTab = 'scripts' | 'general' | 'toml';
	let createMode = $state<'visual' | 'toml'>(untrack(() => initialMode));
	let activeTab = $state<RbTab>('scripts');
	let osTab = $state<OsFamily>('windows');

	let manifest = $state<RunbookManifest>(
		untrack(() => (runbook ? cloneRunbookManifest(runbook.manifest) : emptyRunbookManifest()))
	);
	let secrets = $state<Record<string, string>>({});
	let clearSecrets = $state<Record<string, boolean>>({});
	let scope = $state<ResourceScope>(
		untrack(() => runbook?.scope ?? (session.canManageInfra ? 'global' : 'user'))
	);
	let visibility = $state<ResourceVisibility>(
		untrack(() => runbook?.visibility ?? (session.canManageInfra ? 'everyone' : 'private'))
	);
	let allowedRoles = $state<Role[]>(untrack(() => (runbook ? [...runbook.allowed_roles] : [])));
	let allowedGroupIds = $state<string[]>(
		untrack(() => (runbook ? [...runbook.allowed_group_ids] : []))
	);
	let sharedUserIds = $state<string[]>(
		untrack(() => (runbook ? [...runbook.shared_user_ids] : []))
	);

	function snapshotSharing() {
		return JSON.stringify({
			scope,
			visibility,
			allowedRoles: visibility === 'scoped' ? [...allowedRoles].sort() : [],
			allowedGroupIds: visibility === 'scoped' ? [...allowedGroupIds].sort() : [],
			sharedUserIds: visibility === 'scoped' ? [...sharedUserIds].sort() : []
		});
	}

	function sharingPayload() {
		return {
			visibility,
			allowed_roles: visibility === 'scoped' ? allowedRoles : [],
			allowed_group_ids: visibility === 'scoped' ? allowedGroupIds : [],
			shared_user_ids: visibility === 'scoped' ? sharedUserIds : []
		};
	}

	let baselineJson = $state(
		untrack(() =>
			JSON.stringify(sanitizeRunbookManifest(runbook ? runbook.manifest : emptyRunbookManifest()))
		)
	);
	let baselineSharingJson = $state(untrack(() => snapshotSharing()));

	let tomlText = $state('');
	let tomlDirty = $state(false);
	let tomlError = $state<string | null>(null);
	let importTomlText = $state('');

	let busy = $state(false);
	let error = $state<unknown>(null);
	let deleting = $state(false);
	let deleteBusy = $state(false);
	let pendingNavUrl = $state<URL | null>(null);
	let bypassGuard = false;

	let loadedId = $state<string | null>(untrack(() => runbook?.id ?? null));
	let loadedUpdated = $state<string | null>(untrack(() => runbook?.updated_at ?? null));
	$effect(() => {
		const nextId = runbook?.id ?? null;
		const nextUpd = runbook?.updated_at ?? null;
		if (nextId !== loadedId || nextUpd !== loadedUpdated) {
			untrack(() => {
				loadedId = nextId;
				loadedUpdated = nextUpd;
				const next = runbook ? cloneRunbookManifest(runbook.manifest) : emptyRunbookManifest();
				manifest = next;
				secrets = {};
				clearSecrets = {};
				scope = runbook?.scope ?? (session.canManageInfra ? 'global' : 'user');
				visibility = runbook?.visibility ?? (session.canManageInfra ? 'everyone' : 'private');
				allowedRoles = runbook ? [...runbook.allowed_roles] : [];
				allowedGroupIds = runbook ? [...runbook.allowed_group_ids] : [];
				sharedUserIds = runbook ? [...runbook.shared_user_ids] : [];
				baselineJson = JSON.stringify(sanitizeRunbookManifest(next));
				baselineSharingJson = snapshotSharing();
				tomlText = runbookManifestToToml(next);
				tomlDirty = false;
				tomlError = null;
				error = null;
			});
		}
	});

	$effect(() => {
		const rawMode = page.url.searchParams.get('mode');
		untrack(() => {
			if (isNew && (rawMode === 'toml' || rawMode === 'visual')) createMode = rawMode;
		});
	});

	const hasSecretEdits = $derived(
		canEditSecrets &&
			(Object.values(secrets).some((v) => v.length > 0) ||
				Object.values(clearSecrets).some((on) => on))
	);
	const sharingDirty = $derived(canEditSharing && snapshotSharing() !== baselineSharingJson);
	const isDirty = $derived.by(() => {
		if (!canEditManifest && !canEditSecrets && !canEditSharing) return false;
		if (isNew && createMode === 'toml') return importTomlText.trim().length > 0 || sharingDirty;
		if (hasSecretEdits || sharingDirty) return true;
		if (readOnlyManifest) return false;
		if (tomlDirty) return true;
		return JSON.stringify(sanitizeRunbookManifest(manifest)) !== baselineJson;
	});

	const curHook = $derived(manifest.os[osTab]);
	const curShell = $derived<PackShell>(curHook?.shell ?? defaultShellForOs(osTab));
	const codeLang = $derived<CodeLanguage>(
		curShell === 'powershell' || curShell === 'pwsh' ? 'powershell' : 'shell'
	);
	const configuredOsCount = $derived(
		PACK_OSES.filter((item) => scriptLineCount(manifest.os[item.os]?.script) > 0).length
	);
	const currentTomlForGuide = $derived.by(() => {
		if (isNew && createMode === 'toml') return importTomlText.trim();
		if (activeTab === 'toml' && tomlDirty) return tomlText.trim();
		if (!isNew || isDirty) return runbookManifestToToml(manifest).trim();
		return '';
	});
	const osOptions = $derived(
		PACK_OSES.map((item) => ({
			value: item.os,
			label: item.label,
			badge:
				scriptLineCount(manifest.os[item.os]?.script) > 0
					? (manifest.os[item.os]?.shell ?? defaultShellForOs(item.os))
					: undefined
		}))
	);
	const envChips = $derived<EnvChip[]>(
		[
			'LAB_RESULT_FILE',
			...(manifest.collect_bundle ? ['LAB_BUNDLE_DIR'] : []),
			...(manifest.params ?? [])
				.map((p) => p.key)
				.filter(Boolean)
				.map((k) => `LAB_PARAM_${k.toUpperCase()}`)
		].map((name) => ({ label: name, insert: formatEnvInsert(curShell, name) }))
	);

	beforeNavigate((nav) => {
		if (bypassGuard || !isDirty || !nav.to) return;
		if (nav.to.url.pathname === page.url.pathname) return;
		nav.cancel();
		pendingNavUrl = nav.to.url;
	});

	function confirmLeave() {
		const dest = pendingNavUrl;
		pendingNavUrl = null;
		if (!dest) return;
		bypassGuard = true;
		void goto(dest);
	}

	function switchTab(next: RbTab) {
		if (next === activeTab) return;
		if (activeTab === 'toml' && tomlDirty && !readOnlyManifest) {
			try {
				manifest = parseRunbookManifestToml(tomlText);
				tomlDirty = false;
				tomlError = null;
			} catch (err) {
				tomlError = err instanceof Error ? err.message : String(err);
				return;
			}
		}
		if (next === 'toml') {
			tomlText = runbookManifestToToml(manifest);
			tomlDirty = false;
			tomlError = null;
		}
		activeTab = next;
	}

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

	function patchOsHook(
		patch: Partial<{ script: string; shell: PackShell; timeout_secs: number | undefined }>
	) {
		const prev = manifest.os[osTab] ?? {
			shell: defaultShellForOs(osTab),
			needs_artifact: false,
			script: ''
		};
		const next = { ...prev, ...patch };
		if (next.timeout_secs === undefined) delete next.timeout_secs;
		const nextOs = { ...manifest.os };
		if (patch.script !== undefined && !patch.script.trim()) {
			delete nextOs[osTab];
		} else {
			nextOs[osTab] = next;
		}
		manifest = { ...manifest, os: nextOs };
	}

	async function loadTomlFile(
		e: Event & { currentTarget: HTMLInputElement },
		target: 'import' | 'tab'
	) {
		const file = e.currentTarget.files?.[0];
		e.currentTarget.value = '';
		if (!file) return;
		const content = await file.text();
		if (target === 'import') {
			importTomlText = content;
			tomlError = null;
		} else {
			tomlText = content;
			tomlDirty = true;
			tomlError = null;
		}
	}

	async function exportToml() {
		if (!runbook) return;
		const toml = await attempt(
			() => packsApi.exportRunbookToml(runbook.id),
			`Couldn’t export ${runbook.name}`
		);
		if (!toml) return;
		downloadTextFile(`${runbook.slug}.runbook.toml`, toml, 'application/toml;charset=utf-8');
		toasts.success(`Exported ${runbook.slug}.runbook.toml`);
	}

	async function save() {
		if (busy || (!canEditManifest && !canEditSecrets && !canEditSharing)) return;
		busy = true;
		error = null;
		tomlError = null;
		try {
			if (isNew && createMode === 'toml') {
				const saved = await packsApi.importRunbookToml({
					toml: importTomlText,
					scope,
					...sharingPayload()
				});
				toasts.success(`Imported runbook “${saved.name}”`);
				void refresh(keys.runbooks);
				bypassGuard = true;
				await goto(`/software/runbooks/${saved.id}`);
				return;
			}

			const cleanSecrets: Record<string, string> = {};
			for (const [k, v] of Object.entries(secrets)) {
				if (v.length > 0) cleanSecrets[k] = v;
			}
			const toClear = Object.entries(clearSecrets)
				.filter(([, on]) => on)
				.map(([k]) => k);

			if (runbook && readOnlyManifest) {
				// GitOps runbook: omit `manifest` so labd updates only sealed secrets and/or sharing.
				const saved = await packsApi.updateRunbook(runbook.id, {
					...(canEditSecrets && Object.keys(cleanSecrets).length > 0
						? { secrets: cleanSecrets }
						: {}),
					...(canEditSecrets && toClear.length > 0 ? { clear_secrets: toClear } : {}),
					...(canEditSharing ? sharingPayload() : {})
				});
				toasts.success(`Updated “${saved.name}”`);
				secrets = {};
				clearSecrets = {};
				visibility = saved.visibility;
				allowedRoles = [...saved.allowed_roles];
				allowedGroupIds = [...saved.allowed_group_ids];
				sharedUserIds = [...saved.shared_user_ids];
				baselineSharingJson = snapshotSharing();
				void refresh(keys.runbooks);
				void refresh(keys.runbook(saved.id));
				return;
			}

			let toSave = manifest;
			if (activeTab === 'toml' && tomlDirty) {
				try {
					toSave = parseRunbookManifestToml(tomlText);
					manifest = toSave;
					tomlDirty = false;
				} catch (err) {
					tomlError = err instanceof Error ? err.message : String(err);
					return;
				}
			}

			const body = sanitizeRunbookManifest(toSave);
			const saved = runbook
				? await packsApi.updateRunbook(runbook.id, {
						manifest: body,
						...(Object.keys(cleanSecrets).length > 0 ? { secrets: cleanSecrets } : {}),
						...(toClear.length > 0 ? { clear_secrets: toClear } : {}),
						...sharingPayload()
					})
				: await packsApi.createRunbook({
						manifest: body,
						secrets: cleanSecrets,
						scope,
						...sharingPayload()
					});

			toasts.success(
				runbook ? `Updated runbook “${saved.name}”` : `Created runbook “${saved.name}”`
			);
			void refresh(keys.runbooks);
			void refresh(keys.runbook(saved.id));
			secrets = {};
			clearSecrets = {};
			manifest = cloneRunbookManifest(saved.manifest);
			scope = saved.scope;
			visibility = saved.visibility;
			allowedRoles = [...saved.allowed_roles];
			allowedGroupIds = [...saved.allowed_group_ids];
			sharedUserIds = [...saved.shared_user_ids];
			baselineJson = JSON.stringify(sanitizeRunbookManifest(saved.manifest));
			baselineSharingJson = snapshotSharing();
			tomlText = runbookManifestToToml(saved.manifest);
			tomlDirty = false;
			if (!runbook) {
				bypassGuard = true;
				await goto(`/software/runbooks/${saved.id}`);
			}
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	async function confirmDelete() {
		if (!runbook || deleteBusy) return;
		deleteBusy = true;
		const ok = await attempt(async () => {
			await packsApi.deleteRunbook(runbook.id);
			return true;
		}, `Couldn’t delete runbook “${runbook.name}”`);
		deleteBusy = false;
		if (ok) {
			deleting = false;
			toasts.success(`Deleted runbook “${runbook.name}”`);
			void refresh(keys.runbooks);
			bypassGuard = true;
			await goto('/software?tab=runbooks');
		}
	}
</script>

<div class="stack g-20">
	<div class="stack g-6">
		<nav class="crumb" aria-label="Breadcrumb">
			<a href="/software?tab=runbooks">Software</a>
			<span aria-hidden="true">/</span>
			<a href="/software?tab=runbooks">Runbooks</a>
			<span aria-hidden="true">/</span>
			<span aria-current="page">{isNew ? 'New runbook' : runbook?.name}</span>
		</nav>
		<div class="ph">
			<div class="row g-10 min-0">
				<h1>{isNew ? 'New runbook' : runbook?.name}</h1>
				{#if !isNew && runbook}
					<span class="xs muted mono">{runbook.slug} · v{runbook.manifest.version}</span>
					<span class="chip">{resourceScopeLabel(runbook.scope, runbookOwnerName)}</span>
					<span class="chip">{resourceVisibilityLabel(runbook.visibility)}</span>
				{/if}
				{#if isGitOps}
					<span class="chip">GitOps · manifest read-only</span>
				{:else if !isNew && !canEditManifest}
					<span class="chip">Read-only</span>
				{/if}
			</div>
			<div class="row g-8">
				{#if canExport}
					<button type="button" class="btn btn-sec btn-sm" onclick={() => void exportToml()}>
						<Icon name="download" size={14} />Export TOML
					</button>
				{/if}
				{#if !isNew && runbook?.can_edit}
					<button type="button" class="btn btn-red btn-sm" onclick={() => (deleting = true)}>
						Delete
					</button>
				{/if}
				{#if canEditManifest || hasSecretEdits || sharingDirty}
					<button
						type="button"
						class="btn btn-pri btn-sm"
						disabled={busy ||
							(isNew && createMode === 'toml' ? !importTomlText.trim() : !isNew && !isDirty)}
						onclick={() => void save()}
					>
						{#if busy}
							Saving…
						{:else if readOnlyManifest}
							{hasSecretEdits && !sharingDirty
								? 'Save secrets'
								: sharingDirty && !hasSecretEdits
									? 'Save access'
									: 'Save changes'}
						{:else if isNew}
							{createMode === 'toml' ? 'Import runbook' : 'Create runbook'}
						{:else}
							Save runbook
						{/if}
					</button>
				{/if}
			</div>
		</div>
	</div>

	{#if isGitOps}
		<div class="note info">
			<Icon name="info" />
			<span>
				Managed by GitOps. Edit <code class="mono">{runbook?.slug}.runbook.toml</code> in your
				repository and run Sync. Secret parameters and access settings can still be updated on the
				<strong>General &amp; parameters</strong> tab.
			</span>
		</div>
	{:else if !isNew && !canEditManifest}
		<div class="note info">
			<Icon name="info" />
			<span class="sm">
				Read-only runbook. You can inspect its parameters and run it on machines you can control.
			</span>
		</div>
	{/if}

	{#if error}
		<ErrorNote {error} context="Couldn’t save runbook" />
	{/if}

	{#if isNew}
		<AgentGuideTray
			kind="runbook"
			currentToml={currentTomlForGuide}
			itemName={manifest.name}
			itemSlug={manifest.slug}
			allowIncludeCurrent={isDirty}
			includeLabel="Include current draft"
		>
			{#snippet leading()}
				<Segmented
					bind:value={createMode}
					label="Runbook creation mode"
					options={[
						{ value: 'visual', label: 'Visual builder' },
						{ value: 'toml', label: 'Import .runbook.toml' }
					]}
				/>
			{/snippet}
		</AgentGuideTray>
	{:else if canExport}
		<AgentGuideTray
			kind="runbook"
			currentToml={currentTomlForGuide}
			itemName={runbook?.name ?? manifest.name}
			itemSlug={runbook?.slug ?? manifest.slug}
			allowIncludeCurrent
		/>
	{/if}

	{#if isNew && createMode === 'toml'}
		<section class="card pad stack g-14" aria-labelledby="rb-imp-share-h">
			<h2 id="rb-imp-share-h" class="sec-title">Access &amp; sharing</h2>
			<ResourceSharingEditor
				bind:scope
				canChooseScope={true}
				bind:visibility
				bind:allowedRoles
				bind:allowedGroupIds
				bind:sharedUserIds
				resourceLabel="runbook"
			/>
		</section>

		<section class="card pad stack g-14" aria-label="Import runbook TOML">
			<div class="between">
				<p class="sm muted">
					Paste a <code class="mono">.runbook.toml</code> manifest or choose a file.
				</p>
				<label class="btn btn-sec btn-sm file-pick">
					<Icon name="upload" size={14} />Choose .runbook.toml file
					<input
						type="file"
						accept=".toml,text/plain"
						class="sr-only"
						onchange={(e) => void loadTomlFile(e, 'import')}
					/>
				</label>
			</div>
			<CodeEditor
				bind:value={importTomlText}
				language="toml"
				label="Runbook TOML manifest"
				headerLabel="new.runbook.toml"
				minHeight="340px"
				maxHeight="60vh"
			/>
		</section>
	{:else}
		<div class="ws-tabs">
			<Tabs.Root value={activeTab} onValueChange={(v) => switchTab(v as RbTab)}>
				<Tabs.List class="tabs" aria-label="Runbook sections">
					<Tabs.Trigger class="tab" value="scripts">
						Scripts<span class="count">{configuredOsCount}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="general">
						General &amp; parameters<span class="count">{manifest.params?.length ?? 0}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="toml">TOML</Tabs.Trigger>
				</Tabs.List>

				<Tabs.Content value="scripts" class="tab-panel stack g-14">
					<div class="between">
						<Segmented bind:value={osTab} options={osOptions} label="Runbook platform" />
						<div class="row g-8">
							<label class="xs muted" for="rb-shell">Shell</label>
							<select
								id="rb-shell"
								class="input sm mono"
								style="width:auto"
								disabled={readOnlyManifest}
								value={curShell}
								onchange={(e) => patchOsHook({ shell: e.currentTarget.value as PackShell })}
							>
								<option value="powershell">powershell</option>
								<option value="pwsh">pwsh</option>
								<option value="sh">sh</option>
								<option value="bash">bash</option>
							</select>
							<label class="xs muted" for="rb-to">Timeout</label>
							<input
								id="rb-to"
								class="input sm mono num"
								style="width:76px"
								type="number"
								min="1"
								max="3600"
								disabled={readOnlyManifest}
								value={curHook?.timeout_secs ?? ''}
								placeholder="300"
								oninput={(e) => {
									const raw = e.currentTarget.value.trim();
									const n = Number(raw);
									patchOsHook({
										timeout_secs: raw === '' || !Number.isFinite(n) ? undefined : Math.trunc(n)
									});
								}}
							/>
							<span class="xs muted">sec</span>
						</div>
					</div>

					<CodeEditor
						value={curHook?.script ?? ''}
						language={codeLang}
						readOnly={readOnlyManifest}
						label="Runbook script for {osTab}"
						headerLabel={codeLang === 'powershell' ? 'PowerShell' : 'POSIX shell'}
						{envChips}
						minHeight="320px"
						maxHeight="60vh"
						placeholder="Write structured JSON to LAB_RESULT_FILE or diagnostic files to LAB_BUNDLE_DIR"
						onchange={(next: string) => patchOsHook({ script: next })}
					/>
				</Tabs.Content>

				<Tabs.Content value="general" class="tab-panel stack g-16">
					<section class="card pad stack g-14" aria-labelledby="rb-gen-h">
						<h2 id="rb-gen-h" class="sec-title">Details &amp; safety</h2>
						<div class="two-col">
							<div class="field">
								<label class="label" for="rb-name">Name</label>
								<input
									id="rb-name"
									class="input"
									required
									disabled={readOnlyManifest}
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
									disabled={readOnlyManifest || !isNew}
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
									disabled={readOnlyManifest}
									bind:value={manifest.category}
								/>
							</div>
							<div class="field">
								<label class="label" for="rb-ver">Version</label>
								<input
									id="rb-ver"
									class="input mono"
									required
									disabled={readOnlyManifest}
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
								disabled={readOnlyManifest}
								bind:value={manifest.description}></textarea>
						</div>
						<div class="row g-16">
							<label class="check">
								<input
									type="checkbox"
									disabled={readOnlyManifest}
									bind:checked={manifest.safety_snapshot}
								/>
								<span class="sm">Take safety snapshot before running</span>
							</label>
							<label class="check">
								<input
									type="checkbox"
									disabled={readOnlyManifest}
									bind:checked={manifest.confirm}
								/>
								<span class="sm">Confirm before running</span>
							</label>
							<label class="check">
								<input
									type="checkbox"
									disabled={readOnlyManifest}
									bind:checked={manifest.collect_bundle}
								/>
								<span class="sm">Capture downloadable bundle zip</span>
							</label>
						</div>
					</section>

					<section class="card pad stack g-14" aria-labelledby="rb-params-h">
						<div class="between">
							<h2 id="rb-params-h" class="sec-title">
								Parameters &amp; sealed secrets ({manifest.params?.length ?? 0})
							</h2>
							{#if !readOnlyManifest}
								<button type="button" class="btn btn-sec btn-sm" onclick={addParam}>
									<Icon name="plus" size={14} />Add parameter
								</button>
							{/if}
						</div>
						{#each manifest.params ?? [] as p, idx (idx)}
							{@const isSet = !!runbook?.secret_keys_set.includes(p.key)}
							<div class="subcard stack g-10">
								<div class="three-col">
									<div class="field">
										<label class="label" for="rbp-k-{idx}">Key</label>
										<input
											id="rbp-k-{idx}"
											class="input sm mono"
											required
											disabled={readOnlyManifest}
											bind:value={p.key}
											placeholder="target_host"
										/>
									</div>
									<div class="field">
										<label class="label" for="rbp-l-{idx}">Label</label>
										<input
											id="rbp-l-{idx}"
											class="input sm"
											required
											disabled={readOnlyManifest}
											bind:value={p.label}
											placeholder="Target host"
										/>
									</div>
									<div class="field">
										<label class="label" for="rbp-t-{idx}">Kind</label>
										<select
											id="rbp-t-{idx}"
											class="input sm"
											disabled={readOnlyManifest}
											bind:value={p.kind}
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
										<label class="label" for="rbp-v-{idx}">Values (comma-separated)</label>
										<input
											id="rbp-v-{idx}"
											class="input sm mono"
											disabled={readOnlyManifest}
											value={formatCsvList(p.values)}
											oninput={(e) => {
												const list = parseCsvList(e.currentTarget.value);
												p.values = list.length > 0 ? list : undefined;
											}}
										/>
									</div>
								{/if}
								{#if p.kind === 'secret' && p.key}
									<div class="field">
										<div class="between">
											<label class="label" for="rbp-sec-{idx}">Secret value</label>
											{#if isSet}
												<StatusBadge
													look={{ tone: 'run', shape: 'circle', label: 'Sealed' }}
													dense
												/>
											{/if}
										</div>
										<input
											id="rbp-sec-{idx}"
											class="input sm mono"
											type="password"
											autocomplete="off"
											disabled={!canEditSecrets}
											value={secrets[p.key] ?? ''}
											oninput={(e) => (secrets = { ...secrets, [p.key]: e.currentTarget.value })}
											placeholder={isSet
												? 'Leave blank to keep stored secret'
												: 'Enter secret value'}
										/>
										{#if isSet && canEditSecrets}
											<label class="check">
												<input
													type="checkbox"
													checked={!!clearSecrets[p.key]}
													onchange={(e) =>
														(clearSecrets = {
															...clearSecrets,
															[p.key]: e.currentTarget.checked
														})}
												/>
												<span class="xs muted">Clear stored secret on save</span>
											</label>
										{/if}
									</div>
								{/if}
								<div class="between">
									<label class="check">
										<input type="checkbox" disabled={readOnlyManifest} bind:checked={p.required} />
										<span class="xs">Required</span>
									</label>
									{#if !readOnlyManifest}
										<button
											type="button"
											class="btn btn-red btn-sm"
											onclick={() => removeParam(idx)}
										>
											Remove
										</button>
									{/if}
								</div>
							</div>
						{:else}
							<p class="sm muted">No parameters defined.</p>
						{/each}
					</section>

					<section class="card pad stack g-14" aria-labelledby="rb-share-h">
						<h2 id="rb-share-h" class="sec-title">Access &amp; sharing</h2>
						<ResourceSharingEditor
							bind:scope
							canChooseScope={isNew}
							ownerName={runbookOwnerName}
							bind:visibility
							bind:allowedRoles
							bind:allowedGroupIds
							bind:sharedUserIds
							disabled={!canEditSharing}
							resourceLabel="runbook"
						/>
					</section>
				</Tabs.Content>

				<Tabs.Content value="toml" class="tab-panel stack g-12">
					<div class="between">
						<p class="xs muted">
							{readOnlyManifest
								? 'Canonical runbook TOML (read-only).'
								: 'Live-synced with visual tabs.'}
						</p>
						<div class="row g-8">
							{#if !readOnlyManifest}
								<label class="btn btn-sec btn-sm file-pick">
									<Icon name="upload" size={14} />Upload .runbook.toml
									<input
										type="file"
										accept=".toml,text/plain"
										class="sr-only"
										onchange={(e) => void loadTomlFile(e, 'tab')}
									/>
								</label>
							{/if}
							<button
								type="button"
								class="btn btn-sec btn-sm"
								onclick={() => void copyToClipboard(tomlText, 'Runbook TOML')}
							>
								<Icon name="clipboard" size={14} />Copy TOML
							</button>
						</div>
					</div>
					{#if tomlError}
						<ErrorNote error={tomlError} context="Invalid TOML syntax" />
					{/if}
					<CodeEditor
						bind:value={tomlText}
						language="toml"
						readOnly={readOnlyManifest}
						label="Runbook TOML manifest"
						headerLabel="{manifest.slug || 'runbook'}.runbook.toml"
						minHeight="360px"
						maxHeight="64vh"
						onchange={() => {
							tomlDirty = true;
							tomlError = null;
						}}
					/>
				</Tabs.Content>
			</Tabs.Root>
		</div>
	{/if}
</div>

<Dialog
	bind:open={deleting}
	alert
	title={runbook ? `Delete runbook “${runbook.name}”?` : 'Delete runbook?'}
	description="Deletes this runbook script and its sealed secrets."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={deleteBusy}
			onclick={() => (deleting = false)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={deleteBusy}
			onclick={() => void confirmDelete()}
		>
			{deleteBusy ? 'Deleting…' : 'Delete runbook'}
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={
		() => !!pendingNavUrl,
		(v) => {
			if (!v) pendingNavUrl = null;
		}
	}
	alert
	title="Discard unsaved changes?"
	description="You have unsaved edits to this runbook. Leaving this page will discard them."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (pendingNavUrl = null)}>
			Stay on page
		</button>
		<button type="button" class="btn btn-des" onclick={confirmLeave}>Discard &amp; leave</button>
	{/snippet}
</Dialog>

<style>
	.ws-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 12px;
	}
	.three-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(150px, 100%), 1fr));
		gap: 10px;
	}
	.subcard {
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.file-pick {
		cursor: pointer;
	}
</style>
