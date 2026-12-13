import { describe, expect, it } from 'vitest';
import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
import { describeAudit } from './audit.js';

const entry = (
	action: string,
	detail: Record<string, unknown>,
	target_id: string | null = 'm-1234567890'
): AuditEntry => ({
	id: 1,
	at: '2026-12-08T10:00:00Z',
	user_id: 'u1',
	user_login: 'dana@example.com',
	action,
	target_kind: 'machine',
	target_id,
	detail
});

describe('describeAudit', () => {
	it('names the machine of snapshot entries from their detail, no lookup needed', () => {
		const l = describeAudit(entry('snapshot.revert', { name: 'win11-dana', snapshot: 'clean' }));
		expect(l).toMatchObject({ what: 'Went back to snapshot', on: 'win11-dana', details: 'clean' });
		// Older entries without a name still fall back to the lookup, then the id.
		expect(
			describeAudit(
				entry('snapshot.delete', { snapshot: 'x' }),
				new Map([['m-1234567890', 'old-box']])
			).on
		).toBe('old-box');
		expect(describeAudit(entry('snapshot.delete', { snapshot: 'x' })).on).toBe('m-123456');
	});

	it('describes login reveals and image changes', () => {
		expect(
			describeAudit(entry('machine.login.reveal', { name: 'ubu', username: 'testlab' }))
		).toMatchObject({ what: 'Showed the sign-in details', on: 'ubu', details: 'User testlab' });
		expect(
			describeAudit(entry('image.register', { path: '/srv/iso/w.iso' }, 'win11-24h2'))
		).toMatchObject({ on: 'win11-24h2', details: '/srv/iso/w.iso', group: 'admin' });
		expect(
			describeAudit(entry('image.delete', { name: 'Windows 11 base image', path: '/x' }, 'id'))
		).toMatchObject({ what: 'Deleted an image', on: 'Windows 11 base image' });
		expect(
			describeAudit(
				entry(
					'image.build.console.open',
					{ vm_name: 'tl-golden-win11-a1b2', protocol: 'vnc', read_only: true, joined: true },
					'job-1'
				)
			)
		).toMatchObject({
			what: 'Watched a base image build',
			on: 'tl-golden-win11-a1b2',
			details: 'VNC, read-only (joined)',
			group: 'admin'
		});
		expect(
			describeAudit(
				entry(
					'image.build.console.close',
					{ vm_name: 'tl-golden-win11-a1b2', duration_secs: 185, reason: 'client_closed' },
					'job-1'
				)
			)
		).toMatchObject({
			what: 'Closed a base image build screen',
			on: 'tl-golden-win11-a1b2',
			details: 'After 3 min, client_closed',
			group: 'admin'
		});
	});

	it('marks the automatic clean snapshot', () => {
		expect(
			describeAudit(entry('snapshot.create', { name: 'w', snapshot: 'clean', automatic: true }))
				.details
		).toContain('(automatic, at creation)');
	});

	it('describes machine renames and ignores null notes/shared on machine.update', () => {
		expect(
			describeAudit(
				entry('machine.update', {
					name: 'win11-renamed',
					previous_name: 'win11-old'
				})
			)
		).toMatchObject({
			what: 'Changed machine details',
			on: 'win11-renamed',
			details: 'renamed from win11-old to win11-renamed',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.update', {
					name: 'win11-renamed',
					previous_name: 'win11-old',
					notes: null,
					shared: null
				})
			).details
		).toBe('renamed from win11-old to win11-renamed');
		expect(
			describeAudit(
				entry('machine.update', {
					name: 'win11-box',
					notes: 'Updated notes',
					shared: true
				})
			).details
		).toBe('notes changed, shared');
		expect(
			describeAudit(
				entry('machine.update', {
					name: 'win11-box',
					shared: false
				})
			).details
		).toBe('no longer shared');
	});

	it('describes machine cloning and snapshot forking', () => {
		expect(
			describeAudit(
				entry('machine.clone', {
					name: 'win11-fork',
					source_machine_name: 'win11-base',
					snapshot: 'clean',
					start: true
				})
			)
		).toMatchObject({
			what: 'Forked machine from snapshot',
			on: 'win11-fork',
			details: 'from win11-base (@ clean), started',
			group: 'machines',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry('machine.clone', {
					name: 'win11-copy',
					source_machine_name: 'win11-base',
					snapshot: null,
					start: false
				})
			)
		).toMatchObject({
			what: 'Cloned machine',
			on: 'win11-copy',
			details: 'from win11-base',
			group: 'machines',
			tone: 'ok'
		});
	});

	it('describes host and setting changes as admin entries', () => {
		const h = describeAudit(
			entry('host.update', { memory_reserve_mib: { before: 16384, after: 8192 } }, null)
		);
		expect(h).toMatchObject({
			what: 'Changed the RAM held back',
			group: 'admin',
			details: '16 GB to 8 GB'
		});
		const s = describeAudit(
			entry('setting.update', { key: 'team_contact', before: '', after: 'x' }, 'team_contact')
		);
		expect(s).toMatchObject({
			what: 'Changed help text',
			on: 'Team contact on Help',
			group: 'admin'
		});
	});

	it('describes archiving, restoring and image backups', () => {
		expect(
			describeAudit(entry('machine.archive', { name: 'w10', path: '/mnt/a/machines/w10' }))
		).toMatchObject({
			what: 'Archived machine',
			on: 'w10',
			details: 'To /mnt/a/machines/w10',
			group: 'machines'
		});
		expect(describeAudit(entry('machine.restore', { name: 'w10', start: true }))).toMatchObject({
			what: 'Restored machine from the archive',
			details: 'And started it'
		});
		expect(describeAudit(entry('machine.restore', { name: 'w10', start: false })).details).toBe('');
		expect(
			describeAudit(entry('image.backup', { name: 'Win 11 base', path: '/a/images/x' }, 'img'))
		).toMatchObject({ what: 'Backed up a base image', on: 'Win 11 base', group: 'admin' });
	});

	it('describes agent profile changes in words, never as raw JSON', () => {
		const created = describeAudit(
			entry(
				'agent_profile.create',
				{
					name: 'Lab tenant',
					group: null,
					proxy: null,
					windows: null,
					linux: { method: 'guided', steps: 2 },
					mac_os: null
				},
				'p-1'
			)
		);
		expect(created).toMatchObject({
			what: 'Created agent profile',
			on: 'Lab tenant',
			details: 'Linux guided steps',
			group: 'admin'
		});
		const updated = describeAudit(
			entry(
				'agent_profile.update',
				{
					name: 'Lab',
					renamed: false,
					tenant_changed: true,
					code_changed: true,
					group: null,
					proxy: 'p:1',
					windows: { method: 'automatic' }
				},
				'p-1'
			)
		);
		expect(updated.details).toBe(
			'tenant changed, registration code changed, proxy changed, Windows automatic'
		);
		expect(describeAudit(entry('agent_profile.reveal_code', { name: 'Lab' }, 'p-1'))).toMatchObject(
			{ what: 'Showed a registration code', on: 'Lab' }
		);
		expect(
			describeAudit(
				entry(
					'agent_profile.upload_installer',
					{ name: 'Lab', os: 'windows', file_name: 'agent.msi' },
					'p-1'
				)
			).details
		).toBe('agent.msi for Windows');
		expect(describeAudit(entry('agent_profile.delete', { name: 'Lab' }, 'p-1')).what).toBe(
			'Deleted agent profile'
		);
		for (const a of [
			'agent_profile.create',
			'agent_profile.update',
			'agent_profile.delete',
			'agent.install',
			'agent.check'
		]) {
			const l = describeAudit(entry(a, { name: 'x' }, 'p-1'));
			expect(l.what).not.toBe(a);
			expect(l.details).not.toContain('{');
		}
	});

	it('describes team defaults, console sessions and reconciler entries in words', () => {
		const q = { max_vcpus: 8, max_memory_mib: 16384, max_disk_gib: 200, max_running: 2 };
		const t = describeAudit(
			entry(
				'team.settings',
				{
					default_quota: { before: q, after: q },
					audit_retention_days: { before: 365, after: 180 }
				},
				null
			)
		);
		expect(t).toMatchObject({ what: 'Changed team defaults', on: 'The team', group: 'admin' });
		expect(t.details).toBe(
			'new members get 8 vCPU, 16 GB RAM, 200 GB disk, 2 running; audit log kept 180 days'
		);
		expect(describeAudit(entry('console.open', { name: 'w', protocol: 'rdp' }))).toMatchObject({
			what: 'Opened the console',
			details: 'RDP'
		});
		expect(describeAudit(entry('console.close', { name: 'w', duration_secs: 312.4 })).details).toBe(
			'After 5 min'
		);
		expect(
			describeAudit(entry('machine.forget', { name: 'w', owner: 'olga@example.com' })).details
		).toBe('Was olga@example.com’s');
	});

	it('describes machine resizes in words', () => {
		const r = describeAudit(
			entry('machine.resize', {
				name: 'win11-dana',
				from: { vcpus: 4, memory_mib: 8192, disk_gib: 80 },
				to: { vcpus: 8, memory_mib: 16384, disk_gib: 128 },
				restart: true
			})
		);
		expect(r).toMatchObject({
			what: 'Resized machine',
			on: 'win11-dana',
			details: '8 vCPU, 16 GB RAM, 128 GB disk; restarted',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.resize', {
					name: 'win11-dana',
					from: { vcpus: 4, memory_mib: 8192, disk_gib: 80 },
					to: { vcpus: 4, memory_mib: 16384, disk_gib: 80 },
					restart: false
				})
			).details
		).toBe('4 vCPU, 16 GB RAM, 80 GB disk');
	});

	// Every action labd writes (labd's `audit_actions_all_have_words` keeps this list honest).
	const ACTIONS = [
		'machine.create',
		'machine.start',
		'machine.stop',
		'machine.hibernate',
		'machine.reboot',
		'machine.delete',
		'machine.expiry',
		'machine.expiry_warning',
		'machine.keep_running',
		'machine.network',
		'machine.update',
		'machine.resize',
		'machine.archive',
		'machine.restore',
		'machine.import',
		'machine.claim',
		'machine.forget',
		'machine.login.reveal',
		'machine.exec',
		'machine.file_push',
		'machine.file_pull',
		'machine.unlock',
		'machine.send_keys',
		'machine.mouse',
		'machine.ui_tree',
		'machine.clipboard',
		'machine.act',
		'machine.focus_window',
		'machine.release_inputs',
		'machine.wait_for',
		'machine.type_secret',
		'machine.verify_runbook',
		'machine.hitl.request',
		'machine.hitl.takeover',
		'machine.hitl.resume',
		'console.open',
		'console.close',
		'recording.delete',
		'recording.headless.start',
		'recording.headless.stop',
		'snapshot.create',
		'snapshot.revert',
		'snapshot.delete',
		'image.download',
		'image.register',
		'image.build',
		'image.build.console.open',
		'image.build.console.close',
		'image.backup',
		'image.restore',
		'image.delete',
		'host.update',
		'host.lifecycle',
		'team.settings',
		'setting.update',
		'job.cancel',
		'user.update',
		'agent_profile.create',
		'agent_profile.update',
		'agent_profile.delete',
		'agent_profile.reveal_code',
		'agent_profile.upload_installer',
		'agent_profile.download_installer',
		'agent.install',
		'agent.uninstall',
		'agent.check',
		'agent.collect_logs',
		'agent.guided_complete',
		'token.create',
		'token.revoke',
		'node.update_policy',
		'node.update.start',
		'node.update.succeeded',
		'node.update.failed',
		'node.update.cancelled',
		'node.rollout.start',
		'node.rollout.pause',
		'node.rollout.resume',
		'node.rollout.cancel',
		'node.rollout.complete',
		'node.release.upload',
		'node.release.delete',
		'machine.transfer',
		'group.create',
		'group.update',
		'group.delete',
		'group.member_add',
		'group.member_update',
		'group.member_remove'
	];
	it.each(ACTIONS)('never shows %s raw', (action) => {
		const l = describeAudit(entry(action, { name: 'x', key: 'team_contact' }));
		expect(l.what).not.toBe(action);
		expect(l.what).not.toMatch(/^[a-z_]+\.[a-z_.]+$/);
		expect(l.details).not.toContain('{');
	});

	it('describes API token creation and revocation in words', () => {
		const created = describeAudit(
			entry(
				'token.create',
				{
					name: 'claude-code',
					token_prefix: 'lab_0123abcd',
					scopes: ['lab:read', 'lab:vm'],
					machine_prefix: 'ai-',
					expires_in_days: 90
				},
				'tok-1'
			)
		);
		expect(created).toMatchObject({
			what: 'Created API token',
			on: 'claude-code',
			details: 'lab_0123abcd; lab:read, lab:vm; prefix ai-; 90 days',
			group: 'admin',
			tone: 'admin'
		});
		const revoked = describeAudit(
			entry('token.revoke', { name: 'claude-code', token_prefix: 'lab_0123abcd' }, 'tok-1')
		);
		expect(revoked).toMatchObject({
			what: 'Revoked API token',
			on: 'claude-code',
			details: 'lab_0123abcd',
			group: 'admin',
			tone: 'admin'
		});
	});

	it('describes guest unlock and console key sends in words', () => {
		expect(
			describeAudit(entry('machine.unlock', { name: 'win11', unlocked: true, method: 'tscon' }))
		).toMatchObject({
			what: 'Unlocked the desktop',
			on: 'win11',
			details: 'Reattached console session',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(entry('machine.unlock', { name: 'win11', unlocked: false, method: 'send_key' }))
		).toMatchObject({
			what: 'Tried to unlock the desktop',
			on: 'win11',
			details: 'Console sign-in; still locked',
			group: 'machines',
			tone: 'err'
		});
		expect(
			describeAudit(
				entry('machine.send_keys', { name: 'win11', key_count: 2, text_len: 5, events_sent: 7 })
			)
		).toMatchObject({
			what: 'Sent console keys',
			on: 'win11',
			details: '2 keys, 5 characters',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.mouse', { name: 'win11', action: 'double_click', x: 640, y: 360 })
			)
		).toMatchObject({
			what: 'Sent mouse input',
			on: 'win11',
			details: 'Double-click at (640, 360)',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.ui_tree', {
					name: 'win11',
					window_count: 2,
					element_count: 45,
					truncated: true
				})
			)
		).toMatchObject({
			what: 'Inspected the UI tree',
			on: 'win11',
			details: '2 windows, 45 elements, truncated',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.clipboard', { name: 'win11', action: 'set', text_len: 12, pasted: true })
			)
		).toMatchObject({
			what: 'Pasted to the guest clipboard',
			on: 'win11',
			details: '12 bytes',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.clipboard', { name: 'win11', action: 'get', text_len: 1, pasted: false })
			)
		).toMatchObject({
			what: 'Read the guest clipboard',
			on: 'win11',
			details: '1 byte',
			group: 'machines',
			tone: 'neutral'
		});
	});

	it('describes hibernation, resume, discard saved state, and idle action changes', () => {
		expect(
			describeAudit(
				entry('machine.hibernate', { name: 'win11-dana', reason: 'idle', idle_hours: 4 })
			)
		).toMatchObject({
			what: 'Hibernated machine',
			on: 'win11-dana',
			details: 'Idle for 4 h',
			group: 'machines'
		});
		expect(
			describeAudit(entry('machine.start', { name: 'win11-dana', resumed: true }))
		).toMatchObject({
			what: 'Resumed machine',
			on: 'win11-dana',
			details: 'From hibernation'
		});
		expect(
			describeAudit(
				entry('machine.stop', { name: 'win11-dana', force: true, discard_saved_state: true })
			)
		).toMatchObject({
			what: 'Discarded saved state',
			on: 'win11-dana'
		});
		expect(
			describeAudit(
				entry('machine.stop', {
					name: 'win11-dana',
					reason: 'idle',
					idle_hours: 4,
					fallback_from: 'hibernate',
					fallback_reason: 'capacity'
				})
			)
		).toMatchObject({
			what: 'Stopped machine',
			on: 'win11-dana',
			details: 'Idle for 4 h (fallback from hibernate: low save space)'
		});
		expect(
			describeAudit(
				entry('machine.stop', {
					name: 'mac-dana',
					reason: 'idle',
					idle_hours: 4,
					fallback_from: 'hibernate',
					fallback_reason: 'unsupported'
				})
			)
		).toMatchObject({
			what: 'Stopped machine',
			on: 'mac-dana',
			details: 'Idle for 4 h (fallback from hibernate: hibernate unsupported)'
		});
		expect(
			describeAudit(
				entry(
					'host.lifecycle',
					{
						expiry_enabled: { before: true, after: true },
						idle_stop_hours: { before: 4, after: 4 },
						idle_action: { before: 'stop', after: 'hibernate' }
					},
					null
				)
			)
		).toMatchObject({
			what: 'Changed expiry and idle stop',
			details: 'idle action hibernate',
			group: 'admin'
		});
	});

	it('describes software packs, profiles, and runbooks in words', () => {
		expect(
			describeAudit(entry('pack.create', { name: 'Docker', slug: 'docker' }, 'pk-1'))
		).toMatchObject({
			what: 'Created software pack',
			on: 'Docker',
			details: 'docker',
			group: 'admin',
			tone: 'admin'
		});
		expect(
			describeAudit(
				entry(
					'pack.artifact_upload',
					{ pack_slug: 'docker', file_name: 'docker.msi', os: 'windows' },
					'pk-1'
				)
			)
		).toMatchObject({
			what: 'Uploaded a pack artifact',
			on: 'docker',
			details: 'docker.msi for Windows',
			group: 'admin'
		});
		expect(
			describeAudit(entry('pack.action', { name: 'win11', pack_slug: 'docker', action: 'restart' }))
		).toMatchObject({
			what: 'Ran software pack action',
			on: 'win11',
			details: 'docker: restart',
			group: 'machines'
		});
		expect(
			describeAudit(entry('runbook.run', { name: 'win11', runbook_slug: 'collect-sysinfo' }))
		).toMatchObject({
			what: 'Ran runbook script',
			on: 'win11',
			details: 'collect-sysinfo',
			group: 'machines'
		});
	});

	it('describes auth, user management, and node operations in words', () => {
		expect(
			describeAudit(entry('auth.oidc_login', { login: 'dana@example.com', provider: 'Okta' }, 'u1'))
		).toMatchObject({
			what: 'Signed in with SSO',
			on: 'dana@example.com',
			details: 'Okta',
			group: 'admin',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry(
					'auth.invite_create',
					{ purpose: 'password_reset', email: 'dana@example.com', role: 'member' },
					'inv-1'
				)
			)
		).toMatchObject({
			what: 'Issued password reset link',
			on: 'dana@example.com',
			details: 'member',
			group: 'admin'
		});
		expect(describeAudit(entry('user.disable', { login: 'bob@example.com' }, 'u2'))).toMatchObject({
			what: 'Disabled account',
			on: 'bob@example.com',
			details: 'Revoked sessions and API tokens',
			group: 'admin',
			tone: 'err'
		});
		expect(
			describeAudit(
				entry('node.join', { name: 'kvm-01', provider: 'libvirt', arch: 'x86_64' }, 'n1')
			)
		).toMatchObject({
			what: 'Enrolled compute node',
			on: 'kvm-01',
			details: 'libvirt, x86_64',
			group: 'admin',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry('node.update', { name: 'kvm-01', draining: true, schedulable: false }, 'n1')
			)
		).toMatchObject({
			what: 'Updated compute node',
			on: 'kvm-01',
			details: 'draining, unschedulable',
			group: 'admin'
		});
		expect(
			describeAudit(
				entry(
					'node.join_token.create',
					{ suggested_name: 'mac-mini-01', token_prefix: 'labn_1234', expected_provider: 'tart' },
					'jt-1'
				)
			)
		).toMatchObject({
			what: 'Created node join token',
			on: 'mac-mini-01',
			details: 'labn_1234, tart',
			group: 'admin'
		});
	});

	it('describes all 12 node auto-update, rollout, and hosted release audit actions', () => {
		expect(
			describeAudit(
				entry(
					'node.update_policy',
					{ after: { mode: 'auto', drain_mode: 'wait_idle', max_concurrent: 2 } },
					null
				)
			)
		).toMatchObject({
			what: 'Changed node update policy',
			on: 'Fleet updates',
			details: 'mode auto, drain wait idle, max 2 concurrent',
			group: 'admin',
			tone: 'admin'
		});
		expect(
			describeAudit(
				entry(
					'node.update.start',
					{ name: 'kvm-01', from_version: '0.3.2', to_version: '0.4.0', drain_mode: 'quiesce' },
					'kvm-01'
				)
			)
		).toMatchObject({
			what: 'Started node update',
			on: 'kvm-01',
			details: 'v0.3.2 → v0.4.0, quiesce',
			group: 'admin'
		});
		expect(
			describeAudit(
				entry(
					'node.update.succeeded',
					{ name: 'kvm-01', from_version: '0.3.2', to_version: '0.4.0' },
					'kvm-01'
				)
			)
		).toMatchObject({
			what: 'Updated node binary',
			on: 'kvm-01',
			details: 'v0.3.2 → v0.4.0',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry(
					'node.update.failed',
					{ name: 'kvm-01', to_version: '0.4.0', rolled_back: true, reason: 'doctor failed' },
					'kvm-01'
				)
			)
		).toMatchObject({
			what: 'Rolled back node update',
			on: 'kvm-01',
			details: 'v0.4.0 — rolled back — doctor failed',
			tone: 'err'
		});
		expect(
			describeAudit(
				entry('node.update.cancelled', { name: 'kvm-01', to_version: '0.4.0' }, 'kvm-01')
			)
		).toMatchObject({
			what: 'Cancelled node update',
			on: 'kvm-01',
			details: 'v0.4.0'
		});
		expect(
			describeAudit(entry('node.rollout.start', { target_version: '0.4.0', node_count: 3 }, 'r-1'))
		).toMatchObject({
			what: 'Started fleet update rollout',
			on: 'Fleet updates',
			details: 'v0.4.0, 3 nodes'
		});
		expect(
			describeAudit(entry('node.rollout.pause', { reason: 'kvm-01 rolled back' }, 'r-1'))
		).toMatchObject({
			what: 'Paused fleet update rollout',
			details: 'kvm-01 rolled back'
		});
		expect(
			describeAudit(entry('node.rollout.resume', { target_version: '0.4.0' }, 'r-1'))
		).toMatchObject({
			what: 'Resumed fleet update rollout',
			details: 'v0.4.0'
		});
		expect(
			describeAudit(entry('node.rollout.cancel', { target_version: '0.4.0' }, 'r-1'))
		).toMatchObject({
			what: 'Cancelled fleet update rollout',
			details: 'v0.4.0'
		});
		expect(
			describeAudit(
				entry('node.rollout.complete', { target_version: '0.4.0', completed: 3 }, 'r-1')
			)
		).toMatchObject({
			what: 'Completed fleet update rollout',
			details: 'v0.4.0, 3 nodes updated',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry(
					'node.release.upload',
					{
						filename: 'lab-node-v0.4.0-x86_64-unknown-linux-gnu',
						version: '0.4.0',
						target_triple: 'x86_64-unknown-linux-gnu',
						size_bytes: 12 * 1024 * 1024
					},
					'0.4.0/x86_64-unknown-linux-gnu'
				)
			)
		).toMatchObject({
			what: 'Uploaded node release binary',
			on: 'lab-node-v0.4.0-x86_64-unknown-linux-gnu',
			details: 'v0.4.0, x86_64-unknown-linux-gnu, 12 MB',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry(
					'node.release.delete',
					{
						filename: 'lab-node-v0.4.0-x86_64-unknown-linux-gnu',
						version: '0.4.0',
						target_triple: 'x86_64-unknown-linux-gnu'
					},
					'0.4.0/x86_64-unknown-linux-gnu'
				)
			)
		).toMatchObject({
			what: 'Deleted node release binary',
			on: 'lab-node-v0.4.0-x86_64-unknown-linux-gnu',
			details: 'v0.4.0, x86_64-unknown-linux-gnu',
			tone: 'admin'
		});
	});

	it('marks non-zero guest exec exit codes as err and formats hour durations', () => {
		expect(
			describeAudit(entry('machine.exec', { name: 'win11', command: 'whoami', exit_code: 1 }))
		).toMatchObject({
			what: 'Ran a guest command',
			on: 'win11',
			details: 'whoami — exit 1',
			tone: 'err'
		});
		expect(describeAudit(entry('console.close', { name: 'w', duration_secs: 3900 })).details).toBe(
			'After 1 h 5 min'
		);
	});

	it('humanises an action it doesn’t know instead of showing it raw', () => {
		expect(describeAudit(entry('settings.update', {})).what).toBe('Settings update');
	});

	it('describes all 11 CUA, HITL, verifier, and headless recording actions in words', () => {
		expect(
			describeAudit(
				entry('machine.act', {
					name: 'win11-cua',
					step_count: 3,
					steps_executed: 3,
					settled: true
				})
			)
		).toMatchObject({
			what: 'Ran a guest action batch',
			on: 'win11-cua',
			details: '3 of 3 steps, settled',
			group: 'machines',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.act', {
					name: 'win11-cua',
					step_count: 3,
					steps_executed: 1,
					failed_step: 2
				})
			)
		).toMatchObject({
			what: 'Ran a guest action batch',
			details: '1 of 3 steps, failed at step 2',
			tone: 'err'
		});
		expect(
			describeAudit(
				entry('machine.focus_window', {
					name: 'win11-cua',
					focused: true,
					has_title_filter: true,
					has_process_filter: false
				})
			)
		).toMatchObject({
			what: 'Focused a guest window',
			on: 'win11-cua',
			details: 'title filter',
			tone: 'neutral'
		});
		expect(
			describeAudit(entry('machine.focus_window', { name: 'win11-cua', focused: false }))
		).toMatchObject({
			what: 'Couldn’t focus a guest window',
			tone: 'err'
		});
		expect(describeAudit(entry('machine.release_inputs', { name: 'win11-cua' }))).toMatchObject({
			what: 'Released stuck guest inputs',
			on: 'win11-cua',
			details: '',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.wait_for', {
					name: 'win11-cua',
					kind: 'screen_settle',
					matched: true,
					elapsed_ms: 420
				})
			)
		).toMatchObject({
			what: 'Waited for guest state',
			details: 'screen settle, 420 ms',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('machine.wait_for', {
					name: 'win11-cua',
					kind: 'window',
					matched: false,
					elapsed_ms: 5000
				})
			)
		).toMatchObject({
			what: 'Timed out waiting on guest',
			details: 'window, 5000 ms',
			tone: 'err'
		});
		expect(
			describeAudit(
				entry('machine.type_secret', {
					name: 'win11-cua',
					secret_ref: 'pack:erp/admin_password',
					submit_enter: true
				})
			)
		).toMatchObject({
			what: 'Typed a managed secret',
			details: 'pack:erp/admin_password, submitted with Enter',
			tone: 'admin'
		});
		expect(
			describeAudit(
				entry('machine.verify_runbook', {
					name: 'win11-cua',
					runbook_slug: 'check-order-saved',
					passed: true,
					exit_code: 0
				})
			)
		).toMatchObject({
			what: 'Verified machine with runbook',
			details: 'check-order-saved — exit 0',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry('machine.verify_runbook', {
					name: 'win11-cua',
					runbook_slug: 'check-order-saved',
					passed: false,
					exit_code: 2
				})
			)
		).toMatchObject({
			what: 'Verifier runbook failed',
			details: 'check-order-saved — exit 2',
			tone: 'err'
		});
		expect(
			describeAudit(
				entry('machine.hitl.request', {
					name: 'win11-cua',
					approval_id: 'ap-12345678',
					reason: 'Confirm payment dialog'
				})
			)
		).toMatchObject({
			what: 'Requested human takeover',
			details: 'Confirm payment dialog',
			tone: 'admin'
		});
		expect(
			describeAudit(
				entry('machine.hitl.takeover', {
					name: 'win11-cua',
					approval_id: 'ap-12345678',
					operator: 'dana@example.com'
				})
			)
		).toMatchObject({
			what: 'Took over the console',
			details: 'By dana@example.com',
			tone: 'admin'
		});
		expect(
			describeAudit(
				entry('machine.hitl.resume', {
					name: 'win11-cua',
					status: 'approved',
					resolved_by: 'dana@example.com',
					has_note: true
				})
			)
		).toMatchObject({
			what: 'Approved and resumed automation',
			details: 'By dana@example.com, with note',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry('machine.hitl.resume', {
					name: 'win11-cua',
					status: 'denied',
					resolved_by: 'dana@example.com',
					has_note: false
				})
			)
		).toMatchObject({
			what: 'Denied and resumed automation',
			details: 'By dana@example.com',
			tone: 'err'
		});
		expect(
			describeAudit(
				entry('recording.headless.start', {
					name: 'win11-cua',
					protocol: 'vnc',
					recording_id: 'rec-abcdef1234'
				})
			)
		).toMatchObject({
			what: 'Started a background recording',
			details: 'VNC, rec-abcd',
			tone: 'neutral'
		});
		expect(
			describeAudit(
				entry('recording.headless.stop', {
					name: 'win11-cua',
					reason: 'stopped',
					capped: true,
					recording_id: 'rec-abcdef1234'
				})
			)
		).toMatchObject({
			what: 'Stopped a background recording',
			details: 'stopped, size limit reached, rec-abcd',
			tone: 'neutral'
		});
	});

	it('describes retention, remote node ops, VM moves, and webhooks in words', () => {
		expect(
			describeAudit(
				entry(
					'host.retention',
					{
						after: {
							job_retention_days: 60,
							recording_retention_days: 14,
							trajectory_retention_days: 14,
							hitl_retention_days: 90,
							orphan_gc_enabled: true
						}
					},
					null
				)
			)
		).toMatchObject({
			what: 'Changed data retention',
			on: 'The host',
			details: 'jobs 60 d, recordings 14 d, trajectories 14 d, approvals 90 d, orphan GC on',
			group: 'admin'
		});
		expect(
			describeAudit(entry('host.retention.run', { jobs_pruned: 3, orphan_blobs_pruned: 2 }, null))
		).toMatchObject({
			what: 'Ran retention cleanup',
			details: 'Pruned 5 expired items',
			group: 'admin'
		});
		expect(
			describeAudit(
				entry('machine.move', {
					name: 'win11-qa',
					from_node_name: 'KVM Rack A',
					to_node_name: 'KVM Rack B',
					keep_running: true
				})
			)
		).toMatchObject({
			what: 'Moved machine to another node',
			on: 'win11-qa',
			details: 'KVM Rack A to KVM Rack B, kept running',
			group: 'machines'
		});
		expect(
			describeAudit(
				entry('node.doctor', { name: 'KVM Rack A', exit_code: 0, summary: '5 passed' }, 'kvm-main')
			)
		).toMatchObject({
			what: 'Ran remote node diagnostics',
			on: 'KVM Rack A',
			details: '5 passed',
			tone: 'ok'
		});
		expect(
			describeAudit(
				entry(
					'node.cache_evict',
					{ name: 'KVM Rack A', evicted_count: 2, freed_bytes: 4 * 1024 ** 3 },
					'kvm-main'
				)
			)
		).toMatchObject({
			what: 'Evicted cached artifacts on node',
			on: 'KVM Rack A',
			details: '2 items evicted, freed 4 GB',
			group: 'admin'
		});
		expect(
			describeAudit(
				entry('webhook.create', { name: 'Ops Slack', format: 'slack', enabled: true }, 'wh-1')
			)
		).toMatchObject({
			what: 'Created webhook',
			on: 'Ops Slack',
			details: 'slack',
			group: 'admin'
		});
		expect(
			describeAudit(
				entry('webhook.update', { name: 'Ops Slack', format: 'slack', enabled: false }, 'wh-1')
			)
		).toMatchObject({
			what: 'Updated webhook',
			on: 'Ops Slack',
			details: 'slack, paused'
		});
		expect(describeAudit(entry('webhook.delete', { name: 'Ops Slack' }, 'wh-1'))).toMatchObject({
			what: 'Deleted webhook',
			on: 'Ops Slack'
		});
		expect(
			describeAudit(
				entry(
					'webhook.test',
					{ name: 'Ops Slack', ok: true, status_code: 200, duration_ms: 84 },
					'wh-1'
				)
			)
		).toMatchObject({
			what: 'Tested webhook',
			on: 'Ops Slack',
			details: 'HTTP 200, 84 ms',
			tone: 'ok'
		});
	});
});
