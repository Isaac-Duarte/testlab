import { describe, expect, it } from 'vitest';
import type { Image } from '#lib/api/types/Image.js';
import { node, nodeCapabilities, nodeCapacity } from '#lib/test-fixtures.js';
import {
	buildJoinCommand,
	componentStatusLook,
	doctorStatusLook,
	drainModeLabel,
	eligibleMoveTargets,
	enabledCapabilities,
	evaluateNodesForOs,
	formatVersionChip,
	isNodeOffline,
	isNodeUpdateCancellable,
	isNodeUpdating,
	joinTokenState,
	manualUpgradeCommand,
	nodeStatusLook,
	parseNodeLabels,
	resolveCachedImageName,
	rolloutStateLook,
	updatePolicyLabel,
	updateStateLabel,
	updateStateLook,
	versionStatusLook,
	versionStatusShape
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

	it('resolves cached image SHA-256 digests against the image library with short-hash fallback', () => {
		const sha = 'a'.repeat(64);
		const unknownSha = 'b'.repeat(64);
		const img: Image = {
			id: 'img-1',
			catalog_id: 'ubuntu-24.04-server',
			kind: 'golden',
			name: 'Ubuntu Server 24.04',
			path: '/srv/images/ubuntu.qcow2',
			state: 'ready',
			size_bytes: 2_000_000_000,
			sha256: sha,
			managed: true,
			used_by: 1,
			used_by_names: ['dev-1'],
			job_id: null,
			error: null,
			created_at: '2026-12-01T00:00:00Z',
			baked_packs: [],
			required_node_labels: []
		};
		expect(resolveCachedImageName(sha, [img])).toEqual({
			raw: sha,
			label: 'Ubuntu Server 24.04',
			shortHash: 'aaaaaaaaaaaa',
			known: true
		});
		expect(resolveCachedImageName(unknownSha, [img])).toEqual({
			raw: unknownSha,
			label: 'bbbbbbbbbbbb',
			shortHash: 'bbbbbbbbbbbb',
			known: false
		});
		expect(resolveCachedImageName('ghcr.io/cirruslabs/macos-tahoe-base:latest', [img])).toEqual({
			raw: 'ghcr.io/cirruslabs/macos-tahoe-base:latest',
			label: 'ghcr.io/cirruslabs/macos-tahoe-base:latest',
			shortHash: null,
			known: false
		});
	});

	it('filters eligible move targets by provider, OS, status, draining, and schedulability', () => {
		const nodes = [
			node({ id: 'kvm-1', provider: 'libvirt', supported_os: ['linux', 'windows'] }),
			node({ id: 'kvm-2', provider: 'libvirt', supported_os: ['linux', 'windows'] }),
			node({ id: 'kvm-drain', provider: 'libvirt', supported_os: ['linux'], draining: true }),
			node({ id: 'kvm-unsched', provider: 'libvirt', supported_os: ['linux'], schedulable: false }),
			node({ id: 'kvm-off', provider: 'libvirt', supported_os: ['linux'], status: 'offline' }),
			node({ id: 'mac-1', provider: 'tart', supported_os: ['mac_os'] })
		];
		const targets = eligibleMoveTargets(nodes, {
			node_id: 'kvm-1',
			provider: 'libvirt',
			os: 'linux'
		});
		expect(targets.map((t) => t.id)).toEqual(['kvm-2']);
		expect(componentStatusLook('ok').label).toBe('Healthy');
		expect(doctorStatusLook('warn').label).toBe('Warn');
	});
});

describe('node update state, version chip, and policy helpers', () => {
	it('prioritizes active update_state in nodeStatusLook even while restarting', () => {
		expect(
			nodeStatusLook({ status: 'offline', draining: true, update_state: 'restarting' })
		).toEqual({
			tone: 'busy',
			shape: 'ring',
			label: 'Updating'
		});
		expect(nodeStatusLook({ status: 'online', draining: true, update_state: 'staging' })).toEqual({
			tone: 'busy',
			shape: 'ring',
			label: 'Updating'
		});
		expect(
			nodeStatusLook({ status: 'online', draining: false, update_state: 'succeeded' })
		).toEqual({
			tone: 'run',
			shape: 'circle',
			label: 'Online'
		});
	});

	it('classifies active vs cancellable update states', () => {
		expect(isNodeUpdating('queued')).toBe(true);
		expect(isNodeUpdating('verifying')).toBe(true);
		expect(isNodeUpdating('succeeded')).toBe(false);
		expect(isNodeUpdating('rolled_back')).toBe(false);
		expect(isNodeUpdating(undefined)).toBe(false);

		expect(isNodeUpdateCancellable('staging')).toBe(true);
		expect(isNodeUpdateCancellable('quiescing')).toBe(true);
		expect(isNodeUpdateCancellable('applying')).toBe(false);
		expect(isNodeUpdateCancellable('restarting')).toBe(false);
		expect(isNodeUpdateCancellable('verifying')).toBe(false);
	});

	it('formats version chips, shapes, labels, and manual upgrade commands', () => {
		expect(versionStatusShape('up_to_date')).toBe('circle');
		expect(versionStatusShape('update_available')).toBe('triangle');
		expect(versionStatusShape('incompatible')).toBe('square');

		expect(
			formatVersionChip({ version: '0.3.2', version_status: 'update_available' }, '0.4.0')
		).toBe('v0.3.2 → v0.4.0');
		expect(formatVersionChip({ version: '0.4.0', version_status: 'up_to_date' }, '0.4.0')).toBe(
			'v0.4.0 · Up to date'
		);

		expect(updateStateLabel('staging')).toBe('Downloading binary');
		expect(updateStateLook('rolled_back')).toMatchObject({
			tone: 'err',
			shape: 'triangle',
			label: 'Rolled back'
		});
		expect(rolloutStateLook('paused')).toMatchObject({
			tone: 'err',
			shape: 'bars',
			label: 'Paused'
		});
		expect(drainModeLabel('hibernate_vms')).toBe('Hibernate VMs');
		expect(updatePolicyLabel('pinned')).toBe('Pinned');
		expect(manualUpgradeCommand({ provider: 'libvirt' }, '0.4.0')).toBe(
			'sudo lab-node upgrade --version 0.4.0'
		);
		expect(manualUpgradeCommand({ provider: 'tart' }, '0.4.0')).toBe(
			'lab-node upgrade --version 0.4.0'
		);
	});
});
