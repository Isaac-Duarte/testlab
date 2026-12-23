import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import type { CatalogResponse } from '#lib/api/types/CatalogResponse.js';
import type { Group } from '#lib/api/types/Group.js';
import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
import type { Image } from '#lib/api/types/Image.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { NetworkOptions } from '#lib/api/types/NetworkOptions.js';
import type { PackProfile } from '#lib/api/types/PackProfile.js';
import type { SoftwarePackSummary } from '#lib/api/types/SoftwarePackSummary.js';
import type { WifiOptions } from '#lib/api/types/WifiOptions.js';
import { jobs } from '#lib/data/jobs.svelte.js';
import type { Session } from '#lib/data/queries.svelte.js';
import {
	capacity,
	GIB,
	group,
	job,
	machine,
	node,
	nodeCapacity,
	user
} from '#lib/test-fixtures.js';

const gotoMock = vi.fn<(...args: unknown[]) => Promise<void>>(() => Promise.resolve());
const createMachineMock = vi.fn<(...args: unknown[]) => Promise<unknown>>();
const createMachinesBatchMock = vi.fn<(...args: unknown[]) => Promise<unknown>>();

const mockState = {
	url: new URL('http://localhost/machines/new'),
	session: null as unknown as Session,
	machines: [] as Machine[],
	cap: undefined as HostCapacity | undefined,
	cat: undefined as CatalogResponse | undefined,
	imgs: [] as Image[],
	imgsError: false,
	netOpts: undefined as NetworkOptions | undefined,
	wifiOpts: undefined as WifiOptions | undefined,
	packs: [] as SoftwarePackSummary[],
	packProfiles: [] as PackProfile[],
	groups: [] as Group[]
};

vi.mock('$app/navigation', () => ({
	goto: (...args: unknown[]) => gotoMock(...args)
}));

vi.mock('$app/state', () => ({
	page: {
		get url() {
			return mockState.url;
		}
	}
}));

vi.mock('#lib/data/actions.js', () => ({
	createMachine: (...args: unknown[]) => createMachineMock(...args),
	createMachinesBatch: (...args: unknown[]) => createMachinesBatchMock(...args)
}));

vi.mock('#lib/data/queries.svelte.js', () => ({
	getSession: () => mockState.session,
	machinesQuery: () => ({
		get data() {
			return mockState.machines;
		}
	}),
	capacityQuery: () => ({
		get data() {
			return mockState.cap;
		}
	}),
	catalogQuery: () => ({
		get data() {
			return mockState.cat;
		}
	}),
	imagesQuery: () => ({
		get data() {
			return mockState.imgs;
		},
		get isError() {
			return mockState.imgsError;
		}
	}),
	networkOptionsQuery: () => ({
		get data() {
			return mockState.netOpts;
		}
	}),
	wifiAdaptersQuery: () => ({
		get data() {
			return mockState.wifiOpts;
		}
	}),
	packsQuery: () => ({
		get data() {
			return mockState.packs;
		}
	}),
	packProfilesQuery: () => ({
		get data() {
			return mockState.packProfiles;
		}
	}),
	groupsQuery: () => ({
		get data() {
			return mockState.groups;
		}
	})
}));

const { BATCH_MAX, MachineWizard } = await import('./wizard.svelte.js');

const EST = { seconds: 60, source: 'catalog' as const, runs: 0 };

function makeCatalog(): CatalogResponse {
	return {
		os: [
			{
				id: 'ubuntu-24.04-server',
				os: 'linux',
				name: 'Ubuntu Server 24.04',
				description: 'Headless Linux',
				available: true,
				minutes: 1,
				variant: 'LTS',
				setup: 'download',
				needs: [],
				downloadable: true,
				source_page: null,
				build_minutes: null,
				min: { vcpus: 1, memory_mib: 1024, disk_gib: 10 },
				ready: EST,
				build: null,
				snapshot: EST,
				make_image: null
			},
			{
				id: 'win11-24h2',
				os: 'windows',
				name: 'Windows 11',
				description: 'Desktop Windows',
				available: true,
				minutes: 5,
				variant: 'Pro',
				setup: 'build',
				needs: ['virtio-win'],
				downloadable: false,
				source_page: null,
				build_minutes: 30,
				min: { vcpus: 2, memory_mib: 4 * GIB, disk_gib: 64 },
				ready: EST,
				build: null,
				snapshot: EST,
				make_image: EST
			},
			{
				id: 'macos-26',
				os: 'mac_os',
				name: 'macOS 26',
				description: 'Apple Silicon macOS',
				available: true,
				minutes: 2,
				variant: 'Tahoe',
				setup: 'manual',
				needs: [],
				downloadable: false,
				source_page: null,
				build_minutes: null,
				min: { vcpus: 4, memory_mib: 8 * GIB, disk_gib: 50 },
				ready: EST,
				build: null,
				snapshot: EST,
				make_image: null
			},
			{
				id: 'win10-22h2',
				os: 'windows',
				name: 'Windows 10',
				description: 'Legacy Windows',
				available: false,
				reason: 'Base image not built yet.',
				minutes: 5,
				variant: 'Pro',
				setup: 'build',
				needs: [],
				downloadable: false,
				source_page: null,
				build_minutes: 25,
				ready: EST,
				build: null,
				snapshot: EST,
				make_image: null
			}
		],
		presets: [
			{ id: 'small', os: 'linux', vcpus: 2, memory_mib: 2 * GIB, disk_gib: 30 },
			{ id: 'medium', os: 'linux', vcpus: 4, memory_mib: 4 * GIB, disk_gib: 50 },
			{ id: 'large', os: 'linux', vcpus: 8, memory_mib: 16 * GIB, disk_gib: 100 },
			{ id: 'small', os: 'windows', vcpus: 2, memory_mib: 4 * GIB, disk_gib: 64 },
			{ id: 'medium', os: 'windows', vcpus: 4, memory_mib: 8 * GIB, disk_gib: 80 },
			{ id: 'large', os: 'windows', vcpus: 8, memory_mib: 16 * GIB, disk_gib: 120 },
			{ id: 'small', os: 'mac_os', vcpus: 4, memory_mib: 8 * GIB, disk_gib: 50 },
			{ id: 'medium', os: 'mac_os', vcpus: 4, memory_mib: 8 * GIB, disk_gib: 50 },
			{ id: 'large', os: 'mac_os', vcpus: 6, memory_mib: 16 * GIB, disk_gib: 80 }
		],
		media: []
	};
}

function makeNetOpts(overrides: Partial<NetworkOptions> = {}): NetworkOptions {
	return {
		presets: [
			{
				id: '3g',
				label: '3G mobile',
				summary: '200 ms, 1.5 Mbps',
				shaping: { delay_ms: 200, jitter_ms: 40, loss_pct: 1, rate_kbit: 1500 }
			}
		],
		limits: {
			max_delay_ms: 5000,
			max_jitter_ms: 2000,
			max_loss_pct: 50,
			min_rate_kbit: 64,
			max_rate_kbit: 1_000_000,
			max_group_len: 32
		},
		offline: { available: true, reason: null },
		isolated: { available: true, reason: null },
		slow: { available: true, reason: null },
		nodes: [],
		...overrides
	};
}

function makePack(
	overrides: Partial<SoftwarePackSummary> & Pick<SoftwarePackSummary, 'id' | 'name'>
): SoftwarePackSummary {
	return {
		slug: overrides.id,
		description: `${overrides.name} pack`,
		version: '1.0.0',
		category: 'general',
		source: 'ui',
		supported_os: ['linux', 'windows'],
		requires_profile: false,
		profile_count: 0,
		machine_count: 0,
		scope: 'global',
		visibility: 'everyone',
		allowed_roles: [],
		allowed_group_ids: [],
		shared_user_ids: [],
		can_edit: true,
		required_node_labels: [],
		created_at: '2026-12-01T00:00:00Z',
		updated_at: '2026-12-01T00:00:00Z',
		...overrides
	};
}

function makeProfile(id: string, pack_id: string, name: string): PackProfile {
	return {
		id,
		pack_id,
		pack_slug: pack_id,
		name,
		params: {},
		secret_keys_set: [],
		help_overrides: {},
		os_overrides: {},
		artifacts: [],
		machine_count: 0,
		scope: 'global',
		visibility: 'everyone',
		allowed_roles: [],
		allowed_group_ids: [],
		shared_user_ids: [],
		can_edit: true,
		created_at: '2026-12-01T00:00:00Z',
		updated_at: '2026-12-01T00:00:00Z'
	};
}

function makeCustomImage(overrides: Partial<Image> = {}): Image {
	return {
		id: 'img-win-office',
		catalog_id: 'win11-24h2',
		kind: 'golden',
		name: 'Win11 with Office',
		path: '/srv/testlab/images/win11-office.qcow2',
		state: 'ready',
		size_bytes: 20 * 1024 ** 3,
		sha256: null,
		managed: true,
		used_by: 0,
		used_by_names: [],
		job_id: null,
		error: null,
		created_at: '2026-12-01T00:00:00Z',
		custom: {
			description: 'Windows 11 with Office preinstalled',
			os: 'windows',
			created_by: 'u1',
			created_by_login: 'dana@example.com',
			source_machine_id: 'm-gold',
			source_machine_name: 'win11-gold',
			disk_gib: 120,
			boot_mode: 'generalized'
		},
		baked_packs: [
			{
				pack_id: 'pk-sysmon',
				pack_slug: 'sysmon',
				version: '1.0.0',
				ready_for_clones: true
			}
		],
		required_node_labels: [],
		...overrides
	};
}

function makeSession(me = user()): Session {
	return {
		me,
		role: me.role,
		isAdmin: me.role === 'admin',
		isOperator: me.role === 'operator',
		canManageInfra: me.role === 'admin' || me.role === 'operator',
		isViewer: me.role === 'viewer',
		canWriteMachines: me.role !== 'viewer',
		nameOf: (_id, fallback) => fallback ?? me.display_name,
		nameOfLogin: (login) => login,
		mine: (list) => (list ?? []).filter((m) => m.owner_id === me.id),
		canUse: () => me.role !== 'viewer',
		canViewConsole: () => true,
		canManage: () => me.role !== 'viewer'
	};
}

beforeEach(() => {
	gotoMock.mockReset();
	gotoMock.mockResolvedValue(undefined);
	createMachineMock.mockReset();
	createMachinesBatchMock.mockReset();
	vi.stubGlobal('document', { getElementById: vi.fn(() => null) });

	mockState.url = new URL('http://localhost/machines/new');
	mockState.session = makeSession();
	mockState.machines = [];
	mockState.cap = capacity({
		nodes: [
			node({
				id: 'mac-node',
				provider: 'tart',
				supported_os: ['mac_os'],
				capacity: nodeCapacity({ max_vms: 1, running_vms: 0 })
			})
		]
	});
	mockState.cat = makeCatalog();
	mockState.imgs = [makeCustomImage()];
	mockState.imgsError = false;
	mockState.netOpts = makeNetOpts();
	mockState.packs = [
		makePack({ id: 'pk-sysmon', name: 'Sysmon', supported_os: ['windows', 'linux'] }),
		makePack({
			id: 'pk-agent',
			name: 'Endpoint Agent',
			supported_os: ['windows', 'linux'],
			requires_profile: true
		}),
		makePack({ id: 'pk-mac', name: 'Homebrew Pack', supported_os: ['mac_os'] })
	];
	mockState.packProfiles = [makeProfile('pr-prod', 'pk-agent', 'Prod tenant')];
	mockState.groups = [group({ id: 'grp-qa', name: 'QA Team', slug: 'qa-team' })];
	jobs.byId = {};
	jobs.log = {};
});

afterEach(() => {
	jobs.byId = {};
	jobs.log = {};
	vi.unstubAllGlobals();
});

describe('MachineWizard domain state & validation', () => {
	it('blocks step 1 until a usable OS is chosen and derives provider, bases, and disk floor', () => {
		const w = new MachineWizard();
		expect(w.step).toBe(1);
		expect(w.os.unavailable).toBe('Pick an operating system.');
		expect(w.canNext).toBe(false);
		expect(w.usableOs.map((c) => c.id)).toEqual(['ubuntu-24.04-server', 'win11-24h2', 'macos-26']);

		// Selecting an unavailable OS falls back to NONE.
		w.osId = 'win10-22h2';
		expect(w.os.id).toBe('');
		expect(w.canNext).toBe(false);

		// Selecting Windows 11 enables step 1 and exposes custom ready base images.
		w.osId = 'win11-24h2';
		expect(w.canNext).toBe(true);
		expect(w.provider).toBe('libvirt');
		expect(w.isMac).toBe(false);
		expect(w.bases).toHaveLength(1);
		expect(w.diskGib).toBe(80); // medium Windows disk

		// Selecting the 120 GB custom base image raises diskGib floor and updates softwareSummary.
		w.basePick = 'img-win-office';
		expect(w.base?.name).toBe('Win11 with Office');
		expect(w.diskGib).toBe(120);
		expect(w.softwareSummary).toBe('1 baked pack from base image');

		// Switching to macOS switches provider to tart.
		w.osId = 'macos-26';
		expect(w.isMac).toBe(true);
		expect(w.provider).toBe('tart');
	});

	it('validates custom size limits, OS minimums, expiry, and network conditions on step 2', () => {
		const w = new MachineWizard();
		w.osId = 'win11-24h2';
		w.step = 2;
		expect(w.canNext).toBe(true);

		// Custom out-of-bounds vCPU / RAM / Disk
		w.preset = 'custom';
		w.custom = { vcpus: 0, memoryGb: 8, diskGb: 80 };
		expect(w.customProblem).toMatch(/vCPU must be between/);
		expect(w.canNext).toBe(false);

		w.custom = { vcpus: 4, memoryGb: 0, diskGb: 80 };
		expect(w.customProblem).toMatch(/RAM must be between/);
		expect(w.canNext).toBe(false);

		w.custom = { vcpus: 4, memoryGb: 8, diskGb: 5 };
		expect(w.customProblem).toMatch(/Disk must be between/);
		expect(w.canNext).toBe(false);

		// Within global limits, but below Windows 11 OS minimum (2 vCPU, 4 GB RAM, 64 GB disk)
		w.custom = { vcpus: 2, memoryGb: 2, diskGb: 64 };
		expect(w.customProblem).toMatch(/Windows 11 needs at least/);
		expect(w.canNext).toBe(false);

		// Valid custom resources clear customProblem
		w.custom = { vcpus: 4, memoryGb: 8, diskGb: 80 };
		expect(w.customProblem).toBe('');
		expect(w.canNext).toBe(true);

		// Expiry validation & keptText
		expect(w.keptText).toBe('kept until deleted');
		w.expiry = '1';
		expect(w.expiryDays).toBe(1);
		expect(w.keptText).toBe('deletes itself after 1 day');
		w.expiry = 'custom';
		w.expiryCustom = 0;
		expect(w.expiryProblem).not.toBe('');
		expect(w.canNext).toBe(false);
		w.expiryCustom = 14;
		expect(w.expiryProblem).toBe('');
		expect(w.keptText).toBe('deletes itself after 14 days');
		expect(w.canNext).toBe(true);

		// Network shaping validation on Linux/Windows and rejection on macOS
		w.netChoice = 'custom';
		w.netShaping = { delay_ms: 99999, jitter_ms: 0, loss_pct: 0, rate_kbit: undefined };
		expect(w.netProblem).not.toBe('');
		expect(w.canNext).toBe(false);

		w.netShaping = { delay_ms: 250, jitter_ms: 10, loss_pct: 0, rate_kbit: 2000 };
		expect(w.netProblem).toBe('');
		expect(w.canNext).toBe(true);

		w.osId = 'macos-26';
		w.preset = 'medium';
		expect(w.netProblem).toBe(
			'Network conditions (offline, isolated, slow) are not supported on macOS machines.'
		);
		expect(w.canNext).toBe(false);
	});

	it('enforces software pack OS filtering, profile auto-selection, and required-profile gating', () => {
		const w = new MachineWizard();
		w.osId = 'ubuntu-24.04-server';
		w.step = 3;

		expect(w.availablePacks.map((p) => p.id)).toEqual(['pk-sysmon', 'pk-agent']);

		// Toggling a pack with a sole profile auto-selects that profile.
		const agentPack = mockState.packs[1]!;
		w.togglePack(agentPack);
		expect(w.selectedPacks).toEqual([{ packId: 'pk-agent', profileId: 'pr-prod' }]);
		expect(w.packsValid).toBe(true);
		expect(w.canNext).toBe(true);
		expect(w.softwareSummary).toBe('Endpoint Agent (Prod tenant)');
		expect(w.softwareSidebarLabel).toBe('Endpoint Agent');

		// Clearing the required profile fails packsValid and blocks step 3.
		w.setPackProfile('pk-agent', undefined);
		expect(w.packsValid).toBe(false);
		expect(w.canNext).toBe(false);

		// Restoring profile and adding a second pack updates labels.
		w.setPackProfile('pk-agent', 'pr-prod');
		w.togglePack(mockState.packs[0]!);
		expect(w.packsValid).toBe(true);
		expect(w.softwareSidebarLabel).toBe('2 packs');
		expect(w.softwareSummary).toBe('Endpoint Agent (Prod tenant), Sysmon');
		expect(w.said).toContain('installs 2 software packs');

		// Toggling an already-selected pack removes it.
		w.togglePack(agentPack);
		expect(w.selectedPacks).toEqual([{ packId: 'pk-sysmon', profileId: undefined }]);
	});

	it('validates single and batch naming, count bounds, and quota fit on step 4', () => {
		mockState.machines = [
			machine({
				id: 'm-existing',
				name: 'agent-2',
				owner_id: 'u1',
				state: 'stopped',
				resources: { vcpus: 2, memory_mib: 2 * GIB, disk_gib: 30 }
			})
		];
		mockState.session = makeSession(
			user({
				quota: { max_vcpus: 16, max_memory_mib: 8 * GIB, max_disk_gib: 400, max_running: 3 }
			})
		);

		const w = new MachineWizard();
		w.osId = 'ubuntu-24.04-server';
		w.preset = 'medium'; // 4 GiB RAM
		w.step = 4;

		expect(w.nameCheck.ok).toBe(true);
		expect(w.canNext).toBe(true);

		// Duplicate single name fails validation.
		w.nameTouched = true;
		w.name = 'agent-2';
		expect(w.nameCheck.ok).toBe(false);
		expect(w.canNext).toBe(false);

		// Batch naming detects collision with existing `agent-2`.
		w.name = 'agent';
		w.count = 2;
		expect(w.names).toEqual(['agent-1', 'agent-2']);
		expect(w.nameCheck.ok).toBe(false);
		expect(w.canNext).toBe(false);

		// Clean batch prefix fits 2 × 4 GiB = 8 GiB within 8 GiB quota.
		w.name = 'worker';
		expect(w.names).toEqual(['worker-1', 'worker-2']);
		expect(w.nameCheck.ok).toBe(true);
		expect(w.cost.fits).toBe(true);
		expect(w.canNext).toBe(true);

		// 3 × 4 GiB = 12 GiB exceeds 8 GiB quota; fitCount reports 2.
		w.count = 3;
		expect(w.cost.fits).toBe(false);
		expect(w.fitCount).toBe(2);
		expect(w.canNext).toBe(false);

		// Invalid batch count bounds.
		w.count = BATCH_MAX + 1;
		expect(w.countProblem).toBe(`Create 1 to ${BATCH_MAX} at once.`);
		expect(w.canNext).toBe(false);

		w.count = 0;
		expect(w.countProblem).toBe(`Create 1 to ${BATCH_MAX} at once.`);
		expect(w.canNext).toBe(false);
	});

	it('submits single machine creation, tracks job progress, and resets via again()', async () => {
		const createdMachine = machine({ id: 'm-new', name: 'my-ubuntu' });
		const createdJob = job({
			id: 'j-create',
			kind: 'create_machine',
			state: 'running',
			progress: 0.42
		});
		createMachineMock.mockResolvedValue({ machine: createdMachine, job: createdJob });

		const w = new MachineWizard();
		w.osId = 'ubuntu-24.04-server';
		w.preset = 'small';
		w.expiry = '7';
		w.netChoice = 'offline';
		w.nameTouched = true;
		w.name = '  my-ubuntu  ';
		w.togglePack(mockState.packs[0]!);

		await w.submit();

		expect(createMachineMock).toHaveBeenCalledTimes(1);
		expect(createMachineMock).toHaveBeenCalledWith(
			{
				name: 'my-ubuntu',
				os: 'linux',
				os_variant: 'ubuntu-24.04-server',
				size: 'small',
				resources: undefined,
				take_clean_snapshot: true,
				network: 'lab',
				packs: [{ pack_id: 'pk-sysmon', options: {} }],
				base_image_id: undefined,
				expires_in_days: 7,
				network_condition: { mode: 'offline' }
			},
			true
		);
		expect(w.step).toBe(5);
		expect(w.created).toEqual({ machine: createdMachine, jobId: 'j-create' });
		expect(w.submitting).toBe(false);

		// Job progress flows through jobs store into createPct / ready.
		jobs.upsert(createdJob);
		expect(w.createPct).toBe(42);
		expect(w.ready).toBe(false);

		jobs.upsert({ ...createdJob, state: 'succeeded', progress: 1 });
		expect(w.createPct).toBe(100);
		expect(w.ready).toBe(true);

		// again() resets creation state and returns to step 1.
		w.again();
		expect(w.step).toBe(1);
		expect(w.created).toBeNull();
		expect(w.nameTouched).toBe(false);
		expect(w.name).toBe('');
	});

	it('submits batch creation, navigates to batch URL, and handles validation/API errors cleanly', async () => {
		const m1 = machine({ id: 'm-b1', name: 'batch-1' });
		const m2 = machine({ id: 'm-b2', name: 'batch-2' });
		createMachinesBatchMock.mockResolvedValue({
			machines: [
				{ machine: m1, job: job({ id: 'j1' }) },
				{ machine: m2, job: job({ id: 'j2' }) }
			]
		});

		const w = new MachineWizard();
		w.osId = 'ubuntu-24.04-server';
		w.preset = 'small';
		w.count = 2;

		// Invalid name marks nameTouched without calling API.
		w.nameTouched = true;
		w.name = 'INVALID NAME!';
		await w.submit();
		expect(createMachinesBatchMock).not.toHaveBeenCalled();

		// Valid batch submit navigates to `/?batch=m-b1,m-b2`.
		w.name = 'batch';
		await w.submit();
		expect(createMachinesBatchMock).toHaveBeenCalledTimes(1);
		expect(gotoMock).toHaveBeenCalledWith('/?batch=m-b1,m-b2');

		// API failure populates submitError and resets submitting; go() clears submitError.
		const boom = new Error('quota exceeded');
		createMachinesBatchMock.mockRejectedValueOnce(boom);
		await w.submit();
		expect(w.submitError).toBe(boom);
		expect(w.submitting).toBe(false);

		w.go(2);
		expect(w.step).toBe(2);
		expect(w.submitError).toBeNull();
	});

	it('supports Boot from ISO mode with OS hardware defaults, 3-step stepper, and ISO payload', async () => {
		mockState.imgs = [
			...mockState.imgs,
			{
				id: 'iso-fedora',
				catalog_id: 'custom',
				kind: 'iso',
				name: 'Fedora Workstation 42',
				path: '/srv/testlab/images/fedora.iso',
				state: 'ready',
				size_bytes: 2_400_000_000,
				sha256: 'abc',
				managed: true,
				used_by: 0,
				used_by_names: [],
				job_id: null,
				error: null,
				created_at: '2026-12-01T00:00:00Z',
				custom_iso: {
					description: 'Workstation live installer',
					os: 'linux',
					created_by: 'u1',
					created_by_login: 'dana@example.com'
				},
				baked_packs: [],
				required_node_labels: []
			},
			{
				id: 'iso-win-custom',
				catalog_id: 'custom',
				kind: 'iso',
				name: 'Windows 11 Custom',
				path: '/srv/testlab/images/win11.iso',
				state: 'ready',
				size_bytes: 5_800_000_000,
				sha256: 'def',
				managed: true,
				used_by: 0,
				used_by_names: [],
				job_id: null,
				error: null,
				created_at: '2026-12-01T00:00:00Z',
				custom_iso: {
					description: 'Enterprise evaluation',
					os: 'windows',
					created_by: 'u1',
					created_by_login: 'dana@example.com'
				},
				baked_packs: [],
				required_node_labels: []
			},
			{
				id: 'iso-virtio',
				catalog_id: 'virtio-win',
				kind: 'iso',
				name: 'virtio-win',
				path: '/srv/testlab/images/virtio.iso',
				state: 'ready',
				size_bytes: 700_000_000,
				sha256: 'ghi',
				managed: true,
				used_by: 0,
				used_by_names: [],
				job_id: null,
				error: null,
				created_at: '2026-12-01T00:00:00Z',
				baked_packs: [],
				required_node_labels: []
			}
		];

		const createdMachine = machine({ id: 'm-iso', name: 'fedora-box', iso_boot: true });
		createMachineMock.mockResolvedValue({
			machine: createdMachine,
			job: job({ id: 'j-iso', kind: 'create_machine', state: 'running' })
		});

		const w = new MachineWizard();
		w.setSourceMode('iso');
		expect(w.isIsoBoot).toBe(true);
		expect(w.steps).toHaveLength(3);
		expect(w.selectedIso?.image.id).toBe('iso-fedora');
		expect(w.canNext).toBe(true);
		expect(w.diskBus).toBe('virtio');
		expect(w.secureBoot).toBe(false);
		expect(w.tpm).toBe(false);

		// Switching to step 2 -> nextStep skips Software straight to step 4 (Review).
		w.nextStep();
		expect(w.step).toBe(2);
		expect(w.nextStepLabel).toBe('review and name');
		w.nextStep();
		expect(w.step).toBe(4);
		expect(w.stepperCurrent).toBe(3);

		// Submit sends iso_image_id + hardware overrides and take_clean_snapshot: false.
		w.nameTouched = true;
		w.name = 'fedora-box';
		w.secureBoot = true;
		await w.submit();
		expect(createMachineMock).toHaveBeenCalledWith(
			expect.objectContaining({
				name: 'fedora-box',
				os: 'linux',
				iso_image_id: 'iso-fedora',
				disk_bus: 'virtio',
				secure_boot: true,
				tpm: false,
				take_clean_snapshot: false
			}),
			false
		);
	});

	it('resolves best-fit node headroom, filters by node_labels, and submits tags & group visibility', async () => {
		const kvmGpu = node({
			id: 'kvm-gpu',
			name: 'kvm-gpu-01',
			provider: 'libvirt',
			arch: 'x86_64',
			supported_os: ['linux', 'windows'],
			labels: ['gpu', 'nvme'],
			capacity: nodeCapacity({
				memory_total_mib: 64 * GIB,
				memory_available_mib: 40 * GIB,
				memory_reserved_mib: 8 * GIB,
				disk_total_gib: 1000,
				disk_free_gib: 620,
				max_vms: 0,
				running_vms: 1
			})
		});
		const kvmStd = node({
			id: 'kvm-std',
			name: 'kvm-std-01',
			provider: 'libvirt',
			arch: 'x86_64',
			supported_os: ['linux', 'windows'],
			labels: ['nvme'],
			capacity: nodeCapacity({
				memory_total_mib: 128 * GIB,
				memory_available_mib: 96 * GIB,
				memory_reserved_mib: 8 * GIB,
				disk_total_gib: 2000,
				disk_free_gib: 1400,
				max_vms: 0,
				running_vms: 0
			})
		});
		mockState.cap = capacity({ nodes: [kvmGpu, kvmStd] });
		createMachineMock.mockResolvedValue({
			machine: machine({ id: 'm-gpu', name: 'gpu-runner' }),
			job: job({ id: 'j-gpu', kind: 'create_machine', state: 'running' })
		});

		const w = new MachineWizard();
		w.osId = 'ubuntu-24.04-server';
		w.preset = 'small';
		// Without labels, kvm-std-01 has more free RAM and wins best-fit preview.
		expect(w.bestFitNode?.id).toBe('kvm-std');
		expect(w.targetNodeDisk).toEqual({ totalGib: 2000, freeGib: 1400 });

		// Requiring 'gpu' narrows placement to kvm-gpu-01.
		w.toggleNodeLabel('gpu');
		expect(w.bestFitNode?.id).toBe('kvm-gpu');
		expect(w.nodeOptions.find((o) => o.node.id === 'kvm-std')?.compatible).toBe(false);

		w.nameTouched = true;
		w.name = 'gpu-runner';
		w.tagsRaw = 'QA, release-2.4';
		w.visibility = 'group';
		w.groupId = 'grp-qa';
		await w.submit();

		expect(createMachineMock).toHaveBeenCalledWith(
			expect.objectContaining({
				name: 'gpu-runner',
				node_labels: ['gpu'],
				tags: ['qa', 'release-2.4'],
				visibility: 'group',
				group_id: 'grp-qa'
			}),
			true
		);
	});

	it('scopes USB Wi-Fi availability to the pinned node and guards batch counts', () => {
		const kvmA = node({
			id: 'kvm-a',
			name: 'arch',
			provider: 'libvirt',
			arch: 'x86_64',
			supported_os: ['linux', 'windows'],
			capacity: nodeCapacity({
				memory_total_mib: 64 * GIB,
				memory_available_mib: 48 * GIB,
				memory_reserved_mib: 8 * GIB
			})
		});
		const kvmB = node({
			id: 'kvm-b',
			name: 'lab-b',
			provider: 'libvirt',
			arch: 'x86_64',
			supported_os: ['linux', 'windows'],
			capacity: nodeCapacity({
				memory_total_mib: 64 * GIB,
				memory_available_mib: 48 * GIB,
				memory_reserved_mib: 8 * GIB
			})
		});
		mockState.cap = capacity({ nodes: [kvmA, kvmB] });
		mockState.wifiOpts = {
			adapters: [
				{
					node_id: 'kvm-a',
					node_name: 'arch',
					node_online: true,
					adapter: {
						id: '1-9',
						vendor_id: '35bc',
						product_id: '0108',
						label: 'Realtek 802.11ax WLAN Adapter',
						interface_name: 'wlan1',
						bus: 1,
						device: 11,
						speed_mbps: 480
					},
					available: true
				}
			],
			available_count: 1,
			total_count: 1,
			available: true
		};

		const w = new MachineWizard();
		w.osId = 'ubuntu-24.04-server';
		w.preset = 'small';
		w.wifi = true;

		// Unpinned with 1 machine: 1 adapter free -> valid.
		expect(w.effectiveWifiOptions?.available_count).toBe(1);
		expect(w.wifiProblem).toBe('');

		// Batch count exceeding free USB Wi-Fi adapters blocks submission.
		w.count = 2;
		expect(w.wifiProblem).toContain('Only 1 USB Wi-Fi adapter is free');
		w.step = 4;
		expect(w.canNext).toBe(false);

		// Pinning to a node with 0 dongles reports that node specifically.
		w.count = 1;
		w.nodeId = 'kvm-b';
		expect(w.effectiveWifiOptions?.available).toBe(false);
		expect(w.wifiProblem).toContain('lab-b');
		w.step = 2;
		expect(w.canNext).toBe(false);

		// Pinning back to kvm-a clears the problem.
		w.nodeId = 'kvm-a';
		expect(w.effectiveWifiOptions?.available).toBe(true);
		expect(w.wifiProblem).toBe('');
		expect(w.canNext).toBe(true);
	});
});
