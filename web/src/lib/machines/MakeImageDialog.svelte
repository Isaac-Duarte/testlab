<script lang="ts">
	// Make a base image from any managed Windows or Linux machine (catalog or custom-ISO):
	// supports generalized (cloud-init / sysprep) and raw disk copy modes.
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MakeImageMode } from '#lib/api/types/MakeImageMode.js';
	import { makeImage } from '#lib/data/actions.js';
	import { catalogQuery } from '#lib/data/queries.svelte.js';
	import { estimateText } from '#lib/domain/catalog.js';
	import { defaultMakeImageSecs } from '#lib/domain/images.js';
	import { parseNodeLabels } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';

	type PickerMode = Exclude<MakeImageMode, 'auto'>;

	const MODE_OPTIONS: { value: PickerMode; label: string }[] = [
		{ value: 'generalize', label: 'Generalize' },
		{ value: 'raw', label: 'Copy disk as-is' }
	];

	let { open = $bindable(false), m }: { open?: boolean; m: Machine } = $props();
	const cat = catalogQuery();

	const linux = $derived(m.os === 'linux');
	const running = $derived(m.state === 'running');
	const isCustomOrigin = $derived(
		m.iso_boot || m.os_variant === 'custom-iso' || m.os_variant === 'custom'
	);
	const canGeneralize = $derived(linux || !isCustomOrigin);
	const defaultMode = $derived<PickerMode>(isCustomOrigin ? 'raw' : 'generalize');

	let mode = $state<PickerMode>('generalize');
	let name = $state('');
	let description = $state('');
	let labelsRaw = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);

	const takes = $derived(
		mode === 'raw'
			? 'about 1–3 min, longer on a busy node'
			: estimateText(
					cat.data?.os.find((o) => o.id === m.os_variant)?.make_image,
					defaultMakeImageSecs(m.os)
				)
	);
	const hasInstalledPacks = $derived(
		(m.packs ?? []).some((p) => p.state === 'installed' || p.state === 'degraded')
	);
	const deferredOnStoppedWin = $derived(
		mode === 'generalize' && !linux && !running && (m.packs ?? []).some((p) => p.deferred_start)
	);
	const mountedDiscs = $derived((m.attached_media ?? []).filter((s) => !!s.image_id));
	const valid = $derived(name.trim().length > 0 && name.trim().length <= 64);

	let wasOpen = false;
	$effect(() => {
		const isOpen = open;
		if (isOpen && !wasOpen) {
			untrack(() => {
				error = null;
				name = `${m.name} image`.slice(0, 64);
				description = '';
				labelsRaw = '';
				mode = defaultMode;
			});
		}
		wasOpen = isOpen;
	});

	async function confirm() {
		if (busy || !valid) return;
		busy = true;
		error = null;
		try {
			await makeImage(m, name.trim(), description.trim(), mode, parseNodeLabels(labelsRaw));
			open = false;
		} catch (e) {
			error = e;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog
	bind:open
	wide
	title="Make a base image from {m.name}"
	description="New machines can then start from a copy of it, with its apps and settings."
>
	<form
		class="stack sm"
		style="gap:10px"
		onsubmit={(e) => {
			e.preventDefault();
			void confirm();
		}}
	>
		<div class="name-desc-grid">
			<div class="field">
				<label class="label" for="mi-name">Image name</label>
				<input
					id="mi-name"
					class="input"
					maxlength="64"
					required
					bind:value={name}
					autocomplete="off"
				/>
			</div>
			<div class="field">
				<label class="label" for="mi-desc">Description <span class="muted">(optional)</span></label>
				<input
					id="mi-desc"
					class="input"
					maxlength="500"
					bind:value={description}
					placeholder="What’s installed and configured"
					autocomplete="off"
				/>
			</div>
		</div>

		<div class="field">
			<label class="label" for="mi-labels">
				Required node labels <span class="muted">(optional)</span>
			</label>
			<input
				id="mi-labels"
				class="input mono"
				bind:value={labelsRaw}
				placeholder="gpu, nvme"
				spellcheck="false"
				autocomplete="off"
			/>
			<span class="help">
				Comma-separated node labels required when creating machines from this base image.
			</span>
		</div>

		{#if canGeneralize}
			<div class="field">
				<span class="label">Preparation</span>
				<div class="row">
					<Segmented bind:value={mode} options={MODE_OPTIONS} label="Image preparation mode" wrap />
				</div>
				<span class="help">
					{#if mode === 'raw'}
						Copies the disk as-is without running cloud-init or sysprep. Clones boot directly with
						the current accounts and settings.
					{:else if isCustomOrigin}
						Requires cloud-init and the guest agent installed inside the machine.
					{:else}
						Resets machine identity so every clone gets its own name and password.
					{/if}
				</span>
			</div>
		{/if}

		<div class="stack" style="gap:6px">
			<span class="label">What happens</span>
			<ol class="steps">
				{#if mode === 'raw'}
					{#if running}
						<li>Takes a safety snapshot of {m.name}, including what’s running.</li>
						<li>Shuts {m.name} down cleanly so the disk is consistent.</li>
						<li>
							Saves the disk as a standalone base image. Installed OS, accounts, packages, and files
							stay as-is.
						</li>
						<li>Puts {m.name} back running and deletes the snapshot.</li>
					{:else}
						<li>Reads {m.name}’s stopped disk without starting it.</li>
						<li>
							Saves the disk as a standalone base image. Installed OS, accounts, packages, and files
							stay as-is.
						</li>
						<li>Leaves {m.name} stopped.</li>
					{/if}
				{:else}
					<li>Takes a safety snapshot of {m.name}{running ? ', including what’s running' : ''}.</li>
					<li>
						{#if linux}
							{running ? 'Generalizes' : 'Starts it, then generalizes'} Linux with cloud-init, so every
							machine made from the image gets its own hostname, password, machine ID and SSH host keys.
							Installed packages, files and settings stay{hasInstalledPacks
								? ', and installed software packs run their pre-image generalize hooks first'
								: ''}.
						{:else}
							{running ? 'Generalizes' : 'Starts it, then generalizes'} Windows with sysprep, so every
							machine made from the image gets its own name, account password and identity. Apps stay.
							Store apps don’t update on their own on Testlab machines, since sysprep refuses apps updated
							for one account; any that were updated are removed first.
						{/if}
					</li>
					<li>Saves its disk as a new, independent base image.</li>
					<li>
						Puts {m.name} back exactly as it was ({running ? 'running' : 'stopped'}) and deletes the
						snapshot.
					</li>
				{/if}
			</ol>
		</div>

		<p class="muted" style="margin:0">
			Takes {takes}. {m.name} can’t be used meanwhile{running
				? ' and open consoles disconnect'
				: ''}. The image takes up to {m.resources.disk_gib} GB in image storage (usually much less){running
				? `, plus ${Math.ceil(m.resources.memory_mib / 1024)} GB while the job runs`
				: ''}. Everyone can create machines from it. <LearnMore
				page="fromMachine"
				about="base images from machines"
			/>
		</p>

		{#if mountedDiscs.length > 0}
			<div class="note warn" role="note" style="margin:0">
				<Icon name="warning" />
				<span>
					An ISO ({mountedDiscs[0]?.image_name ?? mountedDiscs[0]?.target_dev}) is still attached.
					Attached discs aren’t included in the saved base image.
				</span>
			</div>
		{/if}

		{#if deferredOnStoppedWin}
			<div class="note warn" role="note" style="margin:0">
				<Icon name="warning" />
				<span>
					{m.name} is stopped, so booting it for sysprep will start deferred-start software packs. Start
					the machine first and make the image while it runs to keep deferred packs unregistered.
				</span>
			</div>
		{/if}
		{#if error}<ErrorNote {error} context="Couldn’t make the base image" />{/if}
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Cancel</button>
		<button type="button" class="btn btn-pri" disabled={busy || !valid} onclick={confirm}>
			<Icon name="images" />{busy ? 'Starting…' : 'Make base image'}
		</button>
	{/snippet}
</Dialog>

<style>
	.name-desc-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(220px, 100%), 1fr));
		gap: 12px;
	}
	.steps {
		margin: 0;
		padding-left: 20px;
		display: flex;
		flex-direction: column;
		gap: 4px;
	}
</style>
