// Team and host admin actions: update reserved host RAM and member roles/quotas,
// keeping the relevant query caches and audit log fresh.
import { api } from '#lib/api/client.js';
import type { HostCapacity } from '#lib/api/types/HostCapacity.js';
import type { UpdateUserRequest } from '#lib/api/types/UpdateUserRequest.js';
import type { User } from '#lib/api/types/User.js';
import { gb } from '#lib/domain/format.js';
import { attempt, keys, refresh } from './actions.js';
import { toasts } from './toasts.svelte.js';

/** Change how much host RAM is held back for non-VM services. */
export async function updateHostMemoryReserve(
	reserveGb: number,
	retry?: () => void
): Promise<HostCapacity | undefined> {
	const r = await attempt(
		() => api.updateHost({ memory_reserve_mib: Math.round(reserveGb * 1024) }),
		'Couldn’t change the RAM held back',
		retry
	);
	if (r) {
		toasts.success(
			`${gb(r.memory_reserved_mib)} of RAM is now held back`,
			'Running machines aren’t affected.'
		);
		void refresh(keys.capacity);
		void refresh(['audit']);
	}
	return r;
}

/** Save a person's role and quota limits. */
export async function updateTeamUser(
	user: Pick<User, 'id' | 'display_name'>,
	req: UpdateUserRequest,
	retry?: () => void
): Promise<User | undefined> {
	const r = await attempt(
		() => api.updateUser(user.id, req),
		`Couldn’t save ${user.display_name}’s role and quota`,
		retry
	);
	if (r) {
		toasts.success(`Saved ${user.display_name}’s role and quota`);
		void refresh(keys.users);
		void refresh(['audit']);
	}
	return r;
}
