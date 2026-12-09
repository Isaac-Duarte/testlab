import { describe, expect, it } from 'vitest';
import { machine, user } from '#lib/test-fixtures.js';
import { canManage, canUse } from './sharing.js';

describe('sharing rules (match labd can_use / can_manage)', () => {
	const people = {
		owner: user({ id: 'u1' }),
		member: user({ id: 'u2' }),
		admin: user({ id: 'u3', role: 'admin' })
	};
	const cases = [
		{ who: 'owner', shared: false, use: true, manage: true },
		{ who: 'owner', shared: true, use: true, manage: true },
		{ who: 'member', shared: false, use: false, manage: false },
		{ who: 'member', shared: true, use: true, manage: false },
		{ who: 'admin', shared: false, use: true, manage: true },
		{ who: 'admin', shared: true, use: true, manage: true }
	] as const;
	it.each(cases)('$who, shared=$shared', ({ who, shared, use, manage }) => {
		const m = machine({ owner_id: 'u1', shared });
		expect(canUse(people[who], m)).toBe(use);
		expect(canManage(people[who], m)).toBe(manage);
	});
});
