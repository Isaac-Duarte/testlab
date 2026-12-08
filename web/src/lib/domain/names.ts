// Machine and snapshot names: the same rules labd enforces (`validate_name`,
// `validate_snapshot_name`), said as a fix the user can accept.

export const MACHINE_NAME_MAX = 48;
export const SNAPSHOT_NAME_MAX = 64;

/** Lower-case, dashes for anything else, no leading/trailing dashes. */
export function slugify(s: string, max = MACHINE_NAME_MAX): string {
	return s
		.toLowerCase()
		.replace(/[^a-z0-9._-]+/g, '-')
		.replace(/-{2,}/g, '-')
		.replace(/^[-._]+|[-._]+$/g, '')
		.slice(0, max)
		.replace(/[-._]+$/g, '');
}

/** `base`, or `base-2`, `base-3`… whichever isn't taken. */
export function firstFree(base: string, taken: Iterable<string>): string {
	const set = new Set(taken);
	if (!set.has(base)) return base;
	for (let i = 2; ; i++) {
		const candidate = `${base.slice(0, MACHINE_NAME_MAX - String(i).length - 1)}-${i}`;
		if (!set.has(candidate)) return candidate;
	}
}

/** "win11-dana" for prefix "win11" and login "dana@example.com", made unique. */
export function suggestName(prefix: string, login: string, taken: Iterable<string>): string {
	const who = slugify(login.split('@')[0]).slice(0, 16) || 'me';
	return firstFree(slugify(`${prefix}-${who}`), taken);
}

export type NameCheck = { ok: true; message: string } | { ok: false; message: string; suggestion?: string };

/**
 * Check a machine name. `taken` = names of the user's own machines (labd requires a name to be
 * unique among your machines).
 */
export function checkMachineName(raw: string, taken: Iterable<string>): NameCheck {
	const name = raw.trim();
	if (!name) return { ok: false, message: 'Give the machine a name.' };
	if (name.length > MACHINE_NAME_MAX) {
		const s = slugify(name);
		return { ok: false, message: `Keep it to ${MACHINE_NAME_MAX} characters or fewer. Try “${s}”.`, suggestion: s };
	}
	if (!/^[A-Za-z0-9._-]+$/.test(name) || !/^[A-Za-z0-9]/.test(name)) {
		const s = slugify(name) || 'my-machine';
		return {
			ok: false,
			message: `Use letters, numbers, dots, dashes or underscores, starting with a letter or number. Try “${s}”.`,
			suggestion: s
		};
	}
	const set = new Set(taken);
	if (set.has(name)) {
		const s = firstFree(name, set);
		return { ok: false, message: `You already have a machine called “${name}”. Try “${s}”.`, suggestion: s };
	}
	return { ok: true, message: 'Looks good. You’ll see this name everywhere, including in ControlUp.' };
}

export function checkSnapshotName(raw: string, taken: Iterable<string> = []): NameCheck {
	const name = raw.trim();
	if (!name) return { ok: false, message: 'Give the snapshot a name, like before-update.' };
	if (name.length > SNAPSHOT_NAME_MAX || !/^[A-Za-z0-9._-]+$/.test(name)) {
		const s = slugify(name, SNAPSHOT_NAME_MAX) || 'snapshot';
		return { ok: false, message: `Use up to ${SNAPSHOT_NAME_MAX} letters, numbers, dots, dashes or underscores. Try “${s}”.`, suggestion: s };
	}
	const set = new Set(taken);
	if (set.has(name)) {
		const s = firstFree(name, set);
		return { ok: false, message: `This machine already has a snapshot called “${name}”. Try “${s}”.`, suggestion: s };
	}
	return { ok: true, message: '' };
}

/** A timestamped snapshot name, e.g. "before-going-back-1208-1044". */
export function stampedName(prefix: string, d = new Date()): string {
	const p = (n: number) => String(n).padStart(2, '0');
	return `${prefix}-${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}`;
}
