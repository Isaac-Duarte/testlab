<script lang="ts">
	// One software pack card on the Machine → Software tab: status, lifecycle actions,
	// inline Day-2 action trays (<=3 non-confirm params), auto-expanding health checks when
	// unhealthy, dedicated collected-logs footer, and guided checklists.
	import { untrack } from 'svelte';
	import { packsApi } from '#lib/api/packs.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
	import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import {
		checkMachinePack,
		collectMachinePackLogs,
		completeGuidedPack,
		runMachinePackAction,
		tickGuidedPackStep
	} from '#lib/data/pack-actions.js';
	import { getSession } from '#lib/data/queries.svelte.js';
	import { ago, dateTime, utcTitle } from '#lib/domain/format.js';
	import { fileSize } from '#lib/domain/images.js';
	import { healthCheckItemLook, isPackInstalledState, packHealthLook } from '#lib/domain/packs.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import Segmented from '#lib/ui/Segmented.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import { asText, visibleParams } from './param-helpers.js';

	let {
		m,
		pack,
		canAct,
		execDisabledReason,
		day2Actions,
		activeTrayKey = null,
		onopentray,
		oninstall,
		onuninstall,
		onaction
	}: {
		m: Machine;
		pack: MachinePackDetail;
		canAct: boolean;
		execDisabledReason: string;
		day2Actions: PackActionDef[];
		activeTrayKey?: string | null;
		onopentray?: (key: string | null) => void;
		oninstall: (packId: string, profileId?: string) => void;
		onuninstall: (pack: MachinePackDetail) => void;
		onaction: (pack: MachinePackDetail, action: PackActionDef) => void;
	} = $props();

	const session = getSession();
	const effectiveCanAct = $derived(canAct && session.canWriteMachines);
	const look = $derived(packHealthLook(pack));
	const checks = $derived(pack.health?.checks ?? []);
	const isInstalled = $derived(isPackInstalledState(pack.state));
	const isUnhealthy = $derived(
		pack.state === 'failed' ||
			pack.state === 'degraded' ||
			(pack.state === 'installed' && !pack.healthy && !pack.deferred_start)
	);

	// Auto-expand health checks when degraded/unhealthy; keep collapsed when healthy.
	let checksExpanded = $state(untrack(() => isUnhealthy));
	let trayParams = $state<Record<string, unknown>>({});
	let trayBusy = $state(false);

	function trayKeyFor(act: PackActionDef): string {
		return `${pack.pack_id}:${act.slug}`;
	}

	function usesInlineTray(act: PackActionDef): boolean {
		const params = visibleParams(act.params, m.os);
		return !act.confirm && params.length > 0 && params.length <= 3;
	}

	const openTrayAction = $derived(
		day2Actions.find((a) => activeTrayKey === trayKeyFor(a) && usesInlineTray(a)) ?? null
	);

	function handleActionClick(act: PackActionDef) {
		if (!usesInlineTray(act)) {
			onaction(pack, act);
			return;
		}
		const key = trayKeyFor(act);
		if (activeTrayKey === key) {
			onopentray?.(null);
			return;
		}
		const defaults: Record<string, unknown> = {};
		for (const p of visibleParams(act.params, m.os)) {
			if (p.default !== undefined) defaults[p.key] = p.default;
			else if (p.kind === 'enum' && p.values?.[0]) defaults[p.key] = p.values[0];
		}
		trayParams = defaults;
		onopentray?.(key);
	}

	async function submitInlineTray(e: SubmitEvent) {
		e.preventDefault();
		if (!openTrayAction || trayBusy) return;
		trayBusy = true;
		const act = openTrayAction;
		const submitted = { ...trayParams };
		onopentray?.(null);
		try {
			await runMachinePackAction(m, pack.pack_id, act.slug, act.label, submitted);
		} finally {
			trayBusy = false;
		}
	}
</script>

<article class="pack-card stack g-12">
	<div class="between">
		<div class="stack g-4 min-0 grow">
			<div class="row g-8">
				<span class="semi">{pack.pack_name}</span>
				<StatusBadge {look} />
				<span class="xs muted wrap-any">
					{#if pack.profile_name}{pack.profile_name}{/if}
					{#if pack.version}
						{pack.profile_name ? ' · ' : ''}<code class="mono">v{pack.version}</code>
					{/if}
					{#if pack.in_clean_snapshot}
						{pack.profile_name || pack.version ? ' · ' : ''}In clean snapshot
					{/if}
				</span>
			</div>
			{#if pack.summary}
				<p class="sm muted">{pack.summary}</p>
			{/if}
			<div class="row g-8 xs muted">
				{#if pack.installed_at}
					<span title={utcTitle(pack.installed_at)}>
						Installed {ago(pack.installed_at, clock.now.getTime())}
					</span>
				{/if}
				{#if pack.checked_at}
					<span title={utcTitle(pack.checked_at)}>
						· Checked {ago(pack.checked_at, clock.now.getTime())}
					</span>
				{/if}
			</div>
		</div>

		{#if effectiveCanAct && pack.mode === 'automatic'}
			<div class="row g-6">
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={!!execDisabledReason}
					onclick={() => void checkMachinePack(m, pack.pack_id, pack.pack_name)}
				>
					Check
				</button>
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={!!execDisabledReason}
					onclick={() => void collectMachinePackLogs(m, pack.pack_id, pack.pack_name)}
				>
					Collect logs
				</button>
				<button
					type="button"
					class="btn btn-sec btn-sm"
					disabled={!!execDisabledReason}
					onclick={() => oninstall(pack.pack_id, pack.profile_id)}
				>
					{isInstalled ? 'Reinstall' : 'Install'}
				</button>
				{#if isInstalled}
					<button
						type="button"
						class="btn btn-red btn-sm"
						disabled={!!execDisabledReason}
						onclick={() => onuninstall(pack)}
					>
						Uninstall
					</button>
				{/if}
			</div>
		{/if}
	</div>

	{#if (day2Actions.length > 0 && effectiveCanAct) || checks.length > 0}
		<div class="row g-8">
			{#if day2Actions.length > 0 && effectiveCanAct}
				<span class="xs muted">Actions:</span>
				{#each day2Actions as act (act.slug)}
					{@const isOpen = activeTrayKey === trayKeyFor(act)}
					<button
						type="button"
						class="btn btn-sec btn-sm"
						class:tray-open={isOpen}
						aria-expanded={usesInlineTray(act) ? isOpen : undefined}
						disabled={!!execDisabledReason}
						title={act.description || act.label}
						onclick={() => handleActionClick(act)}
					>
						{act.label}{usesInlineTray(act) ? '…' : ''}
					</button>
				{/each}
			{/if}

			{#if checks.length > 0}
				<button
					type="button"
					class="disclosure-btn"
					aria-expanded={checksExpanded}
					onclick={() => (checksExpanded = !checksExpanded)}
				>
					<span>{checksExpanded ? 'Hide' : 'Show'} health checks ({checks.length})</span>
					<Icon name="chevronDown" size={12} />
				</button>
			{/if}
		</div>
	{/if}

	<!-- Inline Day-2 Action Tray (<=3 non-confirm params) -->
	{#if openTrayAction}
		{@const trayFields = visibleParams(openTrayAction.params, m.os)}
		<form class="action-tray stack g-10" onsubmit={submitInlineTray}>
			<div class="between">
				<div class="row g-12 min-0">
					<span class="sm semi">{openTrayAction.label}</span>
					{#each trayFields as p (p.key)}
						{#if p.kind === 'enum' && p.values && p.values.length <= 4}
							<Segmented
								value={asText(trayParams[p.key] ?? p.default ?? p.values[0])}
								label={p.label}
								options={p.values.map((v) => ({ value: v, label: v }))}
								onchange={(v: string) => (trayParams = { ...trayParams, [p.key]: v })}
							/>
						{:else if p.kind === 'bool'}
							<label class="check">
								<input
									type="checkbox"
									checked={Boolean(trayParams[p.key] ?? p.default)}
									onchange={(e) =>
										(trayParams = { ...trayParams, [p.key]: e.currentTarget.checked })}
								/>
								<span class="sm">{p.label}</span>
							</label>
						{:else if p.kind === 'enum' && p.values}
							<select
								class="input sm"
								style="width:auto"
								aria-label={p.label}
								value={asText(trayParams[p.key] ?? p.default)}
								onchange={(e) => (trayParams = { ...trayParams, [p.key]: e.currentTarget.value })}
							>
								{#each p.values as v (v)}<option value={v}>{v}</option>{/each}
							</select>
						{:else}
							<input
								class="input sm mono"
								style="max-width:220px"
								type={p.kind === 'int' ? 'number' : 'text'}
								required={p.required}
								aria-label={p.label}
								placeholder={p.label}
								value={asText(trayParams[p.key])}
								oninput={(e) => {
									const raw = e.currentTarget.value;
									trayParams = {
										...trayParams,
										[p.key]: p.kind === 'int' && raw !== '' ? Number(raw) : raw
									};
								}}
							/>
						{/if}
					{/each}
				</div>
				<div class="row g-6">
					<button type="button" class="btn btn-sec btn-sm" onclick={() => onopentray?.(null)}>
						Cancel
					</button>
					<button type="submit" class="btn btn-sec btn-sm" disabled={trayBusy}>
						{trayBusy ? 'Running…' : 'Run action'}
					</button>
				</div>
			</div>
			{#if openTrayAction.description}
				<p class="xs muted">{openTrayAction.description}</p>
			{/if}
		</form>
	{/if}

	<!-- Expandable Health Checks Table (hides DETAIL header on narrow mobile widths) -->
	{#if checks.length > 0 && checksExpanded}
		<div class="checks-table" role="table" aria-label="Health checks for {pack.pack_name}">
			<div role="row" class="check-row check-head">
				<span role="columnheader">Check</span>
				<span role="columnheader">Status</span>
				<span role="columnheader">Detail</span>
			</div>
			{#each checks as chk (chk.name)}
				{@const cLook = healthCheckItemLook(chk.status)}
				<div role="row" class="check-row">
					<span role="cell" class="sm semi">{chk.name}</span>
					<span role="cell"><StatusBadge look={cLook} dense /></span>
					<span role="cell" class="xs muted wrap-any">{chk.detail ?? '—'}</span>
				</div>
			{/each}
		</div>
	{/if}

	<!-- Guided Checklist -->
	{#if pack.mode === 'guided' && pack.steps.length > 0}
		<div class="guided-box stack g-10">
			<div class="between">
				<span class="label">
					Guided checklist ({pack.steps.filter((s) => s.done).length} of {pack.steps.length})
				</span>
				{#if effectiveCanAct && pack.steps.some((s) => !s.done)}
					<button
						type="button"
						class="btn btn-sec btn-sm"
						onclick={() =>
							void completeGuidedPack(m, pack.pack_id, pack.pack_name, pack.profile_id)}
					>
						<Icon name="check" size={13} />Mark all done
					</button>
				{/if}
			</div>
			<ol class="plain stack g-8">
				{#each pack.steps as step (step.index)}
					<li class="guided-step">
						<label class="check">
							<input
								type="checkbox"
								checked={step.done}
								disabled={!effectiveCanAct}
								onchange={(e) =>
									void tickGuidedPackStep(
										m,
										pack.pack_id,
										step.index,
										e.currentTarget.checked,
										pack.profile_id
									)}
							/>
							<div class="stack g-2 min-0 grow">
								<Markdown text={step.text} class="sm" />
								{#if step.done && step.done_at}
									<span class="xs muted">
										Completed {ago(step.done_at, clock.now.getTime())}{step.done_by
											? ` by ${step.done_by}`
											: ''}
									</span>
								{/if}
							</div>
						</label>
					</li>
				{/each}
			</ol>
		</div>
	{/if}

	<!-- Dedicated Collected Logs Footer Strip -->
	{#if pack.logs}
		<div class="logs-footer between xs muted">
			<span>
				Last logs collected {dateTime(pack.logs.collected_at)} ({fileSize(pack.logs.size_bytes)})
			</span>
			<a
				class="btn btn-sec btn-sm"
				href={packsApi.packLogsDownloadUrl(m.id, pack.pack_id, pack.logs.job_id)}
				download
			>
				<Icon name="download" size={13} />Download logs (.zip)
			</a>
		</div>
	{/if}
</article>

<style>
	.pack-card {
		padding: 14px 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--card);
	}
	.tray-open {
		border: 1px solid var(--ring);
		background: var(--secondary-hover);
		font-weight: 600;
	}
	.disclosure-btn {
		appearance: none;
		display: inline-flex;
		align-items: center;
		gap: 6px;
		height: var(--control-height-sm);
		padding: 0 10px;
		border-radius: var(--radius-md);
		border: 1px solid var(--border);
		background: transparent;
		color: var(--foreground);
		font: 500 12.5px/1 var(--font-sans);
		cursor: pointer;
		transition: background var(--duration-fast) var(--ease-standard);
	}
	.disclosure-btn:hover {
		background: var(--hover);
	}
	.disclosure-btn :global(svg) {
		transition: transform var(--t-mid) var(--ease-standard);
	}
	.disclosure-btn[aria-expanded='true'] :global(svg) {
		transform: rotate(180deg);
	}
	.action-tray {
		padding: 12px 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
		animation: tl-fade-in 120ms var(--ease-enter) both;
	}
	.checks-table {
		border: 1px solid var(--border);
		border-radius: var(--radius-sm);
		overflow: hidden;
		animation: tl-fade-in 120ms var(--ease-enter) both;
	}
	.check-row {
		display: grid;
		grid-template-columns: minmax(140px, 1.3fr) 100px minmax(140px, 2fr);
		gap: 10px;
		align-items: center;
		padding: 8px 12px;
		border-top: 1px solid var(--border);
	}
	.check-row:first-child {
		border-top: 0;
	}
	.check-head {
		background: var(--muted);
		font-size: 11px;
		font-weight: 600;
		letter-spacing: 0.03em;
		text-transform: uppercase;
		color: var(--muted-foreground);
	}
	@media (max-width: 600px) {
		.check-row {
			grid-template-columns: minmax(0, 1fr) auto;
			gap: 4px 10px;
		}
		.check-row:not(.check-head) > :last-child {
			grid-column: 1 / -1;
		}
		.check-row.check-head > :last-child {
			display: none;
		}
	}
	.guided-box {
		padding: 12px;
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.guided-step {
		padding: 8px 10px;
		border-radius: var(--radius-sm);
		background: var(--card);
		border: 1px solid var(--border);
	}
	.logs-footer {
		border-top: 1px solid var(--border);
		padding-top: 10px;
	}
	@media (prefers-reduced-motion: reduce) {
		.disclosure-btn,
		.disclosure-btn :global(svg) {
			transition: none;
		}
		.action-tray,
		.checks-table {
			animation: none;
		}
	}
</style>
