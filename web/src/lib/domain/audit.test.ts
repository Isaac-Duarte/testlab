import { describe, expect, it } from 'vitest';
import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
import { describeAudit } from './audit.js';

function entry(
	action: string,
	detail: Record<string, unknown> = {},
	target_kind = 'machine',
	target_id: string | null = 'id-1234567890'
): AuditEntry {
	return {
		id: 1,
		at: '2026-01-01T00:00:00Z',
		user_id: null,
		user_login: 'alice@example.com',
		action,
		target_kind,
		target_id,
		detail
	};
}

describe('describeAudit', () => {
	it('formats machine lifecycle, snapshot, and guest actions with expected groups and tones', () => {
		expect(describeAudit(entry('machine.start', { name: 'vm-1' }))).toMatchObject({
			what: 'Started machine',
			on: 'vm-1',
			group: 'machines',
			tone: 'ok'
		});
		expect(describeAudit(entry('machine.start', { name: 'vm-1', resumed: true }))).toMatchObject({
			what: 'Resumed machine',
			tone: 'ok'
		});
		expect(describeAudit(entry('machine.stop', { name: 'vm-1', force: true }))).toMatchObject({
			what: 'Force stopped machine',
			group: 'machines'
		});
		expect(
			describeAudit(
				entry('machine.network', {
					name: 'max-normal',
					before: 'Custom (250 ms, 512 kbit/s)',
					after: 'Normal',
					condition: { mode: 'normal' }
				})
			)
		).toMatchObject({
			what: 'Changed the network',
			on: 'max-normal',
			details: 'Custom (250 ms, 512 kbit/s) to Normal',
			group: 'machines'
		});
		expect(
			describeAudit(
				entry('machine.battery_set', {
					name: 'vm-1',
					before: 'Disabled',
					after: '100% full, AC, 100% health',
					battery: { enabled: true },
					enabled: true
				})
			)
		).toMatchObject({
			what: 'Changed virtual battery',
			on: 'vm-1',
			group: 'machines'
		});
		expect(
			describeAudit(
				entry('machine.battery_set', {
					name: 'vm-1',
					before: '65% discharging, 58% health',
					after: 'Disabled',
					battery: { enabled: false },
					enabled: false
				})
			)
		).toMatchObject({
			what: 'Removed virtual battery',
			on: 'vm-1',
			group: 'machines'
		});
		expect(
			describeAudit(
				entry('machine.battery_set', {
					name: 'vm-1',
					battery: { enabled: false }
				})
			)
		).toMatchObject({
			what: 'Removed virtual battery',
			on: 'vm-1',
			group: 'machines'
		});
		expect(describeAudit(entry('machine.battery_patch', { name: 'vm-1' }))).toMatchObject({
			what: 'Updated virtual battery',
			on: 'vm-1',
			group: 'machines'
		});
		expect(describeAudit(entry('machine.wifi_attach', { name: 'vm-1' }))).toMatchObject({
			what: 'Attached USB Wi-Fi adapter',
			on: 'vm-1',
			group: 'machines'
		});
		expect(describeAudit(entry('machine.wifi_detach', { name: 'vm-1' }))).toMatchObject({
			what: 'Detached USB Wi-Fi adapter',
			on: 'vm-1',
			group: 'machines'
		});
		expect(
			describeAudit(entry('snapshot.revert', { name: 'vm-1', snapshot: 'clean' }))
		).toMatchObject({
			what: 'Went back to snapshot',
			on: 'vm-1',
			details: '“clean”'
		});
		expect(describeAudit(entry('machine.exec', { name: 'vm-1', exit_code: 1 }))).toMatchObject({
			what: 'Ran a guest command',
			tone: 'err'
		});
		expect(
			describeAudit(entry('machine.hitl.resume', { name: 'vm-1', decision: 'deny' }))
		).toMatchObject({
			what: 'Denied and resumed automation',
			tone: 'err'
		});
	});

	it('formats admin, auth, group, node, and software actions with before→after diffs and units', () => {
		const hostLine = describeAudit(
			entry('host.update', { memory_reserve_mib: { before: 2048, after: 4096 } }, 'host', null)
		);
		expect(hostLine).toMatchObject({
			what: 'Changed the RAM held back',
			on: 'The host',
			group: 'admin',
			tone: 'admin'
		});
		expect(hostLine.details).toContain('2 GB → 4 GB');

		const userLine = describeAudit(
			entry(
				'user.update',
				{
					login: 'bob@example.com',
					before: { role: 'member' },
					after: { role: 'admin' }
				},
				'user',
				'u-1'
			)
		);
		expect(userLine).toMatchObject({
			what: 'Changed role or quota',
			on: 'bob@example.com',
			group: 'admin',
			details: 'role: member → admin'
		});

		const settingLine = describeAudit(
			entry('setting.update', { key: 'team_contact', value: 'ops@example.com' }, 'setting', null)
		);
		expect(settingLine).toMatchObject({
			what: 'Changed help text',
			on: 'Team contact on Help',
			group: 'admin'
		});

		const packLine = describeAudit(
			entry('pack.install', { name: 'vm-1', pack_slug: 'endpoint-agent' })
		);
		expect(packLine).toMatchObject({
			what: 'Installed software pack',
			on: 'vm-1',
			group: 'machines',
			tone: 'ok',
			details: 'pack slug: endpoint-agent'
		});

		const nodeLine = describeAudit(
			entry('node.update.failed', { name: 'kvm-1', rolled_back: true, error: 'checksum' }, 'node')
		);
		expect(nodeLine).toMatchObject({
			what: 'Rolled back node update',
			on: 'kvm-1',
			tone: 'err',
			details: 'error: checksum'
		});
	});

	it('formats _gib as GB, _bytes via diskSize, and strips unit suffixes on nested keys', () => {
		const teamLine = describeAudit(
			entry(
				'team.settings',
				{
					default_quota: {
						after: { max_memory_mib: 32768, max_disk_gib: 400 }
					}
				},
				'team',
				null
			)
		);
		expect(teamLine.details).toBe('default quota: max memory 32 GB, max disk 400 GB');

		const resizeLine = describeAudit(
			entry('machine.resize', { name: 'vm-1', disk_gib: { before: 40, after: 80 } })
		);
		expect(resizeLine.details).toBe('disk: 40 GB → 80 GB');

		const archiveLine = describeAudit(
			entry('machine.archive', { name: 'vm-1', size_bytes: 2 * 1024 ** 3 })
		);
		expect(archiveLine.details).toBe('size: 2 GB');
	});

	it('falls back to names map or truncated target_id and humanizes unknown actions', () => {
		const names = new Map([['id-1234567890', 'cached-vm']]);
		expect(describeAudit(entry('machine.delete', {}), names).on).toBe('cached-vm');
		expect(describeAudit(entry('machine.delete', {})).on).toBe('id-12345');

		const unknown = describeAudit(entry('custom.thing_done', { foo: 'bar' }, 'user', 'u-1'));
		expect(unknown).toMatchObject({
			what: 'Custom thing done',
			group: 'admin',
			tone: 'neutral',
			details: '{"foo":"bar"}'
		});
	});
});
