<script lang="ts">
	import type { Machine } from '#lib/api/types/Machine.js';
	import { api } from '#lib/api/client.js';
	import { attempt } from '#lib/data/actions.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import {
		capacityQuery,
		getSession,
		lifecycleQuery,
		machineMetricsQuery,
		packsQuery
	} from '#lib/data/queries.svelte.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { osLabel, opensTerminal } from '#lib/domain/catalog.js';
	import {
		ago,
		dateTime,
		diskSize,
		formatCpuPct,
		formatRamUsage,
		gb,
		plural,
		utcTitle
	} from '#lib/domain/format.js';
	import { expiryDetail, idleDetail } from '#lib/domain/lifecycle.js';
	import { hardwareSummary } from '#lib/domain/images.js';
	import { isNodeOffline } from '#lib/domain/nodes.js';
	import { packsForOs, summarizeMachinePacks } from '#lib/domain/packs.js';
	import { resizeBlocker } from '#lib/domain/resize.js';
	import { machineVisibilityLabel } from '#lib/domain/roles.js';
	import { machineStatus } from '#lib/domain/status.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import Sparkline from '#lib/ui/Sparkline.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import Tip from '#lib/ui/Tip.svelte';
	import BatteryControl from './BatteryControl.svelte';
	import GuestLogin from './GuestLogin.svelte';
	import LifecycleControls from './LifecycleControls.svelte';
	import MachineAgentTray from './MachineAgentTray.svelte';
	import MachineSharingPanel from './MachineSharingPanel.svelte';
	import MediaControl from './MediaControl.svelte';
	import NetworkControl from './NetworkControl.svelte';
	import ThermalControl from './ThermalControl.svelte';
	import WifiControl from './WifiControl.svelte';
	import { createLiveScreenshot } from './screenshot.svelte.js';

	let {
		m,
		canUse,
		canWatch = canUse,
		canManage,
		snapshotCount,
		ondelete,
		onarchive,
		onresize,
		ontransfer,
		onsoftware
	}: {
		m: Machine;
		canUse: boolean;
		canWatch?: boolean;
		canManage: boolean;
		snapshotCount: number | undefined;
		ondelete: () => void;
		onarchive?: () => void;
		onresize?: () => void;
		ontransfer?: () => void;
		onsoftware: () => void;
	} = $props();
	const session = getSession();
	const lifecycle = lifecycleQuery();
	const cap = capacityQuery();
	const allPacks = packsQuery();
	const terminal = $derived(opensTerminal(m));
	const isOwner = $derived(m.owner_id === session.me.id);
	const nodeOffline = $derived(isNodeOffline(cap.data?.nodes, m.node_id));
	const packBadge = $derived(summarizeMachinePacks(m.packs ?? []));
	const packsPossible = $derived(!allPacks.data || packsForOs(allPacks.data, m.os).length > 0);
	const resizeWhy = $derived(resizeBlocker(m, !!jobs.activeFor(m.id)));
	const metrics = machineMetricsQuery(
		() => m.id,
		() => m.state === 'running' && !nodeOffline
	);
	const metricPoints = $derived(metrics.data?.points ?? []);
	const cpuTrend = $derived(metricPoints.map((p) => p.cpu_pct));
	const ramTrend = $derived(
		metricPoints
			.filter((p) => p.memory_used_mib !== undefined && p.memory_total_mib > 0)
			.map((p) => Math.min(100, ((p.memory_used_mib ?? 0) / p.memory_total_mib) * 100))
	);

	const livePreview = $derived(
		m.state === 'running' && (canUse || canWatch) && !m.imported && !nodeOffline
	);
	const screenshot = createLiveScreenshot({
		machineId: () => m.id,
		enabled: () => livePreview,
		intervalMs: 15_000
	});

	const nodeLabel = $derived(m.node_name || m.node_id || 'compute node');

	const specs = $derived([
		['System', osLabel(m)],
		['Compute node', `${m.node_name || m.node_id}${nodeOffline ? ' (offline)' : ''}`],
		['Size', `${gb(m.resources.memory_mib)} RAM, ${m.resources.vcpus} vCPU`],
		[
			'Status',
			`${machineStatus(m.state, undefined).label}${(m.state === 'stopped' || m.state === 'hibernated') && m.idle_stopped_hours !== null ? ` after ${m.idle_stopped_hours} h idle,` : ''} since ${dateTime(m.state_changed_at)} (${ago(m.state_changed_at)})`,
			'',
			utcTitle(m.state_changed_at)
		],
		[
			'Disk',
			m.stats?.disk_used_bytes !== undefined
				? `${diskSize(m.stats.disk_used_bytes)} used on ${nodeLabel}, up to ${m.resources.disk_gib} GB`
				: m.disk_used_gib !== null
					? `${m.disk_used_gib} GB used on ${nodeLabel}, up to ${m.resources.disk_gib} GB`
					: `Up to ${m.resources.disk_gib} GB`
		],
		[
			'IP address',
			m.ip_address ?? (m.state === 'running' ? 'Getting an address…' : 'Only while running'),
			m.ip_address ? 'mono' : ''
		],
		['Owner', `${session.nameOf(m.owner_id, m.owner_login)}${isOwner ? ' (you)' : ''}`],
		['Visibility', machineVisibilityLabel(m.visibility, m.group_name)],
		['Created', dateTime(m.created_at), '', utcTitle(m.created_at)],
		[
			'Came from',
			m.forked_from_machine_name || m.forked_from_machine_id
				? `Forked from ${m.forked_from_machine_name ?? m.forked_from_machine_id}${m.forked_from_snapshot ? ` (@ ${m.forked_from_snapshot})` : ''}`
				: m.imported
					? `Found on ${nodeLabel} (made outside Testlab)`
					: m.iso_boot
						? 'Booted from ISO'
						: 'Created in Testlab'
		],
		...(m.hardware ? [['Hardware', hardwareSummary(m.hardware, m.os)]] : []),
		[
			'Deletes itself',
			expiryDetail(m, lifecycle.data, clock.now),
			'',
			m.expires_at ? utcTitle(m.expires_at) : undefined
		],
		[
			lifecycle.data?.idle_action === 'stop' ? 'Stops when idle' : 'Hibernates when idle',
			idleDetail(m, lifecycle.data, clock.now),
			'',
			m.idle_stop_at ? utcTitle(m.idle_stop_at) : undefined
		],
		...(session.canManageInfra ? [['Domain name', m.backend_ref, 'mono']] : [])
	] as [string, string, string?, string?][]);

	let draft = $state<string | null>(null);
	let savingNotes = $state(false);
	const notesDirty = $derived(draft !== null && draft !== m.notes);
	async function submitNotes(nextNotes: string) {
		savingNotes = true;
		const r = await attempt(
			() => api.updateMachine(m.id, { notes: nextNotes }),
			'Couldn’t save the notes',
			() => void submitNotes(nextNotes)
		);
		savingNotes = false;
		if (r) {
			if (draft === nextNotes) draft = null;
			toasts.success('Notes saved');
		}
	}
	function saveNotes() {
		if (draft !== null) void submitNotes(draft);
	}
</script>

<div class="split">
	<div class="grow stack" style="gap:20px">
		<section
			class="card reveal-rise"
			style="--i:0;padding:14px;display:flex;flex-direction:column;gap:10px"
			aria-label="Screen"
		>
			{#if m.state === 'running' && (canUse || canWatch) && !nodeOffline}
				<a
					class="screen screen-link"
					href={canUse ? `/machines/${m.id}/console` : `/machines/${m.id}/console?watch=1`}
					aria-label={canUse
						? terminal
							? `Open terminal for ${m.name}`
							: `Open desktop for ${m.name}`
						: `Watch ${m.name} (read-only)`}
				>
					{#if screenshot.url}
						<img src={screenshot.url} alt="Live screen preview of {m.name}" class="screen-img" />
					{:else}
						<div class="glow" aria-hidden="true"></div>
						<span class="screen-text" aria-hidden="true">{terminal ? '>_' : ''}</span>
					{/if}
					<span class="screen-hover" aria-hidden="true">
						<Icon name={canUse ? (terminal ? 'terminal' : 'desktop') : 'eye'} size={15} />
						{canUse ? (terminal ? 'Open terminal' : 'Open desktop') : 'Watch (read-only)'}
					</span>
				</a>
			{:else}
				<div class="screen" aria-hidden="true">
					{#if m.state === 'running'}
						<div class="glow"></div>
						<span class="screen-text">{terminal ? '>_' : ''}</span>
					{:else if m.state === 'hibernated'}
						<span class="screen-text muted"><Icon name="moon" size={26} /></span>
					{:else}
						<span class="screen-text muted"><Icon name="stop" size={26} /></span>
					{/if}
				</div>
			{/if}
			<div
				class="sm muted"
				style="display:flex;justify-content:space-between;gap:12px;flex-wrap:wrap;align-items:center"
			>
				{#if nodeOffline}
					<span>Node {m.node_name} is offline.</span>
				{:else if m.state === 'running'}
					<span class="row" style="gap:10px">
						<span>Running.</span>
						{#if livePreview}
							<button
								type="button"
								class="link-btn sm refresh-btn"
								disabled={screenshot.refreshing}
								onclick={() => screenshot.refresh()}
							>
								{screenshot.refreshing ? 'Refreshing…' : 'Refresh'}
							</button>
						{/if}
					</span>
					{#if canUse}
						<a href="/machines/{m.id}/console">
							{terminal ? 'Open terminal' : 'Open desktop'}
						</a>
					{:else if canWatch}
						<a href="/machines/{m.id}/console?watch=1">Watch (read-only)</a>
					{/if}
				{:else if m.state === 'hibernated'}
					<span>Hibernated. Resume to restore the session.</span>
				{:else}
					<span>Screen preview appears while running.</span>
				{/if}
			</div>
		</section>

		{#if canUse && !m.imported && !m.iso_boot && m.state !== 'creating'}<GuestLogin
				{m}
				revealIndex={1}
			/>{/if}

		<section
			class="card pad stack reveal-rise"
			style="--i:2;gap:14px"
			aria-labelledby="sw-summary-t"
		>
			<div
				style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap"
			>
				<h2 id="sw-summary-t" class="sec-title">Software</h2>
				<StatusBadge look={packBadge} title={packBadge.title} />
			</div>
			<p class="sm muted">
				{#if packBadge.mode === 'none'}
					{#if !packsPossible}
						No software packs support this operating system yet.
					{:else}
						No software packs installed. Install packs or run runbooks on the Software tab.
					{/if}
				{:else}
					{packBadge.count === 1
						? (m.packs.find((p) => p.state !== 'not_installed')?.summary ?? packBadge.label)
						: `${packBadge.count} managed software packs recorded on this machine.`}
				{/if}
			</p>
			<div class="row">
				<button type="button" class="btn btn-sec btn-sm" onclick={onsoftware}>
					Open Software tab
				</button>
			</div>
		</section>

		{#if !m.imported && m.state !== 'archived'}<NetworkControl {m} {canUse} revealIndex={3} />{/if}

		{#if !m.imported && m.state !== 'archived' && m.provider !== 'tart'}
			<MediaControl {m} {canUse} revealIndex={4} />
			<ThermalControl {m} {canUse} revealIndex={5} />
			<BatteryControl {m} {canUse} revealIndex={6} />
			<WifiControl {m} {canUse} revealIndex={7} />
		{/if}

		<section class="card pad stack reveal-rise" style="--i:4;gap:10px" aria-labelledby="notes-t">
			<h2 id="notes-t" class="sec-title">Notes</h2>
			{#if canManage}
				<label for="notes" class="sr-only">Notes about {m.name}</label>
				<textarea
					id="notes"
					class="input"
					rows="3"
					maxlength="4000"
					bind:value={() => draft ?? m.notes, (v) => (draft = v)}
					placeholder="What it’s for, and anything others should know before using it"></textarea>
				<div class="row">
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={!notesDirty || savingNotes}
						onclick={saveNotes}
					>
						{savingNotes ? 'Saving…' : 'Save notes'}
					</button>
					{#if notesDirty}<button
							type="button"
							class="btn btn-gh btn-sm"
							onclick={() => (draft = null)}
						>
							Undo changes
						</button>{/if}
				</div>
			{:else}
				<p class="sm {m.notes ? '' : 'muted'}" style="white-space:pre-wrap;overflow-wrap:anywhere">
					{m.notes || 'No notes.'}
				</p>
			{/if}
		</section>

		{#if canManage && !m.imported}
			<section
				class="card pad reveal-rise"
				aria-labelledby="arch-t"
				style="--i:5;display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap"
			>
				<div style="flex:1 1 320px">
					<h2 id="arch-t" class="sec-title">Archive this machine</h2>
					<p class="sm muted" style="margin-top:2px">
						Moves it, compressed, to archive storage{m.disk_used_gib !== null
							? `, freeing ${m.disk_used_gib} GB`
							: ''} on the node and in your disk quota. Restore it any time.
					</p>
				</div>
				<button
					type="button"
					class="btn btn-sec"
					disabled={!onarchive}
					onclick={() => onarchive?.()}
				>
					<Icon name="archive" />Archive…
				</button>
			</section>
		{/if}

		{#if canManage}
			<section
				class="card pad reveal-rise"
				aria-labelledby="del-t"
				style="--i:6;display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap;border-color:color-mix(in srgb, var(--status-error) 35%, var(--border))"
			>
				<div style="flex:1 1 320px">
					<h2 id="del-t" class="sec-title">Delete this machine</h2>
					{#if m.imported}
						<p class="sm muted" style="margin-top:2px">
							Imported machines can’t be deleted from Testlab. An admin can remove it on {nodeLabel}.
						</p>
					{:else}
						<p class="sm muted" style="margin-top:2px">
							Removes the machine{snapshotCount
								? `, its disk and its ${plural(snapshotCount, 'snapshot')}`
								: ' and its disk'} permanently.
						</p>
					{/if}
				</div>
				{#if !m.imported}
					<button type="button" class="btn btn-red outlined" onclick={ondelete}>
						Delete machine…
					</button>
				{/if}
			</section>
		{/if}
	</div>

	<section
		class="card pad side-col stack reveal-rise"
		style="--i:1;gap:2px"
		aria-labelledby="det-t"
	>
		<div class="between" style="margin-bottom:8px">
			<h2 id="det-t" class="sec-title">Details</h2>
			{#if canManage && !m.imported && m.state !== 'archived'}
				{#if !onresize || resizeWhy}
					<Tip text={resizeWhy ?? 'Wait for the current job to finish.'}>
						<button type="button" class="btn btn-sec btn-sm" disabled>Resize…</button>
					</Tip>
				{:else}
					<button type="button" class="btn btn-sec btn-sm" onclick={onresize}>Resize…</button>
				{/if}
			{/if}
		</div>
		{#if m.state === 'running' && (m.stats || cpuTrend.length >= 2)}
			{@const stats = m.stats}
			{@const cpuVal = stats
				? Math.min(100, Math.max(0, Math.round(stats.cpu_pct)))
				: Math.min(100, Math.max(0, Math.round(cpuTrend[cpuTrend.length - 1] ?? 0)))}
			<div class="usage-box stack" style="gap:10px" aria-label="Live usage">
				{#if stats}
					<div class="stack" style="gap:4px">
						<div class="usage-row">
							<span class="muted">CPU</span>
							<span class="num">{formatCpuPct(stats.cpu_pct)}</span>
						</div>
						<Meter
							size="thin"
							label="Guest CPU usage"
							total={100}
							valueText={formatCpuPct(stats.cpu_pct)}
							segments={[{ value: cpuVal, kind: cpuVal >= 90 ? 'warn' : 'used' }]}
						/>
					</div>
					{#if stats.memory_used_mib !== null && stats.memory_used_mib !== undefined}
						{@const memUsed = stats.memory_used_mib}
						{@const memTotal = stats.memory_total_mib}
						{@const memPct = memTotal > 0 ? (memUsed / memTotal) * 100 : 0}
						<div class="stack" style="gap:4px">
							<div class="usage-row">
								<span class="muted">RAM</span>
								<span class="num">{formatRamUsage(memUsed, memTotal)}</span>
							</div>
							<Meter
								size="thin"
								label="Guest RAM usage"
								total={memTotal}
								valueText={formatRamUsage(memUsed, memTotal)}
								segments={[{ value: memUsed, kind: memPct >= 90 ? 'warn' : 'used' }]}
							/>
						</div>
					{/if}
					{#if stats.disk_used_bytes !== undefined}
						{@const allocBytes = m.resources.disk_gib * 1024 ** 3}
						{@const diskPct = allocBytes > 0 ? (stats.disk_used_bytes / allocBytes) * 100 : 0}
						<div class="stack" style="gap:4px">
							<div class="usage-row">
								<span class="muted">Disk</span>
								<span class="num">
									{diskSize(stats.disk_used_bytes)} / {m.resources.disk_gib} GB
								</span>
							</div>
							<Meter
								size="thin"
								label="Host disk used"
								total={Math.max(allocBytes, stats.disk_used_bytes)}
								valueText="{diskSize(stats.disk_used_bytes)} of {m.resources.disk_gib} GB allocated"
								segments={[
									{
										value: stats.disk_used_bytes,
										kind: diskPct >= 90 ? 'warn' : 'used'
									}
								]}
							/>
						</div>
					{/if}
				{/if}
				{#if cpuTrend.length >= 2}
					<div class="vm-sparks">
						<Sparkline
							label="CPU trend"
							values={cpuTrend}
							min={0}
							max={100}
							height={32}
							formatValue={formatCpuPct}
							tone={cpuVal >= 90 ? 'warn' : 'default'}
						/>
						{#if ramTrend.length >= 2}
							{@const lastRam = ramTrend[ramTrend.length - 1] ?? 0}
							<Sparkline
								label="RAM trend"
								values={ramTrend}
								min={0}
								max={100}
								height={32}
								formatValue={formatCpuPct}
								tone={lastRam >= 90 ? 'warn' : 'default'}
							/>
						{/if}
					</div>
				{/if}
			</div>
		{/if}
		<dl style="margin:0">
			{#each specs as [k, v, cls, title], i (k)}
				<div
					style="display:flex;justify-content:space-between;gap:16px;padding:9px 0;font-size:13px;{i
						? 'border-top:1px solid var(--border)'
						: ''}"
				>
					<dt class="muted nowrap">{k}</dt>
					<dd class={cls} style="margin:0;text-align:right;overflow-wrap:anywhere" {title}>{v}</dd>
				</div>
			{/each}
		</dl>
		<MachineSharingPanel {m} {canManage} {ontransfer} />
		{#if canManage && !m.imported}<LifecycleControls {m} settings={lifecycle.data} />{/if}
		<MachineAgentTray {m} {snapshotCount} />
	</section>
</div>

<style>
	.screen {
		position: relative;
		aspect-ratio: 16 / 8.5;
		border-radius: 8px;
		overflow: hidden;
		background: var(--console-background);
		display: grid;
		place-items: center;
		border: 1px solid var(--console-border);
	}
	.glow {
		position: absolute;
		inset: 0;
		background: linear-gradient(
			160deg,
			var(--console-border),
			var(--console-surface) 60%,
			var(--console-background)
		);
		opacity: 0.9;
	}
	.screen-text {
		position: relative;
		font: 600 28px var(--font-mono);
		color: var(--console-foreground);
	}
	.screen-img {
		position: relative;
		width: 100%;
		height: 100%;
		object-fit: contain;
		display: block;
	}
	.screen-link {
		text-decoration: none;
		transition: border-color var(--duration-fast) var(--ease-standard);
	}
	.screen-link:hover,
	.screen-link:focus-visible {
		border-color: var(--console-ring);
	}
	.screen-hover {
		position: absolute;
		right: 10px;
		bottom: 10px;
		display: inline-flex;
		align-items: center;
		gap: 6px;
		padding: 5px 10px;
		border-radius: var(--radius-md);
		background: color-mix(in srgb, var(--console-toolbar) 82%, transparent);
		border: 1px solid var(--console-border);
		color: var(--console-foreground-strong);
		font: 500 12.5px var(--font-sans);
		opacity: 0;
		transition: opacity var(--duration-fast) var(--ease-standard);
		pointer-events: none;
	}
	.screen-link:hover .screen-hover,
	.screen-link:focus-visible .screen-hover {
		opacity: 1;
	}
	.refresh-btn:disabled {
		opacity: 0.55;
		cursor: wait;
		text-decoration: none;
	}
	.usage-box {
		padding: 4px 0 12px;
		border-bottom: 1px solid var(--border);
	}
	.usage-row {
		display: flex;
		justify-content: space-between;
		gap: 12px;
		font-size: 13px;
	}
	.vm-sparks {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(min(130px, 100%), 1fr));
		gap: 8px;
		padding-top: 4px;
	}
</style>
