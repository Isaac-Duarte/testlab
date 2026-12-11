<script lang="ts">
	// Machine → Software tab (replacing legacy AgentTab):
	// 1. Installed & available software packs with health badges, expandable structured `checks[]`,
	//    Day-2 action buttons, Install/Reinstall/Check/Uninstall/Collect logs + zip download,
	//    and persistent Guided Markdown checklists with "Mark all done".
	// 2. Runbooks runner section: pick runbook, fill typed params, run, view structured JSON/stdout/stderr
	//    and download diagnostic bundle zip.
	import { packsApi } from '#lib/api/packs.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { MachinePackDetail } from '#lib/api/types/MachinePackDetail.js';
	import type { PackActionDef } from '#lib/api/types/PackActionDef.js';
	import type { ParamDef } from '#lib/api/types/ParamDef.js';
	import type { RunbookRunResult } from '#lib/api/types/RunbookRunResult.js';
	import type { RunbookScript } from '#lib/api/types/RunbookScript.js';
	import type { SoftwarePack } from '#lib/api/types/SoftwarePack.js';
	import { attempt } from '#lib/data/actions.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import {
		checkMachinePack,
		collectMachinePackLogs,
		completeGuidedPack,
		installMachinePack,
		runMachinePackAction,
		runMachineRunbook,
		tickGuidedPackStep,
		uninstallMachinePack
	} from '#lib/data/pack-actions.js';
	import {
		getSession,
		machinePacksQuery,
		packProfilesQuery,
		packsQuery,
		runbooksQuery
	} from '#lib/data/queries.svelte.js';
	import { ago, dateTime, utcTitle } from '#lib/domain/format.js';
	import { fileSize } from '#lib/domain/images.js';
	import {
		defaultProfileIdForPack,
		healthCheckItemLook,
		isPackInstalledState,
		packHealthLook,
		packsForOs,
		profilesForPack
	} from '#lib/domain/packs.js';
	import Dialog from '#lib/ui/Dialog.svelte';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Markdown from '#lib/ui/Markdown.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import StatusBadge from '#lib/ui/StatusBadge.svelte';
	import Tip from '#lib/ui/Tip.svelte';

	let {
		m,
		canAct,
		onmakeimage
	}: {
		m: Machine;
		canAct: boolean;
		onmakeimage?: () => void;
	} = $props();

	const session = getSession();
	const machinePacks = machinePacksQuery(() => m.id);
	const allPacks = packsQuery();
	const allProfiles = packProfilesQuery();
	const allRunbooks = runbooksQuery();

	const compatiblePacks = $derived(packsForOs(allPacks.data, m.os));
	const compatibleRunbooks = $derived(
		(allRunbooks.data ?? []).filter((r) => Boolean(r.manifest.os[m.os]))
	);
	const running = $derived(m.state === 'running');
	const working = $derived(!!jobs.activeFor(m.id));
	const execDisabledReason = $derived(
		!running ? 'Start the machine first.' : working ? 'Wait for the current job to finish.' : ''
	);

	// Cache full pack manifests on demand so Day-2 actions and install_options are available.
	let packDetails = $state<Record<string, SoftwarePack>>({});
	$effect(() => {
		const ids = (machinePacks.data ?? []).map((p) => p.pack_id);
		for (const id of ids) {
			if (!packDetails[id]) {
				void packsApi.getPack(id).then(
					(full) => {
						packDetails = { ...packDetails, [id]: full };
					},
					() => {}
				);
			}
		}
	});

	let expandedChecks = $state<Record<string, boolean>>({});
	let uninstallTarget = $state<MachinePackDetail | null>(null);

	// Install pack dialog state
	let installOpen = $state(false);
	let installPackId = $state('');
	let installProfileId = $state('');
	let installOptions = $state<Record<string, unknown>>({});
	let installPackManifest = $state<SoftwarePack | null>(null);
	let installBusy = $state(false);

	const installPackSummary = $derived(compatiblePacks.find((p) => p.id === installPackId));
	const installProfiles = $derived(
		installPackId ? profilesForPack(allProfiles.data, installPackId) : []
	);
	const installOptionDefs = $derived(
		(installPackManifest?.manifest.install_options ?? []).filter(
			(o) => !o.os_only || o.os_only.length === 0 || o.os_only.includes(m.os)
		)
	);

	async function loadInstallManifest(packId: string) {
		if (!packId) {
			installPackManifest = null;
			return;
		}
		if (packDetails[packId]) {
			installPackManifest = packDetails[packId]!;
			return;
		}
		const full = await packsApi.getPack(packId).catch(() => null);
		if (full) {
			packDetails = { ...packDetails, [packId]: full };
			if (installPackId === packId) installPackManifest = full;
		}
	}

	function openInstallDialog(preselectPackId?: string, preselectProfileId?: string) {
		const target =
			(preselectPackId && compatiblePacks.find((p) => p.id === preselectPackId)) ||
			compatiblePacks[0];
		installPackId = target?.id ?? '';
		installProfileId =
			preselectProfileId ??
			(target ? (defaultProfileIdForPack(target, allProfiles.data ?? []) ?? '') : '');
		installOptions = {};
		installOpen = true;
		if (installPackId) void loadInstallManifest(installPackId);
	}

	function onSelectInstallPack(nextId: string) {
		installPackId = nextId;
		const summary = compatiblePacks.find((p) => p.id === nextId);
		installProfileId = summary
			? (defaultProfileIdForPack(summary, allProfiles.data ?? []) ?? '')
			: '';
		installOptions = {};
		void loadInstallManifest(nextId);
	}

	async function submitInstall(e: SubmitEvent) {
		e.preventDefault();
		if (installBusy || !installPackSummary) return;
		installBusy = true;
		try {
			await installMachinePack(m, installPackSummary.id, installPackSummary.name, {
				...(installProfileId ? { profile_id: installProfileId } : {}),
				options: installOptions
			});
			installOpen = false;
		} finally {
			installBusy = false;
		}
	}

	// Day-2 Action prompt dialog state
	let actionPrompt = $state<{
		pack: MachinePackDetail;
		action: PackActionDef;
	} | null>(null);
	let actionParams = $state<Record<string, unknown>>({});

	function triggerPackAction(pack: MachinePackDetail, action: PackActionDef) {
		if (action.confirm || (action.params && action.params.length > 0)) {
			actionPrompt = { pack, action };
			actionParams = {};
			for (const p of action.params ?? []) {
				if (p.default !== undefined) actionParams[p.key] = p.default;
			}
			return;
		}
		void runMachinePackAction(m, pack.pack_id, action.slug, action.label);
	}

	async function submitPackAction(e: SubmitEvent) {
		e.preventDefault();
		const target = actionPrompt;
		if (!target) return;
		actionPrompt = null;
		await runMachinePackAction(
			m,
			target.pack.pack_id,
			target.action.slug,
			target.action.label,
			actionParams
		);
	}

	// Runbook runner drawer / section state
	let selectedRunbookId = $state('');
	let runbookParams = $state<Record<string, unknown>>({});
	let runbookConfirmOpen = $state(false);
	let runbookRunning = $state(false);
	let runbookResult = $state<RunbookRunResult | null>(null);
	let runbookError = $state<unknown>(null);

	const selectedRunbook = $derived<RunbookScript | undefined>(
		compatibleRunbooks.find((r) => r.id === selectedRunbookId) ?? compatibleRunbooks[0]
	);

	$effect(() => {
		if (!selectedRunbookId && compatibleRunbooks[0]) {
			selectedRunbookId = compatibleRunbooks[0].id;
		}
	});

	function selectRunbook(id: string) {
		selectedRunbookId = id;
		runbookParams = {};
		runbookResult = null;
		runbookError = null;
		const rb = compatibleRunbooks.find((r) => r.id === id);
		for (const p of rb?.manifest.params ?? []) {
			if (p.default !== undefined) runbookParams[p.key] = p.default;
		}
	}

	function visibleParams(params: ParamDef[] | undefined): ParamDef[] {
		return (params ?? []).filter(
			(p) =>
				p.kind !== 'secret' && (!p.os_only || p.os_only.length === 0 || p.os_only.includes(m.os))
		);
	}

	async function executeRunbook() {
		const rb = selectedRunbook;
		if (!rb || runbookRunning) return;
		runbookConfirmOpen = false;
		runbookRunning = true;
		runbookError = null;
		runbookResult = null;
		try {
			const job = await runMachineRunbook(m, rb.slug, rb.name, runbookParams);
			if (!job) return;
			const done = await jobs.waitFor(job.id);
			if (done.state === 'succeeded') {
				const res = await attempt(
					() => packsApi.getRunbookResult(m.id, job.id),
					'Couldn’t load runbook output'
				);
				if (res) runbookResult = res;
			}
		} catch (err) {
			runbookError = err;
		} finally {
			runbookRunning = false;
		}
	}

	function actionsForPack(pack: MachinePackDetail): PackActionDef[] {
		const full = packDetails[pack.pack_id];
		if (!full?.manifest.actions) return [];
		return full.manifest.actions.filter(
			(a) => Boolean(a.os[m.os]) && (!a.requires_installed || isPackInstalledState(pack.state))
		);
	}

	function asText(v: unknown): string {
		return typeof v === 'string' || typeof v === 'number' || typeof v === 'boolean'
			? String(v)
			: '';
	}
</script>

<div class="stack g-20">
	<section class="card pad stack g-16" aria-labelledby="sw-packs-t">
		<div class="between">
			<div>
				<h2 id="sw-packs-t" class="sec-title">Software packs</h2>
				<p class="sm muted" style="margin-top:2px">
					Managed packages, health checks, Day-2 actions, diagnostic logs, and guided checklists.
				</p>
			</div>
			{#if canAct && compatiblePacks.length > 0}
				{#if execDisabledReason}
					<Tip text={execDisabledReason}>
						<button type="button" class="btn btn-pri btn-sm" disabled>
							<Icon name="plus" size={14} />Install pack…
						</button>
					</Tip>
				{:else}
					<button type="button" class="btn btn-pri btn-sm" onclick={() => openInstallDialog()}>
						<Icon name="plus" size={14} />Install pack…
					</button>
				{/if}
			{/if}
		</div>

		{#if machinePacks.isPending}
			<div class="stack g-10" aria-busy="true">
				<Skeleton h="84px" r="10px" />
			</div>
		{:else if machinePacks.isError}
			<ErrorNote
				error={machinePacks.error}
				context="Couldn’t load software packs"
				onretry={() => machinePacks.refetch()}
			/>
		{:else if !machinePacks.data || machinePacks.data.length === 0}
			<div class="stack g-10">
				<p class="sm muted">
					{#if compatiblePacks.length === 0}
						No software packs support this operating system yet.{#if session.isAdmin}
							Add one on <a href="/admin/software">Software</a>.{/if}
					{:else}
						No software packs installed on {m.name} yet.
					{/if}
				</p>
			</div>
		{:else}
			<div class="stack g-14">
				{#each machinePacks.data as p (p.pack_id)}
					{@const look = packHealthLook(p)}
					{@const checks = p.health?.checks ?? []}
					{@const day2 = actionsForPack(p)}
					{@const isInstalled = isPackInstalledState(p.state)}
					<article class="pack-card stack g-12">
						<div class="between">
							<div class="stack g-4 min-0">
								<div class="row g-8">
									<span class="semi">{p.pack_name}</span>
									<StatusBadge {look} />
									{#if p.profile_name}
										<span class="chip">{p.profile_name}</span>
									{/if}
									{#if p.version}
										<span class="chip mono">v{p.version}</span>
									{/if}
									{#if p.in_clean_snapshot}
										<span class="chip ok">In clean snapshot</span>
									{/if}
								</div>
								{#if p.summary}
									<p class="sm muted">{p.summary}</p>
								{/if}
								<div class="row g-10 xs muted">
									{#if p.installed_at}
										<span title={utcTitle(p.installed_at)}>Installed {ago(p.installed_at)}</span>
									{/if}
									{#if p.checked_at}
										<span title={utcTitle(p.checked_at)}>· Checked {ago(p.checked_at)}</span>
									{/if}
								</div>
							</div>

							{#if canAct}
								<div class="row g-6">
									{#if p.mode === 'automatic'}
										<button
											type="button"
											class="btn btn-sec btn-sm"
											disabled={!!execDisabledReason}
											onclick={() => void checkMachinePack(m, p.pack_id, p.pack_name)}
										>
											Check
										</button>
										<button
											type="button"
											class="btn btn-sec btn-sm"
											disabled={!!execDisabledReason}
											onclick={() => openInstallDialog(p.pack_id, p.profile_id)}
										>
											{isInstalled ? 'Reinstall' : 'Install'}
										</button>
										<button
											type="button"
											class="btn btn-sec btn-sm"
											disabled={!!execDisabledReason}
											onclick={() => void collectMachinePackLogs(m, p.pack_id, p.pack_name)}
										>
											Collect logs
										</button>
										{#if isInstalled}
											<button
												type="button"
												class="btn btn-red btn-sm"
												disabled={!!execDisabledReason}
												onclick={() => (uninstallTarget = p)}
											>
												Uninstall
											</button>
										{/if}
									{/if}
								</div>
							{/if}
						</div>

						{#if day2.length > 0 && canAct}
							<div class="row g-6">
								<span class="xs muted">Actions:</span>
								{#each day2 as act (act.slug)}
									<button
										type="button"
										class="btn btn-gh btn-sm"
										disabled={!!execDisabledReason}
										title={act.description || act.label}
										onclick={() => triggerPackAction(p, act)}
									>
										<Icon name="play" size={12} />{act.label}
									</button>
								{/each}
							</div>
						{/if}

						{#if p.logs}
							<div class="row g-10 xs muted">
								<span>
									Last logs collected {dateTime(p.logs.collected_at)} ({fileSize(
										p.logs.size_bytes
									)})
								</span>
								<a
									class="btn btn-sec btn-sm"
									href={packsApi.packLogsDownloadUrl(m.id, p.pack_id, p.logs.job_id)}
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
									onclick={() => (expandedChecks[p.pack_id] = !expandedChecks[p.pack_id])}
								>
									{expandedChecks[p.pack_id] ? 'Hide' : 'Show'} health checks ({checks.length})
								</button>
								{#if expandedChecks[p.pack_id]}
									<div
										class="checks-table"
										role="table"
										aria-label="Health checks for {p.pack_name}"
									>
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

						{#if p.mode === 'guided' && p.steps.length > 0}
							<div class="guided-box stack g-10">
								<div class="between">
									<span class="label">
										Guided checklist ({p.steps.filter((s) => s.done).length} of {p.steps.length})
									</span>
									{#if canAct && p.steps.some((s) => !s.done)}
										<button
											type="button"
											class="btn btn-sec btn-sm"
											onclick={() =>
												void completeGuidedPack(m, p.pack_id, p.pack_name, p.profile_id)}
										>
											<Icon name="check" size={13} />Mark all done
										</button>
									{/if}
								</div>
								<ol class="plain stack g-8">
									{#each p.steps as step (step.index)}
										<li class="guided-step">
											<label class="check">
												<input
													type="checkbox"
													checked={step.done}
													disabled={!canAct}
													onchange={(e) =>
														void tickGuidedPackStep(
															m,
															p.pack_id,
															step.index,
															e.currentTarget.checked,
															p.profile_id
														)}
												/>
												<div class="stack g-2 min-0 grow">
													<Markdown text={step.text} class="sm" />
													{#if step.done && step.done_at}
														<span class="xs muted">
															Completed {ago(step.done_at)}{step.done_by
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
				{/each}
			</div>
		{/if}

		{#if onmakeimage && (machinePacks.data?.some((p) => isPackInstalledState(p.state)) ?? false)}
			<div class="note info">
				<Icon name="info" />
				<span>
					Capture this setup as a reusable base image?
					<button type="button" class="link-btn" onclick={onmakeimage}>Make base image…</button>
				</span>
			</div>
		{/if}
	</section>

	<section class="card pad stack g-16" aria-labelledby="sw-runbooks-t">
		<div class="between">
			<div>
				<h2 id="sw-runbooks-t" class="sec-title">Runbooks</h2>
				<p class="sm muted" style="margin-top:2px">
					Run curated diagnostic or maintenance scripts inside {m.name}.
				</p>
			</div>
		</div>

		{#if allRunbooks.isPending}
			<Skeleton h="64px" r="8px" />
		{:else if compatibleRunbooks.length === 0}
			<p class="sm muted">
				No runbooks configured for this operating system.{#if session.isAdmin}
					Add one under <a href="/admin/software?tab=runbooks">Software → Runbooks</a>.{/if}
			</p>
		{:else}
			<div class="stack g-14">
				<div class="runbook-pick">
					<div class="field" style="flex:1 1 240px">
						<label class="label" for="rb-select">Runbook</label>
						<select
							id="rb-select"
							class="input"
							value={selectedRunbook?.id ?? ''}
							onchange={(e) => selectRunbook(e.currentTarget.value)}
						>
							{#each compatibleRunbooks as rb (rb.id)}
								<option value={rb.id}>{rb.name} ({rb.category})</option>
							{/each}
						</select>
					</div>
					{#if canAct && selectedRunbook}
						<button
							type="button"
							class="btn btn-pri"
							style="align-self:flex-end"
							disabled={!!execDisabledReason || runbookRunning}
							onclick={() => {
								if (selectedRunbook?.manifest.confirm) runbookConfirmOpen = true;
								else void executeRunbook();
							}}
						>
							<Icon name="play" size={14} />{runbookRunning ? 'Running…' : 'Run'}
						</button>
					{/if}
				</div>

				{#if selectedRunbook}
					{#if selectedRunbook.description}
						<p class="sm muted">{selectedRunbook.description}</p>
					{/if}
					{@const rbParams = visibleParams(selectedRunbook.manifest.params)}
					{#if rbParams.length > 0}
						<div class="param-grid">
							{#each rbParams as p (p.key)}
								<div class="field">
									<label class="label" for="rbp-{p.key}">
										{p.label}{#if p.required}<span class="xs err-text"> *</span>{/if}
									</label>
									{#if p.kind === 'bool'}
										<label class="check">
											<input
												id="rbp-{p.key}"
												type="checkbox"
												checked={Boolean(runbookParams[p.key] ?? p.default)}
												onchange={(e) =>
													(runbookParams = { ...runbookParams, [p.key]: e.currentTarget.checked })}
											/>
											<span class="sm">Enabled</span>
										</label>
									{:else if p.kind === 'enum' && p.values}
										<select
											id="rbp-{p.key}"
											class="input sm"
											value={asText(runbookParams[p.key] ?? p.default)}
											onchange={(e) =>
												(runbookParams = { ...runbookParams, [p.key]: e.currentTarget.value })}
										>
											<option value="">Select…</option>
											{#each p.values as v (v)}<option value={v}>{v}</option>{/each}
										</select>
									{:else if p.kind === 'int'}
										<input
											id="rbp-{p.key}"
											class="input sm num"
											type="number"
											step="1"
											value={runbookParams[p.key] !== undefined ? String(runbookParams[p.key]) : ''}
											oninput={(e) =>
												(runbookParams = {
													...runbookParams,
													[p.key]:
														e.currentTarget.value === '' ? undefined : Number(e.currentTarget.value)
												})}
										/>
									{:else}
										<input
											id="rbp-{p.key}"
											class="input sm mono"
											type="text"
											value={asText(runbookParams[p.key])}
											oninput={(e) =>
												(runbookParams = { ...runbookParams, [p.key]: e.currentTarget.value })}
										/>
									{/if}
								</div>
							{/each}
						</div>
					{/if}
				{/if}

				{#if runbookError}
					<ErrorNote error={runbookError} context="Runbook execution failed" />
				{/if}

				{#if runbookResult}
					<div class="result-box stack g-10">
						<div class="between">
							<div class="row g-8">
								<span class="semi">Runbook result</span>
								<span class="chip {runbookResult.exit_code === 0 ? 'ok' : 'warn'} mono">
									exit {runbookResult.exit_code}
								</span>
								{#if runbookResult.truncated}
									<span class="chip warn">Truncated</span>
								{/if}
							</div>
							{#if runbookResult.bundle_url}
								<a
									class="btn btn-sec btn-sm"
									href={packsApi.runbookBundleUrl(m.id, runbookResult.job_id)}
									download
								>
									<Icon name="download" size={14} />Download bundle
									{#if runbookResult.bundle_size_bytes}
										({fileSize(runbookResult.bundle_size_bytes)})
									{/if}
								</a>
							{/if}
						</div>
						{#if runbookResult.result !== undefined && runbookResult.result !== null}
							<div class="stack g-4">
								<span class="xs muted">Structured result</span>
								<pre class="out-pre">{JSON.stringify(runbookResult.result, null, 2)}</pre>
							</div>
						{/if}
						{#if runbookResult.stdout}
							<div class="stack g-4">
								<span class="xs muted">Standard output</span>
								<pre class="out-pre">{runbookResult.stdout}</pre>
							</div>
						{/if}
						{#if runbookResult.stderr}
							<div class="stack g-4">
								<span class="xs err-text">Standard error</span>
								<pre class="out-pre">{runbookResult.stderr}</pre>
							</div>
						{/if}
					</div>
				{/if}
			</div>
		{/if}
	</section>
</div>

<Dialog
	bind:open={installOpen}
	title="Install software pack on {m.name}"
	description="Takes a before-<pack> safety snapshot automatically before installing."
>
	<form id="install-pack-form" class="stack g-14" onsubmit={submitInstall}>
		<div class="field">
			<label class="label" for="inst-pack">Software pack</label>
			<select
				id="inst-pack"
				class="input"
				value={installPackId}
				onchange={(e) => onSelectInstallPack(e.currentTarget.value)}
			>
				{#each compatiblePacks as p (p.id)}
					<option value={p.id}>{p.name} (v{p.version})</option>
				{/each}
			</select>
		</div>

		{#if installProfiles.length > 0 || installPackSummary?.requires_profile}
			<div class="field">
				<label class="label" for="inst-prof">Profile</label>
				{#if installProfiles.length === 0}
					<p class="xs err-text">
						This pack requires a profile. Ask an admin to create one on Software → Profiles.
					</p>
				{:else}
					<select id="inst-prof" class="input" bind:value={installProfileId}>
						{#if !installPackSummary?.requires_profile}
							<option value="">No profile (defaults)</option>
						{/if}
						{#each installProfiles as prof (prof.id)}
							<option value={prof.id}>{prof.name}</option>
						{/each}
					</select>
				{/if}
			</div>
		{/if}

		{#if installOptionDefs.length > 0}
			<div class="stack g-10">
				<span class="label">Install options</span>
				{#each installOptionDefs as opt (opt.key)}
					{#if opt.kind === 'bool'}
						<label class="check">
							<input
								type="checkbox"
								checked={Boolean(installOptions[opt.key] ?? opt.default)}
								onchange={(e) =>
									(installOptions = { ...installOptions, [opt.key]: e.currentTarget.checked })}
							/>
							<span>
								<span class="sm semi">{opt.label}</span>
								{#if opt.defer_start}
									<span class="help">Service starts on next boot instead of immediately.</span>
								{/if}
							</span>
						</label>
					{:else if opt.values}
						<div class="field">
							<label class="label" for="opt-{opt.key}">{opt.label}</label>
							<select
								id="opt-{opt.key}"
								class="input sm"
								value={asText(installOptions[opt.key] ?? opt.default)}
								onchange={(e) =>
									(installOptions = { ...installOptions, [opt.key]: e.currentTarget.value })}
							>
								{#each opt.values as v (v)}<option value={v}>{v}</option>{/each}
							</select>
						</div>
					{/if}
				{/each}
			</div>
		{/if}
	</form>
	{#snippet actions()}
		<button
			type="button"
			class="btn btn-gh"
			disabled={installBusy}
			onclick={() => (installOpen = false)}
		>
			Cancel
		</button>
		<button
			type="submit"
			form="install-pack-form"
			class="btn btn-pri"
			disabled={installBusy ||
				!installPackSummary ||
				(installPackSummary.requires_profile && !installProfileId)}
		>
			{installBusy ? 'Starting…' : 'Install pack'}
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={
		() => !!actionPrompt,
		(v) => {
			if (!v) actionPrompt = null;
		}
	}
	title={actionPrompt ? `${actionPrompt.action.label}` : 'Run action'}
	description={actionPrompt?.action.description ||
		`Run this action for ${actionPrompt?.pack.pack_name} on ${m.name}.`}
>
	{#if actionPrompt}
		<form id="pack-action-form" class="stack g-12" onsubmit={submitPackAction}>
			{#each visibleParams(actionPrompt.action.params) as p (p.key)}
				<div class="field">
					<label class="label" for="actp-{p.key}">{p.label}</label>
					<input
						id="actp-{p.key}"
						class="input sm mono"
						required={p.required}
						value={asText(actionParams[p.key])}
						oninput={(e) => (actionParams = { ...actionParams, [p.key]: e.currentTarget.value })}
					/>
				</div>
			{/each}
		</form>
	{/if}
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (actionPrompt = null)}>Cancel</button>
		<button type="submit" form="pack-action-form" class="btn btn-pri">Run action</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={
		() => !!uninstallTarget,
		(v) => {
			if (!v) uninstallTarget = null;
		}
	}
	alert
	title={uninstallTarget ? `Uninstall ${uninstallTarget.pack_name}?` : 'Uninstall pack?'}
	description="Runs the pack uninstall script inside the machine."
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (uninstallTarget = null)}>
			Cancel
		</button>
		<button
			type="button"
			class="btn btn-des"
			onclick={() => {
				const target = uninstallTarget;
				uninstallTarget = null;
				if (target) void uninstallMachinePack(m, target.pack_id, target.pack_name);
			}}
		>
			Uninstall
		</button>
	{/snippet}
</Dialog>

<Dialog
	bind:open={runbookConfirmOpen}
	alert
	title={selectedRunbook ? `Run “${selectedRunbook.name}” on ${m.name}?` : 'Run runbook?'}
	description={selectedRunbook?.manifest.safety_snapshot
		? 'Takes a safety snapshot automatically before executing the script.'
		: 'Executes inside the running guest.'}
>
	{#snippet actions()}
		<button type="button" class="btn btn-gh" onclick={() => (runbookConfirmOpen = false)}>
			Cancel
		</button>
		<button type="button" class="btn btn-pri" onclick={() => void executeRunbook()}>
			Run now
		</button>
	{/snippet}
</Dialog>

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
	.runbook-pick {
		display: flex;
		gap: 12px;
		flex-wrap: wrap;
		align-items: flex-end;
	}
	.param-grid {
		display: grid;
		grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
		gap: 12px;
	}
	.result-box {
		padding: 14px;
		border: 1px solid var(--border);
		border-radius: var(--radius-md);
		background: var(--muted);
	}
	.out-pre {
		margin: 0;
		padding: 10px 12px;
		border-radius: var(--radius-sm);
		background: var(--card);
		border: 1px solid var(--border);
		font: 12.5px/1.45 var(--font-mono);
		overflow-x: auto;
		max-height: 280px;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
</style>
