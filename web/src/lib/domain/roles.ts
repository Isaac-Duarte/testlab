// Pure helpers for 4-tier RBAC roles, visibility labels, and tag normalization.
import type { GroupRole } from '#lib/api/types/GroupRole.js';
import type { MachineVisibility } from '#lib/api/types/MachineVisibility.js';
import type { ResourceScope } from '#lib/api/types/ResourceScope.js';
import type { ResourceVisibility } from '#lib/api/types/ResourceVisibility.js';
import type { Role } from '#lib/api/types/Role.js';

export const ALL_ROLES: readonly Role[] = ['admin', 'operator', 'member', 'viewer'];

export function roleLabel(role: Role): string {
	switch (role) {
		case 'admin':
			return 'Admin';
		case 'operator':
			return 'Operator';
		case 'member':
			return 'Member';
		case 'viewer':
			return 'Viewer';
	}
}

export function roleDescription(role: Role): string {
	switch (role) {
		case 'admin':
			return 'Full access: users, roles, groups, nodes, images, system settings, and all machines.';
		case 'operator':
			return 'Infrastructure access: nodes, images, global software, alerts, and all machines.';
		case 'member':
			return 'Standard user: create and manage own machines, use shared machines, and author personal software.';
		case 'viewer':
			return 'Read-only access: view permitted machines and watch consoles without making changes.';
	}
}

export function groupRoleLabel(role: GroupRole): string {
	switch (role) {
		case 'manager':
			return 'Manager';
		case 'member':
			return 'Member';
	}
}

export function machineVisibilityLabel(v: MachineVisibility, groupName?: string | null): string {
	switch (v) {
		case 'private':
			return 'Private';
		case 'group':
			return groupName ? `Group · ${groupName}` : 'Group';
		case 'everyone':
			return 'Everyone';
	}
}

export function resourceScopeLabel(scope: ResourceScope, ownerName?: string | null): string {
	switch (scope) {
		case 'global':
			return 'Global';
		case 'user':
			return ownerName ? `Personal · ${ownerName}` : 'Personal';
	}
}

export function resourceVisibilityLabel(v: ResourceVisibility): string {
	switch (v) {
		case 'private':
			return 'Private';
		case 'scoped':
			return 'Selected';
		case 'everyone':
			return 'Everyone';
	}
}

const TAG_RE = /^[a-z0-9][a-z0-9._-]{0,31}$/;

/** Parse comma- or whitespace-separated machine tags into normalized unique lowercase tags (max 16). */
export function parseMachineTags(raw: string): string[] {
	const seen = new Set<string>();
	const out: string[] = [];
	for (const part of raw.split(/[,\s]+/)) {
		const cleaned = part.trim().toLowerCase();
		if (cleaned && TAG_RE.test(cleaned) && !seen.has(cleaned)) {
			seen.add(cleaned);
			out.push(cleaned);
			if (out.length >= 16) break;
		}
	}
	return out;
}

/** Validate a single machine tag or node label draft string; empty string = valid. */
export function validateTagList(raw: string): string {
	const parts = raw
		.split(/[,\s]+/)
		.map((p) => p.trim())
		.filter(Boolean);
	if (parts.length > 16) return 'At most 16 tags.';
	for (const p of parts) {
		const lower = p.toLowerCase();
		if (!TAG_RE.test(lower)) {
			return `“${p}” isn’t valid: use letters, numbers, dots, dashes or underscores (up to 32 chars).`;
		}
	}
	return '';
}
