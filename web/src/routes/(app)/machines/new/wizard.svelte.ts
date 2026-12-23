// Reactive state and submission logic for the new-machine wizard
// (Catalog OS, Custom base images, and Boot from ISO).
import { goto } from '$app/navigation';
import { page } from '$app/state';
import type { CreateMachineRequest } from '#lib/api/types/CreateMachineRequest.js';
import type { DiskBus } from '#lib/api/types/DiskBus.js';
import type { Image } from '#lib/api/types/Image.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { MachinePackInstallSpec } from '#lib/api/types/MachinePackInstallSpec.js';
import type { MachineVisibility } from '#lib/api/types/MachineVisibility.js';
import type { NetShaping } from '#lib/api/types/NetShaping.js';
import type { OsFamily } from '#lib/api/types/OsFamily.js';
import type { ProviderKind } from '#lib/api/types/ProviderKind.js';
import type { Resources } from '#lib/api/types/Resources.js';
import type { SizePreset } from '#lib/api/types/SizePreset.js';
import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
import { createMachine, createMachinesBatch } from '#lib/data/actions.js';
import { jobs } from '#lib/data/jobs.svelte.js';
import {
	capacityQuery,
	catalogQuery,
	getSession,
	groupsQuery,
	imagesQuery,
	machinesQuery,
	networkOptionsQuery,
	wifiAdaptersQuery,
	packProfilesQuery,
	packsQuery
} from '#lib/data/queries.svelte.js';
import type { WizardBatteryPreset } from '#lib/domain/battery.js';
import {
	activeProviderCount,
	hostRam,
	howManyFit,
	nodeRam,
	pendingMibFor,
	pendingMibForNode,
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
	groupOf,
	kindOf,
	minimumText,
	presetResources,
	type OsChoice
} from '#lib/domain/catalog.js';
import { createPlan, planIndex, planSentence } from '#lib/domain/create-plan.js';
import { gb } from '#lib/domain/format.js';
import { hardwareSummary } from '#lib/domain/images.js';
import { expiryDaysProblem } from '#lib/domain/lifecycle.js';
import { batchNames, checkBatchNames, checkMachineName, suggestName } from '#lib/domain/names.js';
import {
	conditionOf,
	netLabel,
	shapingProblem,
	unavailable,
	type NetChoice
} from '#lib/domain/network.js';
import {
	allNodeLabels,
	evaluateNodesForOs,
	parseNodeLabels,
	pickBestFitNode
} from '#lib/domain/nodes.js';
import { defaultProfileIdForPack, packsForOs } from '#lib/domain/packs.js';
import { machineVisibilityLabel, parseMachineTags, validateTagList } from '#lib/domain/roles.js';

export interface SelectedPackEntry {
	packId: string;
	profileId: string | undefined;
}

export type WizardSourceMode = 'catalog' | 'custom_base' | 'iso';

export interface BootableIsoOption {
	image: Image;
	os: OsFamily;
	description: string;
	isCustom: boolean;
}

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

function slugPrefix(text: string): string {
	const p = text
		.split(/[^a-z0-9]+/i)
		.filter(Boolean)
		.slice(0, 2)
		.join('-')
		.toLowerCase();
	return p || 'machine';
}

export class MachineWizard {
	readonly session = getSession();
	readonly machines = machinesQuery();
	readonly cap = capacityQuery();
	readonly cat = catalogQuery();
	readonly imgs = imagesQuery();
	readonly netOpts = networkOptionsQuery();
	readonly wifiOpts = wifiAdaptersQuery();
	readonly packs = packsQuery();
	readonly packProfiles = packProfilesQuery();
	readonly groups = groupsQuery();

	step = $state(1);
	sourceMode = $state<WizardSourceMode>(page.url.searchParams.get('iso') ? 'iso' : 'catalog');
	osId = $state('');
	basePick = $state(page.url.searchParams.get('base') ?? '');
	isoId = $state(page.url.searchParams.get('iso') ?? '');
	diskBus = $state<DiskBus>('virtio');
	secureBoot = $state(false);
	tpm = $state(false);
	attachVirtioWin = $state(false);
	hwOpen = $state(false);
	nodeId = $state('');
	nodeLabels = $state<string[]>([]);
	preset = $state<SizePreset>('medium');
	custom = $state({ vcpus: 4, memoryGb: 8, diskGb: 80 });
	advOpen = $state(false);
	expiry = $state<'never' | '1' | '7' | '30' | 'custom'>('never');
	expiryCustom = $state(14);
	cleanSnap = $state(true);
	name = $state('');
	nameTouched = $state(false);
	count = $state(1);
	tagsRaw = $state('');
	visibility = $state<MachineVisibility>('private');
	groupId = $state('');
	selectedPacks = $state<SelectedPackEntry[]>([]);
	netChoice = $state<NetChoice>('normal');
	netGroup = $state('');
	netShaping = $state<NetShaping>({
		delay_ms: 200,
		jitter_ms: 0,
		loss_pct: 0,
		rate_kbit: undefined
	});
	thermalPreset = $state<'off' | 'normal' | 'warm' | 'throttling' | 'overheat' | 'cold'>('off');
	batteryPreset = $state<WizardBatteryPreset>('off');
	wifi = $state(false);
	submitting = $state(false);
	submitError = $state<unknown>(null);
	created = $state<{ machine: Machine; jobId: string } | null>(null);

	constructor() {
		// Resolve initial source/OS from URL params (`?iso=`, `?base=`, `?os=`).
		let isoParamsApplied = false;
		$effect(() => {
			const wantIso = page.url.searchParams.get('iso');
			if (wantIso && !isoParamsApplied && this.bootableIsos.length > 0) {
				const found = this.bootableIsos.find((x) => x.image.id === wantIso);
				if (found) {
					this.sourceMode = 'iso';
					this.isoId = found.image.id;
					isoParamsApplied = true;
					return;
				}
			}

			const wantBase = page.url.searchParams.get('base');
			const baseImg = wantBase
				? this.imgs.data?.find((i) => i.id === wantBase && !!i.custom && i.state === 'ready')
				: undefined;
			if (baseImg) {
				if (this.usableOs.some((c) => c.id === baseImg.catalog_id)) {
					if (!this.osId) this.osId = baseImg.catalog_id;
					return;
				}
				// Custom base image from an ISO-booted VM (no catalog OS): open Custom base images mode.
				if (this.cat.data && this.sourceMode === 'catalog') {
					this.sourceMode = 'custom_base';
					this.basePick = baseImg.id;
					return;
				}
			}

			if (
				!this.osId &&
				this.usableOs.length &&
				(!wantBase || this.imgs.data || this.imgs.isError)
			) {
				this.osId = firstUsable(this.usableOs, page.url.searchParams.get('os'))?.id ?? '';
			}
		});

		// Auto-pick the first ready ISO or custom base when entering those modes with nothing chosen.
		$effect(() => {
			if (this.sourceMode === 'iso' && !this.selectedIso && this.bootableIsos.length > 0) {
				this.isoId = this.bootableIsos[0]!.image.id;
			}
			if (
				this.sourceMode === 'custom_base' &&
				!this.selectedCustomBase &&
				this.readyCustomBases.length > 0
			) {
				this.basePick = this.readyCustomBases[0]!.id;
			}
		});

		// Seed OS-family KVM hardware defaults whenever the selected ISO changes.
		let lastIsoId = '';
		$effect(() => {
			const picked = this.selectedIso;
			if (!picked || picked.image.id === lastIsoId) return;
			lastIsoId = picked.image.id;
			const win = picked.os === 'windows';
			this.diskBus = win ? 'sata' : 'virtio';
			this.secureBoot = win;
			this.tpm = win;
			this.attachVirtioWin = win && this.virtioWinReady;
			this.nodeId = '';
			this.count = 1;
		});

		// Clear stale basePick, nodeId, and incompatible packs when OS changes in catalog mode.
		let lastOsId = '';
		$effect(() => {
			const cur = this.osId;
			if (!cur) return;
			if (lastOsId && cur !== lastOsId) {
				if (this.sourceMode === 'catalog' && this.basePick) {
					const match = this.imgs.data?.find((i) => i.id === this.basePick);
					if (!match || match.catalog_id !== cur) this.basePick = '';
				}
				this.nodeId = '';
				this.selectedPacks = this.selectedPacks.filter((s) =>
					this.availablePacks.some((p) => p.id === s.packId)
				);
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

		// Remote macOS (Tart) machines only support normal networking and do not support thermal BMC or virtual battery.
		$effect(() => {
			if (this.isMac && this.netChoice !== 'normal') {
				this.netChoice = 'normal';
			}
			if (this.isMac && this.thermalPreset !== 'off') {
				this.thermalPreset = 'off';
			}
			if (this.isMac && this.batteryPreset !== 'off') {
				this.batteryPreset = 'off';
			}
			if (this.isMac && this.wifi) {
				this.wifi = false;
			}
		});

		// Auto-clear pinned node if newly selected labels make it incompatible.
		$effect(() => {
			if (this.nodeId && this.nodeOptions.some((o) => o.node.id === this.nodeId && !o.compatible)) {
				this.nodeId = '';
			}
		});

		// Default group selection when switching visibility to 'group'.
		$effect(() => {
			if (this.visibility === 'group' && !this.groupId && this.availableGroups.length > 0) {
				this.groupId = this.availableGroups[0]!.id;
			}
		});
	}

	choices = $derived(choicesFrom(this.cat.data?.os));
	usableOs = $derived(this.choices.filter((c) => !c.unavailable));
	osGroups = $derived(availableGroups(this.choices));

	readyCustomBases = $derived(
		(this.imgs.data ?? []).filter((i) => !!i.custom && i.state === 'ready')
	);

	virtioWinReady = $derived(
		(this.imgs.data ?? []).some(
			(i) => i.catalog_id === 'virtio-win' && i.kind === 'iso' && i.state === 'ready'
		)
	);

	bootableIsos = $derived.by<BootableIsoOption[]>(() => {
		const imgs = this.imgs.data ?? [];
		const catalogOsList = this.cat.data?.os ?? [];
		const custom: BootableIsoOption[] = [];
		const catalog: BootableIsoOption[] = [];
		for (const img of imgs) {
			if (img.kind !== 'iso' || img.state !== 'ready') continue;
			if (img.custom_iso) {
				custom.push({
					image: img,
					os: img.custom_iso.os,
					description: img.custom_iso.description,
					isCustom: true
				});
			} else {
				const catOs = catalogOsList.find((o) => o.id === img.catalog_id);
				if (catOs && (catOs.os === 'linux' || catOs.os === 'windows')) {
					catalog.push({
						image: img,
						os: catOs.os,
						description: 'Catalog installer ISO',
						isCustom: false
					});
				}
			}
		}
		return [...custom, ...catalog];
	});

	isIsoBoot = $derived(this.sourceMode === 'iso');

	selectedIso = $derived(this.bootableIsos.find((x) => x.image.id === this.isoId));

	selectedCustomBase = $derived(this.readyCustomBases.find((i) => i.id === this.basePick));

	bases = $derived(
		(this.imgs.data ?? []).filter(
			(i) => !!i.custom && i.state === 'ready' && i.catalog_id === this.osId
		)
	);

	base = $derived(
		this.sourceMode === 'custom_base'
			? this.selectedCustomBase
			: this.sourceMode === 'catalog'
				? this.bases.find((i) => i.id === this.basePick)
				: undefined
	);

	os = $derived.by<OsChoice>(() => {
		if (this.sourceMode === 'iso') {
			const iso = this.selectedIso;
			if (!iso) return { ...NONE, unavailable: 'Pick an installer ISO.' };
			const kind = kindOf(iso.os);
			return {
				id: 'custom-iso',
				os: iso.os,
				kind,
				name: iso.image.name,
				desc: iso.description,
				group: groupOf(kind),
				minutes: 1,
				terminal: false,
				prefix: slugPrefix(iso.image.name),
				setup: 'manual'
			};
		}
		if (this.sourceMode === 'custom_base') {
			const img = this.selectedCustomBase;
			if (!img?.custom) return { ...NONE, unavailable: 'Pick a base image.' };
			const catMatch = this.choices.find((c) => c.id === img.catalog_id);
			const kind = kindOf(img.custom.os);
			return {
				id: catMatch ? catMatch.id : 'custom',
				os: img.custom.os,
				kind,
				name: catMatch ? catMatch.name : img.name,
				desc: img.custom.description,
				group: groupOf(kind),
				minutes: img.custom.boot_mode === 'raw' ? 1 : (catMatch?.minutes ?? 2),
				fromCatalog: catMatch?.fromCatalog,
				terminal: catMatch?.terminal,
				prefix: slugPrefix(img.name),
				setup: 'manual',
				min: catMatch?.min
			};
		}
		return this.usableOs.find((c) => c.id === this.osId) ?? NONE;
	});

	isoHardwareSummary = $derived(
		hardwareSummary(
			{
				disk_bus: this.diskBus,
				secure_boot: this.secureBoot,
				tpm: this.tpm
			},
			this.os.os,
			this.os.os === 'windows' && this.attachVirtioWin && this.virtioWinReady
		)
	);

	inheritedNodeLabels = $derived.by(() => {
		const out: string[] = [];
		const push = (lbl: string) => {
			const trimmed = lbl.trim();
			if (trimmed && !out.includes(trimmed)) out.push(trimmed);
		};
		for (const lbl of this.base?.required_node_labels ?? []) push(lbl);
		for (const lbl of this.selectedIso?.image.required_node_labels ?? []) push(lbl);
		for (const sel of this.selectedPacks) {
			const pack = this.packs.data?.find((p) => p.id === sel.packId);
			for (const lbl of pack?.required_node_labels ?? []) push(lbl);
		}
		return out;
	});

	effectiveNodeLabels = $derived.by(() => {
		const out = [...this.inheritedNodeLabels];
		for (const lbl of this.nodeLabels) {
			if (!out.includes(lbl)) out.push(lbl);
		}
		return out;
	});

	availableNodeLabels = $derived(allNodeLabels(this.cap.data?.nodes ?? []));

	nodeOptions = $derived(
		evaluateNodesForOs(this.cap.data?.nodes ?? [], this.os.os, this.effectiveNodeLabels)
	);
	selectedNode = $derived(
		this.nodeId ? this.cap.data?.nodes.find((n) => n.id === this.nodeId) : undefined
	);
	bestFitNode = $derived(pickBestFitNode(this.nodeOptions, this.machines.data ?? []));
	hasOsNodes = $derived(
		(this.cap.data?.nodes ?? []).some((n) => n.supported_os.includes(this.os.os))
	);

	isMac = $derived(this.os.os === 'mac_os');
	macNode = $derived(this.selectedNode ?? this.bestFitNode ?? tartNode(this.cap.data));
	previewNode = $derived(
		this.selectedNode ?? this.bestFitNode ?? (this.isMac ? this.macNode : undefined)
	);
	provider = $derived<ProviderKind>(this.isMac ? 'tart' : 'libvirt');
	owned = $derived(this.session.mine(this.machines.data));
	takenNames = $derived(this.owned.map((m) => m.name));
	pending = $derived(
		this.previewNode
			? pendingMibForNode(this.machines.data ?? [], this.previewNode.id)
			: pendingMibFor(this.machines.data ?? [], this.provider)
	);
	activeTartVms = $derived(activeProviderCount(this.machines.data ?? [], 'tart'));
	ctx = $derived({
		cap: this.cap.data,
		me: this.session.me,
		owned: this.owned,
		pending: this.pending,
		os: this.os.os,
		requiredLabels: this.effectiveNodeLabels,
		...(this.isMac || this.selectedNode || this.hasOsNodes || this.effectiveNodeLabels.length > 0
			? {
					node: this.previewNode ?? null,
					nodeActive: this.previewNode
						? (this.previewNode.capacity?.running_vms ?? 0)
						: this.isMac
							? this.activeTartVms
							: 0
				}
			: {})
	});

	toggleNodeLabel = (label: string) => {
		const trimmed = label.trim();
		if (!trimmed) return;
		if (this.nodeLabels.includes(trimmed)) {
			this.nodeLabels = this.nodeLabels.filter((x) => x !== trimmed);
		} else {
			this.nodeLabels = [...this.nodeLabels, trimmed];
		}
	};

	addNodeLabelsFromInput = (raw: string) => {
		const next = parseNodeLabels(raw);
		if (next.length === 0) return;
		const merged = [...this.nodeLabels];
		for (const lbl of next) {
			if (!merged.includes(lbl)) merged.push(lbl);
		}
		this.nodeLabels = merged;
	};

	availableGroups = $derived(this.groups.data ?? []);
	selectedGroup = $derived(this.availableGroups.find((g) => g.id === this.groupId));
	parsedTags = $derived(parseMachineTags(this.tagsRaw));
	tagsProblem = $derived(validateTagList(this.tagsRaw));
	visibilityProblem = $derived(
		this.visibility === 'group' && !this.groupId ? 'Pick a group for group visibility.' : ''
	);
	visibilitySummary = $derived(machineVisibilityLabel(this.visibility, this.selectedGroup?.name));
	nodeSidebarLabel = $derived(
		this.selectedNode
			? this.selectedNode.name
			: this.bestFitNode
				? `Auto (${this.bestFitNode.name})`
				: 'Auto'
	);
	nodeReviewLabel = $derived(
		this.selectedNode
			? this.selectedNode.name
			: this.bestFitNode
				? `Automatic placement (${this.bestFitNode.name})`
				: 'Automatic placement'
	);
	targetNodeDisk = $derived(
		this.previewNode?.status === 'online' && this.previewNode.capacity
			? {
					totalGib: this.previewNode.capacity.disk_total_gib,
					freeGib: this.previewNode.capacity.disk_free_gib
				}
			: null
	);
	n = $derived(
		this.isIsoBoot
			? 1
			: Number.isInteger(this.count) && this.count >= 1 && this.count <= BATCH_MAX
				? this.count
				: 1
	);
	countProblem = $derived(
		this.isIsoBoot
			? ''
			: Number.isInteger(this.count) && this.count >= 1 && this.count <= BATCH_MAX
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
	effectiveWifiOptions = $derived.by(() => {
		const raw = this.wifiOpts.data;
		if (!raw) return undefined;
		let scoped = raw.adapters;
		if (this.nodeId) {
			scoped = scoped.filter((a) => a.node_id === this.nodeId);
		} else if (this.nodeOptions.length > 0) {
			const compatibleIds = this.nodeOptions.filter((o) => o.compatible).map((o) => o.node.id);
			scoped = scoped.filter((a) => compatibleIds.includes(a.node_id));
		}
		const available_count = scoped.filter((a) => a.available).length;
		const total_count = scoped.length;
		const available = available_count > 0;
		const reason = available
			? undefined
			: this.selectedNode
				? total_count === 0
					? `No physical USB Wi-Fi adapter is detected on ${this.selectedNode.name}.`
					: `All ${total_count} USB Wi-Fi adapter(s) on ${this.selectedNode.name} are currently attached to other machines.`
				: raw.reason;
		return {
			adapters: scoped,
			available_count,
			total_count,
			available,
			...(reason !== undefined ? { reason } : {})
		};
	});
	wifiProblem = $derived.by(() => {
		if (!this.wifi || this.isMac) return '';
		const opts = this.effectiveWifiOptions;
		if (!opts) return '';
		if (!opts.available) {
			return opts.reason ?? 'No free USB Wi-Fi adapter is available.';
		}
		if (this.n > opts.available_count) {
			const scope = this.selectedNode ? ` on ${this.selectedNode.name}` : '';
			return `Only ${opts.available_count} USB Wi-Fi ${opts.available_count === 1 ? 'adapter is' : 'adapters are'} free${scope} for ${this.n} machines. Reduce the count or turn off USB Wi-Fi.`;
		}
		return '';
	});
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

	availablePacks = $derived(packsForOs(this.packs.data, this.os.os));

	togglePack = (pack: SoftwarePackSummary) => {
		if (this.selectedPacks.some((s) => s.packId === pack.id)) {
			this.selectedPacks = this.selectedPacks.filter((s) => s.packId !== pack.id);
		} else {
			const defaultProf = defaultProfileIdForPack(pack, this.packProfiles.data ?? []);
			this.selectedPacks = [...this.selectedPacks, { packId: pack.id, profileId: defaultProf }];
		}
	};

	setPackProfile = (packId: string, profileId: string | undefined) => {
		this.selectedPacks = this.selectedPacks.map((s) =>
			s.packId === packId ? { ...s, profileId } : s
		);
	};

	softwareSummary = $derived.by(() => {
		if (this.isIsoBoot) return 'Manual install';
		if (this.selectedPacks.length === 0) {
			const bakedCount = this.base?.baked_packs.length ?? 0;
			if (bakedCount > 0) {
				return `${bakedCount} baked ${bakedCount === 1 ? 'pack' : 'packs'} from base image`;
			}
			return 'None';
		}
		return this.selectedPacks
			.map((s) => {
				const p = this.availablePacks.find((x) => x.id === s.packId);
				const prof = s.profileId
					? this.packProfiles.data?.find((x) => x.id === s.profileId)
					: undefined;
				return prof ? `${p?.name ?? s.packId} (${prof.name})` : (p?.name ?? s.packId);
			})
			.join(', ');
	});

	softwareSidebarLabel = $derived(
		this.isIsoBoot
			? 'Manual install'
			: this.selectedPacks.length === 0
				? 'None'
				: this.selectedPacks.length === 1
					? (this.availablePacks.find((p) => p.id === this.selectedPacks[0]?.packId)?.name ??
						'1 pack')
					: `${this.selectedPacks.length} packs`
	);

	diskGib = $derived(Math.max(this.resources.disk_gib, this.base?.custom?.disk_gib ?? 0));

	steps = $derived.by(() => {
		const systemStep = {
			label: 'System',
			sub: this.isIsoBoot
				? (this.selectedIso?.image.name ?? 'ISO')
				: this.base
					? this.base.name
					: this.os.name
		};
		const sizeStep = {
			label: 'Size',
			sub:
				this.preset === 'custom'
					? `Custom, ${gb(this.resources.memory_mib)}`
					: `${PRESETS.find((p) => p.id === this.preset)?.name}, ${gb(this.resources.memory_mib)}`
		};
		const reviewStep = {
			label: 'Review and name',
			sub: this.n > 1 ? `${this.n} × ${this.finalName}` : this.finalName
		};
		if (this.isIsoBoot) {
			return [systemStep, sizeStep, reviewStep];
		}
		return [
			systemStep,
			sizeStep,
			{ label: 'Software', sub: this.softwareSidebarLabel },
			reviewStep
		];
	});

	stepperCurrent = $derived(this.isIsoBoot && this.step === 4 ? 3 : this.step);

	oneFits = $derived(this.n === 1 ? this.cost.fits : sizeCost(this.resources, this.ctx).fits);
	packsValid = $derived(
		this.isIsoBoot ||
			!this.selectedPacks.some((s) => {
				const pack = this.availablePacks.find((p) => p.id === s.packId);
				return !!pack?.requires_profile && !s.profileId;
			})
	);
	canNext = $derived(
		this.step === 1
			? !this.os.unavailable
			: this.step === 2
				? this.oneFits &&
					!this.customProblem &&
					!this.expiryProblem &&
					!this.netProblem &&
					!this.wifiProblem
				: this.step === 3
					? this.packsValid
					: this.step === 4
						? this.nameCheck.ok &&
							this.cost.fits &&
							this.packsValid &&
							!this.expiryProblem &&
							!this.netProblem &&
							!this.wifiProblem &&
							!this.countProblem &&
							!this.tagsProblem &&
							!this.visibilityProblem &&
							!this.submitting
						: true
	);
	said = $derived(
		planSentence([
			...createPlan(this.os, this.isIsoBoot ? false : this.cleanSnap, undefined, this.isIsoBoot),
			...(!this.isIsoBoot && this.selectedPacks.length > 0
				? [
						{
							label: '',
							help: '',
							does: `installs ${this.selectedPacks.length === 1 ? '1 software pack' : `${this.selectedPacks.length} software packs`}`
						}
					]
				: [])
		])
	);

	job = $derived(this.created ? jobs.byId[this.created.jobId] : undefined);
	plan = $derived(
		createPlan(this.os, this.isIsoBoot ? false : this.cleanSnap, this.job, this.isIsoBoot)
	);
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
		this.previewNode?.status === 'online' && this.previewNode.capacity
			? nodeRam(this.previewNode.capacity, this.pending)
			: this.isMac || this.hasOsNodes || this.effectiveNodeLabels.length > 0
				? null
				: this.cap.data
					? hostRam(this.cap.data, this.pending)
					: null
	);

	setSourceMode = (next: WizardSourceMode) => {
		if (next === this.sourceMode) return;
		this.sourceMode = next;
		this.submitError = null;
		this.nodeId = '';
		if (next === 'iso') {
			this.count = 1;
			if (!this.selectedIso && this.bootableIsos.length > 0) {
				this.isoId = this.bootableIsos[0]!.image.id;
			}
		} else if (next === 'custom_base') {
			if (!this.selectedCustomBase && this.readyCustomBases.length > 0) {
				this.basePick = this.readyCustomBases[0]!.id;
			}
		} else if (next === 'catalog') {
			if (this.basePick) {
				const match = this.imgs.data?.find((i) => i.id === this.basePick);
				if (!match || match.catalog_id !== this.osId) this.basePick = '';
			}
		}
	};

	go = (target: number) => {
		this.step = target;
		this.submitError = null;
		queueMicrotask(() => document.getElementById('wizard-step')?.focus());
	};

	goStepper = (n: number) => {
		if (this.isIsoBoot && n === 3) {
			this.go(4);
			return;
		}
		this.go(n);
	};

	nextStep = () => {
		if (this.isIsoBoot && this.step === 2) {
			this.go(4);
			return;
		}
		this.go(this.step + 1);
	};

	prevStep = () => {
		if (this.isIsoBoot && this.step === 4) {
			this.go(2);
			return;
		}
		this.go(this.step - 1);
	};

	nextStepLabel = $derived(
		this.isIsoBoot && this.step === 2
			? 'review and name'
			: (this.steps[this.stepperCurrent]?.label.toLowerCase() ?? '')
	);

	submit = async () => {
		if (
			this.os.unavailable ||
			!this.packsValid ||
			this.tagsProblem ||
			this.visibilityProblem ||
			this.wifiProblem
		) {
			return;
		}
		if (!this.nameCheck.ok) {
			this.nameTouched = true;
			this.name = this.finalName;
			return;
		}
		this.submitting = true;
		this.submitError = null;

		const sharedMeta = {
			...(this.nodeLabels.length > 0 ? { node_labels: [...this.nodeLabels] } : {}),
			...(this.parsedTags.length > 0 ? { tags: [...this.parsedTags] } : {}),
			...(this.visibility !== 'private' ? { visibility: this.visibility } : {}),
			...(this.visibility === 'group' && this.groupId ? { group_id: this.groupId } : {})
		};

		let req: CreateMachineRequest;
		let effectiveClean = this.cleanSnap;

		if (this.isIsoBoot && this.selectedIso) {
			effectiveClean = false;
			req = {
				name: this.finalName.trim(),
				os: this.os.os,
				size: this.preset,
				resources: this.preset === 'custom' ? this.resources : undefined,
				take_clean_snapshot: false,
				network: 'lab',
				iso_image_id: this.selectedIso.image.id,
				disk_bus: this.diskBus,
				secure_boot: this.secureBoot,
				tpm: this.tpm,
				...(this.os.os === 'windows'
					? { attach_virtio_win: this.attachVirtioWin && this.virtioWinReady }
					: {}),
				...(this.nodeId ? { node_id: this.nodeId } : {}),
				...(this.expiryDays !== null ? { expires_in_days: this.expiryDays } : {}),
				...(this.netCondition.mode !== 'normal'
					? { network_condition: $state.snapshot(this.netCondition) }
					: {}),
				...(!this.isMac && this.thermalPreset !== 'off'
					? { thermal: { enabled: true, preset: this.thermalPreset } }
					: {}),
				...(!this.isMac && this.batteryPreset !== 'off'
					? { battery: { enabled: true, preset: this.batteryPreset } }
					: {}),
				...(!this.isMac && this.wifi ? { wifi: true } : {}),
				...sharedMeta
			};
		} else {
			const packSpecs: MachinePackInstallSpec[] = this.selectedPacks.map((s) => ({
				pack_id: s.packId,
				...(s.profileId ? { profile_id: s.profileId } : {}),
				options: {}
			}));
			const isCatalogCustomBase =
				this.sourceMode === 'custom_base' &&
				this.base &&
				!this.choices.some((c) => c.id === this.base!.catalog_id);
			req = {
				name: this.finalName.trim(),
				os: this.os.os,
				...(isCatalogCustomBase ? {} : { os_variant: this.os.id }),
				size: this.preset,
				resources: this.preset === 'custom' ? this.resources : undefined,
				take_clean_snapshot: this.cleanSnap,
				network: 'lab',
				...(this.nodeId ? { node_id: this.nodeId } : {}),
				...(packSpecs.length > 0 ? { packs: packSpecs } : {}),
				base_image_id: this.base?.id,
				...(this.expiryDays !== null ? { expires_in_days: this.expiryDays } : {}),
				...(!this.isMac && this.netCondition.mode !== 'normal'
					? { network_condition: $state.snapshot(this.netCondition) }
					: {}),
				...(!this.isMac && this.thermalPreset !== 'off'
					? { thermal: { enabled: true, preset: this.thermalPreset } }
					: {}),
				...(!this.isMac && this.batteryPreset !== 'off'
					? { battery: { enabled: true, preset: this.batteryPreset } }
					: {}),
				...(!this.isMac && this.wifi ? { wifi: true } : {}),
				...sharedMeta
			};
		}

		try {
			if (this.n > 1) {
				const res = await createMachinesBatch({ machine: req, count: this.n });
				await goto(`/?batch=${res.machines.map((c) => c.machine.id).join(',')}`);
			} else {
				const res = await createMachine(req, effectiveClean);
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
