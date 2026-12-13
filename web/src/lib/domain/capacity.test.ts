import { describe, expect, it } from 'vitest';
import { capacity, GIB, machine, node, nodeCapacity, user } from '#lib/test-fixtures.js';
import {
	activeProviderCount,
	formatRamDisplay,
	howManyFit,
	hostRam,
	meterKind,
	meterLevel,
	nodeRam,
	pendingMib,
	pendingMibFor,
	pendingMibForNode,
	quotaUse,
	sizeCost,
	tartNode
} from './capacity.js';

describe('hostRam', () => {
	it('takes the held-back RAM off the top and clamps free to the pool', () => {
		const r = hostRam(
			capacity({
				memory_total_mib: 64 * GIB,
				memory_available_mib: 40 * GIB,
				memory_reserved_mib: 16 * GIB
			})
		);
		expect(r.poolMib).toBe(48 * GIB);
		expect(r.freeMib).toBe(24 * GIB);
		expect(r.usedMib).toBe(24 * GIB);
	});
	it('counts RAM promised to creating/starting machines as gone', () => {
		const pending = pendingMib([
			machine({ state: 'creating' }),
			machine({ state: 'running' }),
			machine({ state: 'starting', resources: { vcpus: 2, memory_mib: 2 * GIB, disk_gib: 24 } })
		]);
		expect(pending).toBe(10 * GIB);
		expect(hostRam(capacity(), pending).freeMib).toBe(14 * GIB);
		expect(hostRam(capacity(), 100 * GIB).freeMib).toBe(0);
	});
});

describe('quotaUse (CPU/RAM count running machines, disk counts all)', () => {
	it('adds up', () => {
		const u = quotaUse([
			machine({ state: 'running' }),
			machine({ state: 'stopped' }),
			machine({ state: 'paused' })
		]);
		expect(u).toEqual({ vcpus: 8, memoryMib: 16 * GIB, diskGib: 240, running: 2 });
	});

	it('archived machines take no disk quota (they live in the archive)', () => {
		const u = quotaUse([machine({ state: 'stopped' }), machine({ id: 'm2', state: 'archived' })]);
		expect(u).toEqual({ vcpus: 0, memoryMib: 0, diskGib: 80, running: 0 });
	});

	it('hibernated machines hold 0 vCPU and 0 RAM, but count toward disk quota', () => {
		const u = quotaUse([machine({ state: 'running' }), machine({ id: 'm2', state: 'hibernated' })]);
		expect(u).toEqual({ vcpus: 4, memoryMib: 8 * GIB, diskGib: 160, running: 1 });
	});
});

describe('sizeCost', () => {
	const medium = { vcpus: 4, memory_mib: 8 * GIB, disk_gib: 80 };

	it('fits and says what it takes', () => {
		const c = sizeCost(medium, { cap: capacity(), me: user(), owned: [] });
		expect(c.fits).toBe(true);
		expect(c.tag).toBe('');
		expect(c.line).toBe('Uses 8 GB of 24 GB free on the host');
		expect(c.host.freeAfterMib).toBe(16 * GIB);
	});

	it('won’t fit on the host: tag and a way out', () => {
		const c = sizeCost(
			{ ...medium, memory_mib: 32 * GIB },
			{ cap: capacity(), me: user({ role: 'admin' }), owned: [] }
		);
		expect(c.fits).toBe(false);
		expect(c.tag).toBe('Won’t fit');
		expect(c.problems[0]?.kind).toBe('host-ram');
		expect(c.line).toContain('only 24 GB is free');
	});

	it('over the RAM quota counts only running machines', () => {
		const me = user({
			quota: { max_vcpus: 16, max_memory_mib: 16 * GIB, max_disk_gib: 400, max_running: 3 }
		});
		const owned = [machine({ state: 'running' }), machine({ id: 'm2', state: 'stopped' })];
		const c = sizeCost({ ...medium, memory_mib: 10 * GIB }, { cap: capacity(), me, owned });
		expect(c.fits).toBe(false);
		expect(c.tag).toBe('Over your quota');
		expect(c.problems.map((p) => p.kind)).toEqual(['quota-ram']);
		expect(c.quota.after.memoryMib).toBe(18 * GIB);
	});

	it('running-machine limit and disk quota', () => {
		const me = user({
			quota: { max_vcpus: 64, max_memory_mib: 256 * GIB, max_disk_gib: 100, max_running: 1 }
		});
		const c = sizeCost(medium, { cap: capacity(), me, owned: [machine()] });
		expect(c.problems.map((p) => p.kind).sort()).toEqual(['quota-disk', 'quota-running']);
	});

	it('admins are exempt from quotas', () => {
		const me = user({
			role: 'admin',
			quota: { max_vcpus: 1, max_memory_mib: 512, max_disk_gib: 8, max_running: 0 }
		});
		const c = sizeCost(medium, { cap: capacity(), me, owned: [] });
		expect(c.quota.exempt).toBe(true);
		expect(c.fits).toBe(true);
	});

	it('without capacity data it still checks the quota and calls the host unknown', () => {
		const c = sizeCost(medium, { cap: undefined, me: user(), owned: [] });
		expect(c.host.known).toBe(false);
		expect(c.fits).toBe(true);
		expect(c.line).toBe('Uses 8 GB of RAM.');
	});
});

describe('batch creation (several at once)', () => {
	const small = { vcpus: 2, memory_mib: 4 * GIB, disk_gib: 40 };
	it('checks them together and says how many fit', () => {
		// 24 GB free on the host: 6 small machines; quota 3 running.
		const ctx = { cap: capacity(), me: user(), owned: [] };
		expect(sizeCost(small, ctx, 3).fits).toBe(true);
		const four = sizeCost(small, ctx, 4);
		expect(four.fits).toBe(false);
		expect(four.problems.map((p) => p.kind)).toContain('quota-running');
		expect(four.host.addMib).toBe(16 * GIB);
		expect(howManyFit(small, ctx, 4)).toBe(3);
		expect(howManyFit(small, { ...ctx, me: user({ role: 'admin' }) }, 10)).toBe(6);
	});
	it('isolates pending RAM per provider so Linux and Tart pools do not interfere', () => {
		const ms = [
			machine({ id: 'm1', provider: 'libvirt', state: 'creating' }),
			machine({
				id: 'm2',
				provider: 'tart',
				os: 'mac_os',
				os_variant: 'macos-26',
				state: 'starting',
				resources: { vcpus: 6, memory_mib: 12 * GIB, disk_gib: 64 }
			}),
			machine({ id: 'm3', provider: 'tart', os: 'mac_os', state: 'running' })
		];
		expect(pendingMibFor(ms, 'libvirt')).toBe(8 * GIB);
		expect(pendingMibFor(ms, 'tart')).toBe(12 * GIB);
		expect(activeProviderCount(ms, 'tart')).toBe(2);
		expect(activeProviderCount(ms, 'libvirt')).toBe(1);
	});
});

describe('remote Mac node capacity', () => {
	const macMedium = { vcpus: 6, memory_mib: 12 * GIB, disk_gib: 64 };

	it('computes nodeRam and locates the Tart node in HostCapacity', () => {
		const n = node();
		const cap = capacity({ nodes: [n] });
		expect(tartNode(cap)?.id).toBe('mac-node');
		expect(tartNode(capacity())).toBeUndefined();
		const r = nodeRam(n.capacity!, 4 * GIB);
		expect(r.poolMib).toBe(32 * GIB);
		expect(r.freeMib).toBe(16 * GIB);
		expect(r.usedMib).toBe(16 * GIB);
	});

	it('sizes a macOS machine against the online Tart node RAM and VM slot limit', () => {
		const n = node({
			capacity: nodeCapacity({
				memory_total_mib: 48 * GIB,
				memory_available_mib: 36 * GIB,
				memory_reserved_mib: 16 * GIB,
				max_vms: 2,
				running_vms: 1
			})
		});
		const fits = sizeCost(macMedium, {
			cap: capacity({ nodes: [n] }),
			me: user(),
			owned: [],
			node: n
		});
		expect(fits.fits).toBe(true);
		expect(fits.line).toBe('Uses 12 GB of 20 GB free on MacBook Pro');
		expect(fits.host.freeAfterMib).toBe(8 * GIB);

		// Batch of 2 fails slot limit (1/2 running -> only 1 slot free).
		const two = sizeCost(
			macMedium,
			{
				cap: capacity({ nodes: [n] }),
				me: user({ role: 'admin' }),
				owned: [],
				node: n
			},
			2
		);
		expect(two.fits).toBe(false);
		expect(two.problems.map((p) => p.kind)).toContain('node-slots');
		expect(
			howManyFit(macMedium, { cap: capacity({ nodes: [n] }), me: user(), owned: [], node: n }, 2)
		).toBe(1);
	});

	it('rejects when the Mac node is at its VM slot limit or offline', () => {
		const full = node({ capacity: nodeCapacity({ max_vms: 1, running_vms: 1 }) });
		const atCap = sizeCost(macMedium, {
			cap: capacity({ nodes: [full] }),
			me: user({ role: 'admin' }),
			owned: [],
			node: full
		});
		expect(atCap.fits).toBe(false);
		expect(atCap.tag).toBe('Won’t fit');
		expect(atCap.problems[0]?.kind).toBe('node-slots');

		const off = node({ status: 'offline' });
		const offlineCost = sizeCost(macMedium, {
			cap: capacity({ nodes: [off] }),
			me: user({ role: 'admin' }),
			owned: [],
			node: off
		});
		expect(offlineCost.fits).toBe(false);
		expect(offlineCost.tag).toBe('Offline');
		expect(offlineCost.problems[0]?.kind).toBe('node-offline');

		const missing = sizeCost(macMedium, {
			cap: capacity(),
			me: user({ role: 'admin' }),
			owned: [],
			node: null
		});
		expect(missing.fits).toBe(false);
		expect(missing.problems[0]?.kind).toBe('node-offline');
	});
});

describe('remote Linux KVM node capacity', () => {
	const linuxMedium = { vcpus: 4, memory_mib: 8 * GIB, disk_gib: 80 };

	it('treats max_vms === 0 as unlimited on libvirt nodes instead of 0 of 0 macOS VMs', () => {
		const kvm = node({
			id: 'kvm-1',
			name: 'izzy-msi-ms7d31',
			provider: 'libvirt',
			arch: 'x86_64',
			max_vms: undefined,
			capacity: nodeCapacity({
				memory_total_mib: 64 * GIB,
				memory_available_mib: 48 * GIB,
				memory_reserved_mib: 8 * GIB,
				max_vms: 0,
				running_vms: 0
			})
		});
		const c = sizeCost(linuxMedium, {
			cap: capacity({ nodes: [kvm] }),
			me: user({ role: 'admin' }),
			owned: [],
			node: kvm
		});
		expect(c.fits).toBe(true);
		expect(c.problems).toEqual([]);
		expect(c.line).toBe('Uses 8 GB of 40 GB free on izzy-msi-ms7d31');
	});

	it('uses generic VM/node wording (never macOS/Mac) for libvirt slot, RAM, and offline errors', () => {
		const capped = node({
			id: 'kvm-2',
			name: 'izzy-msi-ms7d31',
			provider: 'libvirt',
			arch: 'x86_64',
			max_vms: 2,
			capacity: nodeCapacity({
				memory_total_mib: 64 * GIB,
				memory_available_mib: 48 * GIB,
				memory_reserved_mib: 8 * GIB,
				max_vms: 2,
				running_vms: 2
			})
		});
		const full = sizeCost(linuxMedium, {
			cap: capacity({ nodes: [capped] }),
			me: user({ role: 'admin' }),
			owned: [],
			node: capped
		});
		expect(full.fits).toBe(false);
		expect(full.problems[0]?.message).toBe(
			'izzy-msi-ms7d31 already has 2 of 2 VMs running. Stop one first.'
		);

		const tight = node({
			...capped,
			max_vms: undefined,
			capacity: nodeCapacity({
				memory_total_mib: 16 * GIB,
				memory_available_mib: 12 * GIB,
				memory_reserved_mib: 8 * GIB,
				max_vms: 0,
				running_vms: 0
			})
		});
		const oom = sizeCost(linuxMedium, {
			cap: capacity({ nodes: [tight] }),
			me: user({ role: 'admin' }),
			owned: [],
			node: tight
		});
		expect(oom.fits).toBe(false);
		expect(oom.problems[0]?.message).toBe(
			'Needs 8 GB, but only 4 GB is free on izzy-msi-ms7d31. Stop a machine to free RAM.'
		);

		const offline = sizeCost(linuxMedium, {
			cap: capacity({ nodes: [{ ...tight, status: 'offline' }] }),
			me: user({ role: 'admin' }),
			owned: [],
			node: { ...tight, status: 'offline' }
		});
		expect(offline.fits).toBe(false);
		expect(offline.problems[0]?.message).toBe(
			'izzy-msi-ms7d31 is offline. Reconnect this node or pick another node.'
		);
	});
});

describe('meterLevel', () => {
	it('is amber from 80% and red from 95%', () => {
		expect(meterLevel(79, 100)).toBe('ok');
		expect(meterLevel(80, 100)).toBe('warn');
		expect(meterLevel(95, 100)).toBe('err');
		expect(meterLevel(1, 0)).toBe('ok');
	});

	it('maps meterKind directly to Meter segment kinds', () => {
		expect(meterKind(79, 100)).toBe('used');
		expect(meterKind(80, 100)).toBe('warn');
		expect(meterKind(95, 100)).toBe('err');
		expect(meterKind(1, 0)).toBe('used');
	});
});

describe('formatRamDisplay and pendingMibForNode', () => {
	it('reconciles used + free === pool and pool + reserved === total on fractional GiB hosts', () => {
		// Reproduces 62.6 GiB host with 8 GiB reserved and ~30.25 GiB free:
		// independent rounding used to show "24 of 55 GB" + "30 GB free" (24 + 30 = 54 != 55).
		const tumbleweed = nodeRam(
			nodeCapacity({
				memory_total_mib: 64_100,
				memory_available_mib: 39_168,
				memory_reserved_mib: 8 * GIB
			})
		);
		const d = formatRamDisplay(tumbleweed);
		expect(d).toEqual({
			total: '63 GB',
			reserved: '8 GB',
			pool: '55 GB',
			used: '25 GB',
			usedShort: '25',
			free: '30 GB'
		});

		// Same host with 16 GiB reserve (~22.25 GiB free): 25 + 22 = 47, 47 + 16 = 63.
		const host16 = hostRam(
			capacity({
				memory_total_mib: 64_100,
				memory_available_mib: 39_168,
				memory_reserved_mib: 16 * GIB
			})
		);
		const d16 = formatRamDisplay(host16);
		expect(d16).toEqual({
			total: '63 GB',
			reserved: '16 GB',
			pool: '47 GB',
			used: '25 GB',
			usedShort: '25',
			free: '22 GB'
		});
	});

	it('preserves MB precision when under 1 GB is free on a large host', () => {
		const tight = hostRam(
			capacity({
				memory_total_mib: 64 * GIB,
				memory_available_mib: 16 * GIB + 512,
				memory_reserved_mib: 16 * GIB
			})
		);
		const d = formatRamDisplay(tight);
		expect(d.pool).toBe('48 GB');
		expect(d.free).toBe('512 MB');
		expect(d.used).toBe('47.5 GB');
	});

	it('isolates pending RAM per node_id so sibling KVM nodes do not double-count', () => {
		const ms = [
			machine({ id: 'm1', node_id: 'kvm-a', state: 'creating' }),
			machine({
				id: 'm2',
				node_id: 'kvm-b',
				state: 'starting',
				resources: { vcpus: 2, memory_mib: 4 * GIB, disk_gib: 40 }
			}),
			machine({ id: 'm3', node_id: 'kvm-a', state: 'running' })
		];
		expect(pendingMibForNode(ms, 'kvm-a')).toBe(8 * GIB);
		expect(pendingMibForNode(ms, 'kvm-b')).toBe(4 * GIB);
		expect(pendingMibForNode(ms, 'kvm-c')).toBe(0);
	});
});
