import { describe, expect, it } from 'vitest';
import { machine, user } from '#lib/test-fixtures.js';
import { canManage, canUse, canViewConsole } from './sharing.js';

describe('sharing rules (match labd 4-tier RBAC can_use / can_view / can_manage)', () => {
	const people = {
		owner: user({ id: 'u1', role: 'member' }),
		member: user({ id: 'u2', role: 'member' }),
		operator: user({ id: 'u4', role: 'operator' }),
		viewer: user({ id: 'u5', role: 'viewer' }),
		admin: user({ id: 'u3', role: 'admin' })
	};

	it('respects private, everyone, direct share, and 4-tier roles', () => {
		const priv = machine({
			owner_id: 'u1',
			shared: false,
			visibility: 'private',
			can_control: false
		});
		expect(canUse(people.owner, priv)).toBe(true);
		expect(canManage(people.owner, priv)).toBe(true);
		expect(canUse(people.admin, priv)).toBe(true);
		expect(canManage(people.admin, priv)).toBe(true);
		expect(canUse(people.member, priv)).toBe(false);
		expect(canViewConsole(people.member, priv)).toBe(false);
		expect(canUse(people.viewer, priv)).toBe(false);

		const pub = machine({
			owner_id: 'u1',
			shared: true,
			visibility: 'everyone',
			can_control: true
		});
		expect(canUse(people.member, pub)).toBe(true);
		expect(canManage(people.member, pub)).toBe(false);
		expect(canUse(people.viewer, pub)).toBe(false);
		expect(canViewConsole(people.viewer, pub)).toBe(true);
		expect(canManage(people.viewer, pub)).toBe(false);
		expect(canUse(people.operator, pub)).toBe(true);
		expect(canManage(people.operator, pub)).toBe(false);

		const viewShare = machine({
			owner_id: 'u1',
			shared: false,
			visibility: 'private',
			can_control: false,
			shares: [
				{
					user_id: 'u2',
					user_login: 'm@example.com',
					user_display_name: 'Member',
					access: 'view'
				}
			]
		});
		expect(canUse(people.member, viewShare)).toBe(false);
		expect(canViewConsole(people.member, viewShare)).toBe(true);
	});
});
