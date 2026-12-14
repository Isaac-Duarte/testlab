// Shared reactive sharing/visibility state for Software Pack, Runbook, and Profile workspaces.
import type { ResourceScope } from '#lib/api/types/ResourceScope.js';
import type { ResourceVisibility } from '#lib/api/types/ResourceVisibility.js';
import type { Role } from '#lib/api/types/Role.js';

export interface ShareableResource {
	scope: ResourceScope;
	visibility: ResourceVisibility;
	allowed_roles: Role[];
	allowed_group_ids: string[];
	shared_user_ids: string[];
}

export class SharingState {
	scope = $state<ResourceScope>('user');
	visibility = $state<ResourceVisibility>('private');
	allowedRoles = $state<Role[]>([]);
	allowedGroupIds = $state<string[]>([]);
	sharedUserIds = $state<string[]>([]);
	#baseline = $state('');

	constructor(initial: ShareableResource | null | undefined, canManageInfra: boolean) {
		this.sync(initial, canManageInfra);
	}

	snapshot(): string {
		return JSON.stringify({
			scope: this.scope,
			visibility: this.visibility,
			allowedRoles: this.visibility === 'scoped' ? [...this.allowedRoles].sort() : [],
			allowedGroupIds: this.visibility === 'scoped' ? [...this.allowedGroupIds].sort() : [],
			sharedUserIds: this.visibility === 'scoped' ? [...this.sharedUserIds].sort() : []
		});
	}

	get dirty(): boolean {
		return this.snapshot() !== this.#baseline;
	}

	payload() {
		return {
			visibility: this.visibility,
			allowed_roles: this.visibility === 'scoped' ? this.allowedRoles : [],
			allowed_group_ids: this.visibility === 'scoped' ? this.allowedGroupIds : [],
			shared_user_ids: this.visibility === 'scoped' ? this.sharedUserIds : []
		};
	}

	sync(res: ShareableResource | null | undefined, canManageInfra: boolean) {
		this.scope = res?.scope ?? (canManageInfra ? 'global' : 'user');
		this.visibility = res?.visibility ?? (canManageInfra ? 'everyone' : 'private');
		this.allowedRoles = res ? [...res.allowed_roles] : [];
		this.allowedGroupIds = res ? [...res.allowed_group_ids] : [];
		this.sharedUserIds = res ? [...res.shared_user_ids] : [];
		this.#baseline = this.snapshot();
	}

	markClean() {
		this.#baseline = this.snapshot();
	}
}
