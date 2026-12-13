import { describe, expect, it } from 'vitest';
import type { MachinePackSummary } from '#lib/api/types/MachinePackSummary.js';
import type { PackProfile } from '#lib/api/types/PackProfile.js';
import type { Snapshot } from '#lib/api/types/Snapshot.js';
import {
	availableNodeLabels,
	beforePackSnapshots,
	defaultProfileIdForPack,
	matchesResourceScopeFilter,
	packHealthLook,
	removedPacksOnRevert,
	summarizeMachinePacks
} from './packs.js';

function packSummary(p: Partial<MachinePackSummary> = {}): MachinePackSummary {
	return {
		pack_id: 'pk-1',
		pack_slug: 'sysmon',
		pack_name: 'Sysmon',
		state: 'installed',
		healthy: true,
		deferred_start: false,
		checked_at: '2026-12-10T10:00:00Z',
		...p
	};
}

describe('packHealthLook & progressive disclosure badges', () => {
	it('renders deferred_start as Installed · starts on next boot instead of Unhealthy', () => {
		const look = packHealthLook({ state: 'installed', healthy: false, deferred_start: true });
		expect(look.label).toBe('Installed · starts on next boot');
		expect(look.deferred).toBe(true);
		expect(look.tone).toBe('pause');

		const unhealthy = packHealthLook({ state: 'installed', healthy: false, deferred_start: false });
		expect(unhealthy.label).toBe('Unhealthy');
		expect(unhealthy.tone).toBe('err');
	});

	it('shows none for 0 packs, single badge for 1 pack, and compact aggregate pill for 2+ packs', () => {
		expect(summarizeMachinePacks([]).mode).toBe('none');
		expect(summarizeMachinePacks([packSummary({ state: 'not_installed' })]).mode).toBe('none');

		const one = summarizeMachinePacks([packSummary({ pack_name: 'Sysmon' })]);
		expect(one).toMatchObject({ mode: 'single', count: 1, label: 'Sysmon · Healthy', tone: 'run' });

		const twoHealthy = summarizeMachinePacks([
			packSummary({ pack_id: '1', pack_name: 'Sysmon' }),
			packSummary({ pack_id: '2', pack_name: 'Tailscale' })
		]);
		expect(twoHealthy).toMatchObject({
			mode: 'aggregate',
			count: 2,
			label: '2 packs · Healthy',
			tone: 'run'
		});

		const twoWithUnhealthy = summarizeMachinePacks([
			packSummary({ pack_id: '1', pack_name: 'Sysmon', healthy: true }),
			packSummary({ pack_id: '2', pack_name: 'Tailscale', healthy: false })
		]);
		expect(twoWithUnhealthy).toMatchObject({
			mode: 'aggregate',
			count: 2,
			label: '2 packs · 1 unhealthy',
			tone: 'err'
		});
	});
});

describe('before-<pack_slug> snapshots & revert reinstall diff', () => {
	const snap = (name: string, extra: Partial<Snapshot> = {}): Snapshot => ({
		name,
		description: '',
		created_at: '2026-12-10T10:00:00Z',
		is_current: false,
		created_by: null,
		size_bytes: null,
		...extra
	});

	it('identifies before-<pack_slug> snapshots and ignores system snapshots', () => {
		const res = beforePackSnapshots([
			snap('clean'),
			snap('before-reset'),
			snap('before-reset-1212-0516'),
			snap('before-base-image'),
			snap('before-run-netdiag'),
			snap('before-sysmon'),
			snap('before-endpoint-agent')
		]);
		expect(res.map((r) => r.slug)).toEqual(['sysmon', 'endpoint-agent']);
	});

	it('computes packs removed on revert using clean_packs', () => {
		const current = [
			packSummary({ pack_id: 'p-baked', pack_name: 'Baked' }),
			packSummary({ pack_id: 'p-added', pack_name: 'Added', profile_id: 'prof-1' })
		];
		const removed = removedPacksOnRevert(current, snap('clean', { clean_packs: ['p-baked'] }));
		expect(removed.map((p) => p.pack_id)).toEqual(['p-added']);
	});
});

describe('defaultProfileIdForPack', () => {
	const profile = (id: string, pack_id: string): PackProfile => ({
		id,
		pack_id,
		pack_slug: 's',
		name: id,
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
		created_at: '',
		updated_at: ''
	});

	it('auto-selects a sole profile and leaves stateless packs without a unique profile unset', () => {
		const profiles = [profile('pr-1', 'pk-1'), profile('pr-2', 'pk-2'), profile('pr-3', 'pk-2')];
		expect(defaultProfileIdForPack({ id: 'pk-1', requires_profile: false }, profiles)).toBe('pr-1');
		expect(
			defaultProfileIdForPack({ id: 'pk-2', requires_profile: false }, profiles)
		).toBeUndefined();
		expect(defaultProfileIdForPack({ id: 'pk-2', requires_profile: true }, profiles)).toBe('pr-2');
	});
});

describe('matchesResourceScopeFilter & availableNodeLabels', () => {
	it('partitions global, mine, and shared user resources cleanly', () => {
		const globalItem = { scope: 'global' as const };
		const myItem = { scope: 'user' as const, owner_id: 'u-me' };
		const sharedItem = { scope: 'user' as const, owner_id: 'u-other' };

		expect(matchesResourceScopeFilter(globalItem, 'all', 'u-me')).toBe(true);
		expect(matchesResourceScopeFilter(globalItem, 'global', 'u-me')).toBe(true);
		expect(matchesResourceScopeFilter(globalItem, 'mine', 'u-me')).toBe(false);
		expect(matchesResourceScopeFilter(globalItem, 'shared', 'u-me')).toBe(false);

		expect(matchesResourceScopeFilter(myItem, 'global', 'u-me')).toBe(false);
		expect(matchesResourceScopeFilter(myItem, 'mine', 'u-me')).toBe(true);
		expect(matchesResourceScopeFilter(myItem, 'shared', 'u-me')).toBe(false);

		expect(matchesResourceScopeFilter(sharedItem, 'global', 'u-me')).toBe(false);
		expect(matchesResourceScopeFilter(sharedItem, 'mine', 'u-me')).toBe(false);
		expect(matchesResourceScopeFilter(sharedItem, 'shared', 'u-me')).toBe(true);
	});

	it('deduplicates and sorts compute node placement labels', () => {
		expect(
			availableNodeLabels([
				{ labels: ['gpu', 'linux-fast', ''] },
				{ labels: ['arm64', 'gpu', '  dmz  '] }
			])
		).toEqual(['arm64', 'dmz', 'gpu', 'linux-fast']);
		expect(availableNodeLabels(undefined)).toEqual([]);
	});
});
