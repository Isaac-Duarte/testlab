<script lang="ts">
	// Browser resumable 64 MiB multipart/chunked ISO upload dialog (`/api/images/uploads/*`).
	// Delegates execution to the module-level `isoUploads` store so closing the modal or
	// navigating away lets the upload continue in the background.
	import {
		isoUploads,
		uploadPhaseLabel,
		uploadProgressRatio
	} from '#lib/data/iso-uploads.svelte.js';
	import { fileSize } from '#lib/domain/images.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Progress from '#lib/ui/Progress.svelte';

	let {
		open = $bindable(false),
		catalogId,
		name,
		sourcePage = null
	}: {
		open?: boolean;
		catalogId: string;
		name: string;
		sourcePage?: string | null;
	} = $props();

	let file = $state<File | null>(null);

	const upload = $derived(isoUploads.get(catalogId));
	const uploading = $derived(upload?.status === 'uploading');
	const progress = $derived(uploading ? (upload?.progress ?? null) : null);
	const error = $derived(upload?.status === 'error' ? upload.error : null);

	let prevOpen = false;
	let prevCatalogId = '';
	let watchedCatalogId: string | null = null;

	$effect(() => {
		const isOpen = open;
		const id = catalogId;
		const isUploading = uploading;
		const hasError = !!error;

		if (isOpen && (!prevOpen || prevCatalogId !== id)) {
			// Reset only the local file picker when opening; never reset an active upload.
			file = null;
			watchedCatalogId = isUploading ? id : null;
		} else if (!isOpen) {
			watchedCatalogId = null;
		} else if (isUploading) {
			watchedCatalogId = id;
		} else if (watchedCatalogId === id) {
			watchedCatalogId = null;
			if (!hasError) open = false;
		}

		prevOpen = isOpen;
		prevCatalogId = id;
	});

	function onFileChange(e: Event & { currentTarget: HTMLInputElement }) {
		file = e.currentTarget.files?.[0] ?? null;
		isoUploads.clearError(catalogId);
	}

	function startUpload(e: SubmitEvent) {
		e.preventDefault();
		if (!file || uploading) return;
		void isoUploads.start({ catalogId, name, file });
	}

	function cancelUpload() {
		watchedCatalogId = null;
		isoUploads.cancel(catalogId);
	}
</script>

<Dialog
	bind:open
	title="Upload {name}"
	description="Streams in resumable 64 MiB parts with SHA-256 verification."
>
	<form id="upload-iso-form" class="stack g-14" onsubmit={startUpload}>
		{#if uploading && upload}
			<div class="stack g-2">
				<span class="label">Uploading file</span>
				<span class="sm wrap-any">
					<code class="mono">{upload.fileName}</code> ({fileSize(upload.sizeBytes)})
				</span>
			</div>

			<div class="stack g-6">
				<div class="between-sm xs muted">
					<span>{uploadPhaseLabel(progress)}</span>
					<span class="num nowrap">
						{fileSize(progress?.loaded ?? 0)} / {fileSize(progress?.total ?? upload.sizeBytes)}
					</span>
				</div>
				<Progress value={uploadProgressRatio(progress)} label="Uploading {name}" />
			</div>

			<div class="note info">
				<Icon name="info" size={16} />
				<span>
					You can close this dialog and keep working in Testlab while the upload finishes. Keep this
					browser tab open until it completes.
				</span>
			</div>
		{:else}
			{#if sourcePage}
				<p class="sm muted">
					Download the official ISO from
					<a href={sourcePage} target="_blank" rel="noreferrer">the vendor download page</a>, then
					select it below.
				</p>
			{/if}

			<div class="field">
				<label class="label" for="iso-file">ISO image file</label>
				<input
					id="iso-file"
					class="input"
					type="file"
					accept=".iso,.img,application/octet-stream"
					onchange={onFileChange}
				/>
				{#if file}
					<span class="help">
						Selected <code class="mono">{file.name}</code> ({fileSize(file.size)}).
					</span>
				{:else}
					<span class="help">Select a local .iso file from your computer.</span>
				{/if}
			</div>

			{#if error}
				<ErrorNote {error} context="Couldn’t upload ISO" />
			{/if}
		{/if}
	</form>

	{#snippet actions()}
		{#if uploading}
			<button type="button" class="btn btn-red" onclick={cancelUpload}>Cancel upload</button>
			<button type="button" class="btn btn-pri" onclick={() => (open = false)}>
				Run in background
			</button>
		{:else}
			<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
			<button type="submit" form="upload-iso-form" class="btn btn-pri" disabled={!file}>
				<Icon name="upload" size={14} />Upload ISO
			</button>
		{/if}
	{/snippet}
</Dialog>
