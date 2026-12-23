<script lang="ts">
	// Machine page: physical USB Wi-Fi adapter passthrough on Linux KVM nodes.
	// Supports attaching (including live hot-plug) and detaching a USB Wi-Fi dongle exclusively
	// to this machine while keeping Secure Boot enabled on Windows and Linux guests.
	import { useQueryClient } from '@tanstack/svelte-query';
	import { api } from '#lib/api/client.js';
	import type { AttachWifiRequest } from '#lib/api/types/AttachWifiRequest.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachineWifiAttachment } from '#lib/api/types/MachineWifiAttachment.js';
	import type { WifiAdapterStatus } from '#lib/api/types/WifiAdapterStatus.js';
	import { attempt } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { capacityQuery, machineWifiQuery } from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { isNodeOffline } from '#lib/domain/nodes.js';
	import type { StatusLook } from '#lib/domain/status.js';
	import Icon from '#lib/ui/Icon.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	let {
		m,
		canUse,
		revealIndex = 7
	}: {
		m: Machine;
		canUse: boolean;
		revealIndex?: number;
	} = $props();

	const qc = useQueryClient();
	const isMac = $derived(m.os === 'mac_os' || m.provider === 'tart');
	const cap = capacityQuery();
	const wifiQ = machineWifiQuery(
		() => m.id,
		() => !m.imported && m.state !== 'archived' && !isMac
	);

	const nodeOffline = $derived(isNodeOffline(cap.data?.nodes, m.node_id));
	const activeJob = $derived(jobs.activeFor(m.id));
	const transientReason = $derived(
		m.state === 'creating'
			? 'Wait for creation to finish.'
			: m.state === 'starting'
				? 'Wait for the machine to finish starting.'
				: m.state === 'stopping'
					? 'Wait for the machine to finish stopping.'
					: m.state === 'deleting'
						? 'Machine is being deleted.'
						: m.state === 'hibernated'
							? 'Resume or stop before changing USB Wi-Fi.'
							: null
	);
	const detachDisabledReason = $derived(
		nodeOffline
			? `Node ${m.node_name} is offline.`
			: transientReason
				? transientReason
				: activeJob
					? 'Wait for the current job to finish.'
					: null
	);
	const attachDisabledReason = $derived(
		detachDisabledReason ??
			(m.state === 'error' || m.state === 'unknown' || m.state === 'paused'
				? 'Start or stop the machine cleanly before attaching USB Wi-Fi.'
				: null)
	);

	const wifi = $derived<MachineWifiAttachment | undefined>(wifiQ.data?.wifi ?? m.wifi);
	const nodeAdapters = $derived<WifiAdapterStatus[]>(wifiQ.data?.node_adapters ?? []);
	const freeAdapters = $derived(
		nodeAdapters.filter((a) => a.available && a.in_use_by_machine_id !== m.id)
	);
	const soleFree = $derived(freeAdapters.length === 1 ? freeAdapters[0] : undefined);
	const busyAdapters = $derived(
		nodeAdapters.filter((a) => !a.available && a.in_use_by_machine_id !== m.id)
	);

	const statusLook = $derived.by((): StatusLook => {
		if (!wifi) return { tone: 'stop', shape: 'square', label: 'Off' };
		if (!wifi.active) return { tone: 'pause', shape: 'bars', label: 'Pending start' };
		return { tone: 'run', shape: 'circle', label: 'Attached' };
	});

	let trayOpen = $state(false);
	let selectedAdapterId = $state('');
	let working = $state(false);

	// Reset inline picker state when navigating between machines.
	let lastMachineId = '';
	$effect(() => {
		const id = m.id;
		if (lastMachineId && lastMachineId !== id) {
			trayOpen = false;
			selectedAdapterId = '';
		}
		lastMachineId = id;
	});

	// Keep the selected adapter valid if live inventory updates while the picker is open.
	$effect(() => {
		if (!trayOpen) return;
		if (freeAdapters.length === 0) {
			selectedAdapterId = '';
			trayOpen = false;
		} else if (!freeAdapters.some((a) => a.adapter.id === selectedAdapterId)) {
			selectedAdapterId = freeAdapters[0]?.adapter.id ?? '';
		}
	});

	function openTray() {
		selectedAdapterId = freeAdapters[0]?.adapter.id ?? '';
		trayOpen = true;
	}

	async function runAttach(machineId: string, machineName: string, req: AttachWifiRequest) {
		if (working) return;
		working = true;
		try {
			const res = await attempt(
				() => api.attachWifi(machineId, req),
				`Couldn’t attach USB Wi-Fi to ${machineName}`,
				() => void runAttach(machineId, machineName, req)
			);
			if (res) {
				qc.setQueryData(keys.machineWifi(machineId), res);
				void qc.invalidateQueries({ queryKey: keys.machine(machineId) });
				void qc.invalidateQueries({ queryKey: keys.machines });
				void qc.invalidateQueries({ queryKey: keys.wifiAdapters });
				trayOpen = false;
				toasts.success(`Attached ${res.wifi?.label ?? 'USB Wi-Fi adapter'} to ${machineName}.`);
			}
		} finally {
			working = false;
		}
	}

	async function doAttach(e: SubmitEvent) {
		e.preventDefault();
		if (working || attachDisabledReason) return;
		const adapterId = selectedAdapterId.trim() || undefined;
		await runAttach(m.id, m.name, adapterId ? { adapter_id: adapterId } : {});
	}

	async function runDetach(machineId: string, machineName: string) {
		if (working) return;
		working = true;
		try {
			const res = await attempt(
				() => api.detachWifi(machineId),
				`Couldn’t detach USB Wi-Fi from ${machineName}`,
				() => void runDetach(machineId, machineName)
			);
			if (res) {
				qc.setQueryData(keys.machineWifi(machineId), res);
				void qc.invalidateQueries({ queryKey: keys.machine(machineId) });
				void qc.invalidateQueries({ queryKey: keys.machines });
				void qc.invalidateQueries({ queryKey: keys.wifiAdapters });
				toasts.success(`Detached USB Wi-Fi adapter from ${machineName}.`);
			}
		} finally {
			working = false;
		}
	}
</script>

<section
	class="card pad stack reveal-rise"
	style="--i:{revealIndex};gap:12px"
	aria-labelledby="wifi-t"
>
	<div class="between">
		<h2 id="wifi-t" class="sec-title">USB Wi-Fi</h2>
		<StatusBadge look={statusLook} />
	</div>

	{#if wifi}
		<div class="wifi-row">
			<span class="wifi-icon" aria-hidden="true"><Icon name="wifi" size={16} /></span>
			<div class="stack g-2 min-0 grow">
				<span class="sm semi wrap-any">{wifi.label}</span>
				<span class="xs muted mono num">
					USB {wifi.adapter_id} · {wifi.vendor_id}:{wifi.product_id}
				</span>
			</div>
			{#if canUse}
				{#if detachDisabledReason}
					<Tip text={detachDisabledReason}>
						<button type="button" class="btn btn-sec btn-sm" disabled>Detach</button>
					</Tip>
				{:else}
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={working}
						onclick={() => runDetach(m.id, m.name)}
					>
						{working ? 'Detaching…' : 'Detach'}
					</button>
				{/if}
			{/if}
		</div>
		<p class="xs muted">
			{m.state === 'running'
				? 'Passed through directly to the guest over USB. Detaching releases it immediately.'
				: 'Attached on next start and refreshed automatically if the USB port re-enumerates.'}
		</p>
	{:else if wifiQ.isError && nodeAdapters.length === 0}
		<div class="between-sm g-8">
			<p class="sm muted">Couldn’t load USB Wi-Fi adapters on {m.node_name}.</p>
			<button type="button" class="btn btn-sec btn-sm" onclick={() => void wifiQ.refetch()}>
				Retry
			</button>
		</div>
	{:else if wifiQ.isPending && nodeAdapters.length === 0}
		<p class="sm muted">Checking USB Wi-Fi adapters on {m.node_name}…</p>
	{:else if nodeAdapters.length === 0}
		<p class="sm muted">
			No USB Wi-Fi adapter detected on {m.node_name}. Plug a USB Wi-Fi dongle into this compute node
			to pass it through.
		</p>
	{:else if freeAdapters.length === 0}
		<p class="sm muted">
			All USB Wi-Fi adapters on {m.node_name} are currently attached to other machines.
		</p>
		<ul class="plain stack g-8" aria-label="In-use USB Wi-Fi adapters">
			{#each busyAdapters as item (item.adapter.id)}
				<li class="wifi-row">
					<span class="wifi-icon" aria-hidden="true"><Icon name="wifi" size={15} /></span>
					<div class="stack g-2 min-0 grow">
						<span class="sm wrap-any">{item.adapter.label}</span>
						<span class="xs muted mono num">
							USB {item.adapter.id} · {item.adapter.vendor_id}:{item.adapter.product_id}
						</span>
					</div>
					<span
						class="chip wifi-chip"
						title={item.in_use_by_machine_name
							? `In use by ${item.in_use_by_machine_name}`
							: undefined}
					>
						{item.in_use_by_machine_name
							? `In use by ${item.in_use_by_machine_name}`
							: item.node_online
								? 'In use'
								: 'Node offline'}
					</span>
				</li>
			{/each}
		</ul>
	{:else}
		<p class="sm muted">
			{soleFree
				? `1 USB Wi-Fi adapter available on ${m.node_name} (${soleFree.adapter.label}).`
				: `${freeAdapters.length} USB Wi-Fi adapters available on ${m.node_name}.`}
		</p>
		{#if canUse}
			{#if trayOpen}
				<form class="stack g-12 tray-in" onsubmit={doAttach}>
					<div class="field">
						<label class="label" for="wifi-adapter-{m.id}">USB Wi-Fi adapter</label>
						<select id="wifi-adapter-{m.id}" class="input" bind:value={selectedAdapterId}>
							{#each freeAdapters as item (item.adapter.id)}
								<option value={item.adapter.id}>
									{item.adapter.label} (USB {item.adapter.id} · {item.adapter.vendor_id}:{item
										.adapter.product_id})
								</option>
							{/each}
						</select>
						<span class="help">
							{m.state === 'running'
								? 'Hot-plugs immediately without restarting. Guests see a hardware Wi-Fi adapter with Secure Boot intact.'
								: 'Takes effect the next time the machine starts.'}
						</span>
					</div>
					<div class="row g-8">
						<button
							type="submit"
							class="btn btn-sec btn-sm"
							disabled={working || !selectedAdapterId || !!attachDisabledReason}
						>
							{working ? 'Attaching…' : 'Attach adapter'}
						</button>
						<button
							type="button"
							class="btn btn-gh btn-sm"
							disabled={working}
							onclick={() => (trayOpen = false)}
						>
							Cancel
						</button>
					</div>
				</form>
			{:else}
				<div class="row g-8">
					{#if attachDisabledReason}
						<Tip text={attachDisabledReason}>
							<button type="button" class="btn btn-sec btn-sm" disabled>
								{soleFree ? 'Attach Wi-Fi' : 'Attach adapter…'}
							</button>
						</Tip>
					{:else if soleFree}
						<button
							type="button"
							class="btn btn-sec btn-sm"
							disabled={working}
							onclick={() => runAttach(m.id, m.name, { adapter_id: soleFree.adapter.id })}
						>
							{working ? 'Attaching…' : 'Attach Wi-Fi'}
						</button>
					{:else}
						<button type="button" class="btn btn-sec btn-sm" onclick={openTray}>
							Attach adapter…
						</button>
					{/if}
				</div>
			{/if}
		{/if}
	{/if}
</section>

<style>
	.wifi-row {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 10px;
		padding: 10px 12px;
		border: 1px solid var(--border);
		border-radius: var(--radius-sm);
		background: var(--muted);
	}
	.wifi-icon {
		display: inline-flex;
		flex-shrink: 0;
	}
	.wifi-chip {
		display: block;
		max-width: 100%;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
</style>
