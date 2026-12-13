// Sharing and 4-tier RBAC helpers matching labd's can_control_machine / can_manage rules.
import type { Machine } from '#lib/api/types/Machine.js';
import type { User } from '#lib/api/types/User.js';

export const SHARE_HELP_FULL = 'Anyone can open and use it.';
export const SHARE_HELP = SHARE_HELP_FULL;

type Who = Pick<User, 'id' | 'role'> & Partial<Pick<User, 'groups'>>;
type What = Pick<Machine, 'owner_id' | 'shared'> &
	Partial<Pick<Machine, 'visibility' | 'group_id' | 'shares' | 'can_control'>>;

/** Control the machine: start, stop, restart, interactive console, snapshot (labd `can_control`). */
export function canUse(me: Who, m: What): boolean {
	if (me.role === 'viewer') return false;
	if (me.role === 'admin') return true;
	if (m.owner_id === me.id) return true;
	if (typeof m.can_control === 'boolean') return m.can_control;
	if (me.role === 'operator') return true;
	const direct = m.shares?.find((s) => s.user_id === me.id);
	if (direct) return direct.access === 'control';
	if (m.visibility === 'everyone' || m.shared) return true;
	if (m.visibility === 'group' && m.group_id) {
		return (me.groups ?? []).some((g) => g.group_id === m.group_id);
	}
	return false;
}

/** Watch the console read-only (everyone who can see the machine, including Viewers & view shares). */
export function canViewConsole(me: Who, m: What): boolean {
	if (canUse(me, m)) return true;
	if (me.role === 'admin' || me.role === 'operator') return true;
	if (m.owner_id === me.id) return true;
	if (m.shares?.some((s) => s.user_id === me.id)) return true;
	if (m.visibility === 'everyone' || m.shared) return true;
	if (m.visibility === 'group' && m.group_id) {
		return (me.groups ?? []).some((g) => g.group_id === m.group_id);
	}
	return false;
}

/** Delete, revert/delete snapshots, rename, notes, visibility & sharing (owner or admin). */
export function canManage(me: Who, m: What): boolean {
	if (me.role === 'viewer') return false;
	return me.role === 'admin' || m.owner_id === me.id;
}
