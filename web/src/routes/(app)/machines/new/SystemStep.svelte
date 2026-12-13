<script lang="ts">
	// Step 1 of the new-machine wizard: choose between a Catalog OS (with optional derived
	// base image), any Custom base image, or Boot from ISO (interactive console install).
	import { RadioGroup } from 'bits-ui';
	import type { DiskBus } from '#lib/api/types/DiskBus.js';
	import type { Image } from '#lib/api/types/Image.js';
	import { kindOf, type OsChoice } from '#lib/domain/catalog.js';
	import { fileSize, osFamilyLabel } from '#lib/domain/images.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import OsTile from '#lib/ui/OsTile.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import type { BootableIsoOption, WizardSourceMode } from './wizard.svelte.js';

	const BUS_OPTIONS: { value: DiskBus; label: string }[] = [
		{ value: 'virtio', label: 'VirtIO' },
		{ value: 'sata', label: 'SATA' }
	];

	let {
		sourceMode,
		onsetSourceMode,
		osId = $bindable(),
		basePick = $bindable(),
		isoId = $bindable(),
		diskBus = $bindable(),
		secureBoot = $bindable(),
		tpm = $bindable(),
		attachVirtioWin = $bindable(),
		hwOpen = $bindable(),
		os,
		osGroups,
		bases,
		allCustomBases,
		bootableIsos,
		selectedIso,
		virtioWinReady,
		isoHardwareSummary,
		loading,
		error,
		isAdmin,
		nameOf,
		onretry
	}: {
		sourceMode: WizardSourceMode;
		onsetSourceMode: (next: WizardSourceMode) => void;
		osId: string;
		basePick: string;
		isoId: string;
		diskBus: DiskBus;
		secureBoot: boolean;
		tpm: boolean;
		attachVirtioWin: boolean;
		hwOpen: boolean;
		os: OsChoice;
		osGroups: { group: string; choices: OsChoice[] }[];
		bases: Image[];
		allCustomBases: Image[];
		bootableIsos: BootableIsoOption[];
		selectedIso: BootableIsoOption | undefined;
		virtioWinReady: boolean;
		isoHardwareSummary: string;
		loading: boolean;
		error: unknown;
		isAdmin: boolean;
		nameOf: (userId: string | null | undefined, fallback?: string) => string;
		onretry: () => void;
	} = $props();

	const sourceOptions = $derived([
		{ value: 'catalog' as WizardSourceMode, label: 'Catalog OS' },
		{
			value: 'custom_base' as WizardSourceMode,
			label: 'Custom base images',
			count: allCustomBases.length
		},
		{
			value: 'iso' as WizardSourceMode,
			label: 'Boot from ISO',
			count: bootableIsos.length
		}
	]);
</script>

<div class="stack g-12">
	<h2 id="wizard-step" tabindex="-1" class="step-heading">Choose an operating system</h2>
	<div class="row">
		<Segmented
			value={sourceMode}
			options={sourceOptions}
			label="Machine source"
			wrap
			onchange={onsetSourceMode}
		/>
	</div>
</div>

{#if error}
	<ErrorNote {error} context="Couldn’t load the list of systems" {onretry} />
{:else if loading}
	<div class="tile-grid" aria-busy="true">
		{#each [1, 2, 3, 4] as i (i)}<Skeleton h="130px" r="10px" />{/each}
	</div>
	<span class="sr-only" role="status">Loading the list of systems…</span>
{:else if sourceMode === 'catalog'}
	{#if osGroups.length === 0}
		<div class="note info" role="note">
			<Icon name="info" />
			<span>
				<b class="semi">No operating systems are available yet.</b>
				{#if isAdmin}
					Prepare a base image on <a href="/images">Images</a> first. Ubuntu Server takes a few minutes.
				{:else}
					Ask an admin to prepare a base image on the Images page.
				{/if}
			</span>
		</div>
	{:else}
		<RadioGroup.Root bind:value={osId} class="stack g-20" aria-label="Operating system">
			{#each osGroups as { group: g, choices: inGroup } (g)}
				<div class="stack g-10" role="group" aria-labelledby="grp-{g.replace(/\W+/g, '-')}">
					<h3 id="grp-{g.replace(/\W+/g, '-')}" class="sm group-title">{g}</h3>
					<div class="tile-grid">
						{#each inGroup as choice (choice.id)}
							<OsTile {choice} />
						{/each}
					</div>
				</div>
			{/each}
		</RadioGroup.Root>
		{#if bases.length && !os.unavailable}
			<div class="stack g-10 divider-top base-section">
				<h3 id="base-t" class="sm group-title">Start from</h3>
				<RadioGroup.Root bind:value={basePick} aria-labelledby="base-t" class="base-grid">
					<RadioGroup.Item value="" class="tile">
						<span class="tile-top">
							<span class="tile-title">Fresh {os.name}</span><span class="radio">
								<span></span>
							</span>
						</span>
						<span class="sm muted">The catalog base image: a new install, nothing added.</span>
					</RadioGroup.Item>
					{#each bases as b (b.id)}
						<RadioGroup.Item value={b.id} class="tile">
							<span class="tile-top">
								<span class="tile-title wrap-any">{b.name}</span><span class="radio">
									<span></span>
								</span>
							</span>
							{#if b.custom?.description}<span class="sm wrap-any">
									{b.custom.description}
								</span>{/if}
							<span class="xs muted wrap-any">
								Made from {b.custom?.source_machine_name} by {nameOf(
									b.custom?.created_by,
									b.custom?.created_by_login
								)}.{b.baked_packs.length > 0
									? ` Includes ${b.baked_packs.map((p) => p.pack_slug).join(', ')}.`
									: ''}
							</span>
						</RadioGroup.Item>
					{/each}
				</RadioGroup.Root>
				<span class="help">
					Base images made from machines keep their apps, files and settings. Each new machine still
					gets its own name and password.
				</span>
			</div>
		{/if}
	{/if}
{:else if sourceMode === 'custom_base'}
	{#if allCustomBases.length === 0}
		<div class="note info" role="note">
			<Icon name="info" />
			<span>
				No custom base images yet. Use <b class="semi">Make base image…</b> on any Windows or Linux machine’s
				page to save one.
			</span>
		</div>
	{:else}
		<div class="stack g-10 base-section">
			<RadioGroup.Root bind:value={basePick} aria-label="Custom base image" class="base-grid">
				{#each allCustomBases as b (b.id)}
					{@const c = b.custom!}
					<RadioGroup.Item value={b.id} class="tile">
						<span class="tile-top">
							<OsIcon kind={kindOf(c.os)} size="sm" />
							<span class="radio"><span></span></span>
						</span>
						<span class="stack g-4 min-0">
							<span class="tile-title wrap-any">{b.name}</span>
							{#if c.description}
								<span class="sm muted wrap-any">{c.description}</span>
							{/if}
						</span>
						<span class="xs muted wrap-any">
							{osFamilyLabel(c.os)}{c.boot_mode === 'raw' ? ' · Raw disk copy' : ''} · {c.disk_gib} GB
							min · from {c.source_machine_name}
						</span>
					</RadioGroup.Item>
				{/each}
			</RadioGroup.Root>
			<span class="help">
				Generalized images get a fresh hostname and login on each clone. Raw disk copies boot
				directly with their saved accounts and configuration.
			</span>
		</div>
	{/if}
{:else}
	<!-- BOOT FROM ISO -->
	{#if bootableIsos.length === 0}
		<div class="note info" role="note">
			<Icon name="info" />
			<span>
				<b class="semi">No custom ISOs uploaded yet.</b>
				{#if isAdmin}
					Upload a bootable ISO on <a href="/images?tab=isos">Images</a> to install from your own media.
				{:else}
					Ask an admin to upload an ISO on the Images page.
				{/if}
			</span>
		</div>
	{:else}
		<div class="stack g-16 base-section">
			<RadioGroup.Root bind:value={isoId} aria-label="Installer ISO" class="base-grid">
				{#each bootableIsos as opt (opt.image.id)}
					<RadioGroup.Item value={opt.image.id} class="tile">
						<span class="tile-top">
							<OsIcon kind={kindOf(opt.os)} size="sm" />
							<span class="radio"><span></span></span>
						</span>
						<span class="stack g-4 min-0">
							<span class="tile-title wrap-any">{opt.image.name}</span>
							<span class="xs muted wrap-any">
								{opt.description || `${osFamilyLabel(opt.os)} installer ISO`}
							</span>
						</span>
						<span class="xs muted num">
							{osFamilyLabel(opt.os)}{opt.image.size_bytes
								? ` · ${fileSize(opt.image.size_bytes)}`
								: ''}{opt.isCustom ? '' : ' · Catalog ISO'}
						</span>
					</RadioGroup.Item>
				{/each}
			</RadioGroup.Root>

			{#if selectedIso}
				<div class="note info" role="note">
					<Icon name="info" />
					<span>
						Starts right away on a blank disk with this ISO attached. Open the console to install
						the OS—automated setup, guest passwords, and software packs don’t run during ISO boot.
					</span>
				</div>

				<div class="divider-top stack g-12">
					<div class="row g-10">
						<button
							type="button"
							class="disclosure-btn"
							aria-expanded={hwOpen}
							aria-controls="iso-hw-opts"
							onclick={() => (hwOpen = !hwOpen)}
						>
							<span>Hardware &amp; boot options</span>
							<Icon name="chevronDown" size={14} />
						</button>
						<span class="xs muted wrap-any">{isoHardwareSummary}</span>
					</div>

					{#if hwOpen}
						<div id="iso-hw-opts" class="hw-box stack g-14 tray-in">
							<div class="field">
								<span class="label">Disk bus</span>
								<div class="row">
									<Segmented bind:value={diskBus} options={BUS_OPTIONS} label="Disk bus" wrap />
								</div>
								<span class="help">
									VirtIO is faster; use SATA if the installer lacks VirtIO storage drivers.
								</span>
							</div>

							<label class="check">
								<input type="checkbox" bind:checked={secureBoot} />
								<span class="stack g-2">
									<span class="label">Enable Secure Boot</span>
									<span class="help">
										Required for Windows 11. Disable for unsigned Linux kernels or older installers.
									</span>
								</span>
							</label>

							<label class="check">
								<input type="checkbox" bind:checked={tpm} />
								<span class="stack g-2">
									<span class="label">Enable emulated TPM 2.0</span>
									<span class="help">
										Required for Windows 11 and BitLocker testing. Optional for Linux.
									</span>
								</span>
							</label>

							{#if selectedIso.os === 'windows'}
								<label class="check">
									<input
										type="checkbox"
										bind:checked={attachVirtioWin}
										disabled={!virtioWinReady}
									/>
									<span class="stack g-2">
										<span class="label">Attach VirtIO drivers disc (virtio-win)</span>
										<span class="help">
											{#if virtioWinReady}
												Adds a second optical drive with storage and network drivers for Windows
												Setup.
											{:else}
												Download <a href="/images">virtio-win on Images</a> first, or keep Disk bus on
												SATA.
											{/if}
										</span>
									</span>
								</label>
							{/if}
						</div>
					{/if}
				</div>
			{/if}
		</div>
	{/if}
{/if}

<style>
	.step-heading {
		font-size: 22px;
		line-height: 28px;
	}
	.group-title {
		font-family: var(--font-sans);
		letter-spacing: 0;
		color: var(--muted-foreground);
	}
	.tile-grid,
	.base-section :global(.base-grid) {
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(min(220px, 100%), 1fr));
		gap: 12px;
	}
	.tile-top {
		display: flex;
		justify-content: space-between;
		align-items: flex-start;
		width: 100%;
		gap: 8px;
	}
	.tile-title {
		font-weight: 600;
		font-size: 15px;
	}
	.hw-box {
		border: 1px solid var(--border);
		border-radius: var(--radius-lg);
		padding: 16px;
		background: var(--background);
	}
</style>
