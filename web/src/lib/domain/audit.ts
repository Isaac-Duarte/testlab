// Audit rows in plain words. Every `labd` audit action has a `case '<action>':`
// entry below (verified by `crates/labd/tests/suite/security_and_hardening.rs`).
import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
import { diskSize, gb } from './format.js';

export type AuditGroup = 'machines' | 'admin';
export type AuditTone = 'ok' | 'admin' | 'err' | 'neutral';

export interface AuditLine {
	what: string;
	/** Machine name, snapshot, person: what it was done to. */
	on: string;
	details: string;
	group: AuditGroup;
	tone: AuditTone;
}

const SETTING_NAMES: Record<string, string> = {
	agent_code_help: '“Where do I find the registration code?”',
	team_contact: 'Team contact on Help'
};

const SKIP_DETAIL_KEYS = new Set([
	'name',
	'login',
	'email',
	'vm_name',
	'resumed',
	'force',
	'discard_saved_state',
	'read_only',
	'keep_running',
	'purpose',
	'rolled_back',
	'unlocked',
	'focused',
	'matched',
	'passed',
	'decision',
	'ok',
	'delivered',
	'actor_kind'
]);

const str = (v: unknown): string => (typeof v === 'string' ? v : '');

const isRec = (v: unknown): v is Record<string, unknown> =>
	typeof v === 'object' && v !== null && !Array.isArray(v);

function humanize(action: string): string {
	const s = action.replace(/[._]/g, ' ').trim();
	return s ? s[0]!.toUpperCase() + s.slice(1) : action;
}

const cleanKey = (k: string): string =>
	k.replace(/_(mib|gib|bytes|ms|days|hours)$/, '').replace(/_/g, ' ');

function formatVal(key: string, v: unknown): string {
	if (v === null || v === undefined || v === '') return '';
	if (typeof v === 'boolean') return v ? 'on' : 'off';
	if (typeof v === 'number') {
		if (key.endsWith('_mib')) return gb(v);
		if (key.endsWith('_gib')) return `${v} GB`;
		if (key.endsWith('_bytes')) return diskSize(v);
		if (key.endsWith('_ms')) return `${v} ms`;
		if (key.endsWith('_days')) return `${v} d`;
		if (key.endsWith('_hours')) return `${v} h`;
		return String(v);
	}
	if (typeof v === 'string') return v;
	if (Array.isArray(v)) {
		return v
			.map((x) => formatVal('', x))
			.filter(Boolean)
			.join(', ');
	}
	if (isRec(v)) {
		if ('before' in v || 'after' in v) {
			const b = formatVal(key, v.before);
			const a = formatVal(key, v.after);
			if (b && a && b !== a) return `${b} → ${a}`;
			return a || b;
		}
		return Object.entries(v)
			.map(([k, val]) => {
				const fv = formatVal(k, val);
				return fv ? `${cleanKey(k)} ${fv}` : '';
			})
			.filter(Boolean)
			.join(', ');
	}
	return '';
}

function formatDetails(detail: Record<string, unknown>, extraSkip?: string): string {
	const parts: string[] = [];
	if (isRec(detail.before) && isRec(detail.after)) {
		const keys = new Set([...Object.keys(detail.before), ...Object.keys(detail.after)]);
		for (const k of keys) {
			const bv = detail.before[k];
			const av = detail.after[k];
			if (JSON.stringify(bv) === JSON.stringify(av)) continue;
			const label = cleanKey(k);
			const b = formatVal(k, bv);
			const a = formatVal(k, av);
			parts.push(b && a ? `${label}: ${b} → ${a}` : `${label}: ${a || b}`);
		}
	}
	for (const [k, v] of Object.entries(detail)) {
		if (SKIP_DETAIL_KEYS.has(k) || k === extraSkip) continue;
		if ((k === 'before' || k === 'after') && isRec(detail.before) && isRec(detail.after)) continue;
		if (k === 'after' && isRec(v)) {
			const inner = formatVal('', v);
			if (inner) parts.push(inner);
			continue;
		}
		const fv = formatVal(k, v);
		if (!fv) continue;
		const label = cleanKey(k);
		parts.push(k === 'snapshot' ? `“${fv}”` : `${label}: ${fv}`);
	}
	return parts.join('; ');
}

/**
 * labd puts the machine's name in every machine and snapshot entry's detail.
 * `names` (machine id → name) is only a fallback for older entries without it.
 */
export function describeAudit(a: AuditEntry, names?: ReadonlyMap<string, string>): AuditLine {
	const d = a.detail ?? {};
	const targetId = str(a.target_id);
	const name = str(d.name) || names?.get(targetId) || targetId.slice(0, 8);
	const after = isRec(d.after) ? d.after : null;
	const slugOrName = str(d.name) || str(d.slug) || name;
	const releaseLabel =
		[str(d.version), str(d.target)].filter(Boolean).join(' ') || targetId || name;

	const m = (
		what: string,
		tone: AuditTone = 'neutral',
		on = name,
		details?: string,
		skip?: string
	): AuditLine => ({
		what,
		on,
		details: details ?? formatDetails(d, skip),
		group: 'machines',
		tone
	});
	const adm = (
		what: string,
		tone: AuditTone = 'admin',
		on = name,
		details?: string,
		skip?: string
	): AuditLine => ({
		what,
		on,
		details: details ?? formatDetails(d, skip),
		group: 'admin',
		tone
	});

	switch (a.action) {
		// Machines & snapshots
		case 'machine.create':
			return m('Created machine', 'ok');
		case 'machine.clone':
			return m(str(d.snapshot) ? 'Forked machine from snapshot' : 'Cloned machine', 'ok');
		case 'machine.network':
			return m(
				'Changed the network',
				'neutral',
				name,
				str(d.before) && str(d.after)
					? `${str(d.before)} to ${str(d.after)}`
					: str(d.after) || undefined
			);
		case 'machine.thermal':
			return m(d.enabled === false ? 'Removed thermal sensors' : 'Changed thermal sensors');
		case 'machine.battery':
		case 'machine.battery_set': {
			const batteryDetail = isRec(d.battery) ? d.battery : null;
			const disabled = d.enabled === false || batteryDetail?.enabled === false;
			return m(disabled ? 'Removed virtual battery' : 'Changed virtual battery');
		}
		case 'machine.battery_patch':
			return m('Updated virtual battery');
		case 'machine.wifi_attach':
			return m('Attached USB Wi-Fi adapter');
		case 'machine.wifi_detach':
			return m('Detached USB Wi-Fi adapter');
		case 'machine.media.attach':
			return m('Attached an ISO');
		case 'machine.media.eject':
			return m('Ejected an ISO');
		case 'machine.start':
			return m(d.resumed ? 'Resumed machine' : 'Started machine', 'ok');
		case 'machine.stop':
			return m(
				d.discard_saved_state
					? 'Discarded saved state'
					: d.force
						? 'Force stopped machine'
						: 'Stopped machine'
			);
		case 'machine.hibernate':
			return m('Hibernated machine');
		case 'machine.reboot':
			return m('Restarted machine');
		case 'machine.delete':
			return m('Deleted machine');
		case 'machine.expiry':
			return m(d.after ? 'Set when it deletes itself' : 'Turned off deleting itself');
		case 'machine.expiry_warning':
			return m('Warned: deletes itself soon', 'admin');
		case 'machine.keep_running':
			return m(d.keep_running ? 'Turned on Keep running' : 'Turned off Keep running');
		case 'machine.update':
			return m('Changed machine details');
		case 'machine.transfer':
			return adm('Transferred machine ownership');
		case 'machine.resize':
			return m('Resized machine');
		case 'machine.archive':
			return m('Archived machine');
		case 'machine.restore':
			return m('Restored machine from the archive', 'ok');
		case 'machine.move':
			return m('Moved machine to another node');
		case 'machine.import':
			return m('Found an existing machine', 'admin');
		case 'machine.claim':
			return m('Took over a machine from an older Testlab', 'admin');
		case 'machine.forget':
			return m('Removed a machine that’s gone from the host', 'admin');
		case 'console.open':
			return m(d.read_only ? 'Watched the console' : 'Opened the console');
		case 'console.close':
			return m('Closed the console');
		case 'recording.delete':
			return m('Deleted a console recording');
		case 'recording.headless.start':
			return m('Started a background recording');
		case 'recording.headless.stop':
			return m('Stopped a background recording');
		case 'snapshot.create':
			return m('Took snapshot', 'ok');
		case 'snapshot.revert':
			return m('Went back to snapshot');
		case 'snapshot.delete':
			return m('Deleted snapshot');
		case 'machine.login.reveal':
			return m('Showed the sign-in details', 'admin');
		case 'job.cancel':
			return m('Cancelled a job', 'neutral', str(d.kind).replace(/_/g, ' ') || name);

		// Guest automation & CUA
		case 'machine.exec':
			return m('Ran a guest command', d.exit_code === 0 ? 'neutral' : 'err');
		case 'machine.file_push':
			return m('Pushed a file into the guest');
		case 'machine.file_pull':
			return m('Pulled a file from the guest');
		case 'machine.unlock':
			return m(
				d.unlocked === false ? 'Tried to unlock the desktop' : 'Unlocked the desktop',
				d.unlocked === false ? 'err' : 'ok'
			);
		case 'machine.send_keys':
			return m('Sent console keys');
		case 'machine.mouse':
			return m('Sent mouse input');
		case 'machine.ui_tree':
			return m('Inspected the UI tree');
		case 'machine.clipboard':
			return m(d.op === 'write' ? 'Wrote the guest clipboard' : 'Read the guest clipboard');
		case 'machine.act':
			return m('Ran a guest action batch', d.ok === false ? 'err' : 'neutral');
		case 'machine.focus_window':
			return m(
				d.focused === false ? 'Couldn’t focus a guest window' : 'Focused a guest window',
				d.focused === false ? 'err' : 'neutral'
			);
		case 'machine.release_inputs':
			return m('Released stuck guest inputs');
		case 'machine.wait_for':
			return m(
				d.matched === false ? 'Timed out waiting on guest' : 'Waited for guest state',
				d.matched === false ? 'err' : 'neutral'
			);
		case 'machine.type_secret':
			return m('Typed a managed secret', 'admin');
		case 'machine.verify_runbook':
			return m(
				d.passed === false ? 'Verifier runbook failed' : 'Verified machine with runbook',
				d.passed === false ? 'err' : 'ok'
			);
		case 'machine.hitl.request':
			return m('Requested human takeover', 'admin');
		case 'machine.hitl.takeover':
			return m('Took over the console', 'admin');
		case 'machine.hitl.resume':
			return m(
				d.decision === 'deny' ? 'Denied and resumed automation' : 'Approved and resumed automation',
				d.decision === 'deny' ? 'err' : 'ok'
			);

		// Images
		case 'image.create_from_machine':
			return m('Started making a base image');
		case 'image.create_from_machine.done':
			return m('Made a base image', 'neutral', str(d.name) || targetId);
		case 'image.update':
			return m('Renamed or described a base image', 'neutral', str(d.name) || targetId);
		case 'image.download':
			return adm('Started downloading an image', 'admin', targetId);
		case 'image.register':
			return adm('Added an image file from the host', 'admin', str(d.name) || targetId);
		case 'image.iso.upload':
			return adm('Uploaded an ISO image', 'admin', str(d.name) || targetId);
		case 'image.build':
			return adm('Started building a base image', 'admin', targetId);
		case 'image.build.console.open':
			return adm(
				d.read_only ? 'Watched a base image build' : 'Opened a base image build screen',
				'admin',
				str(d.vm_name) || targetId
			);
		case 'image.build.console.close':
			return adm('Closed a base image build screen', 'admin', str(d.vm_name) || targetId);
		case 'image.backup':
			return adm('Backed up a base image', 'admin', str(d.name) || targetId);
		case 'image.restore':
			return adm('Restored a base image from a backup', 'admin', str(d.name) || targetId);
		case 'image.delete':
			return adm('Deleted an image', 'admin', str(d.name) || targetId);

		// Software packs, profiles, runbooks & legacy agent profiles
		case 'agent_profile.create':
			return adm('Created agent profile', 'admin', str(d.name));
		case 'agent_profile.update':
			return adm('Changed agent profile', 'admin', str(d.name));
		case 'agent_profile.delete':
			return adm('Deleted agent profile', 'admin', str(d.name));
		case 'agent_profile.reveal_code':
			return adm('Showed a registration code', 'admin', str(d.name));
		case 'agent_profile.upload_installer':
			return adm('Uploaded an agent installer', 'admin', str(d.name));
		case 'agent_profile.download_installer':
			return adm('Downloaded an agent installer', 'admin', str(d.name));
		case 'agent.install':
			return m('Started installing the agent', 'ok');
		case 'agent.uninstall':
			return m('Removed the agent');
		case 'agent.check':
			return m('Checked the agent');
		case 'agent.collect_logs':
			return m('Collected agent logs');
		case 'agent.guided_complete':
			return m('Finished the guided agent steps', 'ok');
		case 'pack.create':
			return adm('Created software pack', 'admin', slugOrName);
		case 'pack.import':
			return adm('Imported software pack', 'admin', slugOrName);
		case 'pack.update':
			return adm('Updated software pack', 'admin', slugOrName);
		case 'pack.delete':
			return adm('Deleted software pack', 'admin', slugOrName, '');
		case 'pack.sync':
			return adm('Synced packs from packs_dir', 'admin', 'Software packs', '');
		case 'pack.artifact_upload':
			return adm('Uploaded a pack artifact', 'admin', str(d.pack_slug) || name);
		case 'pack.artifact_download':
			return adm('Downloaded a pack artifact', 'admin', str(d.pack_slug) || name);
		case 'pack_profile.create':
			return adm('Created pack profile', 'admin', str(d.name));
		case 'pack_profile.update':
			return adm('Updated pack profile', 'admin', str(d.name));
		case 'pack_profile.delete':
			return adm('Deleted pack profile', 'admin', str(d.name));
		case 'pack_profile.reveal_secret':
			return adm('Revealed a pack profile secret', 'admin', str(d.name));
		case 'pack_profile.artifact_upload':
			return adm('Uploaded a profile artifact', 'admin', str(d.name));
		case 'pack_profile.artifact_download':
			return adm('Downloaded a profile artifact', 'admin', str(d.name));
		case 'pack.install':
			return m('Installed software pack', 'ok');
		case 'pack.uninstall':
			return m('Uninstalled software pack');
		case 'pack.check':
			return m('Checked software pack health');
		case 'pack.logs':
			return m('Collected software pack logs');
		case 'pack.action':
			return m('Ran software pack action');
		case 'pack.guided_step':
			return m('Updated guided checklist step');
		case 'pack.guided_complete':
			return m('Completed guided software install', 'ok');
		case 'runbook.create':
			return adm('Created runbook script', 'admin', slugOrName);
		case 'runbook.import':
			return adm('Imported runbook script', 'admin', slugOrName);
		case 'runbook.update':
			return adm('Updated runbook script', 'admin', slugOrName);
		case 'runbook.delete':
			return adm('Deleted runbook script', 'admin', slugOrName, '');
		case 'runbook.run':
			return m('Ran runbook script');

		// Auth, tokens & users
		case 'token.create':
			return adm('Created API token');
		case 'token.revoke':
			return adm('Revoked API token');
		case 'auth.bootstrap':
			return adm('Completed first-boot admin setup', 'admin', str(d.login), '');
		case 'auth.login':
			return adm('Signed in', 'neutral', str(d.login) || name);
		case 'auth.oidc_login':
			return adm('Signed in with SSO', 'neutral', str(d.login) || name);
		case 'auth.logout':
			return adm('Signed out', 'neutral', str(d.login) || name, '');
		case 'auth.session_revoke':
			return adm('Revoked a session', 'admin', str(d.session_id).slice(0, 8) || name, '');
		case 'auth.password_change':
			return adm('Changed password', 'admin', str(d.login) || name, 'Revoked other sessions');
		case 'auth.password_reset':
			return adm(
				'Reset password via reset link',
				'admin',
				str(d.login) || name,
				'Revoked all sessions'
			);
		case 'auth.totp_enable':
			return adm('Enabled 2FA authenticator', 'ok', str(d.login) || name, '');
		case 'auth.totp_disable':
			return adm('Disabled 2FA authenticator', 'admin', str(d.login) || name, '');
		case 'auth.invite_create':
			return adm(
				d.purpose === 'password_reset' ? 'Issued password reset link' : 'Created user invite',
				'admin',
				str(d.email)
			);
		case 'auth.invite_revoke':
			return adm('Revoked unused invite', 'admin', str(d.invite_id).slice(0, 8) || name, '');
		case 'auth.invite_accept':
			return adm('Accepted invite', 'ok', str(d.login));
		case 'user.update':
			return adm('Changed role or quota', 'admin', str(d.login));
		case 'user.disable':
			return adm('Disabled account', 'err', str(d.login), 'Revoked sessions and API tokens');
		case 'user.enable':
			return adm('Re-enabled account', 'ok', str(d.login), '');
		case 'user.reset_totp':
			return adm('Cleared 2FA authenticator', 'admin', str(d.login), 'Revoked all sessions');
		case 'user.reset_password':
			return adm('Reset user password', 'admin', str(d.login), 'Revoked all sessions');

		// Infrastructure, host, groups, nodes & webhooks
		case 'host.update':
			return adm('Changed the RAM held back', 'admin', 'The host');
		case 'host.lifecycle':
			return adm('Changed expiry and idle stop', 'admin', 'The host');
		case 'host.retention':
			return adm('Changed data retention', 'admin', 'The host');
		case 'host.retention.run':
			return adm('Ran retention cleanup', 'admin', 'The host');
		case 'team.settings':
			return adm('Changed team defaults', 'admin', 'The team');
		case 'group.create':
			return adm('Created group', 'admin', slugOrName);
		case 'group.update':
			return adm('Updated group', 'admin', str(after?.name) || str(after?.slug) || name);
		case 'group.delete':
			return adm('Deleted group', 'admin', slugOrName);
		case 'group.member_add':
			return adm('Added group member', 'admin', str(d.group_slug) || name, undefined, 'group_slug');
		case 'group.member_update':
			return adm(
				'Changed group member role',
				'admin',
				str(d.group_slug) || name,
				undefined,
				'group_slug'
			);
		case 'group.member_remove':
			return adm(
				'Removed group member',
				'admin',
				str(d.group_slug) || name,
				undefined,
				'group_slug'
			);
		case 'setting.update':
			return adm(
				'Changed help text',
				'admin',
				SETTING_NAMES[str(d.key)] ?? str(d.key),
				undefined,
				'key'
			);
		case 'node.join':
			return adm('Enrolled compute node', 'ok');
		case 'node.update':
			return adm('Updated compute node');
		case 'node.update_policy':
			return adm('Changed node update policy', 'admin', 'Fleet updates');
		case 'node.update.start':
			return adm('Started node update');
		case 'node.update.succeeded':
			return adm('Updated node binary', 'ok');
		case 'node.update.failed':
			return adm(d.rolled_back ? 'Rolled back node update' : 'Node update failed', 'err');
		case 'node.update.cancelled':
			return adm('Cancelled node update');
		case 'node.rollout.start':
			return adm('Started fleet update rollout', 'admin', 'Fleet updates');
		case 'node.rollout.pause':
			return adm('Paused fleet update rollout', 'admin', 'Fleet updates');
		case 'node.rollout.resume':
			return adm('Resumed fleet update rollout', 'admin', 'Fleet updates');
		case 'node.rollout.cancel':
			return adm('Cancelled fleet update rollout', 'admin', 'Fleet updates');
		case 'node.rollout.complete':
			return adm('Completed fleet update rollout', 'ok', 'Fleet updates');
		case 'node.release.upload':
			return adm('Uploaded node release binary', 'ok', releaseLabel);
		case 'node.release.delete':
			return adm('Deleted node release binary', 'admin', releaseLabel);
		case 'node.revoke':
			return adm('Revoked compute node');
		case 'node.delete':
			return adm('Removed compute node');
		case 'node.drain_vms':
			return adm('Drained VMs on compute node');
		case 'node.cache_warm':
			return adm('Warmed image cache on node', 'neutral');
		case 'node.cache_evict':
			return adm('Evicted cached artifacts on node');
		case 'node.doctor':
			return adm('Ran remote node diagnostics', d.ok === false ? 'err' : 'ok');
		case 'webhook.create':
			return adm('Created webhook');
		case 'webhook.update':
			return adm('Updated webhook');
		case 'webhook.delete':
			return adm('Deleted webhook');
		case 'webhook.test':
			return adm('Tested webhook', d.delivered === false ? 'err' : 'ok');
		case 'node.join_token.create':
			return adm('Created node join token', 'admin', str(d.suggested_name) || str(d.token_prefix));
		case 'node.join_token.delete':
			return adm('Revoked node join token', 'admin', targetId.slice(0, 8) || name);

		default:
			return {
				what: humanize(a.action),
				on: name,
				details: Object.keys(d).length ? JSON.stringify(d) : '',
				group: a.target_kind === 'user' ? 'admin' : 'machines',
				tone: 'neutral'
			};
	}
}
