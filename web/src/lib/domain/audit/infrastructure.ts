import { gb } from '../format.js';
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
			return null;
	}
}
