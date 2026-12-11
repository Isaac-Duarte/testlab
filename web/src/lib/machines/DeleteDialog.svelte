<script lang="ts">
	// Type-to-confirm delete. Focus starts in the field; the red button stays disabled until the
	// name matches exactly; the safe choice says what stays safe.
	import { goto } from '$app/navigation';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Snapshot } from '#lib/api/types/Snapshot.js';
	import { deleteMachine } from '#lib/data/actions.js';
	import { diskSize } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		m,
		snapshots,
		ondeleted
	}: {
		open?: boolean;
		m: Machine;
		snapshots: Snapshot[] | undefined;
		/** After the delete job started. Default: go to the Machines page. */
		ondeleted?: () => void;
	} = $props();

	let typed = $state('');
	let busy = $state(false);
	let input = $state<HTMLInputElement>();
	const match = $derived(typed === m.name);
	const partial = $derived(typed === '' || m.name.startsWith(typed));
	$effect(() => {
		if (!open) typed = '';
	});

	const snapLine = $derived.by(() => {
		if (m.archive) {
			// Archived: the snapshots were folded into the archived disk; only their names are left.
			const names = m.archive.snapshots;
			if (!names.length) return null;
			return `Everything that was in its ${names.length === 1 ? 'snapshot' : 'snapshots'} (${names
				.slice(0, 2)
				.map((n) => `“${n}”`)
				.join(' and ')}${names.length > 2 ? ', …' : ''}), folded into the archive`;
		}
		if (!snapshots) return 'Its snapshots';
		if (snapshots.length === 0) return null;
		const named = snapshots
			.slice(0, 2)
			.map((s) => `“${s.name}”`)
			.join(' and ');
		return `${snapshots.length === 1 ? '1 snapshot' : `${snapshots.length} snapshots`}, including ${named}`;
	});

	async function confirm() {
		if (!match || busy) return;
		busy = true;
		const job = await deleteMachine(m, typed);
		busy = false;
		if (job) {
			open = false;
			if (ondeleted) ondeleted();
			else await goto('/');
		}
	}
</script>

<Dialog
	bind:open
	alert
	title="Delete {m.name}?"
	description="This permanently removes the machine. You can’t undo it."
	initialFocus={() => input}
>
	<ul class="loss">
		{#if m.archive}
			<li>
				The archived copy of the machine ({diskSize(m.archive.size_bytes)} on the archive drive)
			</li>
		{:else}
			<li>The machine and its {m.resources.disk_gib} GB disk</li>
		{/if}
		{#if snapLine}<li>{snapLine}</li>{/if}
		{#if (m.packs ?? []).some((p) => p.state === 'installed' || p.state === 'degraded')}
			<li>Installed software packs and their guest state</li>
		{/if}
	</ul>
	<form
		class="field"
		onsubmit={(e) => {
			e.preventDefault();
			void confirm();
		}}
	>
		<label class="label" for="confirm-name">
			Type <span class="mono">{m.name}</span> to confirm
		</label>
		<input
			id="confirm-name"
			bind:this={input}
			bind:value={typed}
			class="input mono {partial ? '' : 'bad'}"
			autocomplete="off"
			spellcheck="false"
			aria-describedby="confirm-help"
		/>
		<span id="confirm-help" class="help {match ? 'ok' : partial ? '' : 'err'}" aria-live="polite">
			{#if match}<Icon name="check" size={14} />Name matches.
			{:else if partial}Type the name exactly as shown.
			{:else}<Icon name="warning" size={14} />Doesn’t match the machine name.{/if}
		</span>
	</form>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (open = false)}>Keep machine</button>
		<button type="button" class="btn btn-des" disabled={!match || busy} onclick={confirm}>
			{busy ? 'Deleting…' : 'Delete machine'}
		</button>
	{/snippet}
</Dialog>
