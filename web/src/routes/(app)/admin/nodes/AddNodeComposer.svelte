<script lang="ts">
	// Inline Add Node composer: mints a single-use join token (`POST /api/nodes/join-tokens`)
	// and shows the copyable `lab-node join <url> --token ...` command.
	import { nodesApi } from '#lib/api/nodes.js';
	import type { CreateJoinTokenResponse } from '#lib/api/types/CreateJoinTokenResponse.js';
	import { refresh } from '#lib/data/actions.js';
	import { keys } from '#lib/data/query.js';
	import { dateTime } from '#lib/domain/format.js';
	import { buildJoinCommand } from '#lib/domain/nodes.js';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import NodeSetupGuide from './NodeSetupGuide.svelte';

	type ExpectedProvider = '' | 'libvirt' | 'tart';
	type TtlPreset = '15' | '60' | '1440' | 'custom';

	const PROVIDER_OPTIONS: { value: ExpectedProvider; label: string }[] = [
		{ value: '', label: 'Any' },
		{ value: 'libvirt', label: 'Linux KVM' },
		{ value: 'tart', label: 'macOS Tart' }
	];

	const TTL_OPTIONS: { value: TtlPreset; label: string }[] = [
		{ value: '15', label: '15m' },
		{ value: '60', label: '1h' },
		{ value: '1440', label: '24h' },
		{ value: 'custom', label: 'Custom' }
	];

	let { onclose }: { onclose: () => void } = $props();

	let suggestedName = $state('');
	let expectedProvider = $state<ExpectedProvider>('');
	let ttlPreset = $state<TtlPreset>('15');
	let customTtl = $state(15);
	let busy = $state(false);
	let error = $state<unknown>(null);
	let minted = $state<CreateJoinTokenResponse | null>(null);
	let prereqsOpen = $state(false);

	const effectiveTtl = $derived(
		ttlPreset === 'custom'
			? Math.max(1, Math.min(1440, Math.round(Number.isFinite(customTtl) ? customTtl : 15)))
			: Number(ttlPreset)
	);

	const joinCmd = $derived(
		minted
			? buildJoinCommand(
					typeof window !== 'undefined' ? window.location.origin : 'https://testlab.example.com',
					minted.secret
				)
			: ''
	);

	function handleTtlPresetChange(next: TtlPreset) {
		if (next !== 'custom') {
			customTtl = Number(next);
		}
	}

	function resetForm() {
		suggestedName = '';
		expectedProvider = '';
		ttlPreset = '15';
		customTtl = 15;
		error = null;
		minted = null;
	}

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		busy = true;
		error = null;
		try {
			minted = await nodesApi.createJoinToken({
				...(suggestedName.trim() ? { suggested_name: suggestedName.trim() } : {}),
				...(expectedProvider ? { expected_provider: expectedProvider } : {}),
				ttl_minutes: effectiveTtl
			});
			void refresh(keys.joinTokens);
			void refresh(['audit']);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<section class="card pad stack g-14 tray-in" aria-labelledby="add-node-title">
	<div class="composer-head">
		<div class="min-0">
			<h2 id="add-node-title" class="sec-title">Add compute node</h2>
			<p class="sm muted" style="margin-top:2px">
				{minted
					? 'Run this command on the worker host. The token works once and is shown only now.'
					: 'Mint a single-use join token for a Linux KVM or macOS Tart worker host.'}
			</p>
		</div>
		<button
			type="button"
			class="btn btn-gh btn-sm btn-icon close-btn"
			aria-label="Close add node form"
			disabled={busy}
			onclick={onclose}
		>
			<Icon name="x" size={16} />
		</button>
	</div>

	{#if minted}
		<div class="stack g-12 tray-in">
			<div class="note warn">
				<Icon name="warning" />
				<span>
					Expires {dateTime(minted.token.expires_at)}. Shown once.
				</span>
			</div>
			<div class="cmdbox">
				<div class="cmdbox-head">
					<span>Run on worker host</span>
					<CopyButton
						text={joinCmd}
						toastLabel="Join command"
						label="Copy command"
						class="btn btn-sm cmdbox-copy"
					/>
				</div>
				<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
				<pre
					class="cmd join-pre"
					tabindex="0"
					role="region"
					aria-label="Node join command">{joinCmd}</pre>
			</div>
			<div class="row g-8">
				<button type="button" class="btn btn-pri" onclick={onclose}>Done</button>
				<button type="button" class="btn btn-sec" onclick={resetForm}>Mint another</button>
			</div>
		</div>
	{:else}
		<form class="stack g-14" onsubmit={submit}>
			<div class="composer-grid">
				<div class="field min-0">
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

				<div class="field min-0">
					<span class="label">
						Expected provider <span class="opt">(optional)</span>
					</span>
					<Segmented
						bind:value={expectedProvider}
						options={PROVIDER_OPTIONS}
						label="Expected provider"
						wrap
					/>
				</div>

				<div class="field min-0">
					<span class="label">Expires in</span>
					<Segmented
						bind:value={ttlPreset}
						options={TTL_OPTIONS}
						label="Token lifetime"
						wrap
						onchange={handleTtlPresetChange}
					/>
					{#if ttlPreset === 'custom'}
						<div class="field custom-ttl tray-in">
							<label class="label" for="node-ttl">Custom expiry (minutes)</label>
							<input
								id="node-ttl"
								class="input num"
								type="number"
								min="1"
								max="1440"
								step="1"
								required
								bind:value={customTtl}
							/>
							<span class="help">1 to 1440 minutes (24 hours).</span>
						</div>
					{/if}
				</div>
			</div>

			{#if error}
				<ErrorNote {error} context="Couldn’t create join token" />
			{/if}

			<div class="row g-8">
				<button type="submit" class="btn btn-pri" disabled={busy}>
					{busy ? 'Creating…' : 'Create join token'}
				</button>
				<button type="button" class="btn btn-gh" disabled={busy} onclick={onclose}>Cancel</button>
			</div>
		</form>
	{/if}

	<div class="divider-top stack g-10">
		<div class="between g-8">
			<button
				type="button"
				class="disclosure-btn"
				aria-expanded={prereqsOpen}
				onclick={() => (prereqsOpen = !prereqsOpen)}
			>
				<span>Host prerequisites &amp; packages</span>
				<Icon name="chevronDown" size={14} />
			</button>
			<span class="xs muted">
				Distro install commands, services, and <code class="mono">lab-node doctor</code>.
			</span>
		</div>
		{#if prereqsOpen}
			<NodeSetupGuide providerHint={expectedProvider} embedded />
		{/if}
	</div>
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
		grid-template-columns: repeat(auto-fit, minmax(min(270px, 100%), 1fr));
		gap: 14px 20px;
		align-items: start;
	}
	.custom-ttl {
		margin-top: 6px;
		max-width: 220px;
	}
	.join-pre {
		user-select: all;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
</style>
