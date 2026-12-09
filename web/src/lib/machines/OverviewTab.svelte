<script lang="ts">
	import { untrack } from 'svelte';
	import type { Machine } from '#lib/api/types/Machine.js';
	import { attempt, setShared } from '#lib/data/actions.js';
	import { agentProfilesQuery, checkAgent } from '#lib/data/agent.svelte.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import { usableProfiles } from '#lib/domain/agent.js';
	import Tip from '#lib/ui/Tip.svelte';
	import AgentBadge from './AgentBadge.svelte';
	import { api } from '#lib/api/client.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { toasts } from '#lib/data/toasts.svelte.js';
	import { osLabel, opensTerminal } from '#lib/domain/catalog.js';
	import { SHARE_HELP } from '#lib/domain/sharing.js';
	import {
		ago,
		dateTime,
		formatCpuPct,
		formatRamUsage,
		gb,
		plural,
		utcTitle
	} from '#lib/domain/format.js';
	import { machineStatus } from '#lib/domain/status.js';
	import { resizeBlocker } from '#lib/domain/resize.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import GuestLogin from './GuestLogin.svelte';
	import LifecycleControls from './LifecycleControls.svelte';
	import NetworkControl from './NetworkControl.svelte';
	import { clock } from '#lib/data/clock.svelte.js';
	import { lifecycleQuery } from '#lib/data/queries.svelte.js';
	import { expiryDetail, idleDetail } from '#lib/domain/lifecycle.js';

	let {
		m,
		canUse,
		canManage,
		snapshotCount,
		ondelete,
		onarchive,
		onresize,
		onagent
	}: {
		m: Machine;
		canUse: boolean;
		canManage: boolean;
		snapshotCount: number | undefined;
		ondelete: () => void;
		/** Open the Archive dialog; undefined while archiving isn't possible (imported, busy). */
		onarchive?: () => void;
		/** Open the Resize dialog; undefined while resizing isn't possible (imported, busy, wrong state). */
		onresize?: () => void;
		onagent: () => void;
	} = $props();
	const session = getSession();
	const lifecycle = lifecycleQuery();
	const terminal = $derived(opensTerminal(m));
	const isOwner = $derived(m.owner_id === session.me.id);
	const profiles = agentProfilesQuery();
	const agentPossible = $derived(!profiles.data || usableProfiles(profiles.data, m.os).length > 0);
	const checkWhy = $derived(
		m.state !== 'running'
			? 'Start the machine first.'
			: jobs.activeFor(m.id)
				? 'Wait for the current job to finish.'
				: ''
	);
	const resizeWhy = $derived(resizeBlocker(m, !!jobs.activeFor(m.id)));

	const SCREENSHOT_INTERVAL_MS = 15_000;
	const machineId = $derived(m.id);
	const livePreview = $derived(m.state === 'running' && canUse && !m.imported);
	let previewUrl = $state<string | null>(null);
	let refreshing = $state(false);
	let refreshPreview: (() => void) | null = null;

	function preloadImage(url: string, signal: AbortSignal): Promise<boolean> {
		return new Promise((resolve) => {
			if (signal.aborted) {
				resolve(false);
				return;
			}
			const img = new Image();
			const finish = (ok: boolean) => {
				signal.removeEventListener('abort', onAbort);
				img.onload = null;
				img.onerror = null;
				resolve(ok);
			};
			const onAbort = () => finish(false);
			signal.addEventListener('abort', onAbort, { once: true });
			img.onload = () => finish(true);
			img.onerror = () => finish(false);
			img.src = url;
		});
	}

	$effect(() => {
		const id = machineId;
		if (!livePreview) return;

		let inflight: AbortController | null = null;
		let disposed = false;

		async function load() {
			if (disposed) return;
			inflight?.abort();
			const ctrl = new AbortController();
			inflight = ctrl;
			refreshing = true;
			try {
				const res = await fetch(`/api/machines/${encodeURIComponent(id)}/screenshot`, {
					cache: 'no-store',
					signal: ctrl.signal
				});
				if (!res.ok) {
					if (!disposed && !ctrl.signal.aborted) {
						const prev = untrack(() => previewUrl);
						previewUrl = null;
						if (prev) URL.revokeObjectURL(prev);
					}
					return;
				}
				const blob = await res.blob();
				if (disposed || ctrl.signal.aborted) return;
				const nextUrl = URL.createObjectURL(blob);
				const loaded = await preloadImage(nextUrl, ctrl.signal);
				if (!loaded || disposed || ctrl.signal.aborted) {
					URL.revokeObjectURL(nextUrl);
					return;
				}
				const prev = untrack(() => previewUrl);
				previewUrl = nextUrl;
				if (prev) URL.revokeObjectURL(prev);
			} catch {
				// Aborted or unreachable: keep placeholder (or clear stale frame on real error).
				if (!disposed && !ctrl.signal.aborted) {
					const prev = untrack(() => previewUrl);
					previewUrl = null;
					if (prev) URL.revokeObjectURL(prev);
				}
			} finally {
				if (inflight === ctrl) {
					inflight = null;
					refreshing = false;
				}
			}
		}

		const trigger = () => void load();
		refreshPreview = trigger;
		if (document.visibilityState === 'visible') trigger();

		const timer = setInterval(() => {
			if (document.visibilityState === 'visible') trigger();
		}, SCREENSHOT_INTERVAL_MS);

		const onVisibility = () => {
			if (document.visibilityState === 'visible') trigger();
		};
		document.addEventListener('visibilitychange', onVisibility);

		return () => {
			disposed = true;
			refreshPreview = null;
			clearInterval(timer);
			document.removeEventListener('visibilitychange', onVisibility);
			inflight?.abort();
			inflight = null;
			refreshing = false;
			const prev = untrack(() => previewUrl);
			previewUrl = null;
			if (prev) URL.revokeObjectURL(prev);
		};
	});

	const specs = $derived([
		['System', osLabel(m)],
		['Size', `${gb(m.resources.memory_mib)} RAM, ${m.resources.vcpus} vCPU`],
		[
			'Status',
			`${machineStatus(m.state, undefined).label}${m.state === 'stopped' && m.idle_stopped_hours !== null ? ` after ${m.idle_stopped_hours} h idle,` : ''} since ${dateTime(m.state_changed_at)} (${ago(m.state_changed_at)})`,
			'',
			utcTitle(m.state_changed_at)
		],
		[
			'Disk',
			m.disk_used_gib !== null
				? `${m.disk_used_gib} GB used on the host, up to ${m.resources.disk_gib} GB`
				: `Up to ${m.resources.disk_gib} GB`
		],
		[
			'IP address',
			m.ip_address ?? (m.state === 'running' ? 'Getting an address…' : 'Only while running'),
			m.ip_address ? 'mono' : ''
		],
		['Owner', `${session.nameOf(m.owner_id, m.owner_login)}${isOwner ? ' (you)' : ''}`],
		['Created', dateTime(m.created_at), '', utcTitle(m.created_at)],
		['Came from', m.imported ? 'Found on the host (made outside Testlab)' : 'Created in Testlab'],
		[
			'Deletes itself',
			expiryDetail(m, lifecycle.data, clock.now),
			'',
			m.expires_at ? utcTitle(m.expires_at) : undefined
		],
		[
			'Stops when idle',
			idleDetail(m, lifecycle.data, clock.now),
			'',
			m.idle_stop_at ? utcTitle(m.idle_stop_at) : undefined
		],
		['Shared', m.shared ? 'Yes: anyone can open and use it' : 'No: only the owner and admins'],
		...(session.isAdmin ? [['Name on the host', m.backend_ref, 'mono']] : [])
	] as [string, string, string?, string?][]);

	// null = not edited: follow the machine's notes as they change live.
	let draft = $state<string | null>(null);
	let savingNotes = $state(false);
	const notesDirty = $derived(draft !== null && draft !== m.notes);
	async function saveNotes() {
		if (draft === null) return;
		savingNotes = true;
		const r = await attempt(
			() => api.updateMachine(m.id, { notes: draft ?? '' }),
			'Couldn’t save the notes',
			() => void saveNotes()
		);
		savingNotes = false;
		if (r) {
			draft = null;
			toasts.success('Notes saved');
		}
	}
</script>

<div class="split">
	<div class="grow stack" style="gap:20px">
		<section
			class="card"
			style="padding:14px;display:flex;flex-direction:column;gap:10px"
			aria-label="Screen"
		>
			{#if m.state === 'running' && canUse}
				<a
					class="screen screen-link"
					href="/machines/{m.id}/console"
					aria-label={terminal ? `Open terminal for ${m.name}` : `Open desktop for ${m.name}`}
				>
					{#if previewUrl}
						<img src={previewUrl} alt="Live screen preview of {m.name}" class="screen-img" />
					{:else}
						<div class="glow" aria-hidden="true"></div>
						<span class="screen-text" aria-hidden="true">{terminal ? '>_' : ''}</span>
					{/if}
					<span class="screen-hover" aria-hidden="true">
						<Icon name={terminal ? 'terminal' : 'desktop'} size={15} />
						{terminal ? 'Open terminal' : 'Open desktop'}
					</span>
				</a>
			{:else}
				<div class="screen" aria-hidden="true">
					{#if m.state === 'running'}
						<div class="glow"></div>
						<span class="screen-text">{terminal ? '>_' : ''}</span>
					{:else}
						<span class="screen-text muted"><Icon name="stop" size={26} /></span>
					{/if}
				</div>
			{/if}
			<div
				class="sm muted"
				style="display:flex;justify-content:space-between;gap:12px;flex-wrap:wrap;align-items:center"
			>
				{#if m.state === 'running'}
					<span class="row" style="gap:10px">
						<span>Running.</span>
						{#if livePreview}
							<button
								type="button"
								class="link-btn sm refresh-btn"
								disabled={refreshing}
								onclick={() => refreshPreview?.()}
							>
								{refreshing ? 'Refreshing…' : 'Refresh'}
							</button>
						{/if}
					</span>
					{#if canUse}<a href="/machines/{m.id}/console">
							{terminal ? 'Open terminal' : 'Open desktop'}
						</a>{/if}
				{:else}
					<span>Screen preview appears while running.</span>
				{/if}
			</div>
		</section>

		{#if canUse && !m.imported && m.state !== 'creating'}<GuestLogin {m} />{/if}

		<section class="card pad stack" style="gap:14px" aria-labelledby="agent-t">
			<div
				style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap"
			>
				<h2 id="agent-t" class="sec-title">ControlUp agent</h2>
				<AgentBadge state={m.agent_state} />
			</div>
			<p class="sm muted">
				{#if m.agent_state === 'installed'}Reporting to ControlUp{m.agent_version
						? `, version ${m.agent_version}`
						: ''}.
				{:else if m.agent_state === 'installing'}Installing.
				{:else if m.agent_state === 'failed'}Last install failed. See the Agent tab for details.
				{:else if !agentPossible}No agent profile supports this system yet.
				{:else}Not reporting to ControlUp. Installing takes a “before-agent” snapshot first.{/if}
			</p>
			<div class="row">
				{#if m.agent_state === 'installed'}
					{#if canUse}
						{#if checkWhy}<Tip text={checkWhy}>
								<button type="button" class="btn btn-sec btn-sm" disabled>Check status</button>
							</Tip>
						{:else}<button
								type="button"
								class="btn btn-sec btn-sm"
								onclick={() => void checkAgent(m)}
							>
								Check status
							</button>{/if}
					{/if}
					<button type="button" class="btn btn-gh btn-sm" onclick={onagent}>Manage agent</button>
				{:else if m.agent_state !== 'installing' && agentPossible && canUse}
					<button type="button" class="btn btn-pri" onclick={onagent}>
						{m.agent_state === 'failed' ? 'See what happened' : 'Install agent…'}
					</button>
				{:else}
					<button type="button" class="link-btn sm" onclick={onagent}>Open the Agent tab</button>
				{/if}
			</div>
		</section>

		{#if !m.imported && m.state !== 'archived'}<NetworkControl {m} {canUse} />{/if}

		<section class="card pad stack" style="gap:10px" aria-labelledby="notes-t">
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
				class="card pad"
				aria-labelledby="arch-t"
				style="display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap"
			>
				<div style="flex:1 1 320px">
					<h2 id="arch-t" class="sec-title">Archive this machine</h2>
					<p class="sm muted" style="margin-top:2px">
						Moves it, compressed, to the archive drive{m.disk_used_gib !== null
							? `, freeing ${m.disk_used_gib} GB`
							: ''} on the host and in your disk quota. Restore it any time.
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
				class="card pad"
				aria-labelledby="del-t"
				style="display:flex;justify-content:space-between;align-items:center;gap:16px;flex-wrap:wrap;border-color:color-mix(in srgb, var(--status-error) 35%, var(--border))"
			>
				<div style="flex:1 1 320px">
					<h2 id="del-t" class="sec-title">Delete this machine</h2>
					{#if m.imported}
						<p class="sm muted" style="margin-top:2px">
							Imported machines can’t be deleted from Testlab. An admin can remove it on the host.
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

	<section class="card pad side-col stack" style="gap:2px" aria-labelledby="det-t">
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
		{#if m.state === 'running' && m.stats}
			{@const stats = m.stats}
			{@const cpuVal = Math.min(100, Math.max(0, Math.round(stats.cpu_pct)))}
			<div class="usage-box stack" style="gap:10px" aria-label="Live usage">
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
		{#if canManage}
			<label class="check" style="padding-top:12px;border-top:1px solid var(--border)">
				<input
					type="checkbox"
					checked={m.shared}
					onchange={(e) => void setShared(m, e.currentTarget.checked)}
				/>
				<span>
					<span class="label">Share</span><span class="help" style="display:block;margin-top:2px">
						{SHARE_HELP}
					</span>
				</span>
			</label>
			{#if !m.imported}<LifecycleControls {m} settings={lifecycle.data} />{/if}
		{/if}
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
		background: linear-gradient(160deg, #27272b, #161619 60%, #0d0d0f);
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
		background: rgb(17 17 19 / 0.82);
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
</style>
