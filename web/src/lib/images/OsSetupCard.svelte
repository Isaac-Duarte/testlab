<script lang="ts">
	// One operating system on the Images screen: the checklist that makes it creatable
	// (installer, driver disc, base image), with the one next action for admins.
	import type { CatalogOs } from '#lib/api/types/CatalogOs.js';
	import type { Image } from '#lib/api/types/Image.js';
	import { buildImage, downloadImage, retryImage } from '#lib/data/image-actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { choiceFrom } from '#lib/domain/catalog.js';
	import { fileSize, setupSummary, usedByLine, type OsSetup, type SetupItem } from '#lib/domain/images.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import type { StatusLook } from '#lib/domain/status.js';
	import JobProgress from './JobProgress.svelte';
	import RegisterDialog from './RegisterDialog.svelte';

	let { setup, isAdmin, hostname, primary: isPrimaryCard = false }: { setup: OsSetup; isAdmin: boolean; hostname?: string; /** This card holds the page's one primary button. */ primary?: boolean } = $props();
	const os: CatalogOs = $derived(setup.os);
	const choice = $derived(choiceFrom(os));
	const nameOf = (it: SetupItem) => (it.kind === 'golden' ? `${os.name} base image` : it.label === 'Installer ISO' ? `${os.name} installer ISO` : it.label);

	let registerFor = $state<SetupItem | null>(null);
	let registerOpen = $state(false);
	let buildOpen = $state(false);
	let starting = $state<string | null>(null);

	/** "Building" / "Checking" (a file added from the host) / "Downloading". */
	function workingLabel(it: SetupItem): string {
		if (it.kind === 'golden' && os.setup === 'build') return 'Building';
		const job = it.image?.job_id ? jobs.byId[it.image.job_id] : undefined;
		if (it.image && !it.image.managed) return 'Checking';
		return job && /check/i.test(job.message) && !/download/i.test(job.message) ? 'Checking' : 'Downloading';
	}

	function look(it: SetupItem): StatusLook {
		switch (it.state) {
			case 'ready':
				return { tone: 'run', shape: 'circle', label: 'Ready' };
			case 'working':
				return { tone: 'busy', shape: 'ring', label: workingLabel(it) };
			case 'failed':
				return { tone: 'err', shape: 'triangle', label: 'Didn’t work' };
			case 'blocked':
				return { tone: 'stop', shape: 'square', label: 'Waiting' };
			default:
				return { tone: 'stop', shape: 'square', label: 'Not added yet' };
		}
	}

	function detail(it: SetupItem, img: Image | undefined): string {
		if (it.state === 'blocked') return `Can be built once ${it.waitingFor} ${it.waitingFor?.includes(' and ') ? 'are' : 'is'} ready.`;
		if (it.state === 'missing') {
			if (it.kind === 'golden' && os.setup === 'build') return `An unattended install makes it, about ${os.build_minutes ?? 15} minutes.`;
			if (it.kind === 'golden') return 'Testlab downloads the official cloud image and checks it. A few minutes.';
			if (it.downloadable) return 'Testlab can download it for you, or you can add a copy that’s already on the host.';
			return 'You download this yourself (the link expires), copy it to the host and add it here.';
		}
		if (!img) return '';
		if (it.state === 'failed') return img.error ?? 'It didn’t work. Try again.';
		return [fileSize(img.size_bytes), it.state === 'ready' ? usedByLine(img) : ''].filter(Boolean).join(' · ');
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

	// The one primary button: on the next thing to do.
	const primaryKey = $derived(isPrimaryCard && setup.next ? `${setup.next.catalogId}:${setup.next.kind}` : '');
</script>

<section id="setup-{os.id}" class="card pad stack" style="gap:16px;scroll-margin-top:16px" aria-labelledby="setup-{os.id}-t">
	<div style="display:flex;gap:14px;align-items:flex-start;flex-wrap:wrap">
		<OsIcon kind={choice.kind} />
		<div class="stack" style="gap:2px;flex:1 1 260px;min-width:0">
			<h2 id="setup-{os.id}-t" style="font-size:17px;line-height:24px;font-family:var(--font-sans);letter-spacing:0;font-weight:600">
				{os.name}{#if os.variant}<span class="muted" style="font-weight:400">&nbsp;· {os.variant}</span>{/if}
			</h2>
			<span class="sm muted">{os.description}</span>
			<span class="sm" style="margin-top:4px">{setupSummary(setup)}</span>
		</div>
		{#if setup.ready}
			<div class="row">
				<StatusBadge look={{ tone: 'run', shape: 'circle', label: 'Ready to use' }} />
				<a class="btn btn-sec btn-sm" href="/machines/new?os={encodeURIComponent(os.id)}">New {os.name} machine</a>
			</div>
		{/if}
	</div>

	{#if setup.items.length && !(setup.ready && !isAdmin)}
		<ol class="plain stack" style="gap:0;border:1px solid var(--border);border-radius:10px" aria-label="{os.name}: what it needs">
			{#each setup.items as it, i (it.catalogId + it.kind)}
				{@const key = `${it.catalogId}:${it.kind}`}
				{@const img = it.image}
				{@const primary = key === primaryKey}
				<li class="stack" style="gap:10px;padding:12px 14px;{i ? 'border-top:1px solid var(--border)' : ''}">
					<div style="display:flex;gap:12px;align-items:center;flex-wrap:wrap">
						<span class="num sm muted" style="width:20px;flex:none" aria-hidden="true">{i + 1}.</span>
						<div class="stack" style="gap:2px;flex:1 1 240px;min-width:0">
							<span style="font-weight:600">{it.label}</span>
							<span class="xs {it.state === 'failed' ? 'err-text' : 'muted'}" style="overflow-wrap:anywhere">{detail(it, img)}</span>
							{#if isAdmin && img && it.state !== 'missing' && img.path}<span class="xs muted mono" style="overflow-wrap:anywhere">{img.path}</span>{/if}
						</div>
						<StatusBadge look={look(it)} dense />
						{#if isAdmin}
							<div class="row" style="gap:6px">
								{#if it.state === 'missing' || it.state === 'failed'}
									{#if it.kind === 'golden' && os.setup === 'build'}
										<button type="button" class="btn {primary ? 'btn-pri' : 'btn-sec'} btn-sm" onclick={() => (buildOpen = true)}>{it.state === 'failed' ? 'Build again…' : 'Build base image…'}</button>
									{:else if it.downloadable}
										<button
											type="button"
											class="btn {primary ? 'btn-pri' : 'btn-sec'} btn-sm"
											disabled={starting === key}
											onclick={() => run(key, () => retryImage(img, () => downloadImage(it.catalogId, nameOf(it))))}
											><Icon name="download" />{starting === key ? 'Starting…' : it.state === 'failed' ? 'Download again' : 'Download'}</button
										>
										{#if it.kind === 'iso'}<button type="button" class="btn btn-gh btn-sm" onclick={() => openRegister(it)}>Use a file on the host…</button>{/if}
									{:else}
										<button type="button" class="btn {primary ? 'btn-pri' : 'btn-sec'} btn-sm" onclick={() => openRegister(it)}>{it.state === 'failed' ? 'Add a different file…' : 'Add the file…'}</button>
									{/if}
								{/if}
							</div>
						{/if}
					</div>
					{#if it.state === 'working' && img?.job_id}
						<div style="padding-left:32px">
							<JobProgress
								jobId={img.job_id}
								what={it.kind === 'golden' && os.setup === 'build' ? `Building the ${os.name} base image` : `Getting ${nameOf(it)}`}
								minutes={it.kind === 'golden' && os.setup === 'build' ? os.build_minutes : null}
								canCancel={isAdmin}
							/>
						</div>
					{/if}
				</li>
			{/each}
		</ol>
	{/if}
	{#if !isAdmin && !setup.ready && !setup.manual}
		<p class="sm muted">An admin sets this up on this page. Ask an admin if you need it.</p>
	{/if}
</section>

{#if isAdmin && registerFor}
	<RegisterDialog bind:open={registerOpen} catalogId={registerFor.catalogId} name={nameOf(registerFor)} sourcePage={registerFor.label === 'Installer ISO' ? os.source_page : null} {hostname} />
{/if}

{#if isAdmin && os.setup === 'build'}
	<Dialog bind:open={buildOpen} title="Build the {os.name} base image?">
		<div class="stack body sm" style="gap:10px">
			<p>Testlab installs {os.name} from the installer ISO in a temporary machine, adds the drivers and Remote Desktop, prepares it for copying and saves it as the base image. Every {os.name} machine is then a quick copy of it.</p>
			<ul class="stack" style="gap:4px;padding-left:18px;margin:0">
				<li>It takes about <b style="font-weight:600">{os.build_minutes ?? 15} minutes</b>, sometimes longer. Nothing for you to do.</li>
				<li>While it runs it borrows 8 GB of the host’s RAM, given back when it’s done.</li>
				<li>You can close this tab; it carries on on the server.</li>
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
				}}>Start building</button
			>
		{/snippet}
	</Dialog>
{/if}
