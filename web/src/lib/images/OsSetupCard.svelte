<script lang="ts">
	// One operating system on the Images screen: the checklist that makes it creatable
	// (installer, driver disc, base image), with the one next action for admins.
	import type { CatalogOs } from '#lib/api/types/CatalogOs.js';
	import type { Image } from '#lib/api/types/Image.js';
	import { joinSentences, sentence } from '#lib/api/errors.js';
	import { buildImage, downloadImage, retryImage } from '#lib/data/image-actions.js';
	import {
		isoUploads,
		uploadPhaseLabel,
		uploadProgressRatio
	} from '#lib/data/iso-uploads.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { choiceFrom, estimateMinutes, estimateText } from '#lib/domain/catalog.js';
	import {
		fileSize,
		setupSummary,
		usedByLine,
		wasCancelled,
		type OsSetup,
		type SetupItem
	} from '#lib/domain/images.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import type { StatusLook } from '#lib/domain/status.js';
	import JobProgress from './JobProgress.svelte';
	import RegisterDialog from './RegisterDialog.svelte';
	import UploadIsoDialog from './UploadIsoDialog.svelte';

	let {
		setup,
		isAdmin,
		canCreateMachine = true,
		isObjectStore = false,
		hostname,
		primary: isPrimaryCard = false,
		index = 0
	}: {
		setup: OsSetup;
		isAdmin: boolean;
		canCreateMachine?: boolean;
		isObjectStore?: boolean;
		hostname?: string;
		/** This card holds the page's one primary button. */ primary?: boolean;
		/** Stagger index for reveal-rise entrance animation. */ index?: number;
	} = $props();
	const os: CatalogOs = $derived(setup.os);
	const choice = $derived(choiceFrom(os));
	// This host's recent builds, else the catalog's figure (with the busy-host caveat).
	const buildTakes = $derived(estimateText(os.build, (os.build_minutes ?? 15) * 60));
	/** This OS's own base image (not the cloud image a `build_from` entry is built on). */
	const own = (it: SetupItem) => it.kind === 'golden' && it.catalogId === os.id;
	/** The base image that a build makes. */
	const built = (it: SetupItem) => own(it) && os.setup === 'build';
	const nameOf = (it: SetupItem) =>
		own(it)
			? `${os.name} base image`
			: it.kind === 'golden' || it.label !== 'Installer ISO'
				? it.label
				: `${os.name} installer ISO`;

	let registerFor = $state<SetupItem | null>(null);
	let registerOpen = $state(false);
	let uploadFor = $state<SetupItem | null>(null);
	let uploadOpen = $state(false);
	let buildOpen = $state(false);
	let starting = $state<string | null>(null);

	/** "Building" / "Checking" (a file added from the host) / "Downloading". */
	function workingLabel(it: SetupItem): string {
		if (built(it)) return 'Building';
		const job = it.image?.job_id ? jobs.byId[it.image.job_id] : undefined;
		if (it.image && !it.image.managed) return 'Checking';
		return job && /check/i.test(job.message) && !/download/i.test(job.message)
			? 'Checking'
			: 'Downloading';
	}

	/** Failed because someone cancelled it (its job, or labd's error, says so). */
	const cancelled = (it: SetupItem) =>
		wasCancelled(it.image, it.image?.job_id ? jobs.byId[it.image.job_id]?.state : undefined);

	const activeUpload = (it: SetupItem) => {
		if (it.kind !== 'iso') return undefined;
		const u = isoUploads.get(it.catalogId);
		return u?.status === 'uploading' ? u : undefined;
	};
	const uploadingItem = $derived(setup.items.find((it) => !!activeUpload(it)));

	function look(it: SetupItem): StatusLook {
		if (activeUpload(it)) return { tone: 'busy', shape: 'ring', label: 'Uploading' };
		if (cancelled(it)) return { tone: 'stop', shape: 'square', label: 'Cancelled' };
		switch (it.state) {
			case 'ready':
				return { tone: 'run', shape: 'circle', label: 'Ready' };
			case 'working':
				return { tone: 'busy', shape: 'ring', label: workingLabel(it) };
			case 'failed':
				return { tone: 'err', shape: 'triangle', label: 'Didn’t work' };
			case 'blocked':
				return { tone: 'stop', shape: 'square', label: 'Waiting' };
			case 'missing':
				return { tone: 'stop', shape: 'square', label: 'Not added yet' };
		}
	}

	function detail(it: SetupItem, img: Image | undefined): string {
		if (activeUpload(it))
			return 'Uploading from this browser. Keep this tab open until it finishes.';
		if (it.state === 'blocked')
			return `Can be built once ${it.waitingFor} ${it.waitingFor?.includes(' and ') ? 'are' : 'is'} ready.`;
		if (it.state === 'missing') {
			if (built(it) && os.build_from)
				return `Installs the desktop on it, ${buildTakes}. Needs the Ubuntu archive.`;
			if (built(it)) return `Unattended install, ${buildTakes}.`;
			if (it.kind === 'golden')
				return 'Official cloud image, downloaded and verified. A few minutes.';
			if (it.downloadable)
				return isObjectStore
					? 'Download it directly, or upload it from your browser.'
					: 'Download it, upload it from your browser, or use a local file on the controller.';
			return isObjectStore
				? 'Download it manually (the link expires), then upload it from your browser.'
				: 'Download it manually (the link expires), then upload it here or register a controller file.';
		}
		if (!img) return '';
		if (it.state === 'ready' && it.kind === 'golden' && it.catalogId !== os.id) {
			return `Same download as ${it.label.replace(/ image$/, '')}: one copy serves both.`;
		}
		if (it.state === 'failed' && cancelled(it))
			return built(it) ? 'Build cancelled. Nothing was kept.' : 'Cancelled. Nothing was kept.';
		if (it.state === 'failed') {
			// labd's error reads like a log line ("backend error: …"); say it as a sentence, with
			// what to do when the job still knows.
			const hint = img.job_id ? jobs.byId[img.job_id]?.error?.hint : null;
			return img.error
				? joinSentences(sentence(img.error), hint ? sentence(hint) : '')
				: 'Failed. Try again.';
		}
		return [fileSize(img.size_bytes), it.state === 'ready' ? usedByLine(img) : '']
			.filter(Boolean)
			.join(' · ');
	}

	async function run(key: string, fn: () => Promise<unknown>) {
		starting = key;
		try {
			await fn();
		} finally {
			starting = null;
		}
	}

	function openRegister(it: SetupItem) {
		registerFor = it;
		registerOpen = true;
	}

	function openUpload(it: SetupItem) {
		uploadFor = it;
		uploadOpen = true;
	}

	// The one primary button: on the next thing to do.
	const primaryKey = $derived(
		isPrimaryCard && setup.next ? `${setup.next.catalogId}:${setup.next.kind}` : ''
	);
</script>

<section
	id="setup-{os.id}"
	class="card pad stack reveal-rise"
	style="--i:{index};gap:16px;scroll-margin-top:16px"
	aria-labelledby="setup-{os.id}-t"
>
	<div style="display:flex;gap:14px;align-items:flex-start;flex-wrap:wrap">
		<OsIcon kind={choice.kind} />
		<div class="stack" style="gap:2px;flex:1 1 260px;min-width:0">
			<h2
				id="setup-{os.id}-t"
				style="font-size:17px;line-height:24px;font-family:var(--font-sans);letter-spacing:0;font-weight:600"
			>
				{os.name}{#if os.variant}<span class="muted" style="font-weight:400">
						&nbsp;· {os.variant}
					</span>{/if}
			</h2>
			<span class="sm muted">{os.description}</span>
			<span class="sm" style="margin-top:4px">
				{uploadingItem
					? `Uploading ${uploadingItem.label === 'Installer ISO' ? 'the installer ISO' : uploadingItem.label}…`
					: setupSummary(setup)}
			</span>
		</div>
		{#if setup.ready}
			<div class="row">
				<StatusBadge look={{ tone: 'run', shape: 'circle', label: 'Ready to use' }} />
				{#if canCreateMachine}
					<a class="btn btn-sec btn-sm" href="/machines/new?os={encodeURIComponent(os.id)}">
						New {os.name} machine
					</a>
				{/if}
			</div>
		{/if}
	</div>

	{#if setup.items.length && !(setup.ready && !isAdmin)}
		<ol
			class="plain stack"
			style="gap:0;border:1px solid var(--border);border-radius:10px"
			aria-label="{os.name}: what it needs"
		>
			{#each setup.items as it, i (it.catalogId + it.kind)}
				{@const key = `${it.catalogId}:${it.kind}`}
				{@const img = it.image}
				{@const primary = key === primaryKey}
				{@const upload = activeUpload(it)}
				<li
					class="stack"
					style="gap:10px;padding:12px 14px;{i ? 'border-top:1px solid var(--border)' : ''}"
				>
					<div style="display:flex;gap:12px;align-items:center;flex-wrap:wrap">
						<span class="num sm muted" style="width:20px;flex:none" aria-hidden="true">
							{i + 1}.
						</span>
						<div class="stack" style="gap:2px;flex:1 1 240px;min-width:0">
							<span style="font-weight:600">{it.label}</span>
							<span
								class="xs {!upload && it.state === 'failed' && !cancelled(it)
									? 'err-text'
									: 'muted'}"
								style="overflow-wrap:anywhere"
							>
								{detail(it, img)}
							</span>
							{#if isAdmin && img && it.state !== 'missing' && img.path}<span
									class="xs muted mono"
									style="overflow-wrap:anywhere"
								>
									{img.path}
								</span>{/if}
						</div>
						<StatusBadge look={look(it)} dense />
						{#if isAdmin}
							<div class="row" style="gap:6px">
								{#if upload}
									<button type="button" class="btn btn-sec btn-sm" onclick={() => openUpload(it)}>
										<Icon name="upload" size={14} />View upload
									</button>
								{:else if it.state === 'missing' || it.state === 'failed'}
									{#if built(it)}
										<button
											type="button"
											class="btn {primary ? 'btn-pri' : 'btn-sec'} btn-sm"
											onclick={() => (buildOpen = true)}
										>
											{it.state === 'failed' ? 'Build again…' : 'Build base image…'}
										</button>
									{:else if it.downloadable}
										<button
											type="button"
											class="btn {primary ? 'btn-pri' : 'btn-sec'} btn-sm"
											disabled={starting === key}
											onclick={() =>
												run(key, () =>
													retryImage(img, () => downloadImage(it.catalogId, nameOf(it)))
												)}
										>
											<Icon name="download" />{starting === key
												? 'Starting…'
												: it.state === 'failed'
													? 'Download again'
													: 'Download'}
										</button>
										{#if it.kind === 'iso'}
											<button
												type="button"
												class="btn btn-sec btn-sm"
												onclick={() => openUpload(it)}
											>
												<Icon name="upload" size={14} />Upload ISO…
											</button>
											{#if !isObjectStore}
												<button
													type="button"
													class="btn btn-gh btn-sm"
													onclick={() => openRegister(it)}
												>
													Use controller file…
												</button>
											{/if}
										{/if}
									{:else}
										<button
											type="button"
											class="btn {primary ? 'btn-pri' : 'btn-sec'} btn-sm"
											onclick={() => openUpload(it)}
										>
											<Icon name="upload" size={14} />Upload ISO…
										</button>
										{#if !isObjectStore}
											<button
												type="button"
												class="btn btn-gh btn-sm"
												onclick={() => openRegister(it)}
											>
												{it.state === 'failed'
													? 'Add a different controller file…'
													: 'Use controller file…'}
											</button>
										{/if}
									{/if}
								{/if}
							</div>
						{/if}
					</div>
					{#if upload}
						<div class="stack g-6" style="padding-left:32px">
							<div class="between-sm xs">
								<span class="semi wrap-any"><code class="mono">{upload.fileName}</code></span>
								<span class="muted num nowrap">
									{fileSize(upload.progress?.loaded ?? 0)} / {fileSize(
										upload.progress?.total ?? upload.sizeBytes
									)}
								</span>
							</div>
							<Progress
								value={uploadProgressRatio(upload.progress)}
								label="Uploading {nameOf(it)}"
							/>
							<div class="between-sm xs muted" style="align-items:center">
								<span>{uploadPhaseLabel(upload.progress)}</span>
								<button
									type="button"
									class="btn btn-red btn-sm"
									onclick={() => isoUploads.cancel(upload.catalogId)}
								>
									Cancel upload
								</button>
							</div>
						</div>
					{:else if it.state === 'working' && img?.job_id}
						<div style="padding-left:32px">
							<JobProgress
								jobId={img.job_id}
								what={built(it) ? `Building the ${os.name} base image` : `Getting ${nameOf(it)}`}
								minutes={built(it) ? estimateMinutes(os.build, os.build_minutes ?? 15) : null}
								canCancel={isAdmin}
							/>
						</div>
					{/if}
				</li>
			{/each}
		</ol>
	{/if}
	{#if !isAdmin && !setup.ready && !setup.manual}
		<p class="sm muted">Not set up yet. Ask an admin.</p>
	{/if}
</section>

{#if isAdmin && registerFor}
	<RegisterDialog
		bind:open={registerOpen}
		catalogId={registerFor.catalogId}
		name={nameOf(registerFor)}
		sourcePage={registerFor.label === 'Installer ISO' ? os.source_page : null}
		{hostname}
	/>
{/if}

{#if isAdmin && uploadFor}
	<UploadIsoDialog
		bind:open={uploadOpen}
		catalogId={uploadFor.catalogId}
		name={nameOf(uploadFor)}
		sourcePage={uploadFor.label === 'Installer ISO' ? os.source_page : null}
	/>
{/if}

{#if isAdmin && os.setup === 'build'}
	<Dialog bind:open={buildOpen} title="Build the {os.name} base image?">
		<div class="stack body sm" style="gap:10px">
			{#if os.build_from}
				<p>
					Installs the desktop on the {setup.items[0]?.label ?? 'cloud image'} in a temporary machine,
					and saves the result as the base image for every {os.name} machine.
				</p>
			{:else}
				<p>
					Installs {os.name} from the ISO in a temporary machine, adds drivers and Remote Desktop, and
					saves the result as the base image for every {os.name} machine.
				</p>
			{/if}
			<ul class="stack" style="gap:4px;padding-left:18px;margin:0">
				<li>Takes {buildTakes}. Unattended.</li>
				<li>Uses {os.build_from ? 4 : 8} GB of compute node RAM while it runs.</li>
				{#if os.build_from}<li>Downloads the desktop’s packages from the Ubuntu archive.</li>{/if}
				<li>You can close this tab; it continues on the server.</li>
			</ul>
		</div>
		{#snippet actions()}
			<button type="button" class="btn btn-gh" onclick={() => (buildOpen = false)}>Not now</button>
			<button
				type="button"
				class="btn btn-pri"
				onclick={() => {
					buildOpen = false;
					const failed = setup.items.find((x) => x.kind === 'golden')?.image;
					void retryImage(failed, () => buildImage(os.id, os.name));
				}}
			>
				Start building
			</button>
		{/snippet}
	</Dialog>
{/if}
