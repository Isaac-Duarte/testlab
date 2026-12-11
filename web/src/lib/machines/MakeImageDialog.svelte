<script lang="ts">
	// Make a base image from a Windows or Linux machine: what happens to the machine,
	// how long it takes and what it costs on disk, then the job. labd checks everything again
	// and its refusals show here.
	import type { Machine } from '#lib/api/types/Machine.js';
	import { makeImage } from '#lib/data/actions.js';
	import { catalogQuery } from '#lib/data/queries.svelte.js';
	import { estimateText } from '#lib/domain/catalog.js';
	import { defaultMakeImageSecs } from '#lib/domain/images.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';

	let { open = $bindable(false), m }: { open?: boolean; m: Machine } = $props();
	// This host's recent runs for this system, else the OS's typical figure.
	const cat = catalogQuery();
	const takes = $derived(
		estimateText(
			cat.data?.os.find((o) => o.id === m.os_variant)?.make_image,
			defaultMakeImageSecs(m.os)
		)
	);

	let name = $state('');
	let description = $state('');
	let busy = $state(false);
	let error = $state<unknown>(null);
	const linux = $derived(m.os === 'linux');
	const running = $derived(m.state === 'running');
	const hasInstalledPacks = $derived(
		(m.packs ?? []).some((p) => p.state === 'installed' || p.state === 'degraded')
	);
	const deferredOnStoppedWin = $derived(
		!linux && !running && (m.packs ?? []).some((p) => p.deferred_start)
	);
	const valid = $derived(name.trim().length > 0 && name.trim().length <= 64);

	$effect(() => {
		if (open) {
			error = null;
			name = `${m.name} image`.slice(0, 64);
			description = '';
		}
	});

	async function confirm() {
		if (busy || !valid) return;
		busy = true;
		error = null;
		try {
			await makeImage(m, name.trim(), description.trim());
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
	title="Make a base image from {m.name}"
	description="New machines can then start from a copy of it, with its apps and settings."
>
	<form
		class="stack sm"
		style="gap:14px"
		onsubmit={(e) => {
			e.preventDefault();
			void confirm();
		}}
	>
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
			<textarea
				id="mi-desc"
				class="input"
				rows="2"
				maxlength="500"
				bind:value={description}
				placeholder="What's installed and configured"></textarea>
		</div>
		<div class="stack" style="gap:6px">
			<span class="label">What happens</span>
			<ol class="steps">
				<li>Takes a safety snapshot of {m.name}{running ? ', including what’s running' : ''}.</li>
				<li>
					{#if linux}
						{running ? 'Generalizes' : 'Starts it, then generalizes'} Linux with cloud-init, so every
						machine made from the image gets its own hostname, password, machine ID and SSH host keys.
						Installed packages, files and settings stay{hasInstalledPacks
							? ', and installed software packs run their pre-image generalize hooks first'
							: ''}.
					{:else}
						{running ? 'Generalizes' : 'Starts it, then generalizes'} Windows with sysprep, so every machine
						made from the image gets its own name, account password and identity. Apps stay. Store apps
						don’t update on their own on Testlab machines, since sysprep refuses apps updated for one
						account; any that were updated are removed first.
					{/if}
				</li>
				<li>Saves its disk as a new, independent base image.</li>
				<li>
					Puts {m.name} back exactly as it was ({running ? 'running' : 'stopped'}) and deletes the
					snapshot.
				</li>
			</ol>
		</div>
		<p class="muted" style="margin:0">
			Takes {takes}. {m.name} can’t be used meanwhile and open consoles disconnect. The image takes up
			to {m.resources.disk_gib} GB on the host (usually much less){running
				? `, plus ${Math.ceil(m.resources.memory_mib / 1024)} GB while the job runs`
				: ''}. Everyone can create machines from it. <LearnMore
				page="fromMachine"
				about="base images from machines"
			/>
		</p>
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
	.steps {
		margin: 0;
		padding-left: 20px;
		display: flex;
		flex-direction: column;
		gap: 6px;
	}
</style>
