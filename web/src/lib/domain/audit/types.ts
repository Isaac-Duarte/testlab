import type { AuditEntry } from '#lib/api/types/AuditEntry.js';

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

/** Pre-extracted context shared across domain audit describers. */
export interface AuditContext {
	entry: AuditEntry;
	detail: Record<string, unknown>;
	name: string;
	snap: string;
}

export type AuditDescriber = (ctx: AuditContext) => AuditLine | null;
