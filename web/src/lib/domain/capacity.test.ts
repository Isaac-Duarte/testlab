import { describe, expect, it } from 'vitest';
import { capacity, GIB, machine, user } from '#lib/test-fixtures.js';
import { howManyFit, hostRam, meterLevel, pendingMib, quotaUse, sizeCost } from './capacity.js';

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
});

describe('meterLevel', () => {
	it('is amber from 80% and red from 95%', () => {
		expect(meterLevel(79, 100)).toBe('ok');
		expect(meterLevel(80, 100)).toBe('warn');
		expect(meterLevel(95, 100)).toBe('err');
		expect(meterLevel(1, 0)).toBe('ok');
	});
});
