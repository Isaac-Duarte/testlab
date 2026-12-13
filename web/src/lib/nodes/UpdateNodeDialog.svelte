<script lang="ts">
	// Confirmation dialog for single-node (`POST /api/nodes/{id}/update`) or rolling fleet
	// (`POST /api/nodes/updates/rollout`) worker updates.
	import { untrack } from 'svelte';
	import { nodesApi } from '#lib/api/nodes.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import type { NodeUpdateDrainMode } from '#lib/api/types/NodeUpdateDrainMode.js';
	import { refresh } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { plural } from '#lib/domain/format.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';

	let {
		open = $bindable(false),
		mode,
		node = null,
		eligibleNodes = [],
		pinnedCount = 0,
		runningVms = 0,
		controllerVersion,
		defaultDrainMode = 'auto',
		retryFailed = false
	}: {
		open?: boolean;
		mode: 'single' | 'fleet';
		node?: NodeInfo | null;
		eligibleNodes?: NodeInfo[];
		pinnedCount?: number;
		runningVms?: number;
		controllerVersion: string;
		defaultDrainMode?: NodeUpdateDrainMode;
		retryFailed?: boolean;
	} = $props();

	let drainMode = $state<NodeUpdateDrainMode>('auto');
	let forcePinned = $state(false);
	let forceDisconnectConsoles = $state(false);
	let busy = $state(false);
	let error = $state<unknown>(null);

	const isKvmSingle = $derived(mode === 'single' && node?.provider === 'libvirt');
	const isTartSingle = $derived(mode === 'single' && node?.provider === 'tart');
	const allowQuiesce = $derived(
		mode === 'single'
			? !isTartSingle
			: eligibleNodes.length > 0 && eligibleNodes.every((n) => n.provider === 'libvirt')
	);
	const canHibernate = $derived(
		mode === 'single'
			? (node?.capabilities.hibernate ?? false)
			: eligibleNodes.some((n) => n.capabilities.hibernate)
	);
	const isPinnedSingle = $derived(mode === 'single' && node?.update_policy === 'pinned');

	const title = $derived(
		mode === 'single'
			? node
				? `Update ${node.name}?`
				: 'Update node?'
			: `Update ${plural(eligibleNodes.length, 'node')}?`
	);
	const description = $derived(
		mode === 'single'
			? `Downloads, verifies, and applies v${controllerVersion}. Rolls back automatically if health checks fail.`
			: `Starts a rolling update to v${controllerVersion}. Pinned nodes are skipped.`
	);

	$effect(() => {
		if (open) {
			untrack(() => {
				const preferred = defaultDrainMode;
				drainMode = !allowQuiesce && preferred === 'quiesce' ? 'auto' : preferred;
				forcePinned = false;
				forceDisconnectConsoles = false;
				error = null;
			});
		}
	});

	async function submit(e: SubmitEvent) {
		e.preventDefault();
		if (busy) return;
		if (mode === 'single') {
			if (!node) return;
			if (isPinnedSingle && !forcePinned) return;
			const targetNode = node;
			const req = {
				drain_mode: drainMode,
				...(forcePinned ? { force_pinned: true } : {}),
				...(isKvmSingle && forceDisconnectConsoles ? { force_disconnect_consoles: true } : {}),
				...(retryFailed ? { retry_failed: true } : {})
			};
			busy = true;
			error = null;
			try {
				const job = await nodesApi.triggerNodeUpdate(targetNode.id, req);
				jobs.track(job, {
					running: `Updating ${targetNode.name}`,
					done: `${targetNode.name} updated to v${controllerVersion}`,
					failed: `Couldn’t update ${targetNode.name}`
				});
				open = false;
				void refresh(keys.nodes);
				void refresh(keys.nodeUpdatePolicy);
			} catch (err) {
				error = err;
			} finally {
				busy = false;
			}
			return;
		}

		if (eligibleNodes.length === 0) return;
		const ids = eligibleNodes.map((n) => n.id);
		busy = true;
		error = null;
		try {
			await nodesApi.startNodeRollout({
				node_ids: ids,
				drain_mode: drainMode
			});
			open = false;
			toasts.success(
				`Started rolling update for ${plural(ids.length, 'node')}`,
				`Target version v${controllerVersion}.`
			);
			void refresh(keys.nodes);
			void refresh(keys.nodeUpdatePolicy);
		} catch (err) {
			error = err;
		} finally {
			busy = false;
		}
	}
</script>

<Dialog bind:open {title} {description}>
	<form id="update-node-form" class="stack g-14" onsubmit={submit}>
		{#if mode === 'single' && node}
			<div class="summary-box stack g-6">
				<div class="between-sm sm">
					<span class="muted">Version</span>
					<span class="mono semi">
						{node.version ? `v${node.version}` : 'unknown'} → v{controllerVersion}
					</span>
				</div>
				<div class="between-sm sm">
					<span class="muted">Running machines</span>
					<span class="num">{plural(runningVms, 'machine')}</span>
				</div>
				<p class="xs muted">
					{#if isTartSingle}
						Running macOS machines do not survive worker restarts; drain waits until idle unless
						stop or hibernate is selected.
					{:else}
						Running KVM machines stay up while the worker restarts.
					{/if}
				</p>
			</div>

			{#if isPinnedSingle}
				<div class="note warn">
					<Icon name="warning" size={16} />
					<div class="stack g-4 min-0">
						<span class="semi">This node is pinned.</span>
						{#if node.update_hold_reason}
							<span class="wrap-any">Reason: {node.update_hold_reason}</span>
						{/if}
					</div>
				</div>
				<label class="check">
					<input type="checkbox" bind:checked={forcePinned} />
					<span>
						<span class="label">Update pinned node anyway</span>
						<span class="help">Overrides the pin for this one-time update.</span>
					</span>
				</label>
			{/if}
		{:else}
			<div class="summary-box stack g-8">
				<span class="xs semi muted">Nodes to update ({eligibleNodes.length})</span>
				<ul class="plain stack g-4">
					{#each eligibleNodes as n (n.id)}
						<li class="between-sm sm">
							<span class="semi wrap-any min-0">{n.name}</span>
							<span class="xs mono muted nowrap">
								{n.version ? `v${n.version}` : 'unknown'} → v{controllerVersion}
							</span>
						</li>
					{/each}
				</ul>
				{#if pinnedCount > 0}
					<p class="xs muted">
						{plural(pinnedCount, 'pinned node')} will be skipped.
					</p>
				{/if}
			</div>
		{/if}

		<div class="field">
			<label class="label" for="upd-drain-mode">Drain behavior</label>
			<select id="upd-drain-mode" class="input" bind:value={drainMode}>
				<option value="auto">
					{isTartSingle
						? 'Automatic (wait until idle)'
						: isKvmSingle
							? 'Automatic (quiesce connections)'
							: 'Automatic (provider default)'}
				</option>
				{#if allowQuiesce}
					<option value="quiesce">Quiesce connections (keep KVM VMs running)</option>
				{/if}
				<option value="wait_idle">Wait until idle (0 running VMs)</option>
				{#if canHibernate}
					<option value="hibernate_vms">Hibernate running VMs and resume after</option>
				{/if}
				<option value="stop_vms">Stop running VMs before restarting</option>
			</select>
		</div>

		{#if isKvmSingle}
			<label class="check">
				<input type="checkbox" bind:checked={forceDisconnectConsoles} />
				<span>
					<span class="label">Disconnect active browser consoles</span>
					<span class="help">Proceed without waiting for open console sessions to close.</span>
				</span>
			</label>
		{/if}

		{#if error}
			<ErrorNote {error} context="Couldn’t start update" />
		{/if}
	</form>

	{#snippet actions()}
		<button type="button" class="btn btn-gh" disabled={busy} onclick={() => (open = false)}>
			Cancel
		</button>
		<button
			type="submit"
			form="update-node-form"
			class="btn btn-pri"
			disabled={busy ||
				(mode === 'single'
					? !node || (isPinnedSingle && !forcePinned)
					: eligibleNodes.length === 0)}
		>
			{busy
				? 'Starting…'
				: mode === 'single'
					? retryFailed
						? 'Retry update'
						: 'Start update'
					: `Update ${plural(eligibleNodes.length, 'node')}`}
		</button>
	{/snippet}
</Dialog>

<style>
	.summary-box {
		padding: 12px 14px;
		border-radius: var(--radius-md);
		background: var(--muted);
		border: 1px solid var(--border);
	}
</style>
