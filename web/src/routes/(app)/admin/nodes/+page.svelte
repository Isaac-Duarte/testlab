<script lang="ts">
	// Multi-node fleet management workspace (`/admin/nodes`):
	// Two top-level tabs (`?tab=nodes` default, `?tab=updates` for global update policy,
	// controller-hosted signed releases, and rollout/update history).
	import { Tabs } from 'bits-ui';
	import { tick } from 'svelte';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { nodesApi } from '#lib/api/nodes.js';
	import type { DrainNodeVmsAction } from '#lib/api/types/DrainNodeVmsAction.js';
	import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
	import type { NodeJoinTokenInfo } from '#lib/api/types/NodeJoinTokenInfo.js';
	import { attempt, refresh } from '#lib/data/actions.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import {
		getSession,
		imagesQuery,
		joinTokensQuery,
		machinesQuery,
		nodesQuery,
		nodeUpdatePolicyQuery
	} from '#lib/data/queries.svelte.js';
	import { keys } from '#lib/data/query.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { formatRamDisplay, meterLevel, nodeRam } from '#lib/domain/capacity.js';
	import {
		ago,
		dateTime,
		diskSize,
		formatCpuPct,
		formatDurationShort,
		formatLoadAvg,
		formatThroughput,
		gb,
		plural,
		utcTitle
	} from '#lib/domain/format.js';
	import {
		enabledCapabilities,
		formatVersionChip,
		isNodeUpdating,
		joinTokenState,
		manualUpgradeCommand,
		nodeStatusLook,
		osLabelShort,
		resolveCachedImageName,
		rolloutStateLook,
		versionStatusLook,
		versionStatusShape
	} from '#lib/domain/nodes.js';
	import FleetTopology from '#lib/nodes/FleetTopology.svelte';
	import NodeReleasesSection from '#lib/nodes/NodeReleasesSection.svelte';
	import NodeUpdateHistorySection from '#lib/nodes/NodeUpdateHistorySection.svelte';
	import NodeUpdatePolicySection from '#lib/nodes/NodeUpdatePolicySection.svelte';
	import NodeUpdateTray from '#lib/nodes/NodeUpdateTray.svelte';
	import UpdateNodeDialog from '#lib/nodes/UpdateNodeDialog.svelte';
	import CopyButton from '#lib/ui/CopyButton.svelte';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Menu from '#lib/ui/Menu.svelte';
	import type { MenuItem } from '#lib/ui/menu.js';
	import Meter from '#lib/ui/Meter.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import StatusShape from '#lib/ui/StatusShape.svelte';
	import AddNodeComposer from './AddNodeComposer.svelte';
	import EditNodeDialog from './EditNodeDialog.svelte';
	import NodeDoctorTray from './NodeDoctorTray.svelte';
	import NodePerfTray from './NodePerfTray.svelte';
	import NodeSetupGuide from './NodeSetupGuide.svelte';
	import WarmCacheTray from './WarmCacheTray.svelte';

	const session = getSession();
	const nodes = nodesQuery(() => session.canManageInfra);
	const updateOverview = nodeUpdatePolicyQuery(() => session.canManageInfra);
	const joinTokens = joinTokensQuery(() => session.canManageInfra);
	const machines = machinesQuery();
	const images = imagesQuery();

	type NodesTab = 'nodes' | 'updates';
	const tab = $derived<NodesTab>(
		page.url.searchParams.get('tab') === 'updates' ? 'updates' : 'nodes'
	);

	function setTab(next: NodesTab) {
		if (next === tab) return;
		const u = new URL(page.url.href);
		if (next === 'nodes') u.searchParams.delete('tab');
		else u.searchParams.set('tab', next);
		void goto(u, { replace: true, reset: false });
	}

	let addOpen = $state(false);
	let composerAnchor = $state.raw<HTMLDivElement | null>(null);
	let guideOpen = $state(false);
	let guideAnchor = $state.raw<HTMLDivElement | null>(null);
	let editingNode = $state<NodeInfo | null>(null);
	let editOpen = $state(false);
	let warmingNodeId = $state<string | null>(null);
	let doctorNodeId = $state<string | null>(null);
	let evictingNodeId = $state<string | null>(null);

	let updateDialogOpen = $state(false);
	let updateDialogMode = $state<'single' | 'fleet'>('single');
	let updateDialogNode = $state<NodeInfo | null>(null);
	let updateDialogRetry = $state(false);
	let rolloutActionBusy = $state<'pause' | 'resume' | 'cancel' | null>(null);

	let drainTarget = $state<NodeInfo | null>(null);
	let drainAction = $state<DrainNodeVmsAction>('stop');
	let drainForce = $state(false);

	let revokeTarget = $state<NodeInfo | null>(null);
	let removeTarget = $state<NodeInfo | null>(null);
	let removeForce = $state(false);
	let actionBusy = $state(false);
	let expandedCache = $state<Record<string, boolean>>({});
	let expandedPerf = $state<Record<string, boolean>>({});

	const lvl = (l: 'ok' | 'warn' | 'err') => (l === 'ok' ? 'used' : l);

	const controllerVersion = $derived(updateOverview.data?.controller_version ?? '');
	const activeRollout = $derived(
		updateOverview.data?.rollout &&
			(updateOverview.data.rollout.state === 'running' ||
				updateOverview.data.rollout.state === 'paused')
			? updateOverview.data.rollout
			: undefined
	);
	const outdatedNodes = $derived(
		(nodes.data ?? []).filter(
			(n) => n.version_status === 'update_available' || n.version_status === 'incompatible'
		)
	);
	const eligibleRolloutNodes = $derived(
		outdatedNodes.filter(
			(n) =>
				n.status === 'online' &&
				n.capabilities.remote_update &&
				n.update_policy !== 'pinned' &&
				!isNodeUpdating(n.update_state)
		)
	);
	const pinnedOutdatedCount = $derived(
		outdatedNodes.filter((n) => n.update_policy === 'pinned').length
	);
	const showFleetBanner = $derived(!!activeRollout || outdatedNodes.length > 0);
	const rolloutDoneCount = $derived(
		activeRollout
			? activeRollout.completed_node_ids.length + activeRollout.skipped_node_ids.length
			: 0
	);
	const rolloutTotalCount = $derived(activeRollout ? activeRollout.node_ids.length : 0);
	const rolloutRatio = $derived(
		rolloutTotalCount > 0 ? rolloutDoneCount / rolloutTotalCount : null
	);

	function nodeDisplayName(nodeId: string | undefined): string {
		if (!nodeId) return '';
		return (nodes.data ?? []).find((n) => n.id === nodeId)?.name ?? nodeId;
	}

	function openSingleUpdate(n: NodeInfo, retry = false) {
		updateDialogMode = 'single';
		updateDialogNode = n;
		updateDialogRetry = retry;
		updateDialogOpen = true;
	}

	function openFleetUpdate() {
		updateDialogMode = 'fleet';
		updateDialogNode = null;
		updateDialogRetry = false;
		updateDialogOpen = true;
	}

	async function runBannerRolloutAction(action: 'pause' | 'resume' | 'cancel') {
		if (rolloutActionBusy) return;
		rolloutActionBusy = action;
		const fn =
			action === 'pause'
				? () => nodesApi.pauseNodeRollout()
				: action === 'resume'
					? () => nodesApi.resumeNodeRollout()
					: () => nodesApi.cancelNodeRollout();
		const res = await attempt(fn, `Couldn’t ${action} fleet rollout`);
		rolloutActionBusy = null;
		if (res) {
			toasts.success(
				action === 'pause'
					? 'Fleet rollout paused'
					: action === 'resume'
						? 'Fleet rollout resumed'
						: 'Fleet rollout cancelled'
			);
			void refresh(keys.nodeUpdatePolicy);
			void refresh(keys.nodes);
		}
	}

	async function openAddComposer() {
		if (tab !== 'nodes') setTab('nodes');
		guideOpen = false;
		addOpen = true;
		await tick();
		const reduced =
			typeof window !== 'undefined' &&
			window.matchMedia('(prefers-reduced-motion: reduce)').matches;
		composerAnchor?.scrollIntoView({ behavior: reduced ? 'auto' : 'smooth', block: 'nearest' });
	}

	async function openSetupGuide() {
		if (tab !== 'nodes') setTab('nodes');
		guideOpen = true;
		await tick();
		const reduced =
			typeof window !== 'undefined' &&
			window.matchMedia('(prefers-reduced-motion: reduce)').matches;
		guideAnchor?.scrollIntoView({ behavior: reduced ? 'auto' : 'smooth', block: 'nearest' });
	}

	function pendingForNode(nodeId: string): number {
		return (machines.data ?? [])
			.filter((m) => m.node_id === nodeId && (m.state === 'creating' || m.state === 'starting'))
			.reduce((sum, m) => sum + m.resources.memory_mib, 0);
	}

	function vmCountForNode(nodeId: string): number {
		return (machines.data ?? []).filter((m) => m.node_id === nodeId && m.state !== 'archived')
			.length;
	}

	function runningVmCountForNode(n: NodeInfo): number {
		if (n.status === 'online' && n.capacity) return n.capacity.running_vms;
		return (machines.data ?? []).filter(
			(m) =>
				m.node_id === n.id &&
				(m.state === 'running' || m.state === 'starting' || m.state === 'creating')
		).length;
	}

	async function toggleDrain(n: NodeInfo) {
		const next = !n.draining;
		const res = await attempt(
			() => nodesApi.update(n.id, { draining: next }),
			`Couldn’t ${next ? 'drain' : 'undrain'} ${n.name}`
		);
		if (res) {
			toasts.success(next ? `${n.name} is draining` : `${n.name} resumed scheduling`);
			void refresh(keys.nodes);
			void refresh(keys.capacity);
		}
	}

	async function confirmDrainVms() {
		const n = drainTarget;
		if (!n) return;
		actionBusy = true;
		const res = await attempt(
			() =>
				nodesApi.drainVms(n.id, {
					action: drainAction,
					force: drainAction === 'stop' && drainForce
				}),
			`Couldn’t drain machines on ${n.name}`
		);
		actionBusy = false;
		if (res) {
			drainTarget = null;
			toasts.success(
				`Started ${drainAction === 'hibernate' ? 'hibernating' : 'stopping'} ${res.jobs.length} ${res.jobs.length === 1 ? 'machine' : 'machines'} on ${n.name}`
			);
			void refresh(keys.nodes);
			void refresh(keys.machines);
		}
	}

	async function confirmRevoke() {
		const n = revokeTarget;
		if (!n) return;
		actionBusy = true;
		const res = await attempt(() => nodesApi.revoke(n.id), `Couldn’t revoke ${n.name}`);
		actionBusy = false;
		if (res) {
			revokeTarget = null;
			toasts.success(`Revoked credentials for ${n.name}`, 'Active connection closed.');
			void refresh(keys.nodes);
			void refresh(keys.capacity);
		}
	}

	async function confirmRemove() {
		const n = removeTarget;
		if (!n) return;
		actionBusy = true;
		const ok = await attempt(async () => {
			await nodesApi.delete(n.id, removeForce);
			return true;
		}, `Couldn’t remove ${n.name}`);
		actionBusy = false;
		if (ok) {
			removeTarget = null;
			removeForce = false;
			toasts.success(`Removed ${n.name}`);
			void refresh(keys.nodes);
			void refresh(keys.capacity);
		}
	}

	async function revokeJoinToken(tok: NodeJoinTokenInfo) {
		const ok = await attempt(async () => {
			await nodesApi.deleteJoinToken(tok.id);
			return true;
		}, 'Couldn’t revoke join token');
		if (ok) {
			toasts.success('Join token revoked');
			void refresh(keys.joinTokens);
		}
	}

	async function evictUnusedCache(n: NodeInfo) {
		if (evictingNodeId) return;
		evictingNodeId = n.id;
		const res = await attempt(
			() => nodesApi.evictCache(n.id, { sha256s: [], all_unused: true }),
			`Couldn’t evict cache on ${n.name}`
		);
		evictingNodeId = null;
		if (res) {
			if (res.evicted.length === 0) {
				toasts.success(
					`Nothing unused to evict on ${n.name}`,
					res.skipped_in_use.length > 0
						? `${plural(res.skipped_in_use.length, 'cached item')} still in use by active VMs.`
						: undefined
				);
			} else {
				toasts.success(
					`Evicted ${plural(res.evicted.length, 'cached item')} on ${n.name}`,
					res.freed_bytes > 0 ? `Freed ${diskSize(res.freed_bytes)}.` : undefined
				);
			}
			void refresh(keys.nodes);
			void refresh(keys.capacity);
		}
	}

	function connectedUptime(iso: string | undefined, nowMs: number): string {
		if (!iso) return '';
		const started = Date.parse(iso);
		if (!Number.isFinite(started)) return '';
		return formatDurationShort(Math.max(0, (nowMs - started) / 1000));
	}

	function canTriggerUpdate(n: NodeInfo): boolean {
		return (
			n.status === 'online' &&
			n.capabilities.remote_update &&
			!isNodeUpdating(n.update_state) &&
			(n.version_status === 'update_available' || n.version_status === 'incompatible')
		);
	}

	function nodeMenu(n: NodeInfo): MenuItem[] {
		const online = n.status === 'online';
		const updating = isNodeUpdating(n.update_state);
		return [
			{
				label: 'Edit settings…',
				run: () => {
					editingNode = n;
					editOpen = true;
				}
			},
			...(canTriggerUpdate(n)
				? [
						{
							label: 'Update worker…',
							aside: controllerVersion ? `v${controllerVersion}` : undefined,
							run: () => openSingleUpdate(n, false)
						}
					]
				: []),
			{
				label: doctorNodeId === n.id ? 'Hide diagnostics' : 'Diagnostics',
				aside: 'remote checks',
				disabled: !online,
				run: () => {
					doctorNodeId = doctorNodeId === n.id ? null : n.id;
				}
			},
			{
				label: n.draining ? 'Undrain node' : 'Drain node',
				aside: n.draining ? 'allow new VMs' : 'block new VMs',
				disabled: updating,
				run: () => void toggleDrain(n)
			},
			{
				label: 'Drain running VMs…',
				aside: 'stop or hibernate',
				disabled: !online || updating,
				run: () => {
					drainTarget = n;
					drainAction = 'stop';
					drainForce = false;
				}
			},
			{
				label: warmingNodeId === n.id ? 'Hide warm cache' : 'Warm image cache',
				disabled: !online || updating,
				run: () => {
					warmingNodeId = warmingNodeId === n.id ? null : n.id;
				}
			},
			{
				label: 'Revoke node token…',
				aside: 'disconnects WS',
				red: true,
				sep: true,
				run: () => (revokeTarget = n)
			},
			{
				label: 'Remove node…',
				red: true,
				run: () => {
					removeForce = false;
					removeTarget = n;
				}
			}
		];
	}
</script>

<svelte:head><title>Nodes · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div class="min-0">
			<h1>Compute nodes</h1>
			<p class="lead">Connected KVM and Tart workers, capacity, updates, and join tokens.</p>
		</div>
		{#if session.canManageInfra && tab === 'nodes' && (!addOpen || !guideOpen)}
			<div class="row g-8">
				{#if !guideOpen}
					<button type="button" class="btn btn-sec" onclick={() => void openSetupGuide()}>
						<Icon name="terminal" size={16} />Setup guide
					</button>
				{/if}
				{#if !addOpen}
					<button type="button" class="btn btn-pri" onclick={() => void openAddComposer()}>
						<Icon name="plus" size={16} />Add node
					</button>
				{/if}
			</div>
		{/if}
	</div>

	{#if !session.canManageInfra}
		<div class="note info">
			<span>Admins and operators only. Ask an admin to manage compute nodes.</span>
		</div>
	{:else}
		<div class="nodes-tabs">
			<Tabs.Root value={tab} onValueChange={(v) => setTab(v as NodesTab)}>
				<Tabs.List class="tabs" aria-label="Compute node sections">
					<Tabs.Trigger class="tab" value="nodes">
						Nodes{#if nodes.data}<span class="count">{nodes.data.length}</span>{/if}
					</Tabs.Trigger>
					<Tabs.Trigger class="tab" value="updates">
						Updates{#if outdatedNodes.length > 0}<span class="count">
								{outdatedNodes.length}
							</span>{/if}
					</Tabs.Trigger>
				</Tabs.List>

				<Tabs.Content value="nodes" class="tab-panel">
					<div class="stack g-16">
						{#if guideOpen}
							<div bind:this={guideAnchor}>
								<NodeSetupGuide onclose={() => (guideOpen = false)} />
							</div>
						{/if}
						{#if addOpen}
							<div bind:this={composerAnchor}>
								<AddNodeComposer onclose={() => (addOpen = false)} />
							</div>
						{/if}

						{#if showFleetBanner}
							{#if activeRollout?.state === 'paused'}
								<div
									class="note bad rollout-banner"
									role="region"
									aria-label="Fleet rollout paused"
								>
									<Icon name="warning" size={16} />
									<div class="stack g-6 min-0" style="flex:1 1 240px">
										<div class="between">
											<div class="row g-8 min-0">
												<span class="semi">
													Fleet rollout paused{activeRollout.failed_node_id
														? ` on ${nodeDisplayName(activeRollout.failed_node_id)}`
														: ''}
												</span>
												<span class="chip mono">v{activeRollout.target_version}</span>
											</div>
											<div class="row g-6">
												<button
													type="button"
													class="btn btn-sec btn-sm"
													disabled={rolloutActionBusy !== null}
													onclick={() => void runBannerRolloutAction('resume')}
												>
													{rolloutActionBusy === 'resume' ? 'Resuming…' : 'Resume'}
												</button>
												<button
													type="button"
													class="btn btn-gh btn-sm"
													onclick={() => setTab('updates')}
												>
													Inspect
												</button>
											</div>
										</div>
										{#if activeRollout.last_error?.message || activeRollout.pause_reason}
											<p class="xs wrap-any">
												{activeRollout.last_error?.message ?? activeRollout.pause_reason}
											</p>
										{/if}
									</div>
								</div>
							{:else if activeRollout?.state === 'running'}
								<section class="card pad stack g-10" aria-label="Active fleet update rollout">
									<div class="between">
										<div class="row g-8 min-0">
											<StatusBadge look={rolloutStateLook('running')} />
											<span class="sm semi">Updating fleet to v{activeRollout.target_version}</span>
											<span class="xs muted num">
												{rolloutDoneCount} of {plural(rolloutTotalCount, 'node')}
											</span>
										</div>
										<div class="row g-6">
											<button
												type="button"
												class="btn btn-sec btn-sm"
												disabled={rolloutActionBusy !== null}
												onclick={() => void runBannerRolloutAction('pause')}
											>
												{rolloutActionBusy === 'pause' ? 'Pausing…' : 'Pause'}
											</button>
											<button
												type="button"
												class="btn btn-red btn-sm"
												disabled={rolloutActionBusy !== null}
												onclick={() => void runBannerRolloutAction('cancel')}
											>
												{rolloutActionBusy === 'cancel' ? 'Cancelling…' : 'Cancel'}
											</button>
										</div>
									</div>
									<Progress
										value={rolloutRatio}
										label="Fleet rollout progress ({rolloutDoneCount} of {rolloutTotalCount})"
									/>
								</section>
							{:else if outdatedNodes.length > 0}
								<section class="card pad between" aria-label="Available node updates">
									<div class="stack g-2 min-0">
										<span class="sm semi">
											{plural(outdatedNodes.length, 'node')} behind{controllerVersion
												? ` controller v${controllerVersion}`
												: ''}
										</span>
										<span class="xs muted">
											{#if eligibleRolloutNodes.length > 0}
												{plural(eligibleRolloutNodes.length, 'node')} ready for rolling remote update.{pinnedOutdatedCount >
												0
													? ` ${plural(pinnedOutdatedCount, 'pinned node')} skipped.`
													: ''}
											{:else}
												Update manually on the worker host or unpin nodes to roll forward.
											{/if}
										</span>
									</div>
									<div class="row g-8">
										<button
											type="button"
											class="btn btn-gh btn-sm"
											onclick={() => setTab('updates')}
										>
											Policy
										</button>
										{#if eligibleRolloutNodes.length > 0}
											<button type="button" class="btn btn-sec btn-sm" onclick={openFleetUpdate}>
												Update all
											</button>
										{/if}
									</div>
								</section>
							{/if}
						{/if}

						{#if nodes.isPending}
							<div class="stack g-14" aria-busy="true">
								<Skeleton h="160px" r="10px" />
								<Skeleton h="160px" r="10px" />
							</div>
						{:else if nodes.isError}
							<ErrorNote
								error={nodes.error}
								context="Couldn’t load compute nodes"
								onretry={() => nodes.refetch()}
							/>
						{:else if !nodes.data || nodes.data.length === 0}
							<section class="card pad stack g-12" style="align-items:flex-start">
								<p class="sm muted">No compute nodes enrolled yet. Add a node to run machines.</p>
								{#if !addOpen || !guideOpen}
									<div class="row g-8">
										{#if !addOpen}
											<button
												type="button"
												class="btn btn-sec btn-sm"
												onclick={() => void openAddComposer()}
											>
												<Icon name="plus" size={15} />Add node
											</button>
										{/if}
										{#if !guideOpen}
											<button
												type="button"
												class="btn btn-gh btn-sm"
												onclick={() => void openSetupGuide()}
											>
												<Icon name="terminal" size={15} />Setup guide
											</button>
										{/if}
									</div>
								{/if}
							</section>
						{:else}
							<FleetTopology nodes={nodes.data} machines={machines.data ?? []} />
							<div class="stack g-16">
								{#each nodes.data as n, idx (n.id)}
									{@const look = nodeStatusLook(n)}
									{@const ver = versionStatusLook(n.version_status)}
									{@const verShape = versionStatusShape(n.version_status)}
									{@const caps = enabledCapabilities(n.capabilities)}
									{@const ncap = n.capacity}
									{@const ram =
										n.status === 'online' && ncap ? nodeRam(ncap, pendingForNode(n.id)) : null}
									{@const ramFmt = ram ? formatRamDisplay(ram) : null}
									{@const diskUsed = ncap
										? Math.max(0, ncap.disk_total_gib - ncap.disk_free_gib)
										: 0}
									{@const vmCount = vmCountForNode(n.id)}
									{@const updating = isNodeUpdating(n.update_state)}
									{@const needsManualUpgrade =
										(n.version_status === 'update_available' ||
											n.version_status === 'incompatible') &&
										!n.capabilities.remote_update &&
										!updating}
									<article
										class="card pad stack g-14 reveal-rise"
										class:node-offline={n.status === 'offline' && !updating}
										style="--i:{idx}"
									>
										<div class="between">
											<div class="stack g-6 min-0">
												<div class="row g-8">
													<h2 class="sec-title wrap-any">{n.name}</h2>
													<StatusBadge {look} />
													{#if !n.schedulable}
														<span class="chip warn">Unschedulable</span>
													{/if}
													<span
														class="chip {ver.tone === 'ok'
															? 'ok'
															: ver.tone === 'warn'
																? 'warn'
																: ''}"
														class:err-chip={ver.tone === 'err'}
													>
														<StatusShape shape={verShape} size={8} />{formatVersionChip(
															n,
															controllerVersion || undefined
														)}
													</span>
													{#if n.update_policy === 'pinned'}
														<span class="chip" title={n.update_hold_reason || 'Pinned'}>
															<StatusShape shape="bars" size={8} />Pinned
														</span>
													{/if}
												</div>
												<div class="row g-6 xs muted">
													<span class="chip mono">{n.provider}</span>
													<span class="chip mono">{n.arch}</span>
													{#each n.supported_os as os (os)}
														<span class="chip">{osLabelShort(os)}</span>
													{/each}
													{#each n.labels as lbl (lbl)}
														<span class="chip accent mono">{lbl}</span>
													{/each}
													<span>{vmCount} {vmCount === 1 ? 'machine' : 'machines'} assigned</span>
													{#if n.last_seen_at}
														<span title={utcTitle(n.last_seen_at)}>
															· Last seen {ago(n.last_seen_at, clock.now.getTime())}
														</span>
													{/if}
												</div>
												{#if n.update_policy === 'pinned' && n.update_hold_reason}
													<p class="xs muted wrap-any">Hold reason: {n.update_hold_reason}</p>
												{/if}
											</div>

											<div class="row g-6">
												{#if canTriggerUpdate(n)}
													<button
														type="button"
														class="btn btn-sec btn-sm"
														onclick={() => openSingleUpdate(n, false)}
													>
														Update
													</button>
												{/if}
												<button
													type="button"
													class="btn btn-sec btn-sm"
													disabled={updating}
													onclick={() => void toggleDrain(n)}
												>
													{n.draining ? 'Undrain' : 'Drain'}
												</button>
												<Menu label="Actions for {n.name}" items={nodeMenu(n)} />
											</div>
										</div>

										{#if updating}
											<NodeUpdateTray node={n} controllerVersion={controllerVersion || undefined} />
										{:else if n.last_update_error && (n.update_state === 'failed' || n.update_state === 'rolled_back')}
											<div class="note bad">
												<Icon name="warning" size={16} />
												<div class="stack g-6 min-0" style="flex:1 1 220px">
													<div class="between">
														<span class="semi">
															{n.update_state === 'rolled_back'
																? 'Update rolled back automatically'
																: 'Last update failed'}
														</span>
														<div class="row g-6">
															{#if n.status === 'online' && n.capabilities.remote_update}
																<button
																	type="button"
																	class="btn btn-sec btn-sm"
																	onclick={() => openSingleUpdate(n, true)}
																>
																	Retry update
																</button>
															{/if}
															{#if n.status === 'online'}
																<button
																	type="button"
																	class="btn btn-gh btn-sm"
																	onclick={() => (doctorNodeId = n.id)}
																>
																	Diagnostics
																</button>
															{/if}
														</div>
													</div>
													<p class="xs wrap-any">{n.last_update_error.message}</p>
													{#if n.last_update_error.hint}
														<p class="xs muted wrap-any">{n.last_update_error.hint}</p>
													{/if}
												</div>
											</div>
										{/if}

										{#if needsManualUpgrade}
											{@const upgradeCmd = manualUpgradeCommand(n, controllerVersion || undefined)}
											<div class="manual-upd between">
												<div class="stack g-4 min-0">
													<span class="xs muted">
														Remote updates aren’t enabled on this host. Upgrade on the worker:
													</span>
													<code class="mono xs wrap-any">{upgradeCmd}</code>
												</div>
												<CopyButton text={upgradeCmd} toastLabel="Upgrade command" label="Copy" />
											</div>
										{/if}

										{#if n.status === 'online' && ncap && ram && ramFmt}
											{@const cpuPct = ncap.cpu_usage_pct}
											{@const cpuRounded =
												cpuPct !== undefined
													? Math.min(100, Math.max(0, Math.round(cpuPct)))
													: null}
											{@const loadText = formatLoadAvg(
												ncap.load_avg_1m,
												ncap.load_avg_5m,
												ncap.load_avg_15m
											)}
											{@const hasDiskIo =
												ncap.disk_read_bytes_per_sec !== undefined ||
												ncap.disk_write_bytes_per_sec !== undefined}
											{@const hasNetIo =
												ncap.net_rx_bytes_per_sec !== undefined ||
												ncap.net_tx_bytes_per_sec !== undefined}
											{@const hasSwap =
												ncap.swap_total_mib !== undefined && ncap.swap_total_mib > 0}
											{@const hasIoPressure = ncap.io_pressure_pct !== undefined}
											{@const hasMemPressure = ncap.mem_pressure_pct !== undefined}
											{@const wsUp = connectedUptime(
												n.transport?.connected_since,
												clock.now.getTime()
											)}
											{@const hasTelemetryStrip =
												hasDiskIo ||
												hasNetIo ||
												hasSwap ||
												hasIoPressure ||
												hasMemPressure ||
												!!n.transport}
											<div class="node-meters">
												<div class="stack g-6">
													<div class="between-sm">
														<span class="sm semi">CPU</span>
														<span class="xs num muted">
															{cpuPct !== undefined
																? `${formatCpuPct(cpuPct)} · ${ncap.cpu_threads} threads`
																: `${ncap.cpu_threads} threads`}
														</span>
													</div>
													{#if cpuRounded !== null}
														<Meter
															size="mid"
															label="CPU on {n.name}"
															total={100}
															valueText="{cpuRounded}% CPU utilization"
															segments={[
																{
																	value: cpuRounded,
																	kind:
																		cpuRounded >= 95 ? 'err' : cpuRounded >= 80 ? 'warn' : 'used'
																}
															]}
														/>
													{:else}
														<div class="meter mid"></div>
													{/if}
													<span class="xs muted num">
														{loadText
															? `Load ${loadText}`
															: `${ncap.cpu_threads} logical CPU threads`}
													</span>
												</div>

												<div class="stack g-6">
													<div class="between-sm">
														<span class="sm semi">RAM</span>
														<span class="xs num muted">
															{ramFmt.usedShort} of {ramFmt.pool} used
														</span>
													</div>
													<Meter
														size="mid"
														label="RAM on {n.name}"
														total={ram.poolMib}
														valueText="{ramFmt.used} of {ramFmt.pool} used"
														segments={[
															{
																value: ram.usedMib,
																kind: lvl(meterLevel(ram.usedMib, ram.poolMib))
															}
														]}
													/>
													<span class="xs muted">
														{ramFmt.free} free ({ramFmt.total} total, {ramFmt.reserved} reserved)
													</span>
												</div>

												<div class="stack g-6">
													<div class="between-sm">
														<span class="sm semi">Disk</span>
														<span class="xs num muted">
															{diskUsed} of {ncap.disk_total_gib} GB used
														</span>
													</div>
													<Meter
														size="mid"
														label="Disk on {n.name}"
														total={ncap.disk_total_gib}
														valueText="{diskUsed} of {ncap.disk_total_gib} GB used"
														segments={[
															{
																value: diskUsed,
																kind: lvl(meterLevel(diskUsed, ncap.disk_total_gib))
															}
														]}
													/>
													<span class="xs muted">
														{ncap.disk_free_gib} GB free{ncap.cache_used_bytes
															? ` · Cache ${diskSize(ncap.cache_used_bytes)}`
															: ''}
													</span>
												</div>

												<div class="stack g-6">
													<div class="between-sm">
														<span class="sm semi">VM slots</span>
														<span class="xs num muted">
															{ncap.running_vms} running{ncap.max_vms > 0
																? ` of ${ncap.max_vms}`
																: ' (no limit)'}
														</span>
													</div>
													{#if ncap.max_vms > 0}
														<Meter
															size="mid"
															label="VM slots on {n.name}"
															total={ncap.max_vms}
															valueText="{ncap.running_vms} of {ncap.max_vms} VM slots used"
															segments={[
																{
																	value: ncap.running_vms,
																	kind: ncap.running_vms >= ncap.max_vms ? 'warn' : 'used'
																}
															]}
														/>
													{:else}
														<div class="meter mid">
															<span
																class="m-used"
																style:width="{Math.min(100, ncap.running_vms * 10)}%"
															></span>
														</div>
													{/if}
													<span class="xs muted">
														{ncap.cached_images.length} cached
														{ncap.cached_images.length === 1 ? 'image' : 'images'}
													</span>
												</div>
											</div>

											{#if hasTelemetryStrip}
												<div class="row g-6 telemetry-strip xs num">
													{#if hasDiskIo}
														<span class="chip">
															Disk R {formatThroughput(ncap.disk_read_bytes_per_sec ?? 0)} · W {formatThroughput(
																ncap.disk_write_bytes_per_sec ?? 0
															)}
														</span>
													{/if}
													{#if hasNetIo}
														<span class="chip">
															Net ↓ {formatThroughput(ncap.net_rx_bytes_per_sec ?? 0)} · ↑ {formatThroughput(
																ncap.net_tx_bytes_per_sec ?? 0
															)}
														</span>
													{/if}
													{#if hasSwap}
														{@const swapUsed = ncap.swap_used_mib ?? 0}
														{@const swapTotal = ncap.swap_total_mib ?? 0}
														<span
															class="chip {swapTotal > 0 && swapUsed / swapTotal >= 0.7
																? 'warn'
																: ''}"
														>
															Swap {gb(swapUsed)} / {gb(swapTotal)}
														</span>
													{/if}
													{#if hasIoPressure}
														{@const ioP = ncap.io_pressure_pct ?? 0}
														<span
															class="chip {ioP >= 40 ? 'err-chip' : ioP >= 15 ? 'warn' : ''}"
															title="Host I/O pressure (10s avg)"
														>
															I/O pressure {Math.round(ioP)}%
														</span>
													{/if}
													{#if hasMemPressure}
														{@const memP = ncap.mem_pressure_pct ?? 0}
														<span
															class="chip {memP >= 40 ? 'err-chip' : memP >= 15 ? 'warn' : ''}"
															title="Host memory pressure (10s avg)"
														>
															Mem pressure {Math.round(memP)}%
														</span>
													{/if}
													{#if n.transport}
														{@const rtt = n.transport.ws_rtt_ms}
														<span
															class="chip {rtt !== undefined && rtt >= 150 ? 'warn' : ''}"
															title={n.transport.connected_since
																? `Connected since ${utcTitle(n.transport.connected_since)} (${plural(n.transport.reconnect_count, 'reconnect')})`
																: `${plural(n.transport.reconnect_count, 'reconnect')}`}
														>
															WS{rtt !== undefined ? ` ${rtt} ms` : ''}{wsUp ? ` · up ${wsUp}` : ''}
															· {plural(n.transport.active_streams, 'stream')}
														</span>
													{/if}
												</div>
											{/if}

											<div class="row g-8">
												<button
													type="button"
													class="disclosure-btn"
													aria-expanded={!!expandedPerf[n.id]}
													onclick={() => (expandedPerf[n.id] = !expandedPerf[n.id])}
												>
													<span>Performance trends</span>
													<Icon name="chevronDown" size={14} />
												</button>
												{#if ncap.cached_images.length > 0 || (ncap.cache_used_bytes ?? 0) > 0}
													<button
														type="button"
														class="disclosure-btn"
														aria-expanded={!!expandedCache[n.id]}
														onclick={() => (expandedCache[n.id] = !expandedCache[n.id])}
													>
														<span>
															{ncap.cached_images.length} cached
															{ncap.cached_images.length === 1
																? 'image'
																: 'images'}{ncap.cache_used_bytes
																? ` · ${diskSize(ncap.cache_used_bytes)}`
																: ''}
														</span>
														<Icon name="chevronDown" size={14} />
													</button>
												{/if}
											</div>

											{#if expandedPerf[n.id]}
												<NodePerfTray node={n} />
											{/if}

											{#if expandedCache[n.id] && (ncap.cached_images.length > 0 || (ncap.cache_used_bytes ?? 0) > 0)}
												<div class="cache-list stack g-10 tray-in">
													<div class="between-sm" style="align-items:center;flex-wrap:wrap">
														<span class="xs semi muted">
															Cached artifacts{ncap.cache_used_bytes
																? ` · ${diskSize(ncap.cache_used_bytes)} total`
																: ''}
														</span>
														<button
															type="button"
															class="btn btn-sec btn-sm"
															disabled={evictingNodeId !== null}
															onclick={() => void evictUnusedCache(n)}
														>
															<Icon name="trash" size={13} />{evictingNodeId === n.id
																? 'Evicting…'
																: 'Evict unused cache'}
														</button>
													</div>
													{#if ncap.cached_images.length > 0}
														<div class="row g-6">
															{#each ncap.cached_images as img (img)}
																{@const resolved = resolveCachedImageName(img, images.data ?? [])}
																<span
																	class="chip {resolved.known ? '' : 'mono'}"
																	title={resolved.raw}
																>
																	{resolved.label}{#if resolved.known && resolved.shortHash}<span
																			class="xs muted mono"
																		>
																			{resolved.shortHash.slice(0, 8)}
																		</span>{/if}
																</span>
															{/each}
														</div>
													{/if}
												</div>
											{/if}
										{:else if n.status === 'offline' && !updating}
											<p class="sm muted">
												Node is offline. Assigned machines remain intact until the worker
												reconnects.
											</p>
										{:else if !updating}
											<p class="sm muted">Connected. Waiting for the first capacity report…</p>
										{/if}

										{#if caps.length > 0}
											<div class="row g-6">
												<span class="xs muted">Capabilities:</span>
												{#each caps as c (c)}
													<span class="chip">{c}</span>
												{/each}
											</div>
										{/if}

										{#if doctorNodeId === n.id && n.status === 'online'}
											<NodeDoctorTray node={n} onclose={() => (doctorNodeId = null)} />
										{/if}

										{#if warmingNodeId === n.id && n.status === 'online'}
											<WarmCacheTray node={n} onclose={() => (warmingNodeId = null)} />
										{/if}
									</article>
								{/each}
							</div>
						{/if}

						<section class="card clip-card" aria-labelledby="jt-title">
							<div class="pad between" style="padding-bottom:12px">
								<div>
									<h2 id="jt-title" class="sec-title">Join tokens</h2>
									<p class="sm muted" style="margin-top:2px">
										Single-use enrollment tokens for <code class="mono">lab-node join</code>.
									</p>
								</div>
								<button
									type="button"
									class="btn btn-sec btn-sm"
									onclick={() => void openAddComposer()}
								>
									<Icon name="plus" size={14} />Mint token
								</button>
							</div>

							{#if joinTokens.isPending}
								<div class="pad" style="padding-top:0"><Skeleton h="36px" /></div>
							{:else if joinTokens.isError}
								<div class="pad" style="padding-top:0">
									<ErrorNote
										error={joinTokens.error}
										context="Couldn’t load join tokens"
										onretry={() => joinTokens.refetch()}
									/>
								</div>
							{:else if !joinTokens.data || joinTokens.data.length === 0}
								<p class="sm muted pad" style="padding-top:0">No join tokens yet.</p>
							{:else}
								<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
								<div class="scroll" tabindex="0" role="region" aria-label="Node join tokens table">
									<div role="table" aria-label="Node join tokens" style="min-width:640px">
										<div role="row" class="trow head jt-cols">
											<span role="columnheader">Token prefix</span>
											<span role="columnheader">Target</span>
											<span role="columnheader">Status</span>
											<span role="columnheader">Expires</span>
											<span role="columnheader"><span class="sr-only">Actions</span></span>
										</div>
										{#each joinTokens.data as tok (tok.id)}
											{@const st = joinTokenState(tok, clock.now.getTime())}
											<div role="row" class="trow jt-cols">
												<div role="cell" class="mono sm">{tok.token_prefix}…</div>
												<div role="cell" class="row g-6 sm">
													<span>{tok.suggested_name || 'Any name'}</span>
													{#if tok.expected_provider}
														<span class="chip mono">{tok.expected_provider}</span>
													{/if}
												</div>
												<div role="cell">
													{#if st === 'active'}
														<span class="chip ok">
															<StatusShape shape="circle" size={8} />Active
														</span>
													{:else if st === 'used'}
														<span class="chip"><StatusShape shape="square" size={8} />Used</span>
													{:else}
														<span class="chip warn">
															<StatusShape shape="triangle" size={8} />Expired
														</span>
													{/if}
												</div>
												<div role="cell" class="xs muted" title={utcTitle(tok.expires_at)}>
													{dateTime(tok.expires_at)}
												</div>
												<div role="cell" class="r">
													{#if st === 'active'}
														<button
															type="button"
															class="btn btn-red btn-sm"
															onclick={() => void revokeJoinToken(tok)}
														>
															Revoke
														</button>
													{/if}
												</div>
											</div>
										{/each}
									</div>
								</div>
							{/if}
						</section>
					</div>
				</Tabs.Content>

				<Tabs.Content value="updates" class="tab-panel">
					<div class="stack g-16">
						{#if updateOverview.isPending}
							<div class="stack g-14" aria-busy="true">
								<Skeleton h="220px" r="10px" />
								<Skeleton h="160px" r="10px" />
								<Skeleton h="160px" r="10px" />
							</div>
						{:else if updateOverview.isError}
							<ErrorNote
								error={updateOverview.error}
								context="Couldn’t load node update settings"
								onretry={() => updateOverview.refetch()}
							/>
						{:else if updateOverview.data}
							<div class="between xs muted">
								<span>
									Controller version
									<span class="chip mono">v{updateOverview.data.controller_version}</span>
								</span>
								{#if eligibleRolloutNodes.length > 0 && !activeRollout}
									<button type="button" class="btn btn-sec btn-sm" onclick={openFleetUpdate}>
										Update {plural(eligibleRolloutNodes.length, 'outdated node')}
									</button>
								{/if}
							</div>

							<NodeUpdatePolicySection policy={updateOverview.data.policy} />

							<NodeReleasesSection releases={updateOverview.data.hosted_releases} />

							<NodeUpdateHistorySection
								rollout={updateOverview.data.rollout}
								records={updateOverview.data.recent_updates}
								nodes={nodes.data ?? []}
							/>
						{/if}
					</div>
				</Tabs.Content>
			</Tabs.Root>
		</div>
	{/if}
</div>

{#if editingNode}
	<EditNodeDialog bind:open={editOpen} node={editingNode} />
{/if}

<UpdateNodeDialog
	bind:open={updateDialogOpen}
	mode={updateDialogMode}
	node={updateDialogNode}
	eligibleNodes={eligibleRolloutNodes}
	pinnedCount={pinnedOutdatedCount}
	runningVms={updateDialogNode ? runningVmCountForNode(updateDialogNode) : 0}
	controllerVersion={controllerVersion || '0.0.0'}
	defaultDrainMode={updateOverview.data?.policy.drain_mode ?? 'auto'}
	retryFailed={updateDialogRetry}
/>

<Dialog
	bind:open={
		() => !!drainTarget,
		(v) => {
			if (!v && !actionBusy) drainTarget = null;
		}
	}
	alert
	title={drainTarget ? `Drain running machines on ${drainTarget.name}?` : 'Drain machines?'}
	description="Stops or hibernates all running machines on this node so it can be restarted or maintained."
>
	<div class="stack g-12">
		<div class="field">
			<label class="label" for="drain-act">Action</label>
			<select id="drain-act" class="input" bind:value={drainAction}>
				<option value="stop">Stop running machines</option>
				<option value="hibernate">Hibernate running machines</option>
			</select>
		</div>
		{#if drainAction === 'stop'}
			<label class="check">
				<input type="checkbox" bind:checked={drainForce} />
				<span>
					<span class="label">Force power off</span>
					<span class="help">Immediate power-off instead of graceful guest shutdown.</span>
				</span>
			</label>
		{/if}
	</div>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={actionBusy}
			onclick={() => (drainTarget = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-pri"
			disabled={actionBusy}
			onclick={() => void confirmDrainVms()}
		>
			{actionBusy ? 'Starting…' : 'Drain machines'}
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={
		() => !!revokeTarget,
		(v) => {
			if (!v && !actionBusy) revokeTarget = null;
		}
	}
	alert
	title={revokeTarget ? `Revoke token for ${revokeTarget.name}?` : 'Revoke node token?'}
	description="Immediately closes the node WebSocket and invalidates its credentials. Re-enroll the host with a new join token to reconnect it."
>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={actionBusy}
			onclick={() => (revokeTarget = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={actionBusy}
			onclick={() => void confirmRevoke()}
		>
			{actionBusy ? 'Revoking…' : 'Revoke token'}
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={
		() => !!removeTarget,
		(v) => {
			if (!v && !actionBusy) removeTarget = null;
		}
	}
	alert
	title={removeTarget ? `Remove ${removeTarget.name}?` : 'Remove node?'}
	description="Deletes the node record and disconnects it. Refused while machines remain assigned unless Force is checked."
>
	<label class="check">
		<input type="checkbox" bind:checked={removeForce} />
		<span>
			<span class="label">Force removal</span>
			<span class="help">Remove even if machines are still assigned to this node.</span>
		</span>
	</label>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={actionBusy}
			onclick={() => (removeTarget = null)}
		>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			disabled={actionBusy}
			onclick={() => void confirmRemove()}
		>
			{actionBusy ? 'Removing…' : 'Remove node'}
		</button>
	{/snippet}
</Dialog>

<style>
	.nodes-tabs :global(.tab-panel) {
		padding-top: 20px;
	}
	.node-offline {
		background: color-mix(in srgb, var(--muted) 45%, var(--card));
	}
	.node-meters {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(200px, 100%), 1fr));
		gap: 16px 24px;
	}
	.telemetry-strip {
		flex-wrap: wrap;
	}
	.manual-upd {
		padding: 10px 12px;
		border-radius: var(--radius-md);
		background: var(--muted);
		border: 1px solid var(--border);
	}
	.cache-list {
		padding: 10px 12px;
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.cache-list .chip {
		background: var(--card);
		border: 1px solid var(--border);
	}
	.err-chip {
		background: var(--status-error-soft);
		color: var(--status-error-text);
	}
	.jt-cols {
		grid-template-columns: minmax(150px, 1.2fr) minmax(160px, 1.4fr) 100px 160px 90px;
	}
</style>
