// Audit rows in plain words. Actions are labd's `machine.create`, `snapshot.revert`, ...
// Every action labd writes has a case here (labd's `audit_actions_all_have_words` test
// checks its source against this file), so none is shown raw.
import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
import { dateOnly, gb } from './format.js';

export type AuditGroup = 'machines' | 'admin';

export interface AuditLine {
	what: string;
	/** Machine name, snapshot, person: what it was done to. */
	on: string;
	details: string;
	group: AuditGroup;
	tone: 'ok' | 'admin' | 'err' | 'neutral';
}

const SETTING_NAMES: Record<string, string> = {
	agent_code_help: '“Where do I find the registration code?”',
	team_contact: 'Team contact on Help'
};

const OS_NAMES: Record<string, string> = { windows: 'Windows', linux: 'Linux', mac_os: 'macOS' };
const METHOD_WORDS: Record<string, string> = {
	automatic: 'automatic',
	guided: 'guided steps',
	off: 'off'
};

/** "Windows automatic, Linux guided steps" from an agent profile entry's per-OS methods. */
function methodsText(d: Record<string, unknown>): string {
	return Object.entries(OS_NAMES)
		.map(([k, label]) => {
			const m = d[k] as { method?: string } | null | undefined;
			return m?.method ? `${label} ${METHOD_WORDS[m.method] ?? m.method}` : '';
		})
		.filter(Boolean)
		.join(', ');
}

const str = (v: unknown) =>
	typeof v === 'string' ? v : typeof v === 'number' || typeof v === 'boolean' ? String(v) : '';

/** "40 s", "5 min", "1 h 5 min" from seconds. */
function duration(secs: unknown): string {
	const s = typeof secs === 'number' ? Math.round(secs) : NaN;
	if (!Number.isFinite(s)) return '';
	if (s < 60) return `${s} s`;
	const m = Math.round(s / 60);
	if (m < 60) return `${m} min`;
	return `${Math.floor(m / 60)} h${m % 60 ? ` ${m % 60} min` : ''}`;
}

/** "settings.update" → "Settings update": the last resort for an action this file doesn't know. */
function humanize(action: string): string {
	const t = action.replace(/[._]+/g, ' ').trim();
	return t.charAt(0).toUpperCase() + t.slice(1);
}

function quotaText(q: unknown): string {
	if (!q || typeof q !== 'object') return '';
	const o = q as Record<string, unknown>;
	const mem = typeof o.max_memory_mib === 'number' ? gb(o.max_memory_mib) : '?';
	return `${String(o.max_vcpus)} vCPU, ${mem} RAM, ${String(o.max_disk_gib)} GB disk, ${String(o.max_running)} running`;
}

function resourcesText(r: unknown): string {
	if (!r || typeof r !== 'object') return '';
	const o = r as Record<string, unknown>;
	const parts: string[] = [];
	if (typeof o.vcpus === 'number') parts.push(`${o.vcpus} vCPU`);
	if (typeof o.memory_mib === 'number') parts.push(`${gb(o.memory_mib)} RAM`);
	if (typeof o.disk_gib === 'number') parts.push(`${o.disk_gib} GB disk`);
	return parts.join(', ');
}

/**
 * labd puts the machine's name in every machine and snapshot entry's detail.
 * `names` (machine id → name) is only a fallback for older entries without it.
 */
export function describeAudit(a: AuditEntry, names?: ReadonlyMap<string, string>): AuditLine {
	const d = a.detail ?? {};
	const name = str(d.name) || names?.get(str(a.target_id)) || str(a.target_id).slice(0, 8);
	const snap = str(d.snapshot);
	switch (a.action) {
		case 'machine.create': {
			const b =
				d.batch && typeof d.batch === 'object' ? (d.batch as Record<string, unknown>) : null;
			const of = b ? `${str(b.index)} of ${str(b.count)} at once` : '';
			return {
				what: 'Created machine',
				on: name,
				details: [str(d.os_variant), str(d.size), of].filter(Boolean).join(', '),
				group: 'machines',
				tone: 'ok'
			};
		}
		case 'machine.clone': {
			const src = str(d.source_machine_name);
			const from = src
				? snap
					? `from ${src} (@ ${snap})`
					: `from ${src}`
				: snap
					? `@ ${snap}`
					: '';
			return {
				what: snap ? 'Forked machine from snapshot' : 'Cloned machine',
				on: name,
				details: [from, d.start ? 'started' : ''].filter(Boolean).join(', '),
				group: 'machines',
				tone: 'ok'
			};
		}
		case 'machine.network':
			return {
				what: 'Changed the network',
				on: name,
				details:
					str(d.before) && str(d.after) ? `${str(d.before)} to ${str(d.after)}` : str(d.after),
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.start':
			return {
				what: d.resumed ? 'Resumed machine' : 'Started machine',
				on: name,
				details: d.resumed ? 'From hibernation' : '',
				group: 'machines',
				tone: 'ok'
			};
		case 'machine.stop': {
			let details = '';
			if (d.reason === 'idle') {
				details = `Idle for ${str(d.idle_hours)} h`;
				if (d.fallback_from === 'hibernate') {
					const why =
						d.fallback_reason === 'capacity'
							? 'low save space'
							: d.fallback_reason === 'unsupported'
								? 'hibernate unsupported'
								: 'hibernate unavailable';
					details += ` (fallback from hibernate: ${why})`;
				}
			}
			return {
				what: d.discard_saved_state
					? 'Discarded saved state'
					: d.force
						? 'Force stopped machine'
						: 'Stopped machine',
				on: name,
				details,
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.hibernate':
			return {
				what: 'Hibernated machine',
				on: name,
				details: d.reason === 'idle' ? `Idle for ${str(d.idle_hours)} h` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.reboot':
			return {
				what: 'Restarted machine',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.delete':
			return {
				what: 'Deleted machine',
				on: name,
				details:
					d.reason === 'expired'
						? 'Its date to delete itself passed'
						: 'With its disk and snapshots',
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.expiry':
			return {
				what: d.after ? 'Set when it deletes itself' : 'Turned off deleting itself',
				on: name,
				details: d.after ? `On ${dateOnly(str(d.after))}` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.expiry_warning':
			return {
				what: 'Warned: deletes itself soon',
				on: name,
				details: d.expires_at ? `On ${dateOnly(str(d.expires_at))}` : '',
				group: 'machines',
				tone: 'admin'
			};
		case 'machine.keep_running':
			return {
				what: d.keep_running ? 'Turned on Keep running' : 'Turned off Keep running',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.update': {
			const parts: string[] = [];
			if (d.name !== undefined && d.name !== name) parts.push(`renamed to ${str(d.name)}`);
			if (d.notes !== undefined) parts.push('notes changed');
			if (d.shared !== undefined) parts.push(d.shared ? 'shared' : 'no longer shared');
			return {
				what: 'Changed machine details',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.resize': {
			const target = resourcesText(d.to && typeof d.to === 'object' ? d.to : d);
			const parts = [target, d.restart ? 'restarted' : ''].filter(Boolean);
			return {
				what: 'Resized machine',
				on: name,
				details: parts.join('; '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.archive':
			return {
				what: 'Archived machine',
				on: name,
				details: str(d.path) ? `To ${str(d.path)}` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.restore':
			return {
				what: 'Restored machine from the archive',
				on: name,
				details: d.start ? 'And started it' : '',
				group: 'machines',
				tone: 'ok'
			};
		case 'machine.import':
			return {
				what: 'Found an existing machine',
				on: name,
				details: 'Imported; Testlab won’t delete it',
				group: 'machines',
				tone: 'admin'
			};
		case 'machine.claim':
			return {
				what: 'Took over a machine from an older Testlab',
				on: name,
				details: str(d.backend_ref),
				group: 'machines',
				tone: 'admin'
			};
		case 'machine.forget':
			return {
				what: 'Removed a machine that’s gone from the host',
				on: name,
				details: str(d.owner) ? `Was ${str(d.owner)}’s` : '',
				group: 'machines',
				tone: 'admin'
			};
		case 'console.open': {
			const parts = [
				str(d.protocol).toUpperCase(),
				d.read_only ? (d.joined ? 'read-only (joined)' : 'read-only') : '',
				d.recording_id ? 'recorded' : ''
			].filter(Boolean);
			return {
				what: d.read_only ? 'Watched the console' : 'Opened the console',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'console.close': {
			const parts = [
				duration(d.duration_secs) ? `After ${duration(d.duration_secs)}` : '',
				d.recording_id ? 'recorded' : ''
			].filter(Boolean);
			return {
				what: 'Closed the console',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'recording.delete':
			return {
				what: 'Deleted a console recording',
				on: name,
				details: str(d.recording_id).slice(0, 8),
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.exec':
			return {
				what: 'Ran a guest command',
				on: name,
				details: [
					str(d.command),
					typeof d.exit_code === 'number' ? `exit ${String(d.exit_code)}` : ''
				]
					.filter(Boolean)
					.join(' — '),
				group: 'machines',
				tone: typeof d.exit_code === 'number' && d.exit_code !== 0 ? 'err' : 'neutral'
			};
		case 'machine.file_push':
			return {
				what: 'Pushed a file into the guest',
				on: name,
				details: str(d.path),
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.file_pull':
			return {
				what: 'Pulled a file from the guest',
				on: name,
				details: str(d.path),
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.unlock': {
			const methodLabels: Record<string, string> = {
				already_unlocked: 'Already unlocked',
				tscon: 'Reattached console session',
				loginctl: 'Unlocked session',
				send_key: 'Console sign-in'
			};
			const method = methodLabels[str(d.method)] ?? str(d.method);
			return {
				what: d.unlocked === false ? 'Tried to unlock the desktop' : 'Unlocked the desktop',
				on: name,
				details: [method, d.unlocked === false ? 'still locked' : ''].filter(Boolean).join('; '),
				group: 'machines',
				tone: d.unlocked === false ? 'err' : 'neutral'
			};
		}
		case 'machine.send_keys': {
			const parts: string[] = [];
			if (typeof d.key_count === 'number' && d.key_count > 0)
				parts.push(`${d.key_count} ${d.key_count === 1 ? 'key' : 'keys'}`);
			if (typeof d.text_len === 'number' && d.text_len > 0)
				parts.push(`${d.text_len} ${d.text_len === 1 ? 'character' : 'characters'}`);
			if (parts.length === 0 && typeof d.events_sent === 'number')
				parts.push(`${d.events_sent} ${d.events_sent === 1 ? 'event' : 'events'}`);
			return {
				what: 'Sent console keys',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.mouse': {
			const actionLabels: Record<string, string> = {
				click: 'Click',
				double_click: 'Double-click',
				right_click: 'Right-click',
				middle_click: 'Middle-click',
				move: 'Move',
				drag: 'Drag',
				scroll: 'Scroll'
			};
			const action = actionLabels[str(d.action)] ?? str(d.action);
			const coords = typeof d.x === 'number' && typeof d.y === 'number' ? `(${d.x}, ${d.y})` : '';
			return {
				what: 'Sent mouse input',
				on: name,
				details: [action, coords].filter(Boolean).join(' at '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.ui_tree': {
			const parts: string[] = [];
			if (typeof d.window_count === 'number')
				parts.push(`${d.window_count} ${d.window_count === 1 ? 'window' : 'windows'}`);
			if (typeof d.element_count === 'number')
				parts.push(`${d.element_count} ${d.element_count === 1 ? 'element' : 'elements'}`);
			if (d.truncated === true) parts.push('truncated');
			return {
				what: 'Inspected the UI tree',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.clipboard': {
			const what =
				d.action === 'set'
					? d.pasted
						? 'Pasted to the guest clipboard'
						: 'Wrote the guest clipboard'
					: d.action === 'get'
						? 'Read the guest clipboard'
						: 'Used the guest clipboard';
			const details =
				typeof d.text_len === 'number'
					? `${d.text_len} ${d.text_len === 1 ? 'byte' : 'bytes'}`
					: '';
			return {
				what,
				on: name,
				details,
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'snapshot.create':
			return {
				what: 'Took snapshot',
				on: name,
				details: d.automatic ? `${snap} (automatic, at creation)` : snap,
				group: 'machines',
				tone: 'ok'
			};
		case 'snapshot.revert':
			return {
				what: 'Went back to snapshot',
				on: name,
				details: snap,
				group: 'machines',
				tone: 'neutral'
			};
		case 'snapshot.delete':
			return {
				what: 'Deleted snapshot',
				on: name,
				details: snap,
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.login.reveal':
			return {
				what: 'Showed the sign-in details',
				on: name,
				details: str(d.username) ? `User ${str(d.username)}` : '',
				group: 'machines',
				tone: 'admin'
			};
		case 'image.create_from_machine':
			return {
				what: 'Started making a base image',
				on: name,
				details: str(d.image_name) ? `“${str(d.image_name)}”` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'image.create_from_machine.done':
			return {
				what: 'Made a base image',
				on: str(d.name) || str(a.target_id),
				details: str(d.machine) ? `From ${str(d.machine)}` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'image.update':
			return {
				what: 'Renamed or described a base image',
				on: str(d.name) || str(a.target_id),
				details: str(d.was) && str(d.was) !== str(d.name) ? `Was ${str(d.was)}` : '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'image.download':
			return {
				what: 'Started downloading an image',
				on: str(a.target_id),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.register':
			return {
				what: 'Added an image file from the host',
				on: str(a.target_id),
				details: str(d.path),
				group: 'admin',
				tone: 'admin'
			};
		case 'image.build':
			return {
				what: 'Started building a base image',
				on: str(a.target_id),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.backup':
			return {
				what: 'Backed up a base image',
				on: str(d.name) || str(a.target_id),
				details: str(d.path) ? `To ${str(d.path)}` : '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.restore':
			return {
				what: 'Restored a base image from a backup',
				on: str(d.name) || str(a.target_id),
				details: str(d.from) ? `From ${str(d.from)}` : '',
				group: 'admin',
				tone: 'admin'
			};
		case 'image.delete':
			return {
				what: 'Deleted an image',
				on: str(d.name) || str(a.target_id),
				details: str(d.path),
				group: 'admin',
				tone: 'admin'
			};
		case 'host.update': {
			const r = d.memory_reserve_mib as { before?: number; after?: number } | undefined;
			return {
				what: 'Changed the RAM held back',
				on: 'The host',
				details:
					typeof r?.after === 'number'
						? `${typeof r.before === 'number' ? `${gb(r.before)} to ` : ''}${gb(r.after)}`
						: '',
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'host.lifecycle': {
			const e = d.expiry_enabled as { before?: boolean; after?: boolean } | undefined;
			const h = d.idle_stop_hours as { before?: number; after?: number } | undefined;
			const a = d.idle_action as { before?: string; after?: string } | undefined;
			const parts: string[] = [];
			if (e && e.before !== e.after) parts.push(`automatic deletion ${e.after ? 'on' : 'off'}`);
			if (h && h.before !== h.after)
				parts.push(h.after ? `idle stop after ${h.after} h` : 'idle stop off');
			if (a && a.before !== a.after)
				parts.push(`idle action ${a.after === 'hibernate' ? 'hibernate' : 'stop'}`);
			return {
				what: 'Changed expiry and idle stop',
				on: 'The host',
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'team.settings': {
			const q = d.default_quota as { after?: unknown } | undefined;
			const r = d.audit_retention_days as { after?: number } | undefined;
			const parts: string[] = [];
			if (q?.after) parts.push(`new members get ${quotaText(q.after)}`);
			if (typeof r?.after === 'number') parts.push(`audit log kept ${r.after} days`);
			return {
				what: 'Changed team defaults',
				on: 'The team',
				details: parts.join('; '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'setting.update':
			return {
				what: 'Changed help text',
				on: SETTING_NAMES[str(d.key)] ?? str(d.key),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'job.cancel':
			return {
				what: 'Cancelled a job',
				on: str(d.kind).replace(/_/g, ' '),
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'user.update': {
			const before = d.before as Record<string, unknown> | undefined;
			const after = d.after as Record<string, unknown> | undefined;
			const parts: string[] = [];
			if (before?.role !== after?.role)
				parts.push(`role ${str(before?.role)} to ${str(after?.role)}`);
			if (JSON.stringify(before?.quota) !== JSON.stringify(after?.quota))
				parts.push(`quota now ${quotaText(after?.quota)}`);
			return {
				what: 'Changed role or quota',
				on: str(d.login),
				details: parts.join('; '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'agent_profile.create':
			return {
				what: 'Created agent profile',
				on: str(d.name),
				details: methodsText(d),
				group: 'admin',
				tone: 'admin'
			};
		case 'agent_profile.update': {
			const parts: string[] = [];
			if (d.renamed) parts.push('renamed');
			if (d.tenant_changed) parts.push('tenant changed');
			if (d.code_changed) parts.push('registration code changed');
			if (d.group !== null && d.group !== undefined) parts.push('device group changed');
			if (
				(d.proxy !== null && d.proxy !== undefined) ||
				(d.proxy_test_ip !== null && d.proxy_test_ip !== undefined)
			)
				parts.push('proxy changed');
			const methods = methodsText(d);
			if (methods) parts.push(methods);
			return {
				what: 'Changed agent profile',
				on: str(d.name),
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'agent_profile.delete':
			return {
				what: 'Deleted agent profile',
				on: str(d.name),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'agent_profile.reveal_code':
			return {
				what: 'Showed a registration code',
				on: str(d.name),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'agent_profile.upload_installer':
		case 'agent_profile.download_installer':
			return {
				what:
					a.action === 'agent_profile.upload_installer'
						? 'Uploaded an agent installer'
						: 'Downloaded the latest agent installer',
				on: str(d.name),
				details: [str(d.file_name), OS_NAMES[str(d.os)] ? `for ${OS_NAMES[str(d.os)]}` : '']
					.filter(Boolean)
					.join(' '),
				group: 'admin',
				tone: 'admin'
			};
		case 'agent.install':
			return {
				what: 'Started installing the agent',
				on: name,
				details: d.start_on_first_boot ? 'Starts on first boot' : '',
				group: 'machines',
				tone: 'ok'
			};
		case 'agent.uninstall':
			return {
				what: 'Removed the agent',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'agent.check':
			return {
				what: 'Checked the agent',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'agent.collect_logs':
			return {
				what: 'Collected agent logs',
				on: name,
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		case 'agent.guided_complete':
			return {
				what: 'Finished the guided agent steps',
				on: name,
				details: '',
				group: 'machines',
				tone: 'ok'
			};
		case 'pack.create':
			return {
				what: 'Created software pack',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.import':
			return {
				what: 'Imported software pack',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.update':
			return {
				what: 'Updated software pack',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.delete':
			return {
				what: 'Deleted software pack',
				on: str(d.name) || str(d.slug),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.sync':
			return {
				what: 'Synced packs from packs_dir',
				on: 'Software packs',
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.artifact_upload':
		case 'pack.artifact_download':
			return {
				what:
					a.action === 'pack.artifact_upload'
						? 'Uploaded a pack artifact'
						: 'Downloaded a pack artifact',
				on: str(d.pack_slug) || str(d.name),
				details: [str(d.file_name), OS_NAMES[str(d.os)] ? `for ${OS_NAMES[str(d.os)]}` : '']
					.filter(Boolean)
					.join(' '),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.create':
			return {
				what: 'Created pack profile',
				on: str(d.name),
				details: str(d.pack_slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.update':
			return {
				what: 'Updated pack profile',
				on: str(d.name),
				details: str(d.pack_slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.delete':
			return {
				what: 'Deleted pack profile',
				on: str(d.name),
				details: str(d.pack_slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.reveal_secret':
			return {
				what: 'Revealed a pack profile secret',
				on: str(d.name),
				details: str(d.key),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack_profile.artifact_upload':
		case 'pack_profile.artifact_download':
			return {
				what:
					a.action === 'pack_profile.artifact_upload'
						? 'Uploaded a profile artifact'
						: 'Downloaded a profile artifact',
				on: str(d.name),
				details: [str(d.file_name), OS_NAMES[str(d.os)] ? `for ${OS_NAMES[str(d.os)]}` : '']
					.filter(Boolean)
					.join(' '),
				group: 'admin',
				tone: 'admin'
			};
		case 'pack.install':
			return {
				what: 'Installed software pack',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'ok'
			};
		case 'pack.uninstall':
			return {
				what: 'Uninstalled software pack',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.check':
			return {
				what: 'Checked software pack health',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.logs':
			return {
				what: 'Collected software pack logs',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.action':
			return {
				what: 'Ran software pack action',
				on: name,
				details: [str(d.pack_slug), str(d.action)].filter(Boolean).join(': '),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.guided_step':
			return {
				what: 'Updated guided checklist step',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'pack.guided_complete':
			return {
				what: 'Completed guided software install',
				on: name,
				details: str(d.pack_slug),
				group: 'machines',
				tone: 'ok'
			};
		case 'runbook.create':
			return {
				what: 'Created runbook script',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.import':
			return {
				what: 'Imported runbook script',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.update':
			return {
				what: 'Updated runbook script',
				on: str(d.name) || str(d.slug),
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.delete':
			return {
				what: 'Deleted runbook script',
				on: str(d.name) || str(d.slug),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'runbook.run':
			return {
				what: 'Ran runbook script',
				on: name,
				details: str(d.runbook_slug) || str(d.slug),
				group: 'machines',
				tone: 'neutral'
			};
		case 'token.create': {
			const scopes = Array.isArray(d.scopes) ? d.scopes.map(str).filter(Boolean).join(', ') : '';
			const parts = [
				str(d.token_prefix),
				scopes,
				str(d.machine_prefix) ? `prefix ${str(d.machine_prefix)}` : '',
				typeof d.expires_in_days === 'number' ? `${d.expires_in_days} days` : ''
			].filter(Boolean);
			return {
				what: 'Created API token',
				on: name,
				details: parts.join('; '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'token.revoke':
			return {
				what: 'Revoked API token',
				on: name,
				details: str(d.token_prefix),
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.bootstrap':
			return {
				what: 'Completed first-boot admin setup',
				on: str(d.login),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.login':
			return {
				what: 'Signed in',
				on: str(d.login) || name,
				details: str(d.method),
				group: 'admin',
				tone: 'neutral'
			};
		case 'auth.oidc_login':
			return {
				what: 'Signed in with SSO',
				on: str(d.login) || name,
				details: str(d.provider),
				group: 'admin',
				tone: 'neutral'
			};
		case 'auth.logout':
			return {
				what: 'Signed out',
				on: str(d.login) || name,
				details: '',
				group: 'admin',
				tone: 'neutral'
			};
		case 'auth.session_revoke':
			return {
				what: 'Revoked a session',
				on: str(d.session_id).slice(0, 8) || name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.password_change':
			return {
				what: 'Changed password',
				on: str(d.login) || name,
				details: 'Revoked other sessions',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.password_reset':
			return {
				what: 'Reset password via reset link',
				on: str(d.login) || name,
				details: 'Revoked all sessions',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.totp_enable':
			return {
				what: 'Enabled 2FA authenticator',
				on: str(d.login) || name,
				details: '',
				group: 'admin',
				tone: 'ok'
			};
		case 'auth.totp_disable':
			return {
				what: 'Disabled 2FA authenticator',
				on: str(d.login) || name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.invite_create':
			return {
				what: d.purpose === 'password_reset' ? 'Issued password reset link' : 'Created user invite',
				on: str(d.email),
				details: str(d.role),
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.invite_revoke':
			return {
				what: 'Revoked unused invite',
				on: str(d.invite_id).slice(0, 8) || name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.invite_accept':
			return {
				what: 'Accepted invite',
				on: str(d.login),
				details: str(d.role),
				group: 'admin',
				tone: 'ok'
			};
		case 'user.disable':
			return {
				what: 'Disabled account',
				on: str(d.login),
				details: 'Revoked sessions and API tokens',
				group: 'admin',
				tone: 'err'
			};
		case 'user.enable':
			return {
				what: 'Re-enabled account',
				on: str(d.login),
				details: '',
				group: 'admin',
				tone: 'ok'
			};
		case 'user.reset_totp':
			return {
				what: 'Cleared 2FA authenticator',
				on: str(d.login),
				details: 'Revoked all sessions',
				group: 'admin',
				tone: 'admin'
			};
		case 'user.reset_password':
			return {
				what: 'Reset user password',
				on: str(d.login),
				details: 'Revoked all sessions',
				group: 'admin',
				tone: 'admin'
			};
		case 'node.join':
			return {
				what: 'Enrolled compute node',
				on: name,
				details: [str(d.provider), str(d.arch)].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'ok'
			};
		case 'node.update':
			return {
				what: 'Updated compute node',
				on: name,
				details: [
					typeof d.draining === 'boolean' ? (d.draining ? 'draining' : 'active') : '',
					typeof d.schedulable === 'boolean'
						? d.schedulable
							? 'schedulable'
							: 'unschedulable'
						: ''
				]
					.filter(Boolean)
					.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'node.revoke':
			return {
				what: 'Revoked compute node',
				on: name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'node.delete':
			return {
				what: 'Removed compute node',
				on: name,
				details: d.force ? 'forced' : '',
				group: 'admin',
				tone: 'admin'
			};
		case 'node.drain_vms':
			return {
				what: 'Drained VMs on compute node',
				on: name,
				details: [str(d.action), typeof d.queued === 'number' ? `${d.queued} queued` : '']
					.filter(Boolean)
					.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'node.cache_warm':
			return {
				what: 'Warmed image cache on node',
				on: name,
				details: str(d.image_name) || str(d.image_id),
				group: 'admin',
				tone: 'neutral'
			};
		case 'node.join_token.create':
			return {
				what: 'Created node join token',
				on: str(d.suggested_name) || str(d.token_prefix),
				details: [str(d.token_prefix), str(d.expected_provider)].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'node.join_token.delete':
			return {
				what: 'Revoked node join token',
				on: str(a.target_id).slice(0, 8),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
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
