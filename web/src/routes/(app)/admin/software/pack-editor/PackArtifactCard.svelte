<script lang="ts">
	// Installer artifact configuration, verification rules, and transfer controls for one OS.
	import { packsApi, uploadPackOrProfileArtifact } from '#lib/api/packs.js';
	import type { ArtifactSource } from '#lib/api/types/ArtifactSource.js';
	import type { MagicCheck } from '#lib/api/types/MagicCheck.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import type { OsPackSpec } from '#lib/api/types/OsPackSpec.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import type { UploadProgress } from '#lib/api/uploads.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import type { ArtifactPatch } from './pack-manifest.js';

	let {
		pack,
		osTab,
		spec,
		readOnly,
		onpatch
	}: {
		pack: SoftwarePack | null;
		osTab: OsFamily;
		spec: OsPackSpec;
		readOnly: boolean;
		onpatch: (patch: ArtifactPatch) => void;
	} = $props();

	let artBusy = $state(false);
	let artProgress = $state<UploadProgress | null>(null);
	let artError = $state<unknown>(null);
	let artAbort = $state.raw<AbortController | null>(null);

	const existingArtifact = $derived(pack?.artifacts.find((a) => a.os === osTab));
	const maxMib = $derived(
		Math.round((spec.artifact?.max_bytes ?? 512 * 1024 * 1024) / (1024 * 1024))
	);

	async function downloadArtifact() {
		if (!pack || artBusy) return;
		artBusy = true;
		artError = null;
		try {
			const url = spec.artifact?.default_url;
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
</script>

<div class="stack g-14">
	<div class="three-col">
		<div class="field">
			<label class="label" for="art-src">Source</label>
			<select
				id="art-src"
				class="input sm"
				disabled={readOnly}
				value={spec.artifact?.default_source ?? 'none'}
				onchange={(e) => onpatch({ default_source: e.currentTarget.value as ArtifactSource })}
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
				class="input sm mono"
				disabled={readOnly}
				value={spec.artifact?.magic_check ?? 'auto'}
				onchange={(e) => onpatch({ magic_check: e.currentTarget.value as MagicCheck })}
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
			<label class="label" for="art-ttl">Cache TTL (hours)</label>
			<input
				id="art-ttl"
				class="input sm mono num"
				type="number"
				min="0"
				max="8760"
				disabled={readOnly}
				value={spec.artifact?.cache_ttl_hours ?? 24}
				oninput={(e) => {
					const n = Number(e.currentTarget.value);
					if (Number.isFinite(n) && n >= 0) onpatch({ cache_ttl_hours: Math.trunc(n) });
				}}
			/>
		</div>
	</div>

	{#if spec.artifact?.default_source === 'download'}
		<div class="field">
			<label class="label" for="art-url">Default HTTPS URL</label>
			<input
				id="art-url"
				class="input sm mono"
				type="url"
				disabled={readOnly}
				value={spec.artifact?.default_url ?? ''}
				oninput={(e) => onpatch({ default_url: e.currentTarget.value })}
				placeholder="https://downloads.example.com/installer.msi"
			/>
		</div>
	{/if}

	<div class="three-col">
		<div class="field">
			<label class="label" for="art-fn">Fallback filename</label>
			<input
				id="art-fn"
				class="input sm mono"
				disabled={readOnly}
				value={spec.artifact?.fallback_filename ?? ''}
				oninput={(e) => onpatch({ fallback_filename: e.currentTarget.value })}
				placeholder="installer.msi"
			/>
		</div>
		<div class="field">
			<label class="label" for="art-max">Max size (MiB)</label>
			<input
				id="art-max"
				class="input sm mono num"
				type="number"
				min="1"
				max="2048"
				disabled={readOnly}
				value={maxMib}
				oninput={(e) => {
					const n = Number(e.currentTarget.value);
					if (Number.isFinite(n) && n >= 1) onpatch({ max_bytes: Math.trunc(n) * 1024 * 1024 });
				}}
			/>
		</div>
		<div class="field">
			<label class="label" for="art-sha">SHA-256 pin <span class="opt">(optional)</span></label>
			<input
				id="art-sha"
				class="input sm mono"
				disabled={readOnly}
				value={spec.artifact?.sha256_pin ?? ''}
				oninput={(e) => onpatch({ sha256_pin: e.currentTarget.value.trim().toLowerCase() })}
				placeholder="64 lowercase hex chars"
			/>
		</div>
	</div>

	<label class="check">
		<input
			type="checkbox"
			disabled={readOnly}
			checked={spec.artifact?.guest_cleanup ?? true}
			onchange={(e) => onpatch({ guest_cleanup: e.currentTarget.checked })}
		/>
		<span class="sm">Remove staged installer from guest after install finishes</span>
	</label>

	{#if spec.artifact?.default_source && spec.artifact.default_source !== 'none'}
		<div class="subcard stack g-10">
			<div class="between">
				<div class="stack g-2 min-0 grow">
					<span class="sm semi">Cached installer</span>
					{#if existingArtifact}
						<span class="xs muted mono wrap-any">
							{existingArtifact.file_name} · {fileSize(existingArtifact.size_bytes)}
						</span>
					{:else if !pack}
						<span class="xs muted">Save this pack first to download or upload an installer.</span>
					{:else}
						<span class="xs muted">Not cached yet — downloads on first install or on demand.</span>
					{/if}
				</div>
				{#if pack && !readOnly}
					<div class="row g-8">
						{#if spec.artifact.default_source === 'download'}
							<button
								type="button"
								class="btn btn-sec btn-sm"
								disabled={artBusy}
								onclick={() => void downloadArtifact()}
							>
								<Icon name="download" size={14} />{artBusy ? 'Downloading…' : 'Download now'}
							</button>
						{/if}
						<label class="btn btn-sec btn-sm file-btn">
							<Icon name="upload" size={14} />Upload file
							<input type="file" class="sr-only" disabled={artBusy} onchange={handleFileUpload} />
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
						label="Uploading installer"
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
		</div>
	{/if}
</div>

<style>
	.three-col {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(160px, 100%), 1fr));
		gap: 12px;
	}
	.subcard {
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.file-btn {
		cursor: pointer;
	}
</style>
