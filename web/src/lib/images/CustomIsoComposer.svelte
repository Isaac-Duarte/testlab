<script lang="ts">
	// Inline custom ISO composer: upload an ISO from the browser (resumable 64 MiB parts)
	// or register a file already on the host (admins only).
	import type { OsFamily } from '#lib/api/types/OsFamily.js';
	import { registerCustomIso } from '#lib/data/image-actions.js';
	import { isoUploads } from '#lib/data/iso-uploads.svelte.js';
	import { checkHostPath, fileSize, suggestIsoName } from '#lib/domain/images.js';
	import { parseNodeLabels } from '#lib/domain/nodes.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';

	type SourceMode = 'upload' | 'host';

	const SOURCE_OPTIONS: { value: SourceMode; label: string }[] = [
		{ value: 'upload', label: 'Upload from browser' },
		{ value: 'host', label: 'Controller local path' }
	];

	const OS_OPTIONS: { value: OsFamily; label: string }[] = [
		{ value: 'linux', label: 'Linux' },
		{ value: 'windows', label: 'Windows' }
	];

	let {
		hostname,
		isObjectStore = false,
		onclose
	}: {
		hostname?: string;
		isObjectStore?: boolean;
		onclose: () => void;
	} = $props();

	let source = $state<SourceMode>('upload');
	let name = $state('');
	let nameTouched = $state(false);
	let os = $state<OsFamily>('linux');
	let description = $state('');
	let labelsRaw = $state('');
	let file = $state.raw<File | null>(null);
	let dragging = $state(false);
	let hostPath = $state('');
	let pathTouched = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let nameInput = $state.raw<HTMLInputElement>();
	let pathInput = $state.raw<HTMLInputElement>();

	$effect(() => {
		if (isObjectStore && source !== 'upload') {
			source = 'upload';
		}
	});

	const trimmedName = $derived(name.trim());
	const pathProblem = $derived(source === 'host' ? checkHostPath(hostPath) : undefined);
	const canSubmit = $derived(
		!busy &&
			trimmedName.length > 0 &&
			trimmedName.length <= 64 &&
			(source === 'upload' ? !!file : !pathProblem)
	);

	function applyFile(next: File | null) {
		file = next;
		error = null;
		if (next && !nameTouched) {
			name = suggestIsoName(next.name);
		}
	}

	function onFileChange(e: Event & { currentTarget: HTMLInputElement }) {
		applyFile(e.currentTarget.files?.[0] ?? null);
	}

	function onDrop(e: DragEvent) {
		e.preventDefault();
		dragging = false;
		const dropped = e.dataTransfer?.files?.[0] ?? null;
		if (dropped) applyFile(dropped);
	}

	function onHostPathInput() {
		error = null;
		if (!nameTouched && hostPath.trim()) {
			const suggested = suggestIsoName(hostPath.trim());
			if (suggested) name = suggested;
		}
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		if (!trimmedName) {
			nameInput?.focus();
			return;
		}
		if (source === 'host') {
			pathTouched = true;
			if (pathProblem) {
				pathInput?.focus();
				return;
			}
			busy = true;
			error = null;
			try {
				await registerCustomIso({
					name: trimmedName,
					os,
					description: description.trim(),
					path: hostPath.trim(),
					required_node_labels: parseNodeLabels(labelsRaw)
				});
				onclose();
			} catch (err) {
				error = err;
			} finally {
				busy = false;
			}
			return;
		}

		if (!file) return;
		const selectedFile = file;
		void isoUploads.start({
			name: trimmedName,
			os,
			description: description.trim() || undefined,
			file: selectedFile
		});
		onclose();
	}
</script>

<section class="card pad stack g-14 tray-in" aria-labelledby="add-iso-title">
	<div class="composer-head">
		<div class="min-0">
			<h2 id="add-iso-title" class="sec-title">Add custom ISO</h2>
			<p class="sm muted" style="margin-top:2px">
				{source === 'upload'
					? 'Streams in resumable 64 MiB parts with SHA-256 verification. Keep this tab open while uploading.'
					: `Verifies an ISO already on the controller${hostname ? ` (${hostname})` : ''} in place without moving or deleting it.`}
			</p>
		</div>
		<button
			type="button"
			class="btn btn-gh btn-sm btn-icon close-btn"
			aria-label="Close custom ISO form"
			disabled={busy}
			onclick={onclose}
		>
			<Icon name="x" size={16} />
		</button>
	</div>

	<form class="stack g-14" onsubmit={submit} novalidate>
		{#if !isObjectStore}
			<div class="row g-12">
				<Segmented
					bind:value={source}
					options={SOURCE_OPTIONS}
					label="ISO source"
					wrap
					onchange={() => {
						error = null;
						pathTouched = false;
					}}
				/>
			</div>
		{/if}

		{#if source === 'upload'}
			<div class="field">
				<span class="label">ISO image file</span>
				<label
					class="iso-dropzone"
					class:dragging
					ondragover={(e) => {
						e.preventDefault();
						dragging = true;
					}}
					ondragleave={() => (dragging = false)}
					ondrop={onDrop}
				>
					<input
						type="file"
						class="sr-only"
						accept=".iso,.img,application/octet-stream"
						onchange={onFileChange}
					/>
					<span class="btn btn-sec btn-sm">
						<Icon name="upload" size={14} />{file ? 'Change file' : 'Choose ISO file'}
					</span>
					<span class="stack g-2 min-0 grow">
						{#if dragging}
							<span class="sm semi">Drop ISO file to select</span>
						{:else if file}
							<span class="sm semi wrap-any">
								<code class="mono">{file.name}</code>
							</span>
							<span class="xs muted num">{fileSize(file.size)}</span>
						{:else}
							<span class="sm">Drag an ISO here or browse your computer.</span>
							<span class="xs muted">Accepts bootable .iso or .img files.</span>
						{/if}
					</span>
				</label>
			</div>
		{:else}
			<div class="field">
				<label class="label" for="custom-iso-path">Controller local path</label>
				<input
					bind:this={pathInput}
					id="custom-iso-path"
					class="input mono {pathTouched && pathProblem ? 'bad' : ''}"
					bind:value={hostPath}
					oninput={onHostPathInput}
					placeholder="/srv/iso/fedora-42.iso"
					spellcheck="false"
					autocomplete="off"
					aria-invalid={pathTouched && !!pathProblem}
					aria-describedby="custom-iso-path-help"
				/>
				<span
					id="custom-iso-path-help"
					class="help {pathTouched && pathProblem ? 'err' : ''}"
					aria-live="polite"
				>
					{#if pathTouched && pathProblem}
						<Icon name="warning" size={14} />{pathProblem}
					{:else}
						Absolute path on the controller filesystem, not your computer.
					{/if}
				</span>
			</div>
		{/if}

		<div class="composer-grid">
			<div class="field min-0">
				<label class="label" for="iso-name">Name</label>
				<input
					bind:this={nameInput}
					id="iso-name"
					class="input"
					type="text"
					maxlength="64"
					required
					bind:value={name}
					oninput={() => (nameTouched = true)}
					placeholder="Fedora Workstation 42"
					autocomplete="off"
				/>
			</div>

			<div class="field min-0">
				<span class="label">Operating system</span>
				<div class="row">
					<Segmented bind:value={os} options={OS_OPTIONS} label="Operating system" wrap />
				</div>
				<span class="help">Sets default disk controller and firmware options when booting.</span>
			</div>

			<div class="field min-0 span-full">
				<label class="label" for="iso-desc">
					Description <span class="opt">(optional)</span>
				</label>
				<input
					id="iso-desc"
					class="input"
					type="text"
					maxlength="500"
					bind:value={description}
					placeholder="Edition, architecture, or notes"
				/>
			</div>

			{#if source === 'host'}
				<div class="field min-0 span-full">
					<label class="label" for="iso-labels">
						Required node labels <span class="opt">(optional)</span>
					</label>
					<input
						id="iso-labels"
						class="input mono"
						type="text"
						bind:value={labelsRaw}
						placeholder="gpu, nvme"
						spellcheck="false"
					/>
					<span class="help">
						Comma-separated compute node labels required when booting machines from this ISO.
					</span>
				</div>
			{/if}
		</div>

		{#if error}
			<ErrorNote {error} context="Couldn’t add custom ISO" />
		{/if}

		<div class="row g-8">
			<button type="submit" class="btn btn-pri" disabled={!canSubmit}>
				{#if source === 'upload'}
					<Icon name="upload" size={14} />Upload ISO
				{:else}
					{busy ? 'Adding…' : 'Add and check'}
				{/if}
			</button>
			<button type="button" class="btn btn-gh" disabled={busy} onclick={onclose}>Cancel</button>
		</div>
	</form>
</section>

<style>
	.composer-head {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		gap: 12px;
		flex-wrap: nowrap;
	}
	.close-btn {
		flex: none;
	}
	.composer-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(260px, 100%), 1fr));
		gap: 14px 20px;
		align-items: start;
	}
	.span-full {
		grid-column: 1 / -1;
	}
	.iso-dropzone {
		display: flex;
		align-items: center;
		flex-wrap: wrap;
		gap: 12px;
		padding: 14px 16px;
		border: 1.5px dashed var(--input);
		border-radius: var(--radius-lg);
		background: var(--background);
		cursor: pointer;
		transition:
			border-color var(--duration-fast) var(--ease-standard),
			background var(--duration-fast) var(--ease-standard),
			box-shadow var(--duration-fast) var(--ease-standard);
	}
	.iso-dropzone:hover {
		border-color: var(--foreground);
	}
	.iso-dropzone.dragging {
		border-color: var(--primary);
		background: var(--accent);
	}
	.iso-dropzone:has(:focus-visible) {
		outline: none;
		border-color: var(--ring);
		box-shadow:
			0 0 0 2px var(--card),
			0 0 0 4px var(--ring);
	}
	@media (prefers-reduced-motion: reduce) {
		.iso-dropzone {
			transition: none;
		}
	}
</style>
