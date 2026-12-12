// Audit rows in plain words. Actions are labd's `machine.create`, `snapshot.revert`, ...
// Every action labd writes has a case in one of the domain describers below (labd's
// `audit_actions_all_have_words` test checks its source against these files), so none is shown raw.
import type { AuditEntry } from '#lib/api/types/AuditEntry.js';
import { describeAuthAudit } from './auth.js';
import { humanize, str } from './formatters.js';
import { describeGuestAudit } from './guest.js';
import { describeImageAudit } from './images.js';
import { describeInfrastructureAudit } from './infrastructure.js';
import { describeMachineAudit } from './machines.js';
import { describeSoftwareAudit } from './software.js';
import type { AuditContext, AuditDescriber, AuditLine } from './types.js';

export type { AuditGroup, AuditLine, AuditTone } from './types.js';

const DESCRIBERS: readonly AuditDescriber[] = [
	describeMachineAudit,
	describeGuestAudit,
	describeImageAudit,
	describeSoftwareAudit,
	describeAuthAudit,
	describeInfrastructureAudit
];

/**
 * labd puts the machine's name in every machine and snapshot entry's detail.
 * `names` (machine id → name) is only a fallback for older entries without it.
 */
export function describeAudit(a: AuditEntry, names?: ReadonlyMap<string, string>): AuditLine {
	const detail = a.detail ?? {};
	const name = str(detail.name) || names?.get(str(a.target_id)) || str(a.target_id).slice(0, 8);
	const snap = str(detail.snapshot);
	const ctx: AuditContext = { entry: a, detail, name, snap };

	for (const describe of DESCRIBERS) {
		const line = describe(ctx);
		if (line) return line;
	}

	return {
		what: humanize(a.action),
		on: name,
		details: Object.keys(detail).length ? JSON.stringify(detail) : '',
		group: a.target_kind === 'user' ? 'admin' : 'machines',
		tone: 'neutral'
	};
}
