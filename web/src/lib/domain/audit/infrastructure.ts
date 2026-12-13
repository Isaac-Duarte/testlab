import { diskSize, gb, plural } from '../format.js';
import { quotaText, SETTING_NAMES, str } from './formatters.js';
import type { AuditContext, AuditLine } from './types.js';

export function describeInfrastructureAudit({
	entry: a,
	detail: d,
	name
}: AuditContext): AuditLine | null {
	switch (a.action) {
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
			const idleAction = d.idle_action as { before?: string; after?: string } | undefined;
			const parts: string[] = [];
			if (e && e.before !== e.after) parts.push(`automatic deletion ${e.after ? 'on' : 'off'}`);
			if (h && h.before !== h.after)
				parts.push(h.after ? `idle stop after ${h.after} h` : 'idle stop off');
			if (idleAction && idleAction.before !== idleAction.after)
				parts.push(`idle action ${idleAction.after === 'hibernate' ? 'hibernate' : 'stop'}`);
			return {
				what: 'Changed expiry and idle stop',
				on: 'The host',
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'host.retention': {
			const after =
				d.after && typeof d.after === 'object' ? (d.after as Record<string, unknown>) : null;
			const parts: string[] = [];
			if (typeof after?.job_retention_days === 'number')
				parts.push(`jobs ${after.job_retention_days} d`);
			if (typeof after?.recording_retention_days === 'number')
				parts.push(`recordings ${after.recording_retention_days} d`);
			if (typeof after?.trajectory_retention_days === 'number')
				parts.push(`trajectories ${after.trajectory_retention_days} d`);
			if (typeof after?.hitl_retention_days === 'number')
				parts.push(`approvals ${after.hitl_retention_days} d`);
			if (typeof after?.orphan_gc_enabled === 'boolean')
				parts.push(`orphan GC ${after.orphan_gc_enabled ? 'on' : 'off'}`);
			return {
				what: 'Changed data retention',
				on: 'The host',
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'host.retention.run': {
			const total =
				(typeof d.jobs_pruned === 'number' ? d.jobs_pruned : 0) +
				(typeof d.recordings_pruned === 'number' ? d.recordings_pruned : 0) +
				(typeof d.trajectories_pruned === 'number' ? d.trajectories_pruned : 0) +
				(typeof d.hitl_pruned === 'number' ? d.hitl_pruned : 0) +
				(typeof d.webhook_deliveries_pruned === 'number' ? d.webhook_deliveries_pruned : 0) +
				(typeof d.orphan_blobs_pruned === 'number' ? d.orphan_blobs_pruned : 0);
			return {
				what: 'Ran retention cleanup',
				on: 'The host',
				details: total > 0 ? `Pruned ${plural(total, 'expired item')}` : 'Nothing expired',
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
		case 'group.create':
			return {
				what: 'Created group',
				on: str(d.name) || str(d.slug) || name,
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'group.update': {
			const after =
				d.after && typeof d.after === 'object' ? (d.after as Record<string, unknown>) : null;
			return {
				what: 'Updated group',
				on: str(after?.name) || str(after?.slug) || name,
				details: str(after?.slug),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'group.delete':
			return {
				what: 'Deleted group',
				on: str(d.name) || str(d.slug) || name,
				details: str(d.slug),
				group: 'admin',
				tone: 'admin'
			};
		case 'group.member_add':
			return {
				what: 'Added group member',
				on: str(d.group_slug) || name,
				details: [str(d.user_login), str(d.group_role)].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'group.member_update':
			return {
				what: 'Changed group member role',
				on: str(d.group_slug) || name,
				details: [
					str(d.user_login),
					str(d.before) && str(d.after) ? `${str(d.before)} to ${str(d.after)}` : str(d.after)
				]
					.filter(Boolean)
					.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'group.member_remove':
			return {
				what: 'Removed group member',
				on: str(d.group_slug) || name,
				details: str(d.user_login),
				group: 'admin',
				tone: 'admin'
			};
		case 'setting.update':
			return {
				what: 'Changed help text',
				on: SETTING_NAMES[str(d.key)] ?? str(d.key),
				details: '',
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
						: '',
					str(d.update_policy) ? `policy ${str(d.update_policy)}` : ''
				]
					.filter(Boolean)
					.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'node.update_policy': {
			const after =
				d.after && typeof d.after === 'object' ? (d.after as Record<string, unknown>) : d;
			const parts: string[] = [];
			if (str(after.mode)) parts.push(`mode ${str(after.mode)}`);
			if (str(after.drain_mode)) parts.push(`drain ${str(after.drain_mode).replace(/_/g, ' ')}`);
			if (typeof after.max_concurrent === 'number')
				parts.push(`max ${after.max_concurrent} concurrent`);
			return {
				what: 'Changed node update policy',
				on: 'Fleet updates',
				details: parts.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'node.update.start': {
			const fromVer = str(d.from_version);
			const toVer = str(d.to_version) || str(d.target_version);
			const ver = fromVer && toVer ? `v${fromVer} → v${toVer}` : toVer ? `v${toVer}` : '';
			const drain = str(d.drain_mode).replace(/_/g, ' ');
			return {
				what: 'Started node update',
				on: name,
				details: [ver, drain].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'node.update.succeeded': {
			const fromVer = str(d.from_version);
			const toVer = str(d.to_version) || str(d.target_version);
			const ver = fromVer && toVer ? `v${fromVer} → v${toVer}` : toVer ? `v${toVer}` : '';
			return {
				what: 'Updated node binary',
				on: name,
				details: ver,
				group: 'admin',
				tone: 'ok'
			};
		}
		case 'node.update.failed': {
			const toVer = str(d.to_version) || str(d.target_version);
			const errMsg =
				str(d.error) ||
				str(d.reason) ||
				(d.error && typeof d.error === 'object'
					? str((d.error as Record<string, unknown>).message)
					: '');
			const rolled = d.rolled_back === true || str(d.state) === 'rolled_back' ? 'rolled back' : '';
			return {
				what: rolled ? 'Rolled back node update' : 'Node update failed',
				on: name,
				details: [toVer ? `v${toVer}` : '', rolled, errMsg].filter(Boolean).join(' — '),
				group: 'admin',
				tone: 'err'
			};
		}
		case 'node.update.cancelled': {
			const toVer = str(d.to_version) || str(d.target_version);
			return {
				what: 'Cancelled node update',
				on: name,
				details: toVer ? `v${toVer}` : '',
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'node.rollout.start': {
			const ver = str(d.target_version);
			const count = typeof d.node_count === 'number' ? plural(d.node_count, 'node') : '';
			return {
				what: 'Started fleet update rollout',
				on: 'Fleet updates',
				details: [ver ? `v${ver}` : '', count].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'node.rollout.pause':
			return {
				what: 'Paused fleet update rollout',
				on: 'Fleet updates',
				details: str(d.reason) || str(d.pause_reason),
				group: 'admin',
				tone: 'admin'
			};
		case 'node.rollout.resume': {
			const ver = str(d.target_version);
			return {
				what: 'Resumed fleet update rollout',
				on: 'Fleet updates',
				details: ver ? `v${ver}` : '',
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'node.rollout.cancel': {
			const ver = str(d.target_version);
			return {
				what: 'Cancelled fleet update rollout',
				on: 'Fleet updates',
				details: ver ? `v${ver}` : '',
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'node.rollout.complete': {
			const ver = str(d.target_version);
			const done = typeof d.completed === 'number' ? `${plural(d.completed, 'node')} updated` : '';
			return {
				what: 'Completed fleet update rollout',
				on: 'Fleet updates',
				details: [ver ? `v${ver}` : '', done].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'ok'
			};
		}
		case 'node.release.upload': {
			const ver = str(d.version);
			const triple = str(d.target_triple);
			const size =
				typeof d.size_bytes === 'number' && d.size_bytes > 0 ? diskSize(d.size_bytes) : '';
			const label =
				str(d.filename) || [ver ? `v${ver}` : '', triple].filter(Boolean).join(' ') || name;
			return {
				what: 'Uploaded node release binary',
				on: label,
				details: [ver ? `v${ver}` : '', triple, size].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'ok'
			};
		}
		case 'node.release.delete': {
			const ver = str(d.version);
			const triple = str(d.target_triple);
			const label =
				str(d.filename) || [ver ? `v${ver}` : '', triple].filter(Boolean).join(' ') || name;
			return {
				what: 'Deleted node release binary',
				on: label,
				details: [ver ? `v${ver}` : '', triple].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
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
		case 'node.cache_evict': {
			const evicted = typeof d.evicted_count === 'number' ? d.evicted_count : 0;
			const freed =
				typeof d.freed_bytes === 'number' && d.freed_bytes > 0 ? diskSize(d.freed_bytes) : '';
			return {
				what: 'Evicted cached artifacts on node',
				on: name,
				details: [
					evicted > 0 ? `${plural(evicted, 'item')} evicted` : 'nothing evicted',
					freed ? `freed ${freed}` : ''
				]
					.filter(Boolean)
					.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'node.doctor':
			return {
				what: 'Ran remote node diagnostics',
				on: name,
				details: str(d.summary),
				group: 'admin',
				tone: d.exit_code === 0 ? 'ok' : 'admin'
			};
		case 'webhook.create':
			return {
				what: 'Created webhook',
				on: name,
				details: [str(d.format), d.enabled === false ? 'paused' : ''].filter(Boolean).join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'webhook.update':
			return {
				what: 'Updated webhook',
				on: name,
				details: [
					str(d.format),
					typeof d.enabled === 'boolean' ? (d.enabled ? 'enabled' : 'paused') : ''
				]
					.filter(Boolean)
					.join(', '),
				group: 'admin',
				tone: 'admin'
			};
		case 'webhook.delete':
			return {
				what: 'Deleted webhook',
				on: name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'webhook.test':
			return {
				what: 'Tested webhook',
				on: name,
				details: [
					typeof d.status_code === 'number' ? `HTTP ${d.status_code}` : d.ok ? 'OK' : 'failed',
					typeof d.duration_ms === 'number' ? `${d.duration_ms} ms` : ''
				]
					.filter(Boolean)
					.join(', '),
				group: 'admin',
				tone: d.ok ? 'ok' : 'err'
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
			return null;
	}
}
