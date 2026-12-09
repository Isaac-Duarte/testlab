<script lang="ts">
	// Installer source picker, download-now trigger, and binary upload control for one OS
	// inside an agent profile's Automatic install method.
	import type { InstallerFile } from '#lib/api/types/InstallerFile.js';
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import { downloadAgentInstaller, uploadAgentInstaller } from '#lib/data/agent-actions.js';
	import {
		DEFAULT_DOWNLOAD_URLS,
		SOURCE_LABELS,
		fileSize,
		shortSha,
		type MethodDraft
	} from '#lib/domain/agent.js';
	import { dateTime } from '#lib/domain/format.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	const ACCEPT: Record<OsFamily, string> = {
		windows: '.msi,.exe',
		linux: '.sh,.deb,.rpm',
		mac_os: '.pkg'
	};

	let {
		profileId,
		osKey,
		osName,
		osFormat,
		methodDraft = $bindable(),
		installer,
		isNew,
		dirty,
		downloadUrlError,
		nameOf
	}: {
		profileId: string | undefined;
		osKey: OsFamily;
		osName: string;
		osFormat: string;
		methodDraft: MethodDraft;
		installer: InstallerFile | null;
		isNew: boolean;
		dirty: boolean;
		downloadUrlError: string;
		nameOf: (userId: string | null | undefined, fallback?: string) => string;
	} = $props();

	let uploadProgress = $state<number | undefined>(undefined);
	let downloading = $state(false);

	async function handleUpload(input: HTMLInputElement) {
		const file = input.files?.[0];
		input.value = '';
		if (!file || !profileId) return;
		uploadProgress = 0;
		try {
			await uploadAgentInstaller(profileId, osKey, file, (f) => (uploadProgress = f));
		} finally {
			uploadProgress = undefined;
		}
	}

	async function handleDownload() {
		if (!profileId) return;
		downloading = true;
		try {
			await downloadAgentInstaller(profileId, osKey, osName);
		} finally {
			downloading = false;
		}
	}
</script>

<div class="stack g-6">
	<span class="label">Installer <span class="opt">({osFormat})</span></span>
	{#if DEFAULT_DOWNLOAD_URLS[osKey] || methodDraft.source === 'download'}
		<div class="seg wrap" role="group" aria-label="Where the {osName} installer comes from">
			<button
				type="button"
				aria-pressed={methodDraft.source === 'download'}
				onclick={() => (
					(methodDraft.source = 'download'),
					methodDraft.download_url || (methodDraft.download_url = DEFAULT_DOWNLOAD_URLS[osKey])
				)}
			>
				{SOURCE_LABELS.download}
			</button>
			<button
				type="button"
				aria-pressed={methodDraft.source === 'upload'}
				onclick={() => (methodDraft.source = 'upload')}
			>
				{SOURCE_LABELS.upload}
			</button>
		</div>
	{/if}
	{#if methodDraft.source === 'download'}
		<div class="field">
			<label class="label" for="dl-{osKey}">Download address</label>
			<input
				id="dl-{osKey}"
				class="input mono"
				bind:value={methodDraft.download_url}
				spellcheck="false"
				aria-invalid={!!downloadUrlError || undefined}
				aria-describedby="dl-{osKey}-help"
			/>
			{#if downloadUrlError}
				<span id="dl-{osKey}-help" class="help err" role="alert">{downloadUrlError}</span>
			{:else}
				<span id="dl-{osKey}-help" class="help">
					Latest version, checked to be {osFormat === '.msi' ? 'an MSI' : 'the right file type'} and cached
					for a day.
				</span>
			{/if}
		</div>
	{/if}
	{#if isNew}
		<p class="sm muted">
			{methodDraft.source === 'download'
				? 'Downloaded on first install.'
				: 'Create the profile, then upload the installer.'}
		</p>
	{:else if methodDraft.source === 'download'}
		<div class="row between">
			{#if installer}
				<div class="stack file-meta min-0">
					<span class="mono sm semi wrap-any">{installer.file_name}</span>
					<span class="xs muted">
						{fileSize(installer.size_bytes)}, SHA-256
						<span class="mono" title={installer.sha256}>{shortSha(installer.sha256)}…</span>,
						{installer.source_url ? 'downloaded' : 'uploaded'}
						{dateTime(installer.uploaded_at)}
					</span>
				</div>
			{:else}
				<span class="xs muted">Not downloaded yet; fetched on first install.</span>
			{/if}
			{#if dirty}
				<Tip text="Save the profile first">
					<button type="button" class="btn btn-sm btn-sec" disabled>
						<Icon name="download" size={15} />Download now
					</button>
				</Tip>
			{:else}
				<button
					type="button"
					class="btn btn-sm btn-sec"
					disabled={downloading}
					onclick={() => void handleDownload()}
				>
					<Icon name="download" size={15} />{downloading ? 'Downloading…' : 'Download now'}
				</button>
			{/if}
		</div>
	{:else}
		<div class="row between">
			{#if installer}
				<div class="stack file-meta min-0">
					<span class="mono sm semi wrap-any">{installer.file_name}</span>
					<span class="xs muted">
						{fileSize(installer.size_bytes)}, SHA-256
						<span class="mono" title={installer.sha256}>{shortSha(installer.sha256)}…</span>,
						uploaded {dateTime(installer.uploaded_at)} by {nameOf(
							installer.uploaded_by,
							installer.uploaded_by
						)}
					</span>
				</div>
			{:else}
				<span class="badge s-pause">
					<StatusShape shape="triangle" />Installer needed
				</span>
			{/if}
			<label
				class="btn btn-sm {installer ? 'btn-gh' : 'btn-sec'}"
				class:disabled={uploadProgress !== undefined}
			>
				<Icon name="upload" size={15} />{installer ? 'Replace' : 'Upload installer'}
				<input
					type="file"
					class="sr-only"
					accept={ACCEPT[osKey] || undefined}
					disabled={uploadProgress !== undefined}
					onchange={(e) => void handleUpload(e.currentTarget)}
				/>
			</label>
		</div>
		{#if uploadProgress !== undefined}
			<div class="stack g-4" role="status">
				<span class="xs muted">Uploading… {Math.round(uploadProgress * 100)}%</span>
				<Progress value={uploadProgress} label="Uploading the {osName} installer" size="hair" />
			</div>
		{/if}
	{/if}
</div>

<style>
	.file-meta {
		gap: 2px;
	}
	label.disabled {
		opacity: 0.5;
		pointer-events: none;
	}
</style>
