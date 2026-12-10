// Reactive state and submission logic for the 4-step (+ creating) new-machine wizard.
import { goto } from '$app/navigation';
import { page } from '$app/state';
import type { Machine } from '#lib/api/types/Machine.js';
import type { NetShaping } from '#lib/api/types/NetShaping.js';
import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
import type { Resources } from '#lib/api/types/Resources.js';
import type { SizePreset } from '#lib/api/types/SizePreset.js';
import { createMachine, createMachinesBatch } from '#lib/data/actions.js';
import { agentProfilesQuery } from '#lib/data/agent.svelte.js';
import { jobs } from '#lib/data/jobs.svelte.js';
import {
	capacityQuery,
	catalogQuery,
	getSession,
	imagesQuery,
	machinesQuery,
	networkOptionsQuery
} from '#lib/data/queries.svelte.js';
import { usableProfiles } from '#lib/domain/agent.js';
import {
	activeProviderCount,
	hostRam,
	howManyFit,
	nodeRam,
	pendingMibFor,
	sizeCost,
	tartNode
} from '#lib/domain/capacity.js';
import {
	CUSTOM_LIMITS,
	PRESETS,
	availableGroups,
	belowMinimum,
	choicesFrom,
	firstUsable,
	minimumText,
	presetResources,
	type OsChoice
} from '#lib/domain/catalog.js';
import { createPlan, planIndex, planSentence } from '#lib/domain/create-plan.js';
import { gb } from '#lib/domain/format.js';
import { expiryDaysProblem } from '#lib/domain/lifecycle.js';
import { batchNames, checkBatchNames, checkMachineName, suggestName } from '#lib/domain/names.js';
import {
	conditionOf,
	netLabel,
	shapingProblem,
	unavailable,
	type NetChoice
} from '#lib/domain/network.js';

export const BATCH_MAX = 10;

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

export class MachineWizard {
	readonly session = getSession();
	readonly machines = machinesQuery(this.session);
	readonly cap = capacityQuery();
	readonly cat = catalogQuery();
	readonly imgs = imagesQuery();
	readonly netOpts = networkOptionsQuery();
	readonly agentProfiles = agentProfilesQuery();

	step = $state(1);
	osId = $state('');
	basePick = $state(page.url.searchParams.get('base') ?? '');
	preset = $state<SizePreset>('medium');
	custom = $state({ vcpus: 4, memoryGb: 8, diskGb: 80 });
	advOpen = $state(false);
	expiry = $state<'never' | '1' | '7' | '30' | 'custom'>('never');
	expiryCustom = $state(14);
	cleanSnap = $state(true);
	name = $state('');
	nameTouched = $state(false);
	count = $state(1);
	agentPick = $state<string | null>(null);
	netChoice = $state<NetChoice>('normal');
	netGroup = $state('');
	netShaping = $state<NetShaping>({
		delay_ms: 200,
		jitter_ms: 0,
		loss_pct: 0,
		rate_kbit: undefined
	});
	submitting = $state(false);
	submitError = $state<unknown>(null);
	created = $state<{ machine: Machine; jobId: string } | null>(null);

	constructor() {
		// Resolve initial OS: if ?base= points to a custom image, prefer its OS over default.
		$effect(() => {
			const want = page.url.searchParams.get('base');
			const img = want ? this.imgs.data?.find((i) => i.id === want && i.custom) : undefined;
			if (img && this.usableOs.some((c) => c.id === img.catalog_id)) {
				if (!this.osId) this.osId = img.catalog_id;
				return;
			}
			if (!this.osId && this.usableOs.length && (!want || this.imgs.data || this.imgs.isError)) {
				this.osId = firstUsable(this.usableOs, page.url.searchParams.get('os'))?.id ?? '';
			}
		});
		// Clear stale basePick when the user switches to an OS that doesn't own it.
		let lastOsId = '';
		$effect(() => {
			const cur = this.osId;
			if (!cur) return;
			if (lastOsId && cur !== lastOsId && this.basePick) {
				const match = this.imgs.data?.find((i) => i.id === this.basePick);
				if (!match || match.catalog_id !== cur) this.basePick = '';
			}
			lastOsId = cur;
		});
		// Keep custom fields seeded from the selected preset so editing starts from its values.
		$effect(() => {
			if (this.preset === 'custom') return;
			const r = presetResources(this.preset, this.os.os, this.cat.data?.presets) as Resources;
			this.custom = { vcpus: r.vcpus, memoryGb: r.memory_mib / 1024, diskGb: r.disk_gib };
		});
		// Fall back to the first fitting preset if changing OS makes the current preset too large.
		$effect(() => {
			if (
				this.preset !== 'custom' &&
				!this.presetCosts.find((x) => x.p.id === this.preset)?.cost.fits
			) {
				const ok = this.presetCosts.find((x) => x.cost.fits);
				if (ok) this.preset = ok.p.id;
			}
		});
		// Remote macOS (Tart) machines only support normal networking.
		$effect(() => {
			if (this.isMac && this.netChoice !== 'normal') {
				this.netChoice = 'normal';
			}
		});
	}

	choices = $derived(choicesFrom(this.cat.data?.os));
	usableOs = $derived(this.choices.filter((c) => !c.unavailable));
	osGroups = $derived(availableGroups(this.choices));
	os = $derived(this.usableOs.find((c) => c.id === this.osId) ?? NONE);
	bases = $derived(
		(this.imgs.data ?? []).filter(
			(i) => i.custom && i.state === 'ready' && i.catalog_id === this.osId
		)
	);
	base = $derived(this.bases.find((i) => i.id === this.basePick));
	baseAgent = $derived(!!this.base?.custom?.agent_version);

	isMac = $derived(this.os.os === 'mac_os');
	macNode = $derived(tartNode(this.cap.data));
	provider = $derived<ProviderKind>(this.isMac ? 'tart' : 'libvirt');
	owned = $derived(this.session.mine(this.machines.data));
	takenNames = $derived(this.owned.map((m) => m.name));
	pending = $derived(pendingMibFor(this.machines.data ?? [], this.provider));
	activeTartVms = $derived(activeProviderCount(this.machines.data ?? [], 'tart'));
	ctx = $derived({
		cap: this.cap.data,
		me: this.session.me,
		owned: this.owned,
		pending: this.pending,
		...(this.isMac ? { node: this.macNode ?? null, nodeActive: this.activeTartVms } : {})
	});
	n = $derived(
		Number.isInteger(this.count) && this.count >= 1 && this.count <= BATCH_MAX ? this.count : 1
	);
	countProblem = $derived(
		Number.isInteger(this.count) && this.count >= 1 && this.count <= BATCH_MAX
			? ''
			: `Create 1 to ${BATCH_MAX} at once.`
	);

	customRes = $derived<Resources>({
		vcpus: this.custom.vcpus,
		memory_mib: Math.round(this.custom.memoryGb * 1024),
		disk_gib: this.custom.diskGb
	});
	resources = $derived(
		this.preset === 'custom'
			? this.customRes
			: (presetResources(this.preset, this.os.os, this.cat.data?.presets) as Resources)
	);
	cost = $derived(sizeCost(this.resources, this.ctx, this.n));
	fitCount = $derived(
		this.n > 1 && !this.cost.fits ? howManyFit(this.resources, this.ctx, this.n) : this.n
	);
	presetCosts = $derived(
		PRESETS.map((p) => ({
			p,
			cost: sizeCost(
				presetResources(p.id, this.os.os, this.cat.data?.presets) as Resources,
				this.ctx
			)
		}))
	);

	minimum = $derived(minimumText(this.os.name, this.os.min));
	customProblem = $derived.by(() => {
		if (this.preset !== 'custom') return '';
		const [c0, c1] = CUSTOM_LIMITS.vcpus,
			[r0, r1] = CUSTOM_LIMITS.memoryGb,
			[d0, d1] = CUSTOM_LIMITS.diskGb;
		if (!(this.custom.vcpus >= c0 && this.custom.vcpus <= c1))
			return `vCPU must be between ${c0} and ${c1}.`;
		if (!(this.custom.memoryGb >= r0 && this.custom.memoryGb <= r1))
			return `RAM must be between ${r0} and ${r1} GB.`;
		if (!(this.custom.diskGb >= d0 && this.custom.diskGb <= d1))
			return `Disk must be between ${d0} and ${d1} GB.`;
		return belowMinimum(this.customRes, this.os.min) ? (this.minimum ?? '') : '';
	});
	netCondition = $derived(
		conditionOf(this.netChoice, { group: this.netGroup, shaping: this.netShaping })
	);
	netText = $derived(netLabel(this.netCondition, this.netOpts.data?.presets));
	netProblem = $derived(
		this.isMac && this.netChoice !== 'normal'
			? 'Network conditions (offline, isolated, slow) are not supported on macOS machines.'
			: (unavailable(this.netChoice, this.netOpts.data) ??
					(this.netChoice === 'custom' ? shapingProblem(this.netShaping, this.netOpts.data) : ''))
	);
	expiryDays = $derived(
		this.expiry === 'never'
			? null
			: this.expiry === 'custom'
				? Number(this.expiryCustom)
				: Number(this.expiry)
	);
	expiryProblem = $derived(this.expiryDays === null ? '' : expiryDaysProblem(this.expiryDays));
	keptText = $derived(
		this.expiryDays === null || this.expiryProblem
			? 'kept until deleted'
			: `deletes itself after ${this.expiryDays === 1 ? '1 day' : `${this.expiryDays} days`}`
	);

	suggested = $derived(suggestName(this.os.prefix, this.session.me.login, this.takenNames));
	finalName = $derived(this.nameTouched ? this.name : this.suggested);
	nameCheck = $derived(
		this.n > 1
			? checkBatchNames(this.finalName, this.n, this.takenNames)
			: checkMachineName(this.finalName, this.takenNames)
	);
	names = $derived(this.n > 1 ? batchNames(this.finalName, this.n) : [this.finalName.trim()]);

	usable = $derived(usableProfiles(this.agentProfiles.data, this.os.os));
	agentChoice = $derived(
		this.agentPick === 'none' || this.usable.some((p) => p.id === this.agentPick)
			? (this.agentPick as string)
			: this.baseAgent
				? 'none'
				: (this.usable[0]?.id ?? 'none')
	);
	agentProfile = $derived(this.usable.find((p) => p.id === this.agentChoice));
	onlyProfile = $derived(
		this.agentPick === null && !this.baseAgent && this.usable.length === 1
			? this.usable[0]
			: undefined
	);
	agentMethod = $derived(this.agentProfile?.methods[this.os.os].method);
	agentSummary = $derived(
		this.agentProfile
			? this.agentMethod === 'automatic'
				? `Install with ${this.agentProfile.name}`
				: `${this.agentProfile.name}: guided steps on the Agent tab`
			: this.usable.length === 0 && !this.agentProfiles.isPending
				? `No agent profile for ${this.os.name} yet`
				: this.baseAgent
					? `Comes with the base image (${this.base?.custom?.agent_version})`
					: 'No agent'
	);
	agentSidebarLabel = $derived(
		this.agentProfile?.name ??
			(this.usable.length === 0 && !this.agentProfiles.isPending ? 'Not available' : 'No agent')
	);
	diskGib = $derived(Math.max(this.resources.disk_gib, this.base?.custom?.disk_gib ?? 0));

	steps = $derived([
		{ label: 'System', sub: this.base ? this.base.name : this.os.name },
		{
			label: 'Size',
			sub:
				this.preset === 'custom'
					? `Custom, ${gb(this.resources.memory_mib)}`
					: `${PRESETS.find((p) => p.id === this.preset)?.name}, ${gb(this.resources.memory_mib)}`
		},
		{ label: 'Agent', sub: this.agentProfile?.name ?? 'No agent' },
		{
			label: 'Review and name',
			sub: this.n > 1 ? `${this.n} × ${this.finalName}` : this.finalName
		}
	]);
	oneFits = $derived(this.n === 1 ? this.cost.fits : sizeCost(this.resources, this.ctx).fits);
	canNext = $derived(
		this.step === 1
			? !this.os.unavailable
			: this.step === 2
				? this.oneFits && !this.customProblem && !this.expiryProblem && !this.netProblem
				: this.step === 4
					? this.nameCheck.ok &&
						this.cost.fits &&
						!this.expiryProblem &&
						!this.netProblem &&
						!this.countProblem &&
						!this.submitting
					: true
	);
	said = $derived(
		planSentence([
			...createPlan(this.os, this.cleanSnap),
			...(this.agentMethod === 'automatic'
				? [{ label: '', help: '', does: 'installs the ControlUp agent' }]
				: [])
		])
	);

	job = $derived(this.created ? jobs.byId[this.created.jobId] : undefined);
	plan = $derived(createPlan(this.os, this.cleanSnap, this.job));
	createPct = $derived(
		this.job?.state === 'succeeded'
			? 100
			: this.job?.progress !== null && this.job?.progress !== undefined
				? Math.round(this.job.progress * 100)
				: 0
	);
	createAt = $derived(planIndex(this.job, this.plan.length));
	ready = $derived(this.job?.state === 'succeeded');
	ram = $derived(
		this.isMac
			? this.macNode?.status === 'online' && this.macNode.capacity
				? nodeRam(this.macNode.capacity, this.pending)
				: null
			: this.cap.data
				? hostRam(this.cap.data, this.pending)
				: null
	);

	go = (target: number) => {
		this.step = target;
		this.submitError = null;
		queueMicrotask(() => document.getElementById('wizard-step')?.focus());
	};

	submit = async () => {
		if (this.os.unavailable) return;
		if (!this.nameCheck.ok) {
			this.nameTouched = true;
			this.name = this.finalName;
			return;
		}
		this.submitting = true;
		this.submitError = null;
		const req = {
			name: this.finalName.trim(),
			os: this.os.os,
			os_variant: this.os.id,
			size: this.preset,
			resources: this.preset === 'custom' ? this.resources : undefined,
			take_clean_snapshot: this.cleanSnap,
			network: 'lab',
			agent_profile_id: this.agentProfile?.id,
			base_image_id: this.base?.id,
			...(this.expiryDays !== null ? { expires_in_days: this.expiryDays } : {}),
			...(!this.isMac && this.netCondition.mode !== 'normal'
				? { network_condition: $state.snapshot(this.netCondition) }
				: {})
		};
		try {
			if (this.n > 1) {
				const res = await createMachinesBatch({ machine: req, count: this.n });
				await goto(`/?batch=${res.machines.map((c) => c.machine.id).join(',')}`);
			} else {
				const res = await createMachine(req, this.cleanSnap);
				this.created = { machine: res.machine, jobId: res.job.id };
				this.go(5);
			}
		} catch (e) {
			this.submitError = e;
		} finally {
			this.submitting = false;
		}
	};

	again = () => {
		this.created = null;
		this.nameTouched = false;
		this.name = '';
		this.go(1);
	};
}
