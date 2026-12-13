<script lang="ts">
	// Full-page Software Pack workspace for creating, importing TOML, editing, or GitOps inspecting.
	// Replaces PackEditorDialog and TomlImportDialog with dedicated tabbed views and CodeMirror 6.
	import { Tabs } from 'bits-ui';
	import { untrack } from 'svelte';
	import { beforeNavigate, goto } from '$app/navigation';
	import { page } from '$app/state';
	import { packsApi } from '#lib/api/packs.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackManifest } from '#lib/api/types/PackManifest.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import type { ResourceScope } from '#lib/api/types/ResourceScope.js';
	import type { ResourceVisibility } from '#lib/api/types/ResourceVisibility.js';
	import type { Role } from '#lib/api/types/Role.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { copyToClipboard } from '#lib/data/clipboard.js';
	import { downloadTextFile } from '#lib/data/download.js';
	import { getSession, packProfilesQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import { emptyPackManifest, PACK_OSES, packModeLabel } from '#lib/domain/packs.js';
	import { resourceScopeLabel, resourceVisibilityLabel } from '#lib/domain/roles.js';
	import ResourceSharingEditor from '#lib/software/ResourceSharingEditor.svelte';
	import CodeEditor from '#lib/ui/CodeEditor.svelte';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import AgentGuideTray from './AgentGuideTray.svelte';
	import PackActionsSection from './pack-editor/PackActionsSection.svelte';
	import PackGeneralSection from './pack-editor/PackGeneralSection.svelte';
	import PackOptionsSection from './pack-editor/PackOptionsSection.svelte';
	import PackOsHooksSection from './pack-editor/PackOsHooksSection.svelte';
	import PackParamsSection from './pack-editor/PackParamsSection.svelte';
	import {
		cloneManifest,
		defaultShellForOs,
		logsSummary,
		scriptLineCount,
		type PackEditorSection
	} from './pack-editor/pack-manifest.js';
	import {
		packManifestToToml,
		parsePackManifestToml,
		sanitizePackManifest
	} from './pack-editor/toml-codec.js';

	const IMPORT_TOML_PLACEHOLDER =
		'schema_version = 1\nslug = "my-pack"\nname = "My Pack"\nversion = "1.0.0"\ncategory = "general"\ndescription = ""';

	let {
		pack = null,
		initialMode = 'visual'
	}: {
		pack?: SoftwarePack | null;
		initialMode?: 'visual' | 'toml';
	} = $props();

	const session = getSession();
	const isNew = $derived(!pack);
	const isGitOps = $derived(pack?.source === 'gitops');
	const canEditManifest = $derived(isNew ? session.canWriteMachines : Boolean(pack?.can_edit));
	const canEditSharing = $derived(
		isNew
			? session.canWriteMachines
			: Boolean(pack && (pack.can_edit || (isGitOps && session.canManageInfra)))
	);
	const canExport = $derived(
		!isNew && Boolean(pack && (pack.can_edit || (isGitOps && session.canManageInfra)))
	);
	const readOnly = $derived(!canEditManifest);
	const packOwnerName = $derived(
		pack && pack.scope === 'user'
			? (pack.owner_name ?? (pack.owner_id ? session.nameOf(pack.owner_id) : undefined))
			: undefined
	);

	const profiles = packProfilesQuery(
		() => pack?.id,
		() => Boolean(pack?.id)
	);

	type NewMode = 'visual' | 'toml';
	let createMode = $state<NewMode>(untrack(() => initialMode));

	const VALID_TABS: PackEditorSection[] = ['overview', 'os', 'params', 'actions', 'toml'];
	let activeTab = $state<PackEditorSection>('overview');
	let osTab = $state<OsFamily>('windows');

	let manifest = $state<PackManifest>(
		untrack(() => (pack ? cloneManifest(pack.manifest) : emptyPackManifest()))
	);
	let scope = $state<ResourceScope>(
		untrack(() => pack?.scope ?? (session.canManageInfra ? 'global' : 'user'))
	);
	let visibility = $state<ResourceVisibility>(
		untrack(() => pack?.visibility ?? (session.canManageInfra ? 'everyone' : 'private'))
	);
	let allowedRoles = $state<Role[]>(untrack(() => (pack ? [...pack.allowed_roles] : [])));
	let allowedGroupIds = $state<string[]>(untrack(() => (pack ? [...pack.allowed_group_ids] : [])));
	let sharedUserIds = $state<string[]>(untrack(() => (pack ? [...pack.shared_user_ids] : [])));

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

	let baselineJson = $state<string>(
		untrack(() => JSON.stringify(sanitizePackManifest(pack ? pack.manifest : emptyPackManifest())))
	);
	let baselineSharingJson = $state<string>(untrack(() => snapshotSharing()));
	let tomlText = $state<string>('');
	let tomlDirty = $state(false);
	let tomlError = $state<string | null>(null);
	let importTomlText = $state('');

	let busy = $state(false);
	let syncBusy = $state(false);
	let error = $state<unknown>(null);

	let deletingPack = $state(false);
	let deletePackBusy = $state(false);
	let deletingProfile = $state<PackProfile | null>(null);
	let deleteProfileBusy = $state(false);

	let pendingNavUrl = $state<URL | null>(null);
	let bypassGuard = false;

	// Seed editor state when loading/switching packs without clobbering active user edits.
	let loadedPackId = $state<string | null>(untrack(() => pack?.id ?? null));
	let loadedUpdatedAt = $state<string | null>(untrack(() => pack?.updated_at ?? null));
	$effect(() => {
		const nextId = pack?.id ?? null;
		const nextUpdated = pack?.updated_at ?? null;
		if (nextId !== loadedPackId || nextUpdated !== loadedUpdatedAt) {
			untrack(() => {
				loadedPackId = nextId;
				loadedUpdatedAt = nextUpdated;
				const nextManifest = pack ? cloneManifest(pack.manifest) : emptyPackManifest();
				manifest = nextManifest;
				scope = pack?.scope ?? (session.canManageInfra ? 'global' : 'user');
				visibility = pack?.visibility ?? (session.canManageInfra ? 'everyone' : 'private');
				allowedRoles = pack ? [...pack.allowed_roles] : [];
				allowedGroupIds = pack ? [...pack.allowed_group_ids] : [];
				sharedUserIds = pack ? [...pack.shared_user_ids] : [];
				baselineJson = JSON.stringify(sanitizePackManifest(nextManifest));
				baselineSharingJson = snapshotSharing();
				tomlText = packManifestToToml(nextManifest);
				tomlDirty = false;
				tomlError = null;
				error = null;
			});
		}
	});

	// Respect `?tab=` and `?os=` query params on initial open.
	$effect(() => {
		const rawTab = page.url.searchParams.get('tab') as PackEditorSection | null;
		const rawOs = page.url.searchParams.get('os') as OsFamily | null;
		const rawMode = page.url.searchParams.get('mode');
		untrack(() => {
			if (isNew && (rawMode === 'toml' || rawMode === 'visual')) {
				createMode = rawMode;
			}
			if (rawTab && VALID_TABS.includes(rawTab)) {
				activeTab = rawTab;
				if (rawTab === 'toml') tomlText = packManifestToToml(manifest);
			}
			if (rawOs === 'windows' || rawOs === 'linux' || rawOs === 'mac_os') {
				osTab = rawOs;
			}
		});
	});

	const sharingDirty = $derived(canEditSharing && snapshotSharing() !== baselineSharingJson);
	const isDirty = $derived.by(() => {
		if (!canEditManifest && !canEditSharing) return false;
		if (isNew && createMode === 'toml') return importTomlText.trim().length > 0 || sharingDirty;
		if (sharingDirty) return true;
		if (readOnly) return false;
		if (tomlDirty) return true;
		return JSON.stringify(sanitizePackManifest(manifest)) !== baselineJson;
	});

	const enabledOsCount = $derived(
		PACK_OSES.filter((item) => manifest.os[item.os] && manifest.os[item.os]?.mode !== 'off').length
	);
	const paramOptCount = $derived(
		(manifest.params?.length ?? 0) + (manifest.install_options?.length ?? 0)
	);
	const profileCount = $derived(profiles.data?.length ?? pack?.profile_count ?? 0);
	const currentTomlForGuide = $derived.by(() => {
		if (isNew && createMode === 'toml') return importTomlText.trim();
		if (activeTab === 'toml' && tomlDirty) return tomlText.trim();
		if (!isNew || isDirty) return packManifestToToml(manifest).trim();
		return '';
	});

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

	function switchTab(next: PackEditorSection) {
		if (next === activeTab) return;
		if (activeTab === 'toml' && tomlDirty && !readOnly) {
			try {
				manifest = parsePackManifestToml(tomlText);
				tomlDirty = false;
				tomlError = null;
			} catch (err) {
				tomlError = err instanceof Error ? err.message : String(err);
				return;
			}
		}
		if (next === 'toml') {
			tomlText = packManifestToToml(manifest);
			tomlDirty = false;
			tomlError = null;
		}
		activeTab = next;
	}

	function jumpToOs(os: OsFamily) {
		osTab = os;
		switchTab('os');
	}

	function discardChanges() {
		const reset = pack ? cloneManifest(pack.manifest) : emptyPackManifest();
		manifest = reset;
		scope = pack?.scope ?? (session.canManageInfra ? 'global' : 'user');
		visibility = pack?.visibility ?? (session.canManageInfra ? 'everyone' : 'private');
		allowedRoles = pack ? [...pack.allowed_roles] : [];
		allowedGroupIds = pack ? [...pack.allowed_group_ids] : [];
		sharedUserIds = pack ? [...pack.shared_user_ids] : [];
		baselineJson = JSON.stringify(sanitizePackManifest(reset));
		baselineSharingJson = snapshotSharing();
		tomlText = packManifestToToml(reset);
		tomlDirty = false;
		tomlError = null;
		error = null;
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

	function loadImportIntoBuilder() {
		if (!importTomlText.trim()) return;
		try {
			manifest = parsePackManifestToml(importTomlText);
			tomlError = null;
			createMode = 'visual';
			activeTab = 'overview';
			toasts.success('Loaded TOML into visual editor');
		} catch (err) {
			tomlError = err instanceof Error ? err.message : String(err);
		}
	}

	function validateCurrentToml() {
		try {
			const parsed = parsePackManifestToml(tomlText);
			manifest = parsed;
			tomlDirty = false;
			tomlError = null;
			toasts.success('TOML syntax is valid');
		} catch (err) {
			tomlError = err instanceof Error ? err.message : String(err);
		}
	}

	async function exportToml() {
		if (pack) {
			const toml = await attempt(
				() => packsApi.exportPackToml(pack.id),
				`Couldn’t export ${pack.name}`
			);
			if (!toml) return;
			downloadTextFile(`${pack.slug}.pack.toml`, toml, 'application/toml;charset=utf-8');
			toasts.success(`Exported ${pack.slug}.pack.toml`);
			return;
		}
		const out = packManifestToToml(manifest);
		downloadTextFile(
			`${manifest.slug || 'software-pack'}.pack.toml`,
			out,
			'application/toml;charset=utf-8'
		);
	}

	async function syncGitOps() {
		syncBusy = true;
		const res = await attempt(() => packsApi.syncPacks(), 'Couldn’t sync GitOps');
		syncBusy = false;
		if (res) {
			toasts.success(
				'Synced GitOps',
				`${res.synced_packs.length} packs, ${res.synced_runbooks.length} runbooks loaded.`
			);
			void refresh(keys.packs);
			if (pack) void refresh(keys.pack(pack.id));
		}
	}

	async function save() {
		if (busy || (!canEditManifest && !canEditSharing)) return;
		busy = true;
		error = null;
		tomlError = null;
		try {
			if (isNew && createMode === 'toml') {
				const saved = await packsApi.importPackToml({
					toml: importTomlText,
					scope,
					...sharingPayload()
				});
				toasts.success(`Imported ${saved.name}`);
				void refresh(keys.packs);
				bypassGuard = true;
				await goto(`/software/packs/${saved.id}`);
				return;
			}

			if (pack && readOnly && canEditSharing) {
				const saved = await packsApi.updatePack(pack.id, sharingPayload());
				toasts.success(`Updated access for ${saved.name}`);
				void refresh(keys.packs);
				void refresh(keys.pack(saved.id));
				visibility = saved.visibility;
				allowedRoles = [...saved.allowed_roles];
				allowedGroupIds = [...saved.allowed_group_ids];
				sharedUserIds = [...saved.shared_user_ids];
				baselineSharingJson = snapshotSharing();
				return;
			}

			let toSave = manifest;
			if (activeTab === 'toml' && tomlDirty) {
				try {
					toSave = parsePackManifestToml(tomlText);
					manifest = toSave;
					tomlDirty = false;
				} catch (err) {
					tomlError = err instanceof Error ? err.message : String(err);
					return;
				}
			}
			const clean = sanitizePackManifest(toSave);
			const saved = pack
				? await packsApi.updatePack(pack.id, { manifest: clean, ...sharingPayload() })
				: await packsApi.createPack({ manifest: clean, scope, ...sharingPayload() });
			toasts.success(pack ? `Updated ${saved.name}` : `Created ${saved.name}`);
			void refresh(keys.packs);
			void refresh(keys.pack(saved.id));
			baselineJson = JSON.stringify(sanitizePackManifest(saved.manifest));
			manifest = cloneManifest(saved.manifest);
			scope = saved.scope;
			visibility = saved.visibility;
			allowedRoles = [...saved.allowed_roles];
			allowedGroupIds = [...saved.allowed_group_ids];
			sharedUserIds = [...saved.shared_user_ids];
			baselineSharingJson = snapshotSharing();
			tomlText = packManifestToToml(saved.manifest);
			tomlDirty = false;
			if (!pack) {
				bypassGuard = true;
				await goto(`/software/packs/${saved.id}`);
			}
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	async function confirmDeletePack() {
		if (!pack || deletePackBusy) return;
		deletePackBusy = true;
		const ok = await attempt(async () => {
			await packsApi.deletePack(pack.id);
			return true;
		}, `Couldn’t delete ${pack.name}`);
		deletePackBusy = false;
		if (ok) {
			deletingPack = false;
			toasts.success(`Deleted ${pack.name}`);
			void refresh(keys.packs);
			void refresh(keys.packProfiles());
			bypassGuard = true;
			await goto('/software');
		}
	}

	async function confirmDeleteProfile() {
		const target = deletingProfile;
		if (!target || deleteProfileBusy) return;
		deleteProfileBusy = true;
		const ok = await attempt(async () => {
			await packsApi.deleteProfile(target.id);
			return true;
		}, `Couldn’t delete profile “${target.name}”`);
		deleteProfileBusy = false;
		if (ok) {
			deletingProfile = null;
			toasts.success(`Deleted profile “${target.name}”`);
			void refresh(keys.packProfiles());
			if (pack) {
				void refresh(keys.packProfiles(pack.id));
				void refresh(keys.pack(pack.id));
			}
			void refresh(keys.packs);
		}
	}

	function profileOwnerName(prof: PackProfile): string | undefined {
		if (prof.scope !== 'user') return undefined;
		return prof.owner_name ?? (prof.owner_id ? session.nameOf(prof.owner_id) : undefined);
	}

	function hookCount(os: OsFamily): number {
		const s = manifest.os[os];
		if (!s) return 0;
		return [s.install, s.health_check, s.uninstall, s.pre_image_generalize].filter(
			(h) => scriptLineCount(h?.script) > 0
		).length;
	}
</script>

<div class="stack g-20">
	<!-- Header & Breadcrumb -->
	<div class="stack g-6">
		<nav class="crumb" aria-label="Breadcrumb">
			<a href="/software">Software</a>
			<span aria-hidden="true">/</span>
			<span aria-current="page">{isNew ? 'New pack' : pack?.name}</span>
		</nav>
		<div class="ph">
			<div class="stack g-6 min-0">
				<div class="row g-10">
					<h1>{isNew ? 'New software pack' : pack?.name}</h1>
					{#if !isNew && pack}
						<span class="xs muted mono">{pack.slug} · v{pack.version}</span>
						<span class="chip">{resourceScopeLabel(pack.scope, packOwnerName)}</span>
						<span class="chip">{resourceVisibilityLabel(pack.visibility)}</span>
					{/if}
					{#if isGitOps}
						<span class="chip">GitOps · read-only</span>
					{:else if !isNew && !canEditManifest}
						<span class="chip">Read-only</span>
					{/if}
				</div>
				{#if isNew}
					<p class="lead">
						Define a reusable software pack visually, or import a <code class="mono">
							.pack.toml
						</code>
						manifest directly.
					</p>
				{/if}
			</div>

			<div class="row g-8">
				{#if canExport}
					<button type="button" class="btn btn-sec btn-sm" onclick={() => void exportToml()}>
						<Icon name="download" size={14} />Export TOML
					</button>
				{/if}
				{#if !isNew && pack?.can_edit}
					<button
						type="button"
						class="btn btn-red btn-sm"
						disabled={profileCount > 0}
						title={profileCount > 0 ? 'Delete its profiles first' : 'Delete pack'}
						onclick={() => (deletingPack = true)}
					>
						Delete
					</button>
				{/if}
				{#if canEditManifest || (canEditSharing && sharingDirty)}
					<button
						type="button"
						class="btn btn-pri btn-sm"
						disabled={busy ||
							(isNew && createMode === 'toml'
								? !importTomlText.trim()
								: isNew
									? !manifest.name.trim() || !manifest.slug.trim()
									: !isDirty)}
						onclick={() => void save()}
					>
						{#if busy}
							{isNew && createMode === 'toml' ? 'Importing…' : 'Saving…'}
						{:else if isNew}
							{createMode === 'toml' ? 'Import pack' : 'Create pack'}
						{:else if readOnly}
							Save access
						{:else}
							Save changes
						{/if}
					</button>
				{/if}
			</div>
		</div>
	</div>

	{#if isGitOps}
		<div class="note info between">
			<span class="sm">
				Managed by GitOps. Edit <code class="mono">{pack?.slug}.pack.toml</code> in your repository and
				run Sync. Profiles and secrets remain editable here.
			</span>
			{#if session.canManageInfra}
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={syncBusy}
					onclick={() => void syncGitOps()}
				>
					<Icon name="refresh" size={14} />{syncBusy ? 'Syncing…' : 'Sync GitOps'}
				</button>
			{/if}
		</div>
	{:else if !isNew && !canEditManifest}
		<div class="note info">
			<Icon name="info" />
			<span class="sm">
				Read-only. You can inspect this pack’s details{#if session.canWriteMachines}&nbsp;or create
					a personal profile below{/if}.
			</span>
		</div>
	{/if}

	{#if isDirty && !isNew}
		<div class="note dirty-bar between" role="status">
			<span class="sm">
				<strong>Unsaved changes</strong> — switching between visual tabs and TOML keeps your draft in
				sync.
			</span>
			<button type="button" class="btn btn-gh btn-sm" onclick={discardChanges}>Discard</button>
		</div>
	{/if}

	{#if error}
		<ErrorNote
			{error}
			context={isNew && createMode === 'toml'
				? 'Couldn’t import pack'
				: 'Couldn’t save software pack'}
		/>
	{/if}

	{#if isNew}
		<AgentGuideTray
			kind="pack"
			currentToml={currentTomlForGuide}
			itemName={manifest.name}
			itemSlug={manifest.slug}
			allowIncludeCurrent={isDirty}
			includeLabel="Include current draft"
		>
			{#snippet leading()}
				<Segmented
					bind:value={createMode}
					label="Pack creation mode"
					options={[
						{ value: 'visual', label: 'Visual builder' },
						{ value: 'toml', label: 'Import .pack.toml' }
					]}
				/>
			{/snippet}
		</AgentGuideTray>
	{:else if canExport}
		<AgentGuideTray
			kind="pack"
			currentToml={currentTomlForGuide}
			itemName={pack?.name ?? manifest.name}
			itemSlug={pack?.slug ?? manifest.slug}
			allowIncludeCurrent
		/>
	{/if}

	{#if isNew && createMode === 'toml'}
		<section class="card pad stack g-14" aria-labelledby="imp-share-h">
			<h2 id="imp-share-h" class="sec-title">Access &amp; sharing</h2>
			<ResourceSharingEditor
				bind:scope
				canChooseScope={true}
				bind:visibility
				bind:allowedRoles
				bind:allowedGroupIds
				bind:sharedUserIds
				resourceLabel="pack"
			/>
		</section>

		<section class="card pad stack g-14" aria-label="Import software pack TOML">
			<div class="between">
				<p class="sm muted">
					Paste a <code class="mono">.pack.toml</code> manifest or choose a file from disk. You can import
					it directly or load it into the visual builder first.
				</p>
				<div class="row g-8">
					<label class="btn btn-sec btn-sm file-pick">
						<Icon name="upload" size={14} />Choose .pack.toml file
						<input
							type="file"
							accept=".toml,text/plain"
							class="sr-only"
							onchange={(e) => void loadTomlFile(e, 'import')}
						/>
					</label>
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={!importTomlText.trim()}
						onclick={loadImportIntoBuilder}
					>
						Inspect in visual builder
					</button>
				</div>
			</div>

			{#if tomlError}
				<ErrorNote error={tomlError} context="Invalid TOML syntax" />
			{/if}

			<CodeEditor
				bind:value={importTomlText}
				language="toml"
				label="Software pack TOML manifest"
				headerLabel="new.pack.toml"
				minHeight="360px"
				maxHeight="62vh"
				placeholder={IMPORT_TOML_PLACEHOLDER}
			/>
		</section>
	{:else}
		<div class="ws-tabs">
			<Tabs.Root value={activeTab} onValueChange={(v) => switchTab(v as PackEditorSection)}>
				<Tabs.List class="tabs" aria-label="Pack workspace sections">
					<Tabs.Trigger class="tab" value="overview">
						{isNew ? 'Overview' : 'Overview & profiles'}
						{#if !isNew}<span class="count">{profileCount}</span>{/if}
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="os">
						Platforms<span class="count">{enabledOsCount}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="params">
						Parameters &amp; options<span class="count">{paramOptCount}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="actions">
						Actions<span class="count">{manifest.actions?.length ?? 0}</span>
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="toml">TOML</Tabs.Trigger>
				</Tabs.List>

				<!-- TAB 1: OVERVIEW & PROFILES -->
				<Tabs.Content value="overview" class="tab-panel stack g-18">
					<!-- Platform Coverage Matrix -->
					<section class="stack g-10" aria-labelledby="ov-cov-h">
						<h2 id="ov-cov-h" class="sec-title">Platform coverage</h2>
						<div class="matrix">
							{#each PACK_OSES as item, i (item.os)}
								{@const spec = manifest.os[item.os]}
								{@const mode = spec?.mode ?? 'off'}
								{@const art = pack?.artifacts.find((a) => a.os === item.os)}
								{@const needsArt =
									mode === 'automatic' &&
									spec?.artifact?.default_source &&
									spec.artifact.default_source !== 'none'}
								<article class="card pad-sm stack g-8 reveal-rise" style="--i:{i}">
									<div class="between">
										<button type="button" class="title-link" onclick={() => jumpToOs(item.os)}>
											{item.label}
										</button>
										<span class="chip">{packModeLabel(mode)}</span>
									</div>
									{#if mode === 'off'}
										<p class="xs muted">Not configured for {item.label}.</p>
									{:else}
										<p class="xs muted">
											Shell: <code class="mono">{spec?.shell ?? defaultShellForOs(item.os)}</code>
											· {hookCount(item.os)}
											{hookCount(item.os) === 1 ? 'hook' : 'hooks'}
											· {logsSummary(spec)}
										</p>
									{/if}
									<div class="between xs">
										{#if art}
											<span class="muted">Cached ({fileSize(art.size_bytes)})</span>
										{:else if needsArt}
											<StatusBadge
												look={{ tone: 'busy', shape: 'triangle', label: 'Not cached' }}
												dense
											/>
										{:else}
											<span class="muted">
												{mode === 'guided' ? `${spec?.guided?.steps?.length ?? 0} steps` : '—'}
											</span>
										{/if}
										<button type="button" class="link-btn xs" onclick={() => jumpToOs(item.os)}>
											{readOnly ? 'Inspect' : 'Configure'}
										</button>
									</div>
								</article>
							{/each}
						</div>
					</section>

					<!-- Profiles bound to this pack -->
					{#if !isNew && pack}
						<section class="card pad stack g-14" id="profiles" aria-labelledby="ov-prof-h">
							<div class="between">
								<div>
									<h2 id="ov-prof-h" class="sec-title">Profiles</h2>
									<p class="xs muted">
										Bind tenant parameters, encrypted secrets, and per-platform installer overrides.
									</p>
								</div>
								{#if session.canWriteMachines}
									<a class="btn btn-sec btn-sm" href="/software/packs/{pack.id}/profiles/new">
										<Icon name="plus" size={14} />New profile
									</a>
								{/if}
							</div>

							{#if profiles.isError}
								<ErrorNote
									error={profiles.error}
									context="Couldn’t load profiles"
									onretry={() => profiles.refetch()}
								/>
							{:else if !profiles.data || profiles.data.length === 0}
								<p class="sm muted">
									{(manifest.params ?? []).some((p) => p.required && p.default === undefined)
										? 'This pack requires a profile before it can be installed on a machine.'
										: 'No profiles yet. Stateless packs can install without one, or create a profile for custom overrides.'}
								</p>
							{:else}
								<div class="stack g-10">
									{#each profiles.data as prof, i (prof.id)}
										<article class="subcard between reveal-rise" style="--i:{i}">
											<div class="stack g-4 min-0 grow">
												<div class="row g-8">
													<a
														class="title-link wrap-any"
														href="/software/packs/{pack.id}/profiles/{prof.id}"
													>
														{prof.name}
													</a>
													<span class="chip">
														{resourceScopeLabel(prof.scope, profileOwnerName(prof))}
													</span>
													<span class="chip">{resourceVisibilityLabel(prof.visibility)}</span>
													{#if prof.secret_keys_set.length > 0}
														<StatusBadge
															look={{
																tone: 'run',
																shape: 'circle',
																label: `${prof.secret_keys_set.length} ${prof.secret_keys_set.length === 1 ? 'secret' : 'secrets'} sealed`
															}}
															dense
														/>
													{/if}
													<span class="xs muted">
														{Object.keys(prof.params).length} params
														{#if prof.artifacts.length > 0}
															· {prof.artifacts.length} custom
															{prof.artifacts.length === 1 ? 'installer' : 'installers'}
														{/if}
														· {prof.machine_count}
														{prof.machine_count === 1 ? 'machine' : 'machines'}
													</span>
												</div>
											</div>
											<div class="row g-6">
												<a
													class="btn btn-sec btn-sm"
													href="/software/packs/{pack.id}/profiles/{prof.id}"
												>
													{prof.can_edit ? 'Edit' : 'View'}
												</a>
												{#if prof.can_edit}
													<button
														type="button"
														class="btn btn-red btn-sm"
														onclick={() => (deletingProfile = prof)}
													>
														Delete
													</button>
												{/if}
											</div>
										</article>
									{/each}
								</div>
							{/if}
						</section>
					{/if}

					<!-- General Metadata & Health Policy -->
					<section class="card pad stack g-14" aria-labelledby="ov-gen-h">
						<h2 id="ov-gen-h" class="sec-title">General &amp; health checks</h2>
						<PackGeneralSection bind:manifest {readOnly} {isNew} />
					</section>

					<!-- Access & Sharing -->
					<section class="card pad stack g-14" aria-labelledby="ov-share-h">
						<h2 id="ov-share-h" class="sec-title">Access &amp; sharing</h2>
						<ResourceSharingEditor
							bind:scope
							canChooseScope={isNew}
							ownerName={packOwnerName}
							bind:visibility
							bind:allowedRoles
							bind:allowedGroupIds
							bind:sharedUserIds
							disabled={!canEditSharing}
							resourceLabel="pack"
						/>
					</section>
				</Tabs.Content>

				<!-- TAB 2: PLATFORMS -->
				<Tabs.Content value="os" class="tab-panel">
					<PackOsHooksSection bind:manifest bind:osTab {pack} {readOnly} />
				</Tabs.Content>

				<!-- TAB 3: PARAMETERS & OPTIONS -->
				<Tabs.Content value="params" class="tab-panel stack g-18">
					<PackParamsSection bind:manifest {readOnly} />
					<PackOptionsSection bind:manifest {readOnly} />
				</Tabs.Content>

				<!-- TAB 4: ACTIONS -->
				<Tabs.Content value="actions" class="tab-panel">
					<PackActionsSection bind:manifest {readOnly} />
				</Tabs.Content>

				<!-- TAB 5: LIVE TOML -->
				<Tabs.Content value="toml" class="tab-panel stack g-12">
					<div class="between">
						<p class="xs muted">
							{#if readOnly}
								Canonical TOML manifest (read-only).
							{:else}
								Live-synced with visual tabs. Edit directly or drop a <code class="mono">
									.pack.toml
								</code>
								file, then click <strong>{isNew ? 'Create pack' : 'Save changes'}</strong>.
							{/if}
						</p>
						<div class="row g-8">
							{#if !readOnly}
								<label class="btn btn-sec btn-sm file-pick">
									<Icon name="upload" size={14} />Upload .pack.toml
									<input
										type="file"
										accept=".toml,text/plain"
										class="sr-only"
										onchange={(e) => void loadTomlFile(e, 'tab')}
									/>
								</label>
								<button type="button" class="btn btn-sec btn-sm" onclick={validateCurrentToml}>
									Validate syntax
								</button>
							{/if}
							<button
								type="button"
								class="btn btn-sec btn-sm"
								onclick={() => void copyToClipboard(tomlText, 'TOML manifest')}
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
						{readOnly}
						label="Pack TOML manifest"
						headerLabel="{manifest.slug || 'pack'}.pack.toml"
						minHeight="400px"
						maxHeight="66vh"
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

<!-- Delete Pack Confirmation -->
<Dialog
	bind:open={deletingPack}
	alert
	title={pack ? `Delete pack “${pack.name}”?` : 'Delete pack?'}
	description="Removes the software pack definition. Existing machines keep their guest files."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={deletePackBusy}
			onclick={() => (deletingPack = false)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={deletePackBusy}
			onclick={() => void confirmDeletePack()}
		>
			{deletePackBusy ? 'Deleting…' : 'Delete pack'}
		</button>
	{/snippet}
</Dialog>

<!-- Delete Profile Confirmation -->
<Dialog
	bind:open={
		() => !!deletingProfile,
		(v) => {
			if (!v && !deleteProfileBusy) deletingProfile = null;
		}
	}
	alert
	title={deletingProfile ? `Delete profile “${deletingProfile.name}”?` : 'Delete profile?'}
	description="Deletes this profile and its sealed secrets. Existing machines keep their installed software."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={deleteProfileBusy}
			onclick={() => (deletingProfile = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={deleteProfileBusy}
			onclick={() => void confirmDeleteProfile()}
		>
			{deleteProfileBusy ? 'Deleting…' : 'Delete profile'}
		</button>
	{/snippet}
</Dialog>

<!-- Unsaved Changes Navigation Guard -->
<Dialog
	bind:open={
		() => !!pendingNavUrl,
		(v) => {
			if (!v) pendingNavUrl = null;
		}
	}
	alert
	title="Discard unsaved changes?"
	description="You have unsaved edits to this software pack. Leaving this page will discard them."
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
	.matrix {
		display: grid;
		grid-template-columns: repeat(3, minmax(0, 1fr));
		gap: 12px;
	}
	@media (max-width: 720px) {
		.matrix {
			grid-template-columns: 1fr;
		}
	}
	.pad-sm {
		padding: 12px 14px;
	}
	.subcard {
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.title-link {
		appearance: none;
		border: 0;
		background: none;
		padding: 0;
		color: var(--foreground);
		font: 600 14px/1.3 var(--font-sans);
		text-decoration: none;
		cursor: pointer;
	}
	.title-link:hover {
		text-decoration: underline;
	}
	.dirty-bar {
		border-color: var(--ring);
		background: var(--secondary);
		animation: tl-fade-in 120ms var(--ease-enter) both;
	}
	.file-pick {
		cursor: pointer;
	}
	@media (prefers-reduced-motion: reduce) {
		.dirty-bar {
			animation: none;
		}
	}
</style>
