// Sharing (ADR-0002 #2 and its WP-05b amendment): `shared` = shared with the whole team.
// Everyone sees every machine; sharing lets every teammate open and use it. Deleting,
// going back to a snapshot and changing sharing stay with the owner and admins.
import type { Machine } from '#lib/api/types/Machine.js';
import type { User } from '#lib/api/types/User.js';

export const SHARE_HELP_FULL = 'Teammates can open and use this machine.';
export const SHARE_HELP = SHARE_HELP_FULL;

type Who = Pick<User, 'id' | 'role'>;
type What = Pick<Machine, 'owner_id' | 'shared'>;

/** Open the console, start, stop, restart, take snapshots (labd `can_use`). */
export function canUse(me: Who, m: What): boolean {
	return me.role === 'admin' || m.owner_id === me.id || m.shared;
}

/** Delete, go back to or delete a snapshot, rename, notes, sharing (labd `can_manage`). */
export function canManage(me: Who, m: What): boolean {
	return me.role === 'admin' || m.owner_id === me.id;
}
