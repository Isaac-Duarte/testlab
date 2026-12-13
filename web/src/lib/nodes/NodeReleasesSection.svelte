<script lang="ts">
	// Controller-hosted signed `lab-node` binaries (`POST /api/nodes/releases`, `DELETE /api/nodes/releases/{v}/{triple}`).
	import { nodesApi } from '#lib/api/nodes.js';
	import type { NodeReleaseAsset } from '#lib/api/types/NodeReleaseAsset.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { dateTime, diskSize, utcTitle } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { releases }: { releases: NodeReleaseAsset[] } = $props();

	let uploadOpen = $state(false);
	let binaryFile = $state.raw<File | null>(null);
	let minisigFile = $state.raw<File | null>(null);
	let uploadBusy = $state(false);
	let uploadError = $state<unknown>(null);

	let deleteTarget = $state<NodeReleaseAsset | null>(null);
	let deleteBusy = $state(false);

	function closeUpload() {
		uploadOpen = false;
		binaryFile = null;
		minisigFile = null;
		uploadError = null;
	}

	function onPickBinary(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		binaryFile = input.files?.[0] ?? null;
		uploadError = null;
	}

	function onPickMinisig(e: Event) {
		const input = e.currentTarget as HTMLInputElement;
		minisigFile = input.files?.[0] ?? null;
		uploadError = null;
	}

	async function submitUpload(e: SubmitEvent) {
		e.preventDefault();
		if (uploadBusy || !binaryFile || !minisigFile) return;
		const bin = binaryFile;
		const sig = minisigFile;
		uploadBusy = true;
		uploadError = null;
		try {
			const asset = await nodesApi.uploadNodeRelease(bin, sig);
			closeUpload();
			toasts.success(
				`Uploaded v${asset.version} (${asset.target_triple})`,
				'Workers can now fetch this signed binary directly from the controller.'
			);
			void refresh(keys.nodeUpdatePolicy);
		} catch (err) {
			uploadError = err;
		} finally {
			uploadBusy = false;
		}
	}

	async function confirmDelete() {
		const target = deleteTarget;
		if (!target || deleteBusy) return;
		const version = target.version;
		const triple = target.target_triple;
		deleteBusy = true;
		const ok = await attempt(async () => {
			await nodesApi.deleteNodeRelease(version, triple);
			return true;
		}, `Couldn’t delete v${version}`);
		deleteBusy = false;
		if (ok) {
			deleteTarget = null;
			toasts.success(`Deleted v${version} (${triple})`);
			void refresh(keys.nodeUpdatePolicy);
		}
	}
</script>

<section class="card clip-card" aria-labelledby="hosted-releases-title">
	<div class="pad between" style="padding-bottom:12px">
		<div class="min-0">
			<h2 id="hosted-releases-title" class="sec-title">Hosted releases</h2>
			<p class="sm muted" style="margin-top:2px">
				Signed <code class="mono">lab-node</code> binaries served directly by this controller for
				self-hosted deployments. Build and sign locally with
				<code class="mono">deploy/release-node.sh</code>.
			</p>
		</div>
		{#if !uploadOpen}
			<button
				type="button"
				class="btn btn-sec btn-sm"
				onclick={() => {
					uploadError = null;
					uploadOpen = true;
				}}
			>
				<Icon name="upload" size={14} />Upload release
			</button>
		{/if}
	</div>

	{#if uploadOpen}
		<form class="upload-tray stack g-12 tray-in" onsubmit={submitUpload}>
			<div class="between">
				<span class="sm semi">Upload signed release</span>
				<button
					type="button"
					class="btn btn-gh btn-sm btn-icon"
					aria-label="Close release upload"
					disabled={uploadBusy}
					onclick={closeUpload}
				>
					<Icon name="x" size={14} />
				</button>
			</div>

			<div class="picker-grid">
				<div class="field min-0">
					<span class="label">Worker binary</span>
					<div class="row g-8">
						<label class="btn btn-sec btn-sm">
							<Icon name="upload" size={14} />Choose binary
							<input type="file" class="sr-only" disabled={uploadBusy} onchange={onPickBinary} />
						</label>
						<span class="xs muted mono wrap-any min-0">
							{binaryFile
								? `${binaryFile.name} (${diskSize(binaryFile.size)})`
								: 'No file selected'}
						</span>
					</div>
				</div>

				<div class="field min-0">
					<span class="label">Minisign signature (.minisig)</span>
					<div class="row g-8">
						<label class="btn btn-sec btn-sm">
							<Icon name="shield" size={14} />Choose .minisig
							<input
								type="file"
								accept=".minisig,text/plain"
								class="sr-only"
								disabled={uploadBusy}
								onchange={onPickMinisig}
							/>
						</label>
						<span class="xs muted mono wrap-any min-0">
							{minisigFile ? minisigFile.name : 'No file selected'}
						</span>
					</div>
				</div>
			</div>

			<p class="xs muted">
				Binary filename must match <code class="mono">
					lab-node-v&lt;version&gt;-&lt;target&gt;
				</code>
				with a matching <code class="mono">.minisig</code> file signed by a trusted release key.
			</p>

			{#if uploadError}
				<ErrorNote error={uploadError} context="Couldn’t upload release" />
			{/if}

			<div class="row g-8">
				<button
					type="submit"
					class="btn btn-sec"
					disabled={uploadBusy || !binaryFile || !minisigFile}
				>
					{uploadBusy ? 'Uploading…' : 'Upload binary'}
				</button>
				<button type="button" class="btn btn-gh" disabled={uploadBusy} onclick={closeUpload}>
					Cancel
				</button>
			</div>
		</form>
	{/if}

	{#if releases.length === 0}
		<p class="sm muted pad" style="padding-top:0">
			No hosted releases yet. Upload a signed binary to serve updates from this controller.
		</p>
	{:else}
		<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
		<div class="scroll" tabindex="0" role="region" aria-label="Hosted node releases table">
			<div role="table" aria-label="Hosted node releases" style="min-width:680px">
				<div role="row" class="trow head rel-cols">
					<span role="columnheader">Version</span>
					<span role="columnheader">Target</span>
					<span role="columnheader">Size</span>
					<span role="columnheader">SHA-256</span>
					<span role="columnheader">Uploaded</span>
					<span role="columnheader"><span class="sr-only">Actions</span></span>
				</div>
				{#each releases as r (`${r.version}-${r.target_triple}`)}
					<div role="row" class="trow rel-cols">
						<div role="cell" class="mono semi">v{r.version}</div>
						<div role="cell">
							<span class="chip mono">{r.target_triple}</span>
						</div>
						<div role="cell" class="num xs muted">{diskSize(r.size_bytes)}</div>
						<div role="cell" class="mono xs muted" title={r.sha256}>
							{r.sha256.slice(0, 12)}…
						</div>
						<div role="cell" class="xs muted" title={utcTitle(r.uploaded_at)}>
							{dateTime(r.uploaded_at)}
						</div>
						<div role="cell" class="r">
							<button type="button" class="btn btn-red btn-sm" onclick={() => (deleteTarget = r)}>
								Delete
							</button>
						</div>
					</div>
				{/each}
			</div>
		</div>
	{/if}
</section>

<Dialog
	bind:open={
		() => !!deleteTarget,
		(v) => {
			if (!v && !deleteBusy) deleteTarget = null;
		}
	}
	alert
	title={deleteTarget
		? `Delete v${deleteTarget.version} (${deleteTarget.target_triple})?`
		: 'Delete release?'}
	description="Removes the binary and signature from the controller. Workers already running this version are unaffected."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={deleteBusy}
			onclick={() => (deleteTarget = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={deleteBusy}
			onclick={() => void confirmDelete()}
		>
			{deleteBusy ? 'Deleting…' : 'Delete release'}
		</button>
	{/snippet}
</Dialog>

<style>
	.upload-tray {
		margin: 0 20px 16px;
		padding: 14px 16px;
		border-radius: var(--radius-md);
		background: var(--muted);
		border: 1px solid var(--border);
	}
	.picker-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(240px, 100%), 1fr));
		gap: 12px;
	}
	.rel-cols {
		grid-template-columns: 96px minmax(190px, 1.4fr) 84px 120px 140px 80px;
	}
</style>
