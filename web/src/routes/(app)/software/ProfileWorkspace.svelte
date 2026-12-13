<script lang="ts">
	// Full-page Pack Profile workspace nested under `/software/packs/[id]/profiles/`.
	// Renders param `help_md` inline, nests `requires_param` children directly beneath their parent,
	// provides a single flipping Reveal/Hide toggle + audited Copy, and exposes per-OS overrides + uploads.
	import { untrack } from 'svelte';
	import { beforeNavigate, goto } from '$app/navigation';
	import { page } from '$app/state';
	import { packsApi, uploadPackOrProfileArtifact } from '#lib/api/packs.js';
	import type { ArtifactSource } from '#lib/api/types/ArtifactSource.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackMode } from '#lib/api/types/PackMode.js';
	import type { PackOsOverrides } from '#lib/api/types/PackOsOverrides.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import type { ResourceScope } from '#lib/api/types/ResourceScope.js';
	import type { ResourceVisibility } from '#lib/api/types/ResourceVisibility.js';
	import type { Role } from '#lib/api/types/Role.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import type { UploadProgress } from '#lib/api/uploads.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import { PACK_OSES, packModeLabel } from '#lib/domain/packs.js';
	import { resourceScopeLabel, resourceVisibilityLabel } from '#lib/domain/roles.js';
	import ResourceSharingEditor from '#lib/software/ResourceSharingEditor.svelte';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		pack,
		profile = null
	}: {
		pack: SoftwarePack;
		profile?: PackProfile | null;
	} = $props();

	const session = getSession();
	const isNew = $derived(!profile);
	const canEdit = $derived(isNew ? session.canWriteMachines : Boolean(profile?.can_edit));
	const readOnly = $derived(!canEdit);
	const canRevealSecrets = $derived(
		profile
			? profile.owner_id === session.me.id || (profile.scope === 'global' && session.canManageInfra)
			: false
	);
	const profileOwnerName = $derived(
		profile && profile.scope === 'user'
			? (profile.owner_name ?? (profile.owner_id ? session.nameOf(profile.owner_id) : undefined))
			: undefined
	);
	const paramDefs = $derived(pack.manifest.params ?? []);

	// Separate top-level parameters from dependent (`requires_param`) parameters so children render directly beneath their parent.
	const paramGroups = $derived.by(() => {
		const knownKeys = paramDefs.map((d) => d.key);
		const childrenOf: Record<string, ParamDef[]> = {};
		const roots: ParamDef[] = [];
		for (const def of paramDefs) {
			if (def.requires_param && knownKeys.includes(def.requires_param)) {
				const list = childrenOf[def.requires_param] ?? [];
				list.push(def);
				childrenOf[def.requires_param] = list;
			} else {
				roots.push(def);
			}
		}
		return roots.map((parent) => ({ parent, children: childrenOf[parent.key] ?? [] }));
	});

	let name = $state(untrack(() => profile?.name ?? ''));
	let params = $state<Record<string, unknown>>(
		untrack(() => (profile ? { ...profile.params } : {}))
	);
	let secrets = $state<Record<string, string>>({});
	let clearSecrets = $state<Record<string, boolean>>({});
	let revealed = $state<Record<string, string>>({});
	let revealingKey = $state<string | null>(null);
	let helpOverrides = $state<Record<string, string>>(
		untrack(() => (profile ? { ...profile.help_overrides } : {}))
	);
	let osOverrides = $state<PackOsOverrides>(
		untrack(() =>
			profile ? (JSON.parse(JSON.stringify(profile.os_overrides)) as PackOsOverrides) : {}
		)
	);
	let scope = $state<ResourceScope>(
		untrack(() => profile?.scope ?? (session.canManageInfra ? 'global' : 'user'))
	);
	let visibility = $state<ResourceVisibility>(
		untrack(() => profile?.visibility ?? (session.canManageInfra ? 'everyone' : 'private'))
	);
	let allowedRoles = $state<Role[]>(untrack(() => (profile ? [...profile.allowed_roles] : [])));
	let allowedGroupIds = $state<string[]>(
		untrack(() => (profile ? [...profile.allowed_group_ids] : []))
	);
	let sharedUserIds = $state<string[]>(
		untrack(() => (profile ? [...profile.shared_user_ids] : []))
	);
	let osTab = $state<OsFamily>('windows');

	let busy = $state(false);
	let error = $state<unknown>(null);
	let deleting = $state(false);
	let deleteBusy = $state(false);

	let artBusy = $state(false);
	let artProgress = $state<UploadProgress | null>(null);
	let artError = $state<unknown>(null);
	let artAbort = $state.raw<AbortController | null>(null);

	let baselineJson = $state(untrack(() => snapshotState()));
	let pendingNavUrl = $state<URL | null>(null);
	let bypassGuard = false;

	function snapshotState() {
		return JSON.stringify({
			name,
			params,
			secrets,
			clearSecrets,
			helpOverrides,
			osOverrides,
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

	// Re-seed if switching profiles by URL.
	let loadedId = $state<string | null>(untrack(() => profile?.id ?? null));
	let loadedUpdated = $state<string | null>(untrack(() => profile?.updated_at ?? null));
	$effect(() => {
		const nextId = profile?.id ?? null;
		const nextUpd = profile?.updated_at ?? null;
		if (nextId !== loadedId || nextUpd !== loadedUpdated) {
			untrack(() => {
				loadedId = nextId;
				loadedUpdated = nextUpd;
				name = profile?.name ?? '';
				params = profile ? { ...profile.params } : {};
				secrets = {};
				clearSecrets = {};
				revealed = {};
				helpOverrides = profile ? { ...profile.help_overrides } : {};
				osOverrides = profile
					? (JSON.parse(JSON.stringify(profile.os_overrides)) as PackOsOverrides)
					: {};
				scope = profile?.scope ?? (session.canManageInfra ? 'global' : 'user');
				visibility = profile?.visibility ?? (session.canManageInfra ? 'everyone' : 'private');
				allowedRoles = profile ? [...profile.allowed_roles] : [];
				allowedGroupIds = profile ? [...profile.allowed_group_ids] : [];
				sharedUserIds = profile ? [...profile.shared_user_ids] : [];
				baselineJson = snapshotState();
				error = null;
			});
		}
	});

	const isDirty = $derived(!readOnly && snapshotState() !== baselineJson);
	const curArtifact = $derived(profile?.artifacts.find((a) => a.os === osTab));
	const osOptions = $derived(
		PACK_OSES.map((item) => ({
			value: item.os,
			label: item.label,
			badge: profile?.artifacts.some((a) => a.os === item.os) ? 'Custom' : undefined
		}))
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

	function asText(v: unknown): string {
		return typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean'
			? String(v)
			: '';
	}

	function isParamValueSet(key: string): boolean {
		const v = params[key];
		if (v === undefined || v === null) return false;
		if (typeof v === 'string') return v.trim().length > 0;
		return true;
	}

	function setParamValue(def: ParamDef, nextVal: unknown) {
		const next = { ...params, [def.key]: nextVal };
		// If a parent parameter is cleared, also clear any dependent children to prevent invalid pairs on save.
		if (nextVal === '' || nextVal === undefined || nextVal === false) {
			for (const child of paramDefs) {
				if (child.requires_param === def.key) {
					delete next[child.key];
				}
			}
		}
		params = next;
	}

	async function toggleRevealSecret(key: string) {
		if (!profile) return;
		if (revealed[key] !== undefined) {
			const next = { ...revealed };
			delete next[key];
			revealed = next;
			return;
		}
		revealingKey = key;
		const res = await attempt(
			() => packsApi.revealSecret(profile.id, key),
			`Couldn’t reveal ${key}`
		);
		revealingKey = null;
		if (res) {
			revealed = { ...revealed, [key]: res.value };
		}
	}

	function setOsOverride(
		os: OsFamily,
		patch: {
			mode?: PackMode;
			artifact_source?: ArtifactSource;
			download_url?: string;
			guided_steps?: string[];
		}
	) {
		const cur = { ...(osOverrides[os] ?? {}), ...patch };
		if (!cur.download_url) delete cur.download_url;
		if (cur.guided_steps && cur.guided_steps.length === 0) delete cur.guided_steps;
		osOverrides = { ...osOverrides, [os]: cur };
	}

	async function downloadOverrideArtifact() {
		if (!profile || artBusy) return;
		artBusy = true;
		artError = null;
		try {
			const url = osOverrides[osTab]?.download_url;
			const info = await packsApi.downloadProfileArtifact(profile.id, osTab, url ? { url } : {});
			toasts.success(`Cached ${info.file_name} (${fileSize(info.size_bytes)})`);
			void refresh(keys.packProfile(profile.id));
			void refresh(keys.packProfiles());
			void refresh(keys.packProfiles(pack.id));
		} catch (err) {
			artError = err;
		} finally {
			artBusy = false;
		}
	}

	async function uploadOverrideArtifact(e: Event & { currentTarget: HTMLInputElement }) {
		const file = e.currentTarget.files?.[0];
		e.currentTarget.value = '';
		if (!file || !profile || artBusy) return;
		artBusy = true;
		artError = null;
		artProgress = null;
		const ac = new AbortController();
		artAbort = ac;
		try {
			const info = await uploadPackOrProfileArtifact({
				packId: pack.id,
				profileId: profile.id,
				os: osTab,
				file,
				onProgress: (p) => (artProgress = p),
				signal: ac.signal
			});
			toasts.success(`Uploaded ${info.file_name} (${fileSize(info.size_bytes)})`);
			void refresh(keys.packProfile(profile.id));
			void refresh(keys.packProfiles());
			void refresh(keys.packProfiles(pack.id));
		} catch (err) {
			if (!(err instanceof DOMException && err.name === 'AbortError')) artError = err;
		} finally {
			artBusy = false;
			artAbort = null;
			artProgress = null;
		}
	}

	async function save(e: SubmitEvent) {
		e.preventDefault();
		if (busy || readOnly || !name.trim()) return;
		busy = true;
		error = null;

		const cleanParams: Record<string, unknown> = {};
		for (const [k, v] of Object.entries(params)) {
			if (v !== undefined && v !== '') cleanParams[k] = v;
		}
		const cleanHelp: Record<string, string> = {};
		for (const [k, v] of Object.entries(helpOverrides)) {
			if (v.trim()) cleanHelp[k] = v.trim();
		}
		const cleanSecrets: Record<string, string> = {};
		for (const [k, v] of Object.entries(secrets)) {
			if (v.length > 0) cleanSecrets[k] = v;
		}
		const toClear = Object.entries(clearSecrets)
			.filter(([, on]) => on)
			.map(([k]) => k);

		try {
			if (profile) {
				const saved = await packsApi.updateProfile(profile.id, {
					name: name.trim(),
					params: cleanParams,
					...(Object.keys(cleanSecrets).length > 0 ? { secrets: cleanSecrets } : {}),
					...(toClear.length > 0 ? { clear_secrets: toClear } : {}),
					help_overrides: cleanHelp,
					os_overrides: osOverrides,
					...sharingPayload()
				});
				toasts.success(`Updated profile “${saved.name}”`);
				void refresh(keys.packProfile(saved.id));
				void refresh(keys.packProfiles());
				void refresh(keys.packProfiles(pack.id));
				void refresh(keys.packs);
				secrets = {};
				clearSecrets = {};
				visibility = saved.visibility;
				allowedRoles = [...saved.allowed_roles];
				allowedGroupIds = [...saved.allowed_group_ids];
				sharedUserIds = [...saved.shared_user_ids];
				baselineJson = snapshotState();
			} else {
				const saved = await packsApi.createProfile({
					pack_id: pack.id,
					name: name.trim(),
					params: cleanParams,
					secrets: cleanSecrets,
					help_overrides: cleanHelp,
					os_overrides: osOverrides,
					scope,
					...sharingPayload()
				});
				toasts.success(`Created profile “${saved.name}”`);
				void refresh(keys.packProfiles());
				void refresh(keys.packProfiles(pack.id));
				void refresh(keys.packs);
				bypassGuard = true;
				await goto(`/software/packs/${pack.id}/profiles/${saved.id}`);
			}
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	async function confirmDelete() {
		if (!profile || deleteBusy) return;
		deleteBusy = true;
		const ok = await attempt(async () => {
			await packsApi.deleteProfile(profile.id);
			return true;
		}, `Couldn’t delete profile “${profile.name}”`);
		deleteBusy = false;
		if (ok) {
			deleting = false;
			toasts.success(`Deleted profile “${profile.name}”`);
			void refresh(keys.packProfiles());
			void refresh(keys.packProfiles(pack.id));
			void refresh(keys.packs);
			bypassGuard = true;
			await goto(`/software/packs/${pack.id}`);
		}
	}
</script>

{#snippet paramField(def: ParamDef, depDisabled: boolean)}
	{@const isSecret = def.kind === 'secret'}
	{@const isSet = !!profile?.secret_keys_set.includes(def.key)}
	{@const isRevealed = revealed[def.key] !== undefined}
	{@const disabled = readOnly || depDisabled}
	<div class="stack g-8">
		<div class="between">
			<div class="row g-8">
				<label class="label" for="param-{def.key}">
					{def.label}{#if def.required}<span class="xs err-text"> *</span>{/if}
				</label>
				{#if def.os_only && def.os_only.length > 0}
					<span class="chip">
						{def.os_only.map((o) => PACK_OSES.find((x) => x.os === o)?.label ?? o).join(', ')} only
					</span>
				{/if}
				{#if def.requires_param}
					<span class="xs muted">Requires {def.requires_param} above</span>
				{:else if def.scrub && !isSecret}
					<span class="xs muted">Scrubbed</span>
				{/if}
			</div>

			{#if isSecret && isSet}
				<div class="row g-6">
					<StatusBadge look={{ tone: 'run', shape: 'circle', label: 'Sealed' }} dense />
					{#if profile && canRevealSecrets}
						<button
							type="button"
							class="btn btn-sec btn-sm"
							disabled={revealingKey === def.key}
							onclick={() => void toggleRevealSecret(def.key)}
						>
							<Icon name="eye" size={14} />{revealingKey === def.key
								? 'Revealing…'
								: isRevealed
									? 'Hide'
									: 'Reveal'}
						</button>
					{/if}
				</div>
			{/if}
		</div>

		{#if isSecret}
			<input
				id="param-{def.key}"
				class="input sm mono"
				type="password"
				autocomplete="off"
				{disabled}
				value={secrets[def.key] ?? ''}
				oninput={(e) => (secrets = { ...secrets, [def.key]: e.currentTarget.value })}
				placeholder={isSet ? 'Leave blank to keep stored secret' : 'Enter secret value'}
			/>
			{#if isRevealed}
				<div class="reveal-strip between tray-in">
					<code class="mono xs wrap-any">{revealed[def.key]}</code>
					<CopyButton text={revealed[def.key] ?? ''} toastLabel={def.label} />
				</div>
			{/if}
			{#if isSet && !readOnly}
				<label class="check">
					<input
						type="checkbox"
						checked={!!clearSecrets[def.key]}
						onchange={(e) =>
							(clearSecrets = { ...clearSecrets, [def.key]: e.currentTarget.checked })}
					/>
					<span class="xs muted">Clear stored secret on save</span>
				</label>
			{/if}
		{:else if def.kind === 'bool'}
			<label class="check">
				<input
					id="param-{def.key}"
					type="checkbox"
					{disabled}
					checked={Boolean(params[def.key] ?? def.default)}
					onchange={(e) => setParamValue(def, e.currentTarget.checked)}
				/>
				<span class="sm">Enabled</span>
			</label>
		{:else if def.kind === 'enum' && def.values}
			<select
				id="param-{def.key}"
				class="input sm"
				{disabled}
				value={asText(params[def.key] ?? def.default)}
				onchange={(e) => setParamValue(def, e.currentTarget.value)}
			>
				<option value="">Select…</option>
				{#each def.values as v (v)}
					<option value={v}>{v}</option>
				{/each}
			</select>
		{:else if def.kind === 'int'}
			<input
				id="param-{def.key}"
				class="input sm num"
				type="number"
				step="1"
				{disabled}
				value={params[def.key] !== undefined ? String(params[def.key]) : ''}
				oninput={(e) => {
					const raw = e.currentTarget.value;
					setParamValue(def, raw === '' ? undefined : Number(raw));
				}}
			/>
		{:else}
			<input
				id="param-{def.key}"
				class="input sm mono"
				type="text"
				{disabled}
				value={asText(params[def.key])}
				placeholder={disabled && def.requires_param
					? `Set ${def.requires_param} above to enable`
					: ''}
				oninput={(e) => setParamValue(def, e.currentTarget.value)}
			/>
		{/if}

		{#if def.help_md}
			<Markdown text={def.help_md} class="xs muted" />
		{/if}

		<details class="xs muted">
			<summary style="cursor:pointer">Org help Markdown override</summary>
			<textarea
				class="input mono"
				style="margin-top:6px"
				rows="2"
				disabled={readOnly}
				value={helpOverrides[def.key] ?? ''}
				oninput={(e) => (helpOverrides = { ...helpOverrides, [def.key]: e.currentTarget.value })}
				placeholder="Optional org-specific instructions for admins and operators"></textarea>
		</details>
	</div>
{/snippet}

<form id="profile-workspace-form" class="stack g-20" onsubmit={save}>
	<div class="stack g-6">
		<nav class="crumb" aria-label="Breadcrumb">
			<a href="/software">Software</a>
			<span aria-hidden="true">/</span>
			<a href="/software/packs/{pack.id}">{pack.name}</a>
			<span aria-hidden="true">/</span>
			<span aria-current="page">{isNew ? 'New profile' : profile?.name}</span>
		</nav>
		<div class="ph">
			<div class="row g-10 min-0">
				<h1>{isNew ? 'New profile' : profile?.name}</h1>
				{#if profile}
					<span class="chip">{resourceScopeLabel(profile.scope, profileOwnerName)}</span>
					<span class="chip">{resourceVisibilityLabel(profile.visibility)}</span>
				{/if}
				{#if !isNew && readOnly}
					<span class="chip">Read-only</span>
				{/if}
				{#if profile && profile.secret_keys_set.length > 0}
					<StatusBadge
						look={{
							tone: 'run',
							shape: 'circle',
							label: `${profile.secret_keys_set.length} ${profile.secret_keys_set.length === 1 ? 'secret' : 'secrets'} sealed`
						}}
					/>
				{/if}
				{#if profile}
					<span class="xs muted">
						{profile.machine_count}
						{profile.machine_count === 1 ? 'machine' : 'machines'}
					</span>
				{/if}
			</div>
			{#if !readOnly}
				<div class="row g-8">
					{#if !isNew}
						<button
							type="button"
							class="btn btn-red btn-sm"
							disabled={busy}
							onclick={() => (deleting = true)}
						>
							Delete
						</button>
					{/if}
					<button
						type="submit"
						class="btn btn-pri btn-sm"
						disabled={busy || !name.trim() || (!isNew && !isDirty)}
					>
						{busy ? 'Saving…' : isNew ? 'Create profile' : 'Save profile'}
					</button>
				</div>
			{/if}
		</div>
	</div>

	{#if !isNew && readOnly}
		<div class="note info">
			<Icon name="info" />
			<span class="sm">
				Read-only profile. You can use it when installing {pack.name}, or create your own personal
				profile on the pack page.
			</span>
		</div>
	{/if}

	{#if error}
		<ErrorNote {error} context="Couldn’t save profile" />
	{/if}

	<section class="card pad stack g-16" aria-labelledby="pf-params-h">
		<div class="field" style="max-width:420px">
			<label class="label" for="pr-name">Profile name</label>
			<input
				id="pr-name"
				class="input"
				required
				maxlength="64"
				disabled={readOnly}
				bind:value={name}
				placeholder="Production US"
			/>
		</div>

		{#if paramGroups.length > 0}
			<h2 id="pf-params-h" class="sec-title">Parameters &amp; secrets</h2>
			<div class="stack g-12">
				{#each paramGroups as grp (grp.parent.key)}
					<div class="subcard stack g-12">
						{@render paramField(grp.parent, false)}
						{#each grp.children as child (child.key)}
							<div class="dep-indent">
								{@render paramField(child, !isParamValueSet(grp.parent.key))}
							</div>
						{/each}
					</div>
				{/each}
			</div>
		{/if}
	</section>

	<section class="card pad stack g-14" aria-labelledby="pf-os-h">
		<div class="between">
			<div>
				<h2 id="pf-os-h" class="sec-title">Platform overrides &amp; custom installers</h2>
				<p class="xs muted">
					Override mode, download URL, guided checklist steps, or upload a pinned installer.
				</p>
			</div>
			<Segmented bind:value={osTab} options={osOptions} label="Profile platform overrides" />
		</div>

		<div class="two-col">
			<div class="field">
				<label class="label" for="ov-mode">Mode override</label>
				<select
					id="ov-mode"
					class="input sm"
					disabled={readOnly}
					value={osOverrides[osTab]?.mode ?? ''}
					onchange={(e) =>
						setOsOverride(osTab, {
							mode: (e.currentTarget.value || undefined) as PackMode | undefined
						})}
				>
					<option value="">
						Inherit ({packModeLabel(pack.manifest.os[osTab]?.mode ?? 'off')})
					</option>
					<option value="automatic">Automatic</option>
					<option value="guided">Guided checklist</option>
					<option value="off">Off</option>
				</select>
			</div>
			<div class="field">
				<label class="label" for="ov-src">Installer source</label>
				<select
					id="ov-src"
					class="input sm"
					disabled={readOnly}
					value={osOverrides[osTab]?.artifact_source ?? ''}
					onchange={(e) =>
						setOsOverride(osTab, {
							artifact_source: (e.currentTarget.value || undefined) as ArtifactSource | undefined
						})}
				>
					<option value="">Inherit from pack</option>
					<option value="download">Download URL</option>
					<option value="upload">Uploaded file</option>
					<option value="none">None</option>
				</select>
			</div>
		</div>

		<div class="field">
			<label class="label" for="ov-url">Download URL override</label>
			<input
				id="ov-url"
				class="input sm mono"
				type="url"
				disabled={readOnly}
				value={osOverrides[osTab]?.download_url ?? ''}
				oninput={(e) => setOsOverride(osTab, { download_url: e.currentTarget.value })}
				placeholder="https://downloads.example.com/custom-installer.msi"
			/>
		</div>

		<details class="xs muted">
			<summary style="cursor:pointer">Guided checklist steps override</summary>
			<textarea
				class="input mono"
				style="margin-top:8px"
				rows="4"
				disabled={readOnly}
				value={(osOverrides[osTab]?.guided_steps ?? []).join('\n---\n')}
				oninput={(e) => {
					const steps = e.currentTarget.value
						.split(/\n---\n/)
						.map((s) => s.trim())
						.filter(Boolean);
					setOsOverride(osTab, { guided_steps: steps });
				}}
				placeholder="Separate custom Markdown steps with a line containing ---"></textarea>
		</details>

		<div class="subcard stack g-10">
			{#if profile}
				<div class="between">
					<span class="xs muted">
						{#if curArtifact}
							Stored: <code class="mono">{curArtifact.file_name}</code> ({fileSize(
								curArtifact.size_bytes
							)})
						{:else}
							No profile-specific installer stored (inheriting pack cache).
						{/if}
					</span>
					{#if !readOnly}
						<div class="row g-8">
							<button
								type="button"
								class="btn btn-sec btn-sm"
								disabled={artBusy}
								onclick={() => void downloadOverrideArtifact()}
							>
								<Icon name="download" size={14} />{artBusy ? 'Downloading…' : 'Download from URL'}
							</button>
							<label class="btn btn-sec btn-sm file-pick">
								<Icon name="upload" size={14} />Upload file
								<input
									type="file"
									class="sr-only"
									disabled={artBusy}
									onchange={uploadOverrideArtifact}
								/>
							</label>
							{#if artAbort}
								<button type="button" class="btn btn-gh btn-sm" onclick={() => artAbort?.abort()}>
									Cancel
								</button>
							{/if}
						</div>
					{/if}
				</div>
				{#if artProgress}
					<div class="stack g-4">
						<Progress
							size="hair"
							value={artProgress.total > 0 ? artProgress.loaded / artProgress.total : null}
							label="Uploading profile installer"
						/>
						<span class="xs muted">
							Part {artProgress.part} of {artProgress.totalParts} ({fileSize(artProgress.loaded)} / {fileSize(
								artProgress.total
							)})
						</span>
					</div>
				{/if}
				{#if artError}
					<ErrorNote error={artError} context="Installer transfer failed" />
				{/if}
			{:else}
				<span class="xs muted">
					Create this profile first to upload or cache profile-specific installers — you’ll land
					directly on its saved page.
				</span>
			{/if}
		</div>
	</section>

	<section class="card pad stack g-14" aria-labelledby="pf-share-h">
		<h2 id="pf-share-h" class="sec-title">Access &amp; sharing</h2>
		<ResourceSharingEditor
			bind:scope
			canChooseScope={isNew}
			ownerName={profileOwnerName}
			bind:visibility
			bind:allowedRoles
			bind:allowedGroupIds
			bind:sharedUserIds
			disabled={readOnly}
			resourceLabel="profile"
		/>
	</section>
</form>

<Dialog
	bind:open={deleting}
	alert
	title={profile ? `Delete profile “${profile.name}”?` : 'Delete profile?'}
	description="Deletes this profile and its sealed secrets. Existing machines keep their installed software."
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
			{deleteBusy ? 'Deleting…' : 'Delete profile'}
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
	description="You have unsaved edits to this profile. Leaving this page will discard them."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (pendingNavUrl = null)}>
			Stay on page
		</button>
		<button type="button" class="btn btn-des" onclick={confirmLeave}>Discard &amp; leave</button>
	{/snippet}
</Dialog>

<style>
	.two-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 12px;
	}
	.subcard {
		padding: 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.dep-indent {
		margin-left: 12px;
		padding-left: 14px;
		border-left: 2px solid var(--border);
	}
	.reveal-strip {
		padding: 8px 10px;
		border: 1px solid var(--border);
		border-radius: var(--radius-sm);
		background: var(--card);
	}
	.file-pick {
		cursor: pointer;
	}
</style>
