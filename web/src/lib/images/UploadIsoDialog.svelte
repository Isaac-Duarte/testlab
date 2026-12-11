<script lang="ts">
	// Browser resumable 64 MiB multipart/chunked ISO upload dialog (`/api/images/uploads/*`).
	// Automatically uses direct Cloudflare R2 presigned multipart (`ETag`) or LocalFS chunked PATCH.
	import { uploadArtifact, type UploadProgress } from '#lib/api/uploads.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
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
	let busy = $state(false);
	let progress = $state<UploadProgress | null>(null);
	let error = $state<unknown>(null);
	let abort = $state<AbortController | null>(null);

	$effect(() => {
		if (open) {
			file = null;
			busy = false;
			progress = null;
			error = null;
			abort = null;
		}
	});

	function onFileChange(e: Event & { currentTarget: HTMLInputElement }) {
		file = e.currentTarget.files?.[0] ?? null;
		error = null;
	}

	async function startUpload(e: SubmitEvent) {
		e.preventDefault();
		if (!file || busy) return;
		busy = true;
		error = null;
		progress = null;
		const ac = new AbortController();
		abort = ac;
		try {
			await uploadArtifact({
				endpoint: '/images/uploads',
				file,
				start: {
					purpose: 'iso',
					catalog_id: catalogId,
					file_name: file.name
				},
				onProgress: (p) => (progress = p),
				signal: ac.signal
			});
			toasts.success(`Uploaded ${file.name}`);
			void refresh(keys.images);
			void refresh(keys.catalog);
			open = false;
		} catch (err) {
			if (!(err instanceof DOMException && err.name === 'AbortError')) {
				error = err;
			}
		} finally {
			busy = false;
			abort = null;
		}
	}

	function cancel() {
		abort?.abort();
		if (!busy) open = false;
	}
</script>

<Dialog
	bind:open
	title="Upload {name}"
	description="Streams in resumable 64 MiB parts with SHA-256 verification."
>
	<form id="upload-iso-form" class="stack g-14" onsubmit={startUpload}>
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
				disabled={busy}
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

		{#if progress}
			<div class="stack g-6">
				<div class="between-sm xs muted">
					<span>
						{#if progress.phase === 'starting'}
							Starting upload session…
						{:else if progress.phase === 'completing'}
							Verifying checksum and finalizing…
						{:else}
							Uploading part {progress.part} of {progress.totalParts}
						{/if}
					</span>
					<span class="num">
						{fileSize(progress.loaded)} / {fileSize(progress.total)}
					</span>
				</div>
				<Progress
					value={progress.total > 0 && progress.phase === 'uploading'
						? progress.loaded / progress.total
						: null}
					label="Uploading {name}"
				/>
			</div>
		{/if}

		{#if error}
			<ErrorNote {error} context="Couldn’t upload ISO" />
		{/if}
	</form>

	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={cancel}>
			{busy ? 'Cancel upload' : 'Cancel'}
		</button>
		<button type="submit" form="upload-iso-form" class="btn btn-pri" disabled={busy || !file}>
			<Icon name="upload" size={14} />{busy ? 'Uploading…' : 'Upload ISO'}
		</button>
	{/snippet}
</Dialog>
