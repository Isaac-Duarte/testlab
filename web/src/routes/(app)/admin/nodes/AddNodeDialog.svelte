<script lang="ts">
	// Add Node modal: mints a single-use join token (`POST /api/nodes/join-tokens`) and shows
	// the copyable `lab-node join <url> --token ...` command.
	import { nodesApi } from '#lib/api/nodes.js';
	import type { CreateJoinTokenResponse } from '#lib/api/types/CreateJoinTokenResponse.js';
	import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { dateTime } from '#lib/domain/format.js';
	import { buildJoinCommand } from '#lib/domain/nodes.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let { open = $bindable(false) }: { open?: boolean } = $props();

	let suggestedName = $state('');
	let expectedProvider = $state<'' | ProviderKind>('');
	let ttlMinutes = $state(15);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let minted = $state<CreateJoinTokenResponse | null>(null);

	$effect(() => {
		if (open) {
			suggestedName = '';
			expectedProvider = '';
			ttlMinutes = 15;
			error = null;
			minted = null;
		}
	});

	const joinCmd = $derived(
		minted
			? buildJoinCommand(
					typeof window !== 'undefined' ? window.location.origin : 'https://testlab.example.com',
					minted.secret
				)
			: ''
	);

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		busy = true;
		error = null;
		try {
			minted = await nodesApi.createJoinToken({
				...(suggestedName.trim() ? { suggested_name: suggestedName.trim() } : {}),
				...(expectedProvider ? { expected_provider: expectedProvider } : {}),
				ttl_minutes: Math.max(1, Math.min(1440, Math.round(ttlMinutes)))
			});
			void refresh(keys.joinTokens);
			void refresh(['audit']);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}

	async function copyCmd() {
		try {
			await navigator.clipboard.writeText(joinCmd);
			toasts.success('Join command copied');
		} catch {
			toasts.error(
				'Couldn’t copy command',
				'The browser blocked clipboard access.',
				'Select and copy the command manually.'
			);
		}
	}
</script>

<Dialog
	bind:open
	title="Add compute node"
	description={minted
		? 'Run this command on the worker host. The token works once and is shown only now.'
		: 'Mint a single-use join token for a Linux KVM or macOS Tart worker host.'}
>
	{#if minted}
		<div class="stack g-12">
			<div class="note warn">
				<Icon name="warning" />
				<span>
					Expires {dateTime(minted.token.expires_at)}. Shown once.
				</span>
			</div>
			<div class="cmdbox">
				<div class="cmdbox-head">
					<span class="xs muted">Run on worker host</span>
					<button type="button" class="btn btn-sm cmdbox-copy" onclick={() => void copyCmd()}>
						<Icon name="clipboard" size={14} />Copy command
					</button>
				</div>
				<pre class="cmd join-pre">{joinCmd}</pre>
			</div>
		</div>
	{:else}
		<form id="add-node-form" class="stack g-14" onsubmit={submit}>
			<div class="field">
				<label class="label" for="node-name">
					Suggested name <span class="opt">(optional)</span>
				</label>
				<input
					id="node-name"
					class="input"
					type="text"
					maxlength="64"
					bind:value={suggestedName}
					placeholder="kvm-2 or mac-studio"
				/>
			</div>
			<div class="field">
				<label class="label" for="node-provider">
					Expected provider <span class="opt">(optional)</span>
				</label>
				<select id="node-provider" class="input" bind:value={expectedProvider}>
					<option value="">Any provider</option>
					<option value="libvirt">Linux KVM (libvirt)</option>
					<option value="tart">macOS Apple Silicon (tart)</option>
				</select>
			</div>
			<div class="field">
				<label class="label" for="node-ttl">Expires in (minutes)</label>
				<input
					id="node-ttl"
					class="input num"
					type="number"
					min="1"
					max="1440"
					step="1"
					bind:value={ttlMinutes}
				/>
				<span class="help">Default 15 minutes (1 to 1440).</span>
			</div>
			{#if error}
				<ErrorNote {error} context="Couldn’t create join token" />
			{/if}
		</form>
	{/if}
	{#snippet actions()}
		{#if minted}
			<button type="button" class="btn btn-pri" onclick={() => (open = false)}>Done</button>
		{:else}
			<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
				Cancel
			</button>
			<button type="submit" form="add-node-form" class="btn btn-pri" disabled={busy}>
				{busy ? 'Creating…' : 'Create join token'}
			</button>
		{/if}
	{/snippet}
</Dialog>

<style>
	.join-pre {
		user-select: all;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
</style>
