<script lang="ts">
	// One software pack card on the Machine → Software tab: status, lifecycle actions,
	// Day-2 actions, collected log downloads, expandable health checks, and guided checklists.
	import { packsApi } from '#lib/api/packs.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
	import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
	import { clock } from '#lib/data/clock.svelte.js';
	import {
		checkMachinePack,
		collectMachinePackLogs,
		completeGuidedPack,
		tickGuidedPackStep
	} from '#lib/data/pack-actions.js';
	import { ago, dateTime, utcTitle } from '#lib/domain/format.js';
	import { fileSize } from '#lib/domain/images.js';
	import { healthCheckItemLook, isPackInstalledState, packHealthLook } from '#lib/domain/packs.js';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';

	let {
		m,
		pack,
		canAct,
		execDisabledReason,
		day2Actions,
		oninstall,
		onuninstall,
		onaction
	}: {
		m: Machine;
		pack: MachinePackDetail;
		canAct: boolean;
		execDisabledReason: string;
		day2Actions: PackActionDef[];
		oninstall: (packId: string, profileId?: string) => void;
		onuninstall: (pack: MachinePackDetail) => void;
		onaction: (pack: MachinePackDetail, action: PackActionDef) => void;
	} = $props();

	let checksExpanded = $state(false);

	const look = $derived(packHealthLook(pack));
	const checks = $derived(pack.health?.checks ?? []);
	const isInstalled = $derived(isPackInstalledState(pack.state));
</script>

<article class="pack-card stack g-12">
	<div class="between">
		<div class="stack g-4 min-0">
			<div class="row g-8">
				<span class="semi">{pack.pack_name}</span>
				<StatusBadge {look} />
				{#if pack.profile_name}
					<span class="chip">{pack.profile_name}</span>
				{/if}
				{#if pack.version}
					<span class="chip mono">v{pack.version}</span>
				{/if}
				{#if pack.in_clean_snapshot}
					<span class="chip ok">In clean snapshot</span>
				{/if}
			</div>
			{#if pack.summary}
				<p class="sm muted">{pack.summary}</p>
			{/if}
			<div class="row g-10 xs muted">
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

		{#if canAct}
			<div class="row g-6">
				{#if pack.mode === 'automatic'}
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
						onclick={() => oninstall(pack.pack_id, pack.profile_id)}
					>
						{isInstalled ? 'Reinstall' : 'Install'}
					</button>
					<button
						type="button"
						class="btn btn-sec btn-sm"
						disabled={!!execDisabledReason}
						onclick={() => void collectMachinePackLogs(m, pack.pack_id, pack.pack_name)}
					>
						Collect logs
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
				{/if}
			</div>
		{/if}
	</div>

	{#if day2Actions.length > 0 && canAct}
		<div class="row g-6">
			<span class="xs muted">Actions:</span>
			{#each day2Actions as act (act.slug)}
				<button
					type="button"
					class="btn btn-gh btn-sm"
					disabled={!!execDisabledReason}
					title={act.description || act.label}
					onclick={() => onaction(pack, act)}
				>
					<Icon name="play" size={12} />{act.label}
				</button>
			{/each}
		</div>
	{/if}

	{#if pack.logs}
		<div class="row g-10 xs muted">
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

	{#if checks.length > 0}
		<div class="stack g-8">
			<button
				type="button"
				class="link-btn xs"
				style="align-self:flex-start"
				onclick={() => (checksExpanded = !checksExpanded)}
			>
				{checksExpanded ? 'Hide' : 'Show'} health checks ({checks.length})
			</button>
			{#if checksExpanded}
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
		</div>
	{/if}

	{#if pack.mode === 'guided' && pack.steps.length > 0}
		<div class="guided-box stack g-10">
			<div class="between">
				<span class="label">
					Guided checklist ({pack.steps.filter((s) => s.done).length} of {pack.steps.length})
				</span>
				{#if canAct && pack.steps.some((s) => !s.done)}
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
								disabled={!canAct}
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
</article>

<style>
	.pack-card {
		padding: 14px 16px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--card);
	}
	.checks-table {
		border: 1px solid var(--border);
		border-radius: var(--radius-sm);
		overflow: hidden;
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
		.check-row > :last-child {
			grid-column: 1 / -1;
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
</style>
