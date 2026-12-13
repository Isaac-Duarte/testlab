import { dateOnly } from '../format.js';
import { duration, resourcesText, str } from './formatters.js';
import type { AuditContext, AuditLine } from './types.js';

export function describeMachineAudit({
	entry: a,
	detail: d,
	name,
	snap
}: AuditContext): AuditLine | null {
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
		case 'machine.media.attach':
			return {
				what: 'Attached an ISO',
				on: name,
				details: [str(d.image_name) || str(d.image_id), str(d.target_dev)]
					.filter(Boolean)
					.join(' · '),
				group: 'machines',
				tone: 'neutral'
			};
		case 'machine.media.eject':
			return {
				what: 'Ejected an ISO',
				on: name,
				details: [str(d.image_name) || str(d.image_id), str(d.target_dev)]
					.filter(Boolean)
					.join(' · '),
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
			const prev = str(d.previous_name);
			const next = str(d.name) || name;
			if (prev && next && prev !== next) parts.push(`renamed from ${prev} to ${next}`);
			else if (d.name !== undefined && d.name !== null && str(d.name) !== name)
				parts.push(`renamed to ${str(d.name)}`);
			if (d.notes !== undefined && d.notes !== null) parts.push('notes changed');
			if (d.visibility !== undefined && d.visibility !== null)
				parts.push(`visibility ${str(d.visibility)}`);
			else if (d.shared !== undefined && d.shared !== null)
				parts.push(d.shared ? 'shared' : 'no longer shared');
			if (Array.isArray(d.tags)) parts.push('tags updated');
			if (Array.isArray(d.shares)) parts.push('direct shares updated');
			return {
				what: 'Changed machine details',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.transfer': {
			const from = str(d.from_owner_login);
			const to = str(d.to_owner_login);
			const route = from && to ? `${from} to ${to}` : to ? `to ${to}` : '';
			return {
				what: 'Transferred machine ownership',
				on: name,
				details: [route, d.override_quota ? 'quota overridden' : ''].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'admin'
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
		case 'machine.move': {
			const from = str(d.from_node_name) || str(d.from_node);
			const to = str(d.to_node_name) || str(d.to_node);
			const route = from && to ? `${from} to ${to}` : to ? `to ${to}` : '';
			return {
				what: 'Moved machine to another node',
				on: name,
				details: [route, d.keep_running ? 'kept running' : ''].filter(Boolean).join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'machine.import':
			return {
				what: 'Found an existing machine',
				on: name,
				details: 'Imported; can’t be deleted from Testlab',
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
		case 'recording.headless.start': {
			const parts = [str(d.protocol).toUpperCase(), str(d.recording_id).slice(0, 8)].filter(
				Boolean
			);
			return {
				what: 'Started a background recording',
				on: name,
				details: parts.join(', '),
				group: 'machines',
				tone: 'neutral'
			};
		}
		case 'recording.headless.stop': {
			const parts = [
				str(d.reason),
				d.capped === true ? 'size limit reached' : '',
				str(d.recording_id).slice(0, 8)
			].filter(Boolean);
			return {
				what: 'Stopped a background recording',
				on: name,
				details: parts.join(', '),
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
		case 'job.cancel':
			return {
				what: 'Cancelled a job',
				on: str(d.kind).replace(/_/g, ' '),
				details: '',
				group: 'machines',
				tone: 'neutral'
			};
		default:
			return null;
	}
}
