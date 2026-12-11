// Pure helpers for scoped Bearer API tokens (validation, status, scope descriptions).
import type { ApiToken } from '#lib/api/types/ApiToken.js';
import type { TokenScope } from '#lib/api/types/TokenScope.js';

export const DEFAULT_EXPIRES_DAYS = 90;
export const MAX_EXPIRES_DAYS = 365;
export const MAX_TOKEN_NAME_LEN = 64;
export const MAX_MACHINE_PREFIX_LEN = 32;

const MACHINE_PREFIX_RE = /^[A-Za-z0-9._-]+$/;

export interface ScopeMeta {
	scope: TokenScope;
	label: string;
	description: string;
}

export const TOKEN_SCOPES: readonly ScopeMeta[] = [
	{
		scope: 'lab:read',
		label: 'lab:read',
		description: 'Read machines, images, snapshots, jobs, and host capacity.'
	},
	{
		scope: 'lab:vm',
		label: 'lab:vm',
		description: 'Create, start, stop, restart, resize, snapshot, and delete machines.'
	},
	{
		scope: 'lab:packs',
		label: 'lab:packs',
		description: 'Install, check, uninstall, collect logs, and run actions or runbooks on machines.'
	},
	{
		scope: 'lab:guest',
		label: 'lab:guest',
		description: 'Run guest commands and push or pull files inside running machines.'
	}
];

export type TokenStatus = 'active' | 'expired' | 'revoked';

export function tokenStatus(token: ApiToken, now = Date.now()): TokenStatus {
	if (token.revoked_at) return 'revoked';
	if (token.expires_at && Date.parse(token.expires_at) <= now) return 'expired';
	return 'active';
}

export interface TokenDraft {
	name: string;
	scopes: TokenScope[];
	machinePrefix: string;
	expiresDays: number;
}

export interface TokenDraftErrors {
	name?: string;
	scopes?: string;
	machinePrefix?: string;
	expiresDays?: string;
}

export function validateTokenDraft(draft: TokenDraft): TokenDraftErrors {
	const errors: TokenDraftErrors = {};
	const name = draft.name.trim();
	if (!name || name.length > MAX_TOKEN_NAME_LEN) {
		errors.name = `Enter a name between 1 and ${MAX_TOKEN_NAME_LEN} characters.`;
	}
	if (draft.scopes.length === 0) {
		errors.scopes = 'Select at least one scope.';
	}
	const prefix = draft.machinePrefix.trim();
	if (prefix) {
		if (prefix.length > MAX_MACHINE_PREFIX_LEN || !MACHINE_PREFIX_RE.test(prefix)) {
			errors.machinePrefix = `Use 1 to ${MAX_MACHINE_PREFIX_LEN} characters (letters, digits, '.', '_', '-').`;
		}
	}
	if (
		!Number.isInteger(draft.expiresDays) ||
		draft.expiresDays < 1 ||
		draft.expiresDays > MAX_EXPIRES_DAYS
	) {
		errors.expiresDays = `Enter a whole number from 1 to ${MAX_EXPIRES_DAYS} days.`;
	}
	return errors;
}

export function hasTokenDraftErrors(errors: TokenDraftErrors): boolean {
	return Object.values(errors).some(Boolean);
}
