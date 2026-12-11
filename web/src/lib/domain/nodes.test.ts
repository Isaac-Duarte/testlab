import { describe, expect, it } from 'vitest';
import { node, nodeCapabilities, nodeCapacity } from '#lib/test-fixtures.js';
import {
	buildJoinCommand,
	enabledCapabilities,
	evaluateNodesForOs,
	isNodeOffline,
	joinTokenState,
	nodeStatusLook,
	parseNodeLabels,
	versionStatusLook
} from './nodes.js';

describe('node status, version, and capabilities helpers', () => {
	it('maps online, draining, and offline node statuses', () => {
		expect(nodeStatusLook({ status: 'online', draining: false })).toMatchObject({
			label: 'Online',
			tone: 'run'
		});
		expect(nodeStatusLook({ status: 'online', draining: true })).toMatchObject({
			label: 'Draining',
			tone: 'busy'
		});
		expect(nodeStatusLook({ status: 'offline', draining: false })).toMatchObject({
			label: 'Offline',
			tone: 'err'
		});
	});

	it('maps version_status badges and enabled capabilities', () => {
		expect(versionStatusLook('up_to_date')).toEqual({ tone: 'ok', label: 'Up to date' });
		expect(versionStatusLook('update_available')).toEqual({
			tone: 'warn',
			label: 'Update available'
		});
		expect(versionStatusLook('incompatible')).toEqual({ tone: 'err', label: 'Incompatible' });

		const caps = enabledCapabilities(
			nodeCapabilities({ live_snapshots: true, net_slow_tc: true, domain_stats: false })
		);
		expect(caps).toEqual(['Live snapshots', 'Traffic shaping']);
	});

	it('formats lab-node join commands and classifies join token states', () => {
		expect(buildJoinCommand('https://lab.example.com/', 'labjoin_abcd_xyz')).toBe(
			'lab-node join https://lab.example.com --token labjoin_abcd_xyz'
		);
		const now = Date.parse('2026-12-10T12:00:00Z');
		const base = {
			id: 'jt-1',
			token_prefix: 'labjoin_1234',
			created_by: 'u1',
			created_at: '2026-12-10T11:00:00Z',
			expires_at: '2026-12-10T13:00:00Z',
			used_at: null
		};
		expect(joinTokenState(base, now)).toBe('active');
		expect(joinTokenState({ ...base, used_at: '2026-12-10T11:30:00Z' }, now)).toBe('used');
		expect(joinTokenState({ ...base, expires_at: '2026-12-10T11:59:00Z' }, now)).toBe('expired');
	});
});

describe('node placement compatibility & labels', () => {
	it('evaluates compatibility per OS, status, draining, version, and VM slots', () => {
		const nodes = [
			node({
				id: 'kvm-ok',
				provider: 'libvirt',
				supported_os: ['windows', 'linux'],
				capacity: nodeCapacity({ max_vms: 8, running_vms: 2 })
			}),
			node({
				id: 'kvm-drain',
				provider: 'libvirt',
				supported_os: ['windows', 'linux'],
				draining: true
			}),
			node({
				id: 'kvm-full',
				provider: 'libvirt',
				supported_os: ['windows', 'linux'],
				capacity: nodeCapacity({ max_vms: 2, running_vms: 2 })
			}),
			node({ id: 'mac-1', provider: 'tart', supported_os: ['mac_os'] })
		];

		const res = evaluateNodesForOs(nodes, 'windows');
		expect(res.map((r) => [r.node.id, r.compatible, r.reason])).toEqual([
			['kvm-ok', true, ''],
			['kvm-drain', false, 'Draining'],
			['kvm-full', false, 'All 2 VM slots used'],
			['mac-1', false, 'Doesn’t run Windows']
		]);
		expect(isNodeOffline([node({ id: 'n1', status: 'offline' })], 'n1')).toBe(true);
		expect(isNodeOffline([node({ id: 'n1', status: 'online' })], 'n1')).toBe(false);
	});

	it('deduplicates comma/space separated node labels', () => {
		expect(parseNodeLabels('gpu, rack-a  gpu, ssd')).toEqual(['gpu', 'rack-a', 'ssd']);
	});
});
