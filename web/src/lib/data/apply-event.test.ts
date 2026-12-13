import { QueryClient } from '@tanstack/query-core';
import { describe, expect, it, vi } from 'vitest';
import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
import type { JobsPage } from '#lib/api/types/JobsPage.js';
import type { Machine } from '#lib/api/types/Machine.js';
import type { NodeInfo } from '#lib/api/types/NodeInfo.js';
import type { NodeRolloutStatus } from '#lib/api/types/NodeRolloutStatus.js';
import type { NodeUpdateOverview } from '#lib/api/types/NodeUpdateOverview.js';
import { capacity, job, machine, node } from '#lib/test-fixtures.js';
import { applyEvent, isNewerJob, parseEvent, removeById, upsertById } from './apply-event.js';
import { keys } from './query.js';

function client() {
	return new QueryClient({ defaultOptions: { queries: { retry: false } } });
}

describe('list helpers', () => {
	it('upserts by id, replacing in place or appending/prepending', () => {
		const a = { id: 'a', v: 1 };
		const b = { id: 'b', v: 1 };
		expect(upsertById([a], { id: 'a', v: 2 })).toEqual([{ id: 'a', v: 2 }]);
		expect(upsertById([a], b)).toEqual([a, b]);
		expect(upsertById([a], b, true)).toEqual([b, a]);
		expect(upsertById(undefined, b)).toBeUndefined();
	});
	it('removes by id', () => {
		expect(removeById([{ id: 'a' }, { id: 'b' }], 'a')).toEqual([{ id: 'b' }]);
		expect(removeById(undefined, 'a')).toBeUndefined();
	});
	it('only takes a job update that is at least as new', () => {
		const old = job({ updated_at: '2026-12-08T10:00:01Z' });
		expect(isNewerJob(job({ updated_at: '2026-12-08T10:00:02Z' }), old)).toBe(true);
		expect(isNewerJob(job({ updated_at: '2026-12-08T10:00:00Z' }), old)).toBe(false);
		expect(isNewerJob(old, undefined)).toBe(true);
	});
});

describe('applyEvent', () => {
	it('machine: patches the list and the detail cache, and refreshes capacity when the state changes', () => {
		const qc = client();
		qc.setQueryData<Machine[]>(keys.machines, [machine({ state: 'stopped' })]);
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, { type: 'machine', data: machine({ state: 'running' }) });
		expect(qc.getQueryData<Machine[]>(keys.machines)?.[0]?.state).toBe('running');
		expect(qc.getQueryData<Machine>(keys.machine('m1'))?.state).toBe('running');
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.capacity });
	});

	it('machine: a same-state update does not refresh capacity', () => {
		const qc = client();
		qc.setQueryData<Machine[]>(keys.machines, [machine()]);
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, { type: 'machine', data: machine({ notes: 'hi' }) });
		expect(qc.getQueryData<Machine[]>(keys.machines)?.[0]?.notes).toBe('hi');
		expect(inv).not.toHaveBeenCalled();
	});

	it('machine_deleted: removes it, drops its cached sub-queries, tells the sink', () => {
		const qc = client();
		qc.setQueryData<Machine[]>(keys.machines, [machine(), machine({ id: 'm2', name: 'other' })]);
		qc.setQueryData(keys.snapshots('m1'), []);
		qc.setQueryData(keys.machinePacks('m1'), []);
		qc.setQueryData(keys.machineHitl('m1'), { status: 'idle' });
		const machineDeleted = vi.fn();
		applyEvent(qc, { type: 'machine_deleted', data: { id: 'm1' } }, { machineDeleted });
		expect(qc.getQueryData<Machine[]>(keys.machines)?.map((m) => m.id)).toEqual(['m2']);
		expect(qc.getQueryData(keys.snapshots('m1'))).toBeUndefined();
		expect(qc.getQueryData(keys.machinePacks('m1'))).toBeUndefined();
		expect(qc.getQueryData(keys.machineHitl('m1'))).toBeUndefined();
		expect(machineDeleted).toHaveBeenCalledWith('m1');
	});

	it('job: feeds the sink and patches paginated machine activity, newest first, ignoring stale updates', () => {
		const qc = client();
		const first = job({ id: 'j1', created_at: '2026-12-08T09:00:00Z' });
		const page1Key = keys.machineJobsPage('m1', 2, 0);
		const page2Key = keys.machineJobsPage('m1', 2, 2);
		qc.setQueryData<JobsPage>(page1Key, {
			items: [first],
			total: 1,
			limit: 2,
			offset: 0,
			has_more: false
		});
		qc.setQueryData<JobsPage>(page2Key, {
			items: [],
			total: 1,
			limit: 2,
			offset: 2,
			has_more: false
		});
		const inv = vi.spyOn(qc, 'invalidateQueries');
		const sink = vi.fn();
		const fresh = job({ id: 'j2', created_at: '2026-12-08T10:00:00Z' });
		applyEvent(qc, { type: 'job', data: fresh }, { job: sink });
		expect(sink).toHaveBeenCalledWith(fresh);
		expect(qc.getQueryData<JobsPage>(page1Key)).toMatchObject({
			total: 2,
			has_more: false
		});
		expect(qc.getQueryData<JobsPage>(page1Key)?.items.map((j) => j.id)).toEqual(['j2', 'j1']);
		expect(inv).toHaveBeenCalledWith(expect.objectContaining({ queryKey: keys.machineJobs('m1') }));

		// A third job overflows page 1 (limit 2), setting has_more to true and clamping items.
		const third = job({ id: 'j3', created_at: '2026-12-08T11:00:00Z' });
		applyEvent(qc, { type: 'job', data: third });
		expect(qc.getQueryData<JobsPage>(page1Key)).toMatchObject({
			total: 3,
			has_more: true
		});
		expect(qc.getQueryData<JobsPage>(page1Key)?.items.map((j) => j.id)).toEqual(['j3', 'j2']);

		// Updating an existing job replaces in place without incrementing total or invalidating.
		inv.mockClear();
		const updated = job({
			id: 'j2',
			message: 'halfway',
			updated_at: '2026-12-08T10:05:00Z'
		});
		applyEvent(qc, { type: 'job', data: updated });
		expect(qc.getQueryData<JobsPage>(page1Key)?.total).toBe(3);
		expect(qc.getQueryData<JobsPage>(page1Key)?.items[1]?.message).toBe('halfway');
		expect(inv).not.toHaveBeenCalled();

		// Stale update is ignored.
		const stale = job({ id: 'j2', message: 'old', updated_at: '2026-12-08T09:59:59Z' });
		applyEvent(qc, { type: 'job', data: stale });
		expect(qc.getQueryData<JobsPage>(page1Key)?.items[1]?.message).toBe('halfway');
	});

	it('job: when only a later page is cached, refreshes on queued/terminal jobs but not running ticks', () => {
		const qc = client();
		qc.setQueryData<JobsPage>(keys.machineJobsPage('m1', 25, 25), {
			items: [job({ id: 'j-old' })],
			total: 30,
			limit: 25,
			offset: 25,
			has_more: false
		});
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, { type: 'job', data: job({ id: 'j-live', state: 'running', progress: 0.4 }) });
		expect(inv).not.toHaveBeenCalled();

		applyEvent(qc, { type: 'job', data: job({ id: 'j-live', state: 'queued' }) });
		expect(inv).toHaveBeenCalledWith(expect.objectContaining({ queryKey: keys.machineJobs('m1') }));
	});

	it('job: a finished snapshot job refreshes the snapshots and the audit log', () => {
		const qc = client();
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, { type: 'job', data: job({ kind: 'snapshot', state: 'succeeded' }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.snapshots('m1') });
		expect(inv).toHaveBeenCalledWith({ queryKey: ['audit'] });
	});

	it('resize job: when it finishes, refreshes machine and capacity queries, not while it runs', () => {
		const qc = client();
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, { type: 'job', data: job({ kind: 'resize_machine', state: 'running' }) });
		expect(inv).not.toHaveBeenCalledWith({ queryKey: keys.capacity });
		expect(inv).not.toHaveBeenCalledWith({ queryKey: keys.machine('m1') });
		applyEvent(qc, { type: 'job', data: job({ kind: 'resize_machine', state: 'succeeded' }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.capacity });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.machine('m1') });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.machines });
		expect(inv).toHaveBeenCalledWith({ queryKey: ['audit'] });
	});

	it('machine: a same-state resource resize refreshes capacity', () => {
		const qc = client();
		qc.setQueryData<Machine[]>(keys.machines, [machine({ state: 'stopped' })]);
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, {
			type: 'machine',
			data: machine({
				state: 'stopped',
				resources: { vcpus: 8, memory_mib: 16384, disk_gib: 128 }
			})
		});
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.capacity });
	});

	it('archive job: when it finishes, refreshes the snapshots and the host’s storage, not while it runs', () => {
		const qc = client();
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, { type: 'job', data: job({ kind: 'archive_machine', state: 'running' }) });
		expect(inv).not.toHaveBeenCalledWith({ queryKey: keys.capacity });
		applyEvent(qc, { type: 'job', data: job({ kind: 'archive_machine', state: 'succeeded' }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.capacity });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.snapshots('m1') });
	});

	it('image job: refreshes the library and the catalog when its state changes, not on every progress tick', () => {
		const qc = client();
		const inv = vi.spyOn(qc, 'invalidateQueries');
		const base = { id: 'img-job', kind: 'download_image' as const, machine_id: null };
		applyEvent(qc, { type: 'job', data: job({ ...base, state: 'running', progress: 0.1 }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.images });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.catalog });
		inv.mockClear();
		applyEvent(qc, { type: 'job', data: job({ ...base, state: 'running', progress: 0.2 }) });
		expect(inv).not.toHaveBeenCalled();
		applyEvent(qc, { type: 'job', data: job({ ...base, state: 'succeeded', progress: 1 }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.catalog });
	});

	it('a finished create job refreshes the library’s “used by” counts', () => {
		const qc = client();
		const inv = vi.spyOn(qc, 'invalidateQueries');
		applyEvent(qc, { type: 'job', data: job({ kind: 'create_machine', state: 'running' }) });
		expect(inv).not.toHaveBeenCalledWith({ queryKey: keys.images });
		applyEvent(qc, { type: 'job', data: job({ kind: 'create_machine', state: 'succeeded' }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.images });
	});

	it('node: patches keys.nodes and HostCapacity.nodes and refreshes capacity', () => {
		const qc = client();
		const initial = node({ id: 'kvm-1', name: 'KVM-1', status: 'online' });
		qc.setQueryData<NodeInfo[]>(keys.nodes, [initial]);
		qc.setQueryData<HostCapacity>(keys.capacity, capacity({ nodes: [initial] }));
		const inv = vi.spyOn(qc, 'invalidateQueries');
		const updated = node({ id: 'kvm-1', name: 'KVM-1', draining: true });
		applyEvent(qc, { type: 'node', data: updated });
		expect(qc.getQueryData<NodeInfo[]>(keys.nodes)?.[0]?.draining).toBe(true);
		expect(qc.getQueryData<HostCapacity>(keys.capacity)?.nodes[0]?.draining).toBe(true);
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.capacity });
	});

	it('node_rollout: patches keys.nodeUpdatePolicy and invalidates on terminal state', () => {
		const qc = client();
		const baseRollout: NodeRolloutStatus = {
			id: 'r-1',
			state: 'running',
			trigger: 'manual',
			target_version: '0.4.0',
			drain_mode: 'auto',
			max_concurrent: 1,
			pause_on_failure: true,
			node_ids: ['kvm-1'],
			completed_node_ids: [],
			skipped_node_ids: [],
			created_at: '2026-12-10T10:00:00Z',
			updated_at: '2026-12-10T10:00:00Z'
		};
		qc.setQueryData<NodeUpdateOverview>(keys.nodeUpdatePolicy, {
			controller_version: '0.4.0',
			policy: {
				mode: 'manual',
				drain_mode: 'auto',
				max_concurrent: 1,
				pause_on_failure: true,
				auto_cordon: true,
				drain_timeout_secs: 900
			},
			recent_updates: [],
			hosted_releases: []
		});
		const inv = vi.spyOn(qc, 'invalidateQueries');

		applyEvent(qc, { type: 'node_rollout', data: baseRollout });
		expect(qc.getQueryData<NodeUpdateOverview>(keys.nodeUpdatePolicy)?.rollout?.state).toBe(
			'running'
		);
		expect(inv).not.toHaveBeenCalled();

		applyEvent(qc, {
			type: 'node_rollout',
			data: { ...baseRollout, state: 'completed', completed_node_ids: ['kvm-1'] }
		});
		expect(qc.getQueryData<NodeUpdateOverview>(keys.nodeUpdatePolicy)?.rollout?.state).toBe(
			'completed'
		);
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.nodeUpdatePolicy });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.nodes });
		expect(inv).toHaveBeenCalledWith({ queryKey: ['audit'] });
	});

	it('update_node job: refreshes nodes, update policy, and audit on state transitions', () => {
		const qc = client();
		const inv = vi.spyOn(qc, 'invalidateQueries');
		const base = { id: 'upd-job-1', kind: 'update_node' as const, machine_id: null };

		applyEvent(qc, { type: 'job', data: job({ ...base, state: 'running', progress: 0.2 }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.nodes });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.nodeUpdatePolicy });
		expect(inv).toHaveBeenCalledWith({ queryKey: ['audit'] });

		inv.mockClear();
		applyEvent(qc, { type: 'job', data: job({ ...base, state: 'running', progress: 0.5 }) });
		expect(inv).not.toHaveBeenCalled();

		applyEvent(qc, { type: 'job', data: job({ ...base, state: 'succeeded', progress: 1 }) });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.nodes });
		expect(inv).toHaveBeenCalledWith({ queryKey: keys.nodeUpdatePolicy });
		expect(inv).toHaveBeenCalledWith({ queryKey: ['audit'] });
	});

	it('resync: refetches everything and tells the sink', () => {
		const qc = client();
		const inv = vi.spyOn(qc, 'invalidateQueries');
		const resync = vi.fn();
		applyEvent(qc, { type: 'resync' }, { resync });
		expect(inv).toHaveBeenCalledWith();
		expect(resync).toHaveBeenCalled();
	});
});

describe('parseEvent', () => {
	it('accepts known events and rejects junk', () => {
		expect(parseEvent('{"type":"resync"}')).toEqual({ type: 'resync' });
		expect(parseEvent('{"type":"node_rollout","data":{"id":"r1"}}')).toEqual({
			type: 'node_rollout',
			data: { id: 'r1' }
		});
		expect(parseEvent('not json')).toBeNull();
		expect(parseEvent('{"type":"weird"}')).toBeNull();
	});
});
