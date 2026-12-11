<script lang="ts">
	// Visual editor for a Pack Profile: bound non-secret params, masked secret inputs with
	// admin audited Reveal/Copy, per-param org help Markdown overrides, and per-OS artifact
	// download/resumable 64 MiB upload.
	import { packsApi, uploadPackOrProfileArtifact } from '#lib/api/packs.js';
	import type { ArtifactSource } from '#lib/api/types/ArtifactSource.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { PackMode } from '#lib/api/types/PackMode.js';
	import type { PackOsOverrides } from '#lib/api/types/PackOsOverrides.js';
	import type { PackProfile } from '#lib/api/types/PackProfile.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
	import type { UploadProgress } from '#lib/api/uploads.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { packQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import { PACK_OSES } from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';

	let {
		open = $bindable(false),
		packs,
		profile = null
	}: {
		open?: boolean;
		packs: SoftwarePackSummary[];
		profile?: PackProfile | null;
	} = $props();

	let packId = $state('');
	let name = $state('');
	let params = $state<Record<string, unknown>>({});
	let secrets = $state<Record<string, string>>({});
	let clearSecrets = $state<Record<string, boolean>>({});
	let revealed = $state<Record<string, string>>({});
	let revealingKey = $state<string | null>(null);
	let helpOverrides = $state<Record<string, string>>({});
	let osOverrides = $state<PackOsOverrides>({});
	let osTab = $state<OsFamily>('windows');

	let busy = $state(false);
	let error = $state<unknown>(null);

	let artBusy = $state(false);
	let artProgress = $state<UploadProgress | null>(null);
	let artError = $state<unknown>(null);
	let artAbort = $state<AbortController | null>(null);

	const fullPack = packQuery(
		() => packId,
		() => open && !!packId
	);
	const packDetail = $derived<SoftwarePack | undefined>(fullPack.data);
	const paramDefs = $derived(packDetail?.manifest.params ?? []);
	const isNew = $derived(!profile);

	function asText(v: unknown): string {
		return typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean'
			? String(v)
			: '';
	}

	$effect(() => {
		if (open) {
			packId = profile?.pack_id ?? packs[0]?.id ?? '';
			name = profile?.name ?? '';
			params = profile ? { ...profile.params } : {};
			secrets = {};
			clearSecrets = {};
			revealed = {};
			helpOverrides = profile ? { ...profile.help_overrides } : {};
			osOverrides = profile
				? (JSON.parse(JSON.stringify(profile.os_overrides)) as PackOsOverrides)
				: {};
			osTab = 'windows';
			error = null;
			artError = null;
			artProgress = null;
		}
	});

	async function revealSecret(key: string) {
		if (!profile) return;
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

	async function copyRevealed(key: string) {
		const val = revealed[key];
		if (!val) return;
		try {
			await navigator.clipboard.writeText(val);
			toasts.success(`${key} copied`);
		} catch {
			toasts.error(
				'Couldn’t copy value',
				'The browser blocked clipboard access.',
				'Select and copy manually.'
			);
		}
	}

	function setOsOverride(
		os: OsFamily,
		patch: { mode?: PackMode; artifact_source?: ArtifactSource; download_url?: string }
	) {
		const cur = { ...(osOverrides[os] ?? {}), ...patch };
		if (!cur.download_url) delete cur.download_url;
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
			void refresh(keys.packProfiles());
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
				packId: profile.pack_id,
				profileId: profile.id,
				os: osTab,
				file,
				onProgress: (p) => (artProgress = p),
				signal: ac.signal
			});
			toasts.success(`Uploaded ${info.file_name} (${fileSize(info.size_bytes)})`);
			void refresh(keys.packProfiles());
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
		if (busy || !name.trim() || !packId) return;
		busy = true;
		error = null;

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
				await packsApi.updateProfile(profile.id, {
					name: name.trim(),
					params,
					...(Object.keys(cleanSecrets).length > 0 ? { secrets: cleanSecrets } : {}),
					...(toClear.length > 0 ? { clear_secrets: toClear } : {}),
					help_overrides: cleanHelp,
					os_overrides: osOverrides
				});
				toasts.success(`Updated profile “${name.trim()}”`);
			} else {
				await packsApi.createProfile({
					pack_id: packId,
					name: name.trim(),
					params,
					secrets: cleanSecrets,
					help_overrides: cleanHelp,
					os_overrides: osOverrides
				});
				toasts.success(`Created profile “${name.trim()}”`);
			}
			void refresh(keys.packProfiles());
			void refresh(keys.packs);
			open = false;
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	const curArtifact = $derived(profile?.artifacts.find((a) => a.os === osTab));
</script>

<Dialog
	bind:open
	wide
	title={isNew ? 'New pack profile' : `Edit profile “${profile?.name}”`}
	description="Bind environment parameters, sealed secrets, help overrides, and OS artifact overrides."
>
	<form id="profile-editor-form" class="stack g-14 editor-body" onsubmit={save}>
		<div class="two-col">
			<div class="field">
				<label class="label" for="pr-pack">Software pack</label>
				<select id="pr-pack" class="input" disabled={!isNew} bind:value={packId}>
					{#each packs as p (p.id)}
						<option value={p.id}>{p.name} ({p.slug})</option>
					{/each}
				</select>
			</div>
			<div class="field">
				<label class="label" for="pr-name">Profile name</label>
				<input
					id="pr-name"
					class="input"
					required
					maxlength="64"
					bind:value={name}
					placeholder="Staging EU"
				/>
			</div>
		</div>

		{#if paramDefs.length > 0}
			<div class="stack g-12">
				<span class="label">Parameters</span>
				{#each paramDefs as def (def.key)}
					{@const isSecret = def.kind === 'secret'}
					{@const isSet = !!profile?.secret_keys_set.includes(def.key)}
					<div class="subcard stack g-8">
						<div class="between">
							<label class="label" for="param-{def.key}">
								{def.label}
								{#if def.required}<span class="xs err-text">*</span>{/if}
								<span class="xs muted mono">({def.key})</span>
							</label>
							{#if isSecret && isSet}
								<div class="row g-6">
									<span class="chip ok">Stored sealed</span>
									{#if profile}
										<button
											type="button"
											class="btn btn-gh btn-sm"
											disabled={revealingKey === def.key}
											onclick={() => void revealSecret(def.key)}
										>
											<Icon name="eye" size={14} />{revealingKey === def.key
												? 'Revealing…'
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
								value={secrets[def.key] ?? ''}
								oninput={(e) => (secrets = { ...secrets, [def.key]: e.currentTarget.value })}
								placeholder={isSet ? 'Leave blank to keep stored secret' : 'Enter secret value'}
							/>
							{#if revealed[def.key]}
								<div class="cmdbox">
									<div class="cmdbox-head">
										<span class="xs muted">Audited reveal</span>
										<div class="row g-6">
											<button
												type="button"
												class="btn btn-sm cmdbox-copy"
												onclick={() => void copyRevealed(def.key)}
											>
												<Icon name="clipboard" size={14} />Copy
											</button>
											<button
												type="button"
												class="btn btn-gh btn-sm"
												onclick={() => {
													const next = { ...revealed };
													delete next[def.key];
													revealed = next;
												}}
											>
												Hide
											</button>
										</div>
									</div>
									<pre class="cmd">{revealed[def.key]}</pre>
								</div>
							{/if}
							{#if isSet}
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
									checked={Boolean(params[def.key] ?? def.default)}
									onchange={(e) => (params = { ...params, [def.key]: e.currentTarget.checked })}
								/>
								<span class="sm">Enabled</span>
							</label>
						{:else if def.kind === 'enum' && def.values}
							<select
								id="param-{def.key}"
								class="input sm"
								value={asText(params[def.key] ?? def.default)}
								onchange={(e) => (params = { ...params, [def.key]: e.currentTarget.value })}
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
								value={params[def.key] !== undefined ? String(params[def.key]) : ''}
								oninput={(e) => {
									const raw = e.currentTarget.value;
									params = { ...params, [def.key]: raw === '' ? undefined : Number(raw) };
								}}
							/>
						{:else}
							<input
								id="param-{def.key}"
								class="input sm mono"
								type="text"
								value={asText(params[def.key])}
								oninput={(e) => (params = { ...params, [def.key]: e.currentTarget.value })}
							/>
						{/if}

						<details class="xs muted">
							<summary style="cursor:pointer">Org help Markdown override</summary>
							<textarea
								class="input mono"
								style="margin-top:6px"
								rows="2"
								value={helpOverrides[def.key] ?? ''}
								oninput={(e) =>
									(helpOverrides = { ...helpOverrides, [def.key]: e.currentTarget.value })}
								placeholder="Optional Markdown instructions for admins and operators"></textarea>
						</details>
					</div>
				{/each}
			</div>
		{/if}

		<div class="stack g-10">
			<span class="label">Per-OS overrides and installer artifacts</span>
			<div class="seg" role="group" aria-label="OS overrides">
				{#each PACK_OSES as item (item.os)}
					<button type="button" aria-pressed={osTab === item.os} onclick={() => (osTab = item.os)}>
						{item.label}
					</button>
				{/each}
			</div>
			<div class="subcard stack g-10">
				<div class="two-col">
					<div class="field">
						<label class="label" for="ov-mode">Mode override</label>
						<select
							id="ov-mode"
							class="input sm"
							value={osOverrides[osTab]?.mode ?? ''}
							onchange={(e) =>
								setOsOverride(osTab, {
									mode: (e.currentTarget.value || undefined) as PackMode | undefined
								})}
						>
							<option value="">Inherit from pack</option>
							<option value="automatic">Automatic</option>
							<option value="guided">Guided checklist</option>
							<option value="off">Off</option>
						</select>
					</div>
					<div class="field">
						<label class="label" for="ov-src">Artifact source</label>
						<select
							id="ov-src"
							class="input sm"
							value={osOverrides[osTab]?.artifact_source ?? ''}
							onchange={(e) =>
								setOsOverride(osTab, {
									artifact_source: (e.currentTarget.value || undefined) as
										ArtifactSource | undefined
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
						value={osOverrides[osTab]?.download_url ?? ''}
						oninput={(e) => setOsOverride(osTab, { download_url: e.currentTarget.value })}
						placeholder="https://downloads.example.com/custom-installer.msi"
					/>
				</div>

				{#if profile}
					<div class="row g-8">
						<button
							type="button"
							class="btn btn-sec btn-sm"
							disabled={artBusy}
							onclick={() => void downloadOverrideArtifact()}
						>
							<Icon name="download" size={14} />{artBusy ? 'Downloading…' : 'Download from URL'}
						</button>
						<label class="btn btn-sec btn-sm" style="cursor:pointer">
							<Icon name="upload" size={14} />Upload artifact
							<input
								type="file"
								style="display:none"
								disabled={artBusy}
								onchange={uploadOverrideArtifact}
							/>
						</label>
						{#if artAbort}
							<button type="button" class="btn btn-gh btn-sm" onclick={() => artAbort?.abort()}>
								Cancel
							</button>
						{/if}
						{#if curArtifact}
							<span class="xs muted">
								Stored: <code class="mono">{curArtifact.file_name}</code> ({fileSize(
									curArtifact.size_bytes
								)})
							</span>
						{/if}
					</div>
					{#if artProgress}
						<div class="stack g-4">
							<Progress
								size="hair"
								value={artProgress.total > 0 ? artProgress.loaded / artProgress.total : null}
								label="Uploading profile artifact"
							/>
							<span class="xs muted">
								Part {artProgress.part} of {artProgress.totalParts} ({fileSize(artProgress.loaded)} /
								{fileSize(artProgress.total)})
							</span>
						</div>
					{/if}
					{#if artError}
						<ErrorNote error={artError} context="Artifact transfer failed" />
					{/if}
				{:else}
					<span class="xs muted">
						Save the profile first to upload or cache profile-specific artifacts.
					</span>
				{/if}
			</div>
		</div>

		{#if error}
			<ErrorNote {error} context="Couldn’t save profile" />
		{/if}
	</form>

	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			Cancel
		</button>
		<button
			type="submit"
			form="profile-editor-form"
			class="btn btn-pri"
			disabled={busy || !name.trim() || !packId}
		>
			{busy ? 'Saving…' : isNew ? 'Create profile' : 'Save profile'}
		</button>
	{/snippet}
</Dialog>

<style>
	.editor-body {
		max-height: 60vh;
		overflow-y: auto;
		padding: 4px 6px 4px 4px;
		margin: -4px -6px -4px -4px;
	}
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
