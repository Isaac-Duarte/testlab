<script lang="ts">
	// New machine: system, size, agent, review and name. Nothing is created until the last
	// step; every size shows what it costs from the shared host (and your quota) up front.
	import { RadioGroup } from 'bits-ui';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { api } from '#lib/api/client.js';
	import type { Machine } from '#lib/api/types/Machine.js';
	import type { Resources } from '#lib/api/types/Resources.js';
	import type { SizePreset } from '#lib/api/types/SizePreset.js';
	import { jobs } from '#lib/data/jobs.svelte.js';
	import {
		capacityQuery,
		catalogQuery,
		getSession,
		imagesQuery,
		machinesQuery,
		networkOptionsQuery
	} from '#lib/data/queries.svelte.js';
	import {
		OS_GROUPS,
		PRESETS,
		CUSTOM_LIMITS,
		belowMinimum,
		choicesFrom,
		firstUsable,
		fixLabel,
		minimumText,
		presetBlurb,
		presetResources,
		readyIn,
		type OsChoice
	} from '#lib/domain/catalog.js';
	import { EXPIRY_LIMITS, expiryDaysProblem } from '#lib/domain/lifecycle.js';
	import { howManyFit, hostRam, pendingMib, sizeCost } from '#lib/domain/capacity.js';
	import { gb, timeLeft } from '#lib/domain/format.js';
	import { batchNames, checkBatchNames, checkMachineName, suggestName } from '#lib/domain/names.js';
	import {
		conditionOf,
		netLabel,
		shapingProblem,
		unavailable,
		type NetChoice
	} from '#lib/domain/network.js';
	import type { NetShaping } from '#lib/api/types/NetShaping.js';
	import NetPicker from '#lib/machines/NetPicker.svelte';
	import { createPlan, planIndex, planSentence } from '#lib/domain/create-plan.js';
	import { agentProfilesQuery } from '#lib/data/agent.svelte.js';
	import { methodLabel, usableProfiles } from '#lib/domain/agent.js';
	import ErrorNote from '#lib/ui/ErrorNote.svelte';
	import Icon from '#lib/ui/Icon.svelte';
	import Meter from '#lib/ui/Meter.svelte';
	import OsIcon from '#lib/ui/OsIcon.svelte';
	import OsTile from '#lib/ui/OsTile.svelte';
	import Skeleton from '#lib/ui/Skeleton.svelte';
	import Progress from '#lib/ui/Progress.svelte';
	import SizeCard from '#lib/ui/SizeCard.svelte';
	import LearnMore from '#lib/ui/LearnMore.svelte';
	import Stepper from '#lib/ui/Stepper.svelte';

	const session = getSession();
	const machines = machinesQuery(session);
	const cap = capacityQuery();
	const cat = catalogQuery();

	let step = $state(1);
	// Chosen once the catalog arrives: `?os=` (from the Images screen) if usable, else the first usable.
	let osId = $state('');
	let preset = $state<SizePreset>('medium');
	let custom = $state({ vcpus: 4, memoryGb: 8, diskGb: 80 });
	let advOpen = $state(false);
	let gpuWanted = $state(false);
	// Delete automatically (WP-22's expiry; labd takes 1-365 days).
	let expiry = $state<'never' | '1' | '7' | '30' | 'custom'>('never');
	let expiryCustom = $state(14);
	let cleanSnap = $state(true);
	let name = $state('');
	let nameTouched = $state(false);
	let submitting = $state(false);
	let submitError = $state<unknown>(null);
	let created = $state<{ machine: Machine; jobId: string } | null>(null);
	// WP-15: network condition once it's set up, and how many to create at once (1-10).
	const netOpts = networkOptionsQuery();
	let netChoice = $state<NetChoice>('normal');
	let netGroup = $state('');
	let netShaping = $state<NetShaping>({
		delay_ms: 200,
		jitter_ms: 0,
		loss_pct: 0,
		rate_kbit: undefined
	});
	const netCondition = $derived(conditionOf(netChoice, { group: netGroup, shaping: netShaping }));
	const netText = $derived(netLabel(netCondition, netOpts.data?.presets));
	const netProblem = $derived(
		unavailable(netChoice, netOpts.data) ??
			(netChoice === 'custom' ? shapingProblem(netShaping, netOpts.data) : '')
	);
	const BATCH_MAX = 10;
	let count = $state(1);
	const n = $derived(Number.isInteger(count) && count >= 1 && count <= BATCH_MAX ? count : 1);
	const countProblem = $derived(
		Number.isInteger(count) && count >= 1 && count <= BATCH_MAX
			? ''
			: `Create 1 to ${BATCH_MAX} at once.`
	);

	const choices = $derived(choicesFrom(cat.data?.os));
	const usableOs = $derived(choices.filter((c) => !c.unavailable));
	$effect(() => {
		if (!osId && choices.length)
			osId = firstUsable(choices, page.url.searchParams.get('os'))?.id ?? '';
	});
	// Until something is picked (or nothing can be), a placeholder keeps the summary readable.
	const NONE: OsChoice = {
		id: '',
		os: 'linux',
		kind: 'linux',
		name: 'Nothing picked yet',
		desc: '',
		group: 'Linux',
		minutes: 1,
		prefix: 'machine',
		setup: 'manual',
		unavailable: 'Pick an operating system.'
	};
	const os = $derived(choices.find((c) => c.id === osId) ?? NONE);
	// Base images made from machines (WP-21) for the chosen system: start from one instead of a
	// fresh install. `?base=<id>` (from the Images page) picks one.
	const imgs = imagesQuery();
	const bases = $derived(
		(imgs.data ?? []).filter((i) => i.custom && i.state === 'ready' && i.catalog_id === osId)
	);
	let basePick = $state(page.url.searchParams.get('base') ?? '');
	$effect(() => {
		const want = page.url.searchParams.get('base');
		const img = want ? imgs.data?.find((i) => i.id === want && i.custom) : undefined;
		if (img && osId !== img.catalog_id && choices.some((c) => c.id === img.catalog_id))
			osId = img.catalog_id;
	});
	const base = $derived(bases.find((i) => i.id === basePick));
	const baseAgent = $derived(!!base?.custom?.agent_version);
	const owned = $derived(session.mine(machines.data));
	const takenNames = $derived(owned.map((m) => m.name));
	const pending = $derived(pendingMib(machines.data ?? []));
	const ctx = $derived({ cap: cap.data, me: session.me, owned, pending });
	const gpuAllowed = $derived(os.os === 'linux');
	const gpu = $derived(!!os.gpu || (gpuAllowed && gpuWanted));

	function customResources(): Resources {
		return {
			vcpus: custom.vcpus,
			memory_mib: Math.round(custom.memoryGb * 1024),
			disk_gib: custom.diskGb
		};
	}
	const resources = $derived(
		preset === 'custom'
			? customResources()
			: (presetResources(preset, os.os, cat.data?.presets) as Resources)
	);
	const cost = $derived(sizeCost(resources, ctx, n));
	const fitCount = $derived(n > 1 && !cost.fits ? howManyFit(resources, ctx, n) : n);
	// The Advanced fields always show the current size, so editing them starts from the chosen preset.
	$effect(() => {
		if (preset === 'custom') return;
		const r = presetResources(preset, os.os, cat.data?.presets) as Resources;
		custom = { vcpus: r.vcpus, memoryGb: r.memory_mib / 1024, diskGb: r.disk_gib };
	});
	const presetCosts = $derived(
		PRESETS.map((p) => ({
			p,
			cost: sizeCost(presetResources(p.id, os.os, cat.data?.presets) as Resources, ctx)
		}))
	);

	// When the OS changes, keep the chosen preset if it still fits, else fall back to the first that does.
	$effect(() => {
		if (preset !== 'custom' && !presetCosts.find((x) => x.p.id === preset)?.cost.fits) {
			const ok = presetCosts.find((x) => x.cost.fits);
			if (ok) preset = ok.p.id;
		}
	});

	const customProblem = $derived.by(() => {
		if (preset !== 'custom') return '';
		const [c0, c1] = CUSTOM_LIMITS.vcpus,
			[r0, r1] = CUSTOM_LIMITS.memoryGb,
			[d0, d1] = CUSTOM_LIMITS.diskGb;
		if (!(custom.vcpus >= c0 && custom.vcpus <= c1)) return `vCPU must be between ${c0} and ${c1}.`;
		if (!(custom.memoryGb >= r0 && custom.memoryGb <= r1))
			return `RAM must be between ${r0} and ${r1} GB.`;
		if (!(custom.diskGb >= d0 && custom.diskGb <= d1))
			return `Disk must be between ${d0} and ${d1} GB.`;
		if (belowMinimum(customResources(), os.min)) return minimumText(os.name, os.min) ?? '';
		return '';
	});
	const minimum = $derived(minimumText(os.name, os.min));
	const expiryDays = $derived(
		expiry === 'never' ? null : expiry === 'custom' ? Number(expiryCustom) : Number(expiry)
	);
	const expiryProblem = $derived(expiryDays === null ? '' : expiryDaysProblem(expiryDays));
	const keptText = $derived(
		expiryDays === null || expiryProblem
			? 'kept until deleted'
			: `deletes itself after ${expiryDays === 1 ? '1 day' : `${expiryDays} days`}`
	);

	const suggested = $derived(suggestName(os.prefix, session.me.login, takenNames));
	const finalName = $derived(nameTouched ? name : suggested);
	const nameCheck = $derived(
		n > 1 ? checkBatchNames(finalName, n, takenNames) : checkMachineName(finalName, takenNames)
	);
	const names = $derived(n > 1 ? batchNames(finalName, n) : [finalName.trim()]);
	// Agent: any profile whose method for this system isn't off, or none. Defaults to the first.
	const agentProfiles = agentProfilesQuery();
	const usable = $derived(usableProfiles(agentProfiles.data, os.os));
	let agentPick = $state<string | null>(null);
	// A base image with the agent in it already brings it: default to no (second) install.
	const agentChoice = $derived(
		agentPick === 'none' || usable.some((p) => p.id === agentPick)
			? (agentPick as string)
			: baseAgent
				? 'none'
				: (usable[0]?.id ?? 'none')
	);
	const agentProfile = $derived(usable.find((p) => p.id === agentChoice));
	/** Preselected because it's the only one (not picked by the person). */
	const onlyProfile = $derived(
		agentPick === null && !baseAgent && usable.length === 1 ? usable[0] : undefined
	);
	const agentMethod = $derived(agentProfile?.methods[os.os].method);
	const agentSummary = $derived(
		agentProfile
			? agentMethod === 'automatic'
				? `Install with ${agentProfile.name}`
				: `${agentProfile.name}: guided steps on the Agent tab`
			: usable.length === 0 && !agentProfiles.isPending
				? `No agent profile for ${os.name} yet`
				: baseAgent
					? `Comes with the base image (${base?.custom?.agent_version})`
					: 'No agent'
	);
	/** The disk is at least the base image's. */
	const diskGib = $derived(Math.max(resources.disk_gib, base?.custom?.disk_gib ?? 0));

	const STEPS = $derived([
		{ label: 'System', sub: base ? base.name : os.name },
		{
			label: 'Size',
			sub:
				preset === 'custom'
					? `Custom, ${gb(resources.memory_mib)}`
					: `${PRESETS.find((p) => p.id === preset)?.name}, ${gb(resources.memory_mib)}`
		},
		{ label: 'Agent', sub: agentProfile?.name ?? 'No agent' },
		{ label: 'Review and name', sub: n > 1 ? `${n} × ${finalName}` : finalName }
	]);
	// Step 2 checks one machine; several at once are checked on step 4, where the number is.
	const oneFits = $derived(n === 1 ? cost.fits : sizeCost(resources, ctx).fits);
	const canNext = $derived(
		step === 1
			? !os.unavailable
			: step === 2
				? oneFits && !customProblem && !expiryProblem && !netProblem
				: step === 4
					? nameCheck.ok &&
						cost.fits &&
						!expiryProblem &&
						!netProblem &&
						!countProblem &&
						!submitting
					: true
	);
	const said = $derived(
		planSentence([
			...createPlan(os, cleanSnap),
			...(agentMethod === 'automatic'
				? [{ label: '', help: '', does: 'installs the ControlUp agent' }]
				: [])
		])
	);

	function go(n: number) {
		step = n;
		submitError = null;
		queueMicrotask(() => document.getElementById('wizard-step')?.focus());
	}

	async function submit() {
		if (!nameCheck.ok) {
			nameTouched = true;
			name = finalName;
			return;
		}
		submitting = true;
		submitError = null;
		const req = {
			name: finalName.trim(),
			os: os.os,
			os_variant: os.id,
			size: preset,
			resources: preset === 'custom' ? resources : undefined,
			gpu,
			// labd takes it in the create job, so it happens even if this tab closes.
			take_clean_snapshot: cleanSnap,
			network: 'lab',
			agent_profile_id: agentProfile?.id,
			base_image_id: base?.id,
			...(expiryDays !== null ? { expires_in_days: expiryDays } : {}),
			...(netCondition.mode !== 'normal'
				? { network_condition: $state.snapshot(netCondition) }
				: {})
		};
		if (n > 1) {
			try {
				const res = await api.createMachines({ machine: req, count: n });
				for (const { machine: m, job } of res.machines)
					jobs.track(job, { failed: `Couldn’t create ${m.name}` });
				await goto(`/?batch=${res.machines.map((c) => c.machine.id).join(',')}`);
			} catch (e) {
				submitError = e;
			} finally {
				submitting = false;
			}
			return;
		}
		try {
			const res = await api.createMachine(req);
			const m = res.machine;
			jobs.track(res.job, {
				running: `Creating ${m.name}`,
				runningActions: [{ label: 'Watch progress', run: () => void goto(`/machines/${m.id}`) }],
				done: `${m.name} is ready`,
				doneBody: cleanSnap ? 'Its clean snapshot is saved: reset to clean any time.' : undefined,
				failed: `Couldn’t create ${m.name}`
			});
			created = { machine: m, jobId: res.job.id };
			step = 5;
		} catch (e) {
			submitError = e;
		} finally {
			submitting = false;
		}
	}

	function again() {
		created = null;
		nameTouched = false;
		name = '';
		go(1);
	}

	const job = $derived(created ? jobs.byId[created.jobId] : undefined);
	const plan = $derived(createPlan(os, cleanSnap, job));
	const createPct = $derived(
		job?.state === 'succeeded'
			? 100
			: job?.progress !== null && job?.progress !== undefined
				? Math.round(job.progress * 100)
				: 0
	);
	const createAt = $derived(planIndex(job, plan.length));
	const ready = $derived(job?.state === 'succeeded');
	const ram = $derived(cap.data ? hostRam(cap.data, pending) : null);
</script>

<svelte:head><title>New machine · Testlab</title></svelte:head>

<div class="page">
	<div class="ph">
		<div>
			<nav class="crumb" aria-label="Breadcrumb">
				<a href="/">Machines</a><span aria-hidden="true">/</span><span aria-current="page">
					New machine
				</span>
			</nav>
			<h1 style="margin-top:6px">New machine</h1>
			<p class="lead">
				{step === 5
					? ready
						? 'It’s ready to use.'
						: 'It’s on its way.'
					: 'Nothing is created until you press Create machine.'}
			</p>
		</div>
		{#if step < 5}<a class="btn btn-gh" href="/">Cancel</a>{/if}
	</div>

	{#if step < 5}
		<Stepper steps={STEPS} current={step} ongo={go} />

		<div class="split">
			<section class="card grow stack" style="padding:24px;gap:20px" aria-labelledby="wizard-step">
				{#if step === 1}
					<div>
						<h2 id="wizard-step" tabindex="-1" style="font-size:22px;line-height:28px">
							Choose an operating system
						</h2>
						<p class="sm muted" style="margin-top:4px"></p>
					</div>
					{#if cat.isError}
						<ErrorNote
							error={cat.error}
							context="Couldn’t load the list of systems"
							onretry={() => cat.refetch()}
						/>
					{:else if !cat.data}
						<div
							style="display:grid;grid-template-columns:repeat(auto-fill,minmax(220px,1fr));gap:12px"
							aria-busy="true"
						>
							{#each [1, 2, 3, 4] as i (i)}<Skeleton h="130px" r="10px" />{/each}
						</div>
						<span class="sr-only" role="status">Loading the list of systems…</span>
					{:else}
						{#if usableOs.length === 0}
							<div class="note info" role="note">
								<Icon name="info" />
								<span>
									<b style="font-weight:600">No base images yet.</b>
									{#if session.isAdmin}
										Prepare one on <a href="/images">Images</a>. Ubuntu Server takes a few minutes.
									{:else}
										An admin needs to prepare one on the Images page.
									{/if}
								</span>
							</div>
						{/if}
						<RadioGroup.Root
							bind:value={osId}
							class="stack"
							style="gap:20px"
							aria-label="Operating system"
						>
							{#each OS_GROUPS as g (g)}
								{@const inGroup = choices.filter((o) => o.group === g)}
								{#if inGroup.length}
									<div
										class="stack"
										style="gap:10px"
										role="group"
										aria-labelledby="grp-{g.replace(/\W+/g, '-')}"
									>
										<h3
											id="grp-{g.replace(/\W+/g, '-')}"
											class="sm"
											style="font-family:var(--font-sans);letter-spacing:0;color:var(--muted-foreground)"
										>
											{g}
										</h3>
										<div
											style="display:grid;grid-template-columns:repeat(auto-fill,minmax(220px,1fr));gap:12px"
										>
											{#each inGroup as choice (choice.id)}
												<OsTile {choice} fix={session.isAdmin ? fixLabel(choice) : undefined} />
											{/each}
										</div>
									</div>
								{/if}
							{/each}
						</RadioGroup.Root>
						{#if bases.length && !os.unavailable}
							<div
								class="stack"
								style="gap:10px;border-top:1px solid var(--border);padding-top:16px"
							>
								<h3
									id="base-t"
									class="sm"
									style="font-family:var(--font-sans);letter-spacing:0;color:var(--muted-foreground)"
								>
									Start from
								</h3>
								<RadioGroup.Root
									bind:value={basePick}
									aria-labelledby="base-t"
									style="display:grid;grid-template-columns:repeat(auto-fill,minmax(220px,1fr));gap:12px"
								>
									<RadioGroup.Item value="" class="tile">
										<span style="display:flex;justify-content:space-between;width:100%;gap:8px">
											<span style="font-weight:600;font-size:15px">Fresh {os.name}</span><span
												class="radio"
											>
												<span></span>
											</span>
										</span>
										<span class="sm muted">
											The catalog base image: a new install, nothing added.
										</span>
									</RadioGroup.Item>
									{#each bases as b (b.id)}
										<RadioGroup.Item value={b.id} class="tile">
											<span style="display:flex;justify-content:space-between;width:100%;gap:8px">
												<span style="font-weight:600;font-size:15px;overflow-wrap:anywhere">
													{b.name}
												</span><span class="radio"><span></span></span>
											</span>
											{#if b.custom?.description}<span class="sm" style="overflow-wrap:anywhere">
													{b.custom.description}
												</span>{/if}
											<span class="xs muted" style="overflow-wrap:anywhere">
												Made from {b.custom?.source_machine_name} by {session.nameOf(
													b.custom?.created_by,
													b.custom?.created_by_login
												)}.{b.custom?.agent_version ? ' Has the ControlUp agent.' : ''}
											</span>
										</RadioGroup.Item>
									{/each}
								</RadioGroup.Root>
								<span class="help">
									Base images made from machines keep their apps, files and settings. Each new
									machine still gets its own name and password.
								</span>
							</div>
						{/if}
					{/if}
				{:else if step === 2}
					<div>
						<h2 id="wizard-step" tabindex="-1" style="font-size:22px;line-height:28px">
							Choose a size
						</h2>
						<p class="sm muted" style="margin-top:4px">
							RAM comes from the shared host. Each bar shows what the size would take. <LearnMore
								page="sizes"
								about="sizes and quotas"
							/>
						</p>
					</div>
					{#if cap.isError}
						<ErrorNote
							error={cap.error}
							context="Couldn’t check how much room the host has"
							onretry={() => cap.refetch()}
						/>
					{/if}
					<RadioGroup.Root
						bind:value={() => preset, (v) => (preset = v)}
						aria-label="Machine size"
						style="display:grid;grid-template-columns:repeat(auto-fill,minmax(230px,1fr));gap:12px"
					>
						{#each presetCosts as { p, cost: c } (p.id)}
							<SizeCard
								value={p.id}
								name={p.name}
								blurb={presetBlurb(p.id, os)}
								cost={c}
								recommended={p.recommended}
							/>
						{/each}
						{#if preset === 'custom'}
							<SizeCard value="custom" name="Custom" blurb="Set under Advanced options." {cost} />
						{/if}
					</RadioGroup.Root>
					<div class="row" style="gap:16px;font-size:12.5px;color:var(--muted-foreground)">
						<span><span class="key m-used"></span>Already in use on the host</span>
						<span><span class="key m-add stripes"></span>This machine would add</span>
						<span><span class="key free"></span>Free</span>
					</div>

					<div class="stack" style="border-top:1px solid var(--border);padding-top:16px;gap:16px">
						<button
							type="button"
							class="btn btn-gh"
							aria-expanded={advOpen}
							aria-controls="adv"
							onclick={() => (advOpen = !advOpen)}
							style="align-self:flex-start;padding-left:8px;flex-wrap:wrap;justify-content:flex-start;white-space:normal;height:auto;min-height:var(--control-height);padding-block:6px;text-align:left;line-height:1.3;max-width:100%"
						>
							<Icon name={advOpen ? 'chevronLeft' : 'chevronRight'} size={15} />Advanced options
							<span class="sm muted" style="font-weight:400">
								{preset === 'custom' ? 'Custom size, ' : ''}{netChoice === 'normal'
									? 'Normal network'
									: `Network: ${netText}`}, graphics card {gpu ? 'on' : 'off'}, {keptText}
							</span>
						</button>
						{#if advOpen}
							<div
								id="adv"
								style="display:grid;grid-template-columns:repeat(auto-fit,minmax(240px,1fr));gap:20px"
							>
								<fieldset
									class="stack"
									style="border:1px solid var(--border);border-radius:10px;padding:14px 16px 16px;margin:0;gap:12px;grid-column:1 / -1"
								>
									<legend class="label" style="padding:0 6px">Custom size</legend>
									<div style="display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:12px">
										<div class="field">
											<label class="label" for="cpu">vCPU</label><input
												id="cpu"
												class="input num"
												type="number"
												min={CUSTOM_LIMITS.vcpus[0]}
												max={CUSTOM_LIMITS.vcpus[1]}
												bind:value={custom.vcpus}
												oninput={() => (preset = 'custom')}
											/>
										</div>
										<div class="field">
											<label class="label" for="ram">RAM (GB)</label><input
												id="ram"
												class="input num"
												type="number"
												step="0.5"
												min={CUSTOM_LIMITS.memoryGb[0]}
												max={CUSTOM_LIMITS.memoryGb[1]}
												bind:value={custom.memoryGb}
												oninput={() => (preset = 'custom')}
											/>
										</div>
										<div class="field">
											<label class="label" for="disk">Disk (GB)</label><input
												id="disk"
												class="input num"
												type="number"
												min={CUSTOM_LIMITS.diskGb[0]}
												max={CUSTOM_LIMITS.diskGb[1]}
												bind:value={custom.diskGb}
												oninput={() => (preset = 'custom')}
											/>
										</div>
									</div>
									<p class="help {customProblem ? 'err' : ''}">
										{customProblem ||
											[
												minimum,
												cap.data
													? `The host has ${cap.data.cpu_threads} CPU threads, shared by all machines. 8 vCPU or less is a good limit.`
													: ''
											]
												.filter(Boolean)
												.join(' ')}
									</p>
								</fieldset>
								<div class="field">
									<label class="check" for="gpu">
										<input
											id="gpu"
											type="checkbox"
											checked={gpu}
											disabled={!!os.gpu || !gpuAllowed}
											onchange={(e) => (gpuWanted = e.currentTarget.checked)}
										/>
										<span>
											<span class="label">Use the shared graphics card</span>
											<span class="help" style="display:block;margin-top:2px">
												{#if os.gpu}Always on for GPU desktops.
												{:else if !gpuAllowed}Only Linux machines can use it for now.
												{:else}Smoother 3D and video.{/if}
												{#if cap.data?.gpu}{gb(
														cap.data.gpu.memory_total_mib - cap.data.gpu.memory_used_mib
													)} of its memory is free.{:else if cap.data}This host has no graphics
													card.{/if}
											</span>
										</span>
									</label>
								</div>
								<div style="grid-column:1 / -1">
									<NetPicker
										id="net"
										opts={netOpts.data}
										bind:choice={netChoice}
										bind:group={netGroup}
										bind:shaping={netShaping}
										label="Network"
									/>
								</div>
								<div class="field">
									<label class="label" for="exp">Delete automatically</label>
									<select id="exp" class="input" bind:value={expiry} aria-describedby="exp-help">
										<option value="never">Never</option>
										<option value="1">After 1 day</option>
										<option value="7">After 7 days</option>
										<option value="30">After 30 days</option>
										<option value="custom">After…</option>
									</select>
									{#if expiry === 'custom'}
										<div class="row" style="gap:8px;margin-top:6px">
											<input
												id="exp-days"
												class="input num {expiryProblem ? 'bad' : ''}"
												type="number"
												min={EXPIRY_LIMITS[0]}
												max={EXPIRY_LIMITS[1]}
												step="1"
												style="width:96px"
												bind:value={expiryCustom}
												aria-label="Days until it deletes itself"
												aria-invalid={!!expiryProblem || undefined}
												aria-describedby="exp-help"
											/>
											<span class="sm muted">days</span>
										</div>
									{/if}
									<span id="exp-help" class="help {expiryProblem ? 'err' : ''}">
										{expiryProblem ||
											(expiryDays === null
												? 'Kept until you delete it.'
												: `Deleted with its snapshots ${expiryDays === 1 ? 'a day' : `${expiryDays} days`} after it’s created. Change it later on its page.`)}
									</span>
								</div>
							</div>
						{/if}
					</div>
				{:else if step === 3}
					<div>
						<h2 id="wizard-step" tabindex="-1" style="font-size:22px;line-height:28px">
							ControlUp agent
						</h2>
						<p class="sm muted" style="margin-top:4px">
							Installed after setup. The machine appears in ControlUp about a minute after it’s
							ready.
						</p>
					</div>
					{#if agentProfiles.isError}
						<ErrorNote
							error={agentProfiles.error}
							context="Couldn’t load the agent profiles"
							onretry={() => agentProfiles.refetch()}
						/>
					{/if}
					{#if baseAgent}
						{#if base?.custom?.agent_first_boot === false}
							<div class="note warn" role="note">
								<Icon name="warning" /><span>
									The base image {base?.name} has the ControlUp agent, but it had already started on {base
										?.custom?.source_machine_name} before the image was made. It may not register as a
									new device.
								</span>
							</div>
						{:else}
							<div class="note info" role="note">
								<Icon name="info" /><span>
									The base image {base?.name} already has the ControlUp agent. It registers on this machine’s
									first boot; no need to install it again.
								</span>
							</div>
						{/if}
					{:else if !agentProfiles.isError && !agentProfiles.isPending && usable.length === 0}
						<div class="note info">
							<Icon name="info" /><span>
								No agent profile supports {os.name} yet. An admin can add one under Agent profiles.
							</span>
						</div>
					{/if}
					<RadioGroup.Root
						bind:value={() => agentChoice, (v) => (agentPick = v)}
						aria-label="ControlUp agent"
						style="display:grid;grid-template-columns:repeat(auto-fit,minmax(240px,1fr));gap:12px"
					>
						{#each agentProfiles.data ?? [] as p (p.id)}
							{@const method = p.methods[os.os].method}
							{#if method === 'off'}
								<div class="tile off" role="radio" aria-checked="false" aria-disabled="true">
									<span style="font-weight:600;font-size:15px">{p.name}</span>
									<span class="sm muted">Not available on {os.name}.</span>
								</div>
							{:else}
								<RadioGroup.Item value={p.id} class="tile">
									<span style="display:flex;justify-content:space-between;width:100%;gap:8px">
										<span style="font-weight:600;font-size:15px">{p.name}</span><span class="radio">
											<span></span>
										</span>
									</span>
									{#if p.tenant}<span class="sm muted">Reports to {p.tenant}.</span>{/if}
									<span class="chip" style="align-self:flex-start">{methodLabel(method)}</span>
									<span class="xs muted">
										{method === 'automatic'
											? 'Installed after the clean snapshot, so clean has no agent.'
											: 'Follow the steps on the machine’s Agent tab.'}
									</span>
								</RadioGroup.Item>
							{/if}
						{/each}
						<RadioGroup.Item value="none" class="tile">
							<span style="display:flex;justify-content:space-between;width:100%;gap:8px">
								<span style="font-weight:600;font-size:15px">No agent</span><span class="radio">
									<span></span>
								</span>
							</span>
							<span class="sm muted">Install it later from the Agent tab if needed.</span>
						</RadioGroup.Item>
					</RadioGroup.Root>
					{#if onlyProfile}
						<span class="help">Using {onlyProfile.name}, the only profile for {os.name}.</span>
					{:else if usable.length > 0}
						<span class="help">
							A profile is a tenant and registration code set up by an admin.
						</span>
					{/if}
					<label class="check boxed" for="snap">
						<input id="snap" type="checkbox" bind:checked={cleanSnap} />
						<span>
							<span class="label">Take the clean snapshot</span>
							<span class="help" style="display:block;margin-top:2px">
								{baseAgent
									? 'The machine right after setup, with the agent from the base image, before your changes.'
									: 'The machine right after setup, before the agent and your changes.'} Reset to clean
								returns to it.
							</span>
						</span>
					</label>
				{:else if step === 4}
					<div>
						<h2 id="wizard-step" tabindex="-1" style="font-size:22px;line-height:28px">
							Review and name
						</h2>
						<p class="sm muted" style="margin-top:4px"></p>
					</div>
					<div class="name-row">
						<div class="field" style="flex:1 1 280px;max-width:460px">
							<label class="label" for="mname">
								{n > 1 ? 'Base name' : 'Machine name'} <span class="opt">(required)</span>
							</label>
							<input
								id="mname"
								class="input mono {nameTouched && !nameCheck.ok ? 'bad' : ''}"
								value={finalName}
								oninput={(e) => {
									nameTouched = true;
									name = e.currentTarget.value;
								}}
								aria-invalid={!nameCheck.ok}
								aria-describedby="mname-help"
								spellcheck="false"
								autocomplete="off"
							/>
							<span id="mname-help" class="help {nameCheck.ok ? 'ok' : 'err'}" aria-live="polite">
								<Icon name={nameCheck.ok ? 'check' : 'warning'} size={14} />{nameCheck.message}
								{#if !nameCheck.ok && nameCheck.suggestion}
									<button
										type="button"
										class="link-btn"
										onclick={() => {
											nameTouched = true;
											name = nameCheck.ok ? name : (nameCheck.suggestion ?? name);
										}}
									>
										Use it
									</button>
								{/if}
							</span>
						</div>
						<div class="field" style="flex:0 0 120px">
							<label class="label" for="count">How many</label>
							<input
								id="count"
								class="input num {countProblem ? 'bad' : ''}"
								type="number"
								min="1"
								max={BATCH_MAX}
								step="1"
								bind:value={count}
								aria-invalid={!!countProblem || undefined}
								aria-describedby="count-help"
							/>
							<span id="count-help" class="help {countProblem ? 'err' : ''}">
								{countProblem || (n > 1 ? `${n} identical machines` : `Up to ${BATCH_MAX} at once`)}
							</span>
						</div>
					</div>
					<dl style="margin:0;border:1px solid var(--border);border-radius:10px;overflow:hidden">
						{#each [{ k: 'Operating system', v: base ? `${os.name}, from the base image ${base.name}` : os.name, n: 1 }, { k: 'Size', v: `${gb(resources.memory_mib)} RAM, ${resources.vcpus} vCPU, disk up to ${diskGib} GB${n > 1 ? ', each' : ''}`, n: 2 }, { k: 'Options', v: `${netChoice === 'normal' ? 'Normal network' : `Network: ${netText}`}, graphics card ${gpu ? 'on' : 'off'}, ${expiryDays === null ? 'kept until you delete it' : keptText}`, n: 2 }, { k: 'ControlUp agent', v: agentSummary, n: 3 }, { k: 'Clean snapshot', v: cleanSnap ? (agentMethod === 'automatic' ? 'Before the agent is installed' : 'When it’s ready') : 'Not taken', n: 3 }] as r, i (r.k)}
							<div class="review-row" style={i ? 'border-top:1px solid var(--border)' : ''}>
								<dt class="sm muted">{r.k}</dt>
								<dd style="margin:0;overflow-wrap:anywhere">{r.v}</dd>
								<dd class="chg">
									<button
										type="button"
										class="btn btn-gh btn-sm"
										onclick={() => go(r.n)}
										aria-label="Change {r.k.toLowerCase()}"
									>
										Change
									</button>
								</dd>
							</div>
						{/each}
					</dl>
					<div class="note">
						<span>
							<b style="font-weight:600">What happens next:</b> Testlab {said}. {readyIn(
								os.minutes,
								os.fromCatalog
							)}{os.os === 'windows' ? ', including one automatic restart' : ''}; you can close this
							tab.
						</span>
					</div>
					{#if !cost.fits}
						<div class="note bad" role="alert">
							<Icon name="warning" />
							<span>
								{#if n > 1}{fitCount === 0
										? `None of the ${n} fit.`
										: `Only ${fitCount} of ${n} fit.`}{/if}
								{cost.line}
								{#if n > 1 && fitCount > 0}<button
										type="button"
										class="link-btn"
										onclick={() => (count = fitCount)}
									>
										Create {fitCount} instead
									</button>{/if}
							</span>
						</div>
					{/if}
					{#if submitError}
						<ErrorNote error={submitError} context="Couldn’t create {finalName}" onretry={submit} />
					{/if}
				{/if}

				<div
					class="sticky-foot"
					style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap"
				>
					{#if step > 1}
						<button type="button" class="btn btn-gh" onclick={() => go(step - 1)}>
							<Icon name="chevronLeft" />Back
						</button>
					{:else}
						<span class="sm muted">Step 1 of 4</span>
					{/if}
					{#if step < 4}
						<button
							type="button"
							class="btn btn-pri"
							disabled={!canNext}
							onclick={() => go(step + 1)}
						>
							Next: {STEPS[step].label.toLowerCase()}<Icon name="chevronRight" />
						</button>
					{:else}
						<button type="button" class="btn btn-pri btn-lg" disabled={!canNext} onclick={submit}>
							{submitting ? 'Creating…' : n > 1 ? `Create ${n} machines` : 'Create machine'}
						</button>
					{/if}
				</div>
			</section>

			<aside class="card side-col stack" aria-label="Summary" style="padding:20px;gap:16px">
				<h2 class="sec-title">{n > 1 ? `Your ${n} machines` : 'Your machine'}</h2>
				<div style="display:flex;gap:12px;align-items:center">
					<OsIcon kind={os.kind} />
					<div style="min-width:0">
						<div class="mono" style="font-weight:600;overflow-wrap:anywhere">
							{n > 1 ? `${names[0]} to ${names[n - 1]}` : finalName || '…'}
						</div>
						<div class="sm muted" style="overflow-wrap:anywhere">
							{base ? `${os.name}, from ${base.name}` : os.name}
						</div>
					</div>
				</div>
				<div class="stack" style="gap:8px;font-size:13px">
					<div style="display:flex;justify-content:space-between;gap:12px">
						<span class="muted">Size</span><span class="num" style="text-align:right">
							{gb(resources.memory_mib)}, {resources.vcpus} vCPU, {diskGib} GB disk{n > 1
								? ' each'
								: ''}
						</span>
					</div>
					<div style="display:flex;justify-content:space-between;gap:12px">
						<span class="muted">Agent</span><span style="text-align:right">
							{agentProfile?.name ??
								(usable.length === 0 && !agentProfiles.isPending ? 'Not available' : 'No agent')}
						</span>
					</div>
					<div style="display:flex;justify-content:space-between;gap:12px">
						<span class="muted">Ready in</span><span style="text-align:right">
							{os.minutes <= 1 ? 'under a minute' : `about ${os.minutes} min`}
						</span>
					</div>
				</div>
				<hr class="rule" />
				<div class="stack" style="gap:8px">
					<div style="display:flex;justify-content:space-between;align-items:baseline">
						<span style="font-weight:600">RAM on the host</span>{#if ram}<span class="sm num">
								{gb(ram.usedMib + cost.host.addMib).replace(' GB', '')} of {gb(ram.poolMib)}
							</span>{/if}
					</div>
					{#if ram}
						<Meter
							label="Host RAM after this machine"
							total={ram.poolMib}
							valueText="{gb(ram.usedMib)} in use, this adds {gb(cost.host.addMib)}"
							segments={[
								{ value: ram.usedMib, kind: 'used' },
								{ value: cost.host.addMib, kind: cost.host.fits ? 'add' : 'err' }
							]}
						/>
						<span class="xs {cost.host.fits ? 'muted' : 'err-text'}">
							{cost.host.fits
								? `Leaves ${gb(cost.host.freeAfterMib)} free of ${gb(ram.poolMib)} for machines.`
								: `Doesn’t fit: only ${gb(ram.freeMib)} free.`}
						</span>
					{:else if cap.isPending}
						<span class="xs muted">Checking the host…</span>
					{/if}
				</div>
				<div class="stack" style="gap:8px">
					<div style="display:flex;justify-content:space-between;align-items:baseline">
						<span style="font-weight:600">Your RAM quota</span>
						<span class="sm num">
							{cost.quota.exempt
								? 'None'
								: `${gb(cost.quota.after.memoryMib).replace(' GB', '')} of ${gb(cost.quota.max.max_memory_mib)}`}
						</span>
					</div>
					{#if !cost.quota.exempt}
						<Meter
							size="thin"
							label="Your RAM quota after this machine"
							total={cost.quota.max.max_memory_mib}
							valueText="{gb(
								cost.quota.use.memoryMib
							)} used by your running machines, this adds {gb(cost.host.addMib)}"
							segments={[
								{ value: cost.quota.use.memoryMib, kind: 'used' },
								{ value: cost.host.addMib, kind: cost.quota.fits ? 'add' : 'err' }
							]}
						/>
					{/if}
					<span class="xs {cost.quota.fits ? 'muted' : 'err-text'}">
						{#if cost.quota.exempt}Admins have no quota.
						{:else if cost.quota.fits}Fits. Your running machines use {gb(
								cost.quota.use.memoryMib
							)}.
						{:else}Over your quota. Stop a machine or ask an admin for more.{/if}
					</span>
				</div>
			</aside>
		</div>
	{:else if created}
		{@const m = created.machine}
		<section
			class="card"
			style="padding:clamp(20px,4vw,40px);display:grid;grid-template-columns:repeat(auto-fit,minmax(300px,1fr));gap:40px;align-items:center"
		>
			<div aria-hidden="true" class="monitor">
				<div class="screen">
					<div class="fill" style:height="{createPct}%"></div>
					<span class="num big">{createPct}%</span>
				</div>
				<div class="stand"></div>
			</div>
			<div class="stack" style="gap:18px">
				{#if job?.state === 'failed' || job?.state === 'cancelled'}
					<span class="badge s-err" style="align-self:flex-start">
						<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
							<path d="M5 0.6L9.6 9H0.4Z" fill="currentColor" />
						</svg>{job.state === 'failed' ? 'Didn’t work' : 'Cancelled'}
					</span>
					<h2 style="font-size:28px;line-height:34px">Couldn’t create {m.name}</h2>
					{#if job.error}<ErrorNote error={job.error} />{/if}
					<div class="row">
						<button type="button" class="btn btn-pri btn-lg" onclick={() => go(4)}>
							Back to review
						</button><a class="btn btn-gh btn-lg" href="/">Go to machines</a>
					</div>
				{:else}
					<span class="badge {ready ? 's-run' : 's-busy'}" style="align-self:flex-start">
						{#if ready}<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
								<circle cx="5" cy="5" r="4" fill="currentColor" />
							</svg>Ready
						{:else}<svg class="spin" width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
								<circle
									cx="5"
									cy="5"
									r="3.6"
									fill="none"
									stroke="currentColor"
									stroke-width="1.8"
									stroke-dasharray="15 8"
								/>
							</svg>Creating {createPct}%{/if}
					</span>
					<h2 style="font-size:28px;line-height:34px">
						{ready ? `${m.name} is ready` : `Creating ${m.name}`}
					</h2>
					<ol class="plain stack" style="gap:12px">
						{#each plan as s, i (s.label)}
							{@const done = i < createAt || ready}
							{@const now = !done && i === createAt}
							<li
								style="display:flex;gap:12px;align-items:center"
								aria-current={now ? 'step' : undefined}
							>
								<span
									style="width:24px;height:24px;border-radius:9999px;display:grid;place-items:center;flex:none;background:{done
										? 'var(--status-running-soft)'
										: now
											? 'var(--status-busy-soft)'
											: 'transparent'};color:{done
										? 'var(--status-running)'
										: 'var(--status-busy)'};border:{done || now ? '0' : '1.5px solid var(--input)'}"
								>
									{#if done}<Icon name="check" size={13} stroke={3} />{:else if now}<svg
											class="spin"
											width="14"
											height="14"
											viewBox="0 0 16 16"
											fill="none"
											aria-hidden="true"
										>
											<circle
												cx="8"
												cy="8"
												r="6"
												stroke="currentColor"
												stroke-opacity="0.3"
												stroke-width="2"
											/><path
												d="M14 8a6 6 0 0 0-6-6"
												stroke="currentColor"
												stroke-width="2"
												stroke-linecap="round"
											/>
										</svg>{/if}
								</span>
								<span
									style="font-weight:{now ? 600 : 400};color:{done || now
										? 'var(--foreground)'
										: 'var(--muted-foreground)'}"
								>
									Step {i + 1} of {plan.length}: {s.label.charAt(0).toLowerCase() +
										s.label.slice(1)}
								</span>
							</li>
						{/each}
					</ol>
					<div class="stack" style="gap:6px">
						<Progress
							value={job && job.state !== 'queued' ? createPct / 100 : null}
							label="Creating {m.name}"
							size="thick"
						/>
						<span class="sm muted">
							{job?.eta_seconds !== null && job?.eta_seconds !== undefined
								? `${timeLeft(job.eta_seconds)}. `
								: ''}{ready
								? `Created by ${session.me.display_name}.`
								: `Started by ${session.me.display_name}.`}
						</span>
					</div>
					{#if !ready && m.os === 'windows'}
						<div class="note info" role="note" style="max-width:480px;margin:0">
							<Icon name="clock" /><span>
								Windows takes about {os.minutes} minutes, including
								<b style="font-weight:600">one automatic restart</b>. Progress can stall for several
								minutes; that’s normal.
							</span>
						</div>
					{/if}
					{#if !ready}<p class="sm muted" style="max-width:440px">
							You can close this tab. Progress shows on the machine’s card.
						</p>{/if}
					<div class="row">
						{#if ready}
							<a class="btn btn-pri btn-lg" href="/machines/{m.id}/console">
								<Icon name={os.terminal ? 'terminal' : 'desktop'} size={18} />{os.terminal
									? 'Open terminal'
									: 'Open desktop'}
							</a>
							<a class="btn btn-gh btn-lg" href="/machines/{m.id}">Details</a>
						{:else}
							<a class="btn btn-pri btn-lg" href="/?new={m.id}">Go to machines</a>
						{/if}
						<button type="button" class="btn btn-gh btn-lg" onclick={again}>Create another</button>
					</div>
				{/if}
			</div>
		</section>
	{/if}
</div>

<style>
	.name-row {
		display: flex;
		gap: 12px 16px;
		flex-wrap: wrap;
		align-items: flex-start;
	}
	.review-row .chg {
		margin: 0;
	}
	.review-row {
		display: grid;
		grid-template-columns: 160px minmax(0, 1fr) auto;
		gap: 12px;
		align-items: center;
		padding: 12px 16px;
	}
	/* Phones: the value goes under its label and Change, instead of a sliver between them. */
	@media (max-width: 640px) {
		.review-row {
			grid-template-columns: minmax(0, 1fr) auto;
			gap: 4px 12px;
		}
		.review-row dd:not(.chg) {
			grid-column: 1 / -1;
			grid-row: 2;
		}
	}
	.monitor {
		position: relative;
		aspect-ratio: 16 / 11;
		max-width: 520px;
		width: 100%;
		justify-self: center;
	}
	.screen {
		position: absolute;
		inset: 0 0 12% 0;
		border-radius: 18px;
		border: 4px solid var(--foreground);
		background: var(--muted);
		overflow: hidden;
	}
	.fill {
		position: absolute;
		left: 0;
		right: 0;
		bottom: 0;
		background: color-mix(in srgb, var(--primary) 30%, var(--muted));
		transition: height var(--duration-slow) var(--ease-standard);
	}
	.big {
		position: absolute;
		left: 24px;
		top: 20px;
		font: 600 56px/1 var(--font-display);
		letter-spacing: -0.03em;
	}
	.stand {
		position: absolute;
		left: 36%;
		right: 36%;
		bottom: 0;
		height: 6px;
		border-radius: 9999px;
		background: var(--foreground);
	}
</style>
