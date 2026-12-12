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

/** `base`, or `base-2`, `base-3`… whichever isn't taken (case-insensitive). */
export function firstFree(base: string, taken: Iterable<string>): string {
	const set = new Set(Array.from(taken, (t) => t.toLowerCase()));
	if (!set.has(base.toLowerCase())) return base;
	for (let i = 2; ; i++) {
		const candidate = `${base.slice(0, MACHINE_NAME_MAX - String(i).length - 1)}-${i}`;
		if (!set.has(candidate.toLowerCase())) return candidate;
	}
}

/** "win11-dana" for prefix "win11" and login "dana@example.com", made unique. */
export function suggestName(prefix: string, login: string, taken: Iterable<string>): string {
	const who = slugify(login.split('@')[0] ?? '').slice(0, 16) || 'me';
	return firstFree(slugify(`${prefix}-${who}`), taken);
}

export type NameCheck =
	{ ok: true; message: string } | { ok: false; message: string; suggestion?: string };

/**
 * Check a machine name. `taken` = names of the user's own machines (labd requires a name to be
 * unique among your machines).
 */
export function checkMachineName(raw: string, taken: Iterable<string>): NameCheck {
	const name = raw.trim();
	if (!name) return { ok: false, message: 'Enter a name.' };
	if (name.length > MACHINE_NAME_MAX) {
		const s = slugify(name);
		return {
			ok: false,
			message: `Use ${MACHINE_NAME_MAX} characters or fewer. Try “${s}”.`,
			suggestion: s
		};
	}
	if (!/^[A-Za-z0-9._-]+$/.test(name) || !/^[A-Za-z0-9]/.test(name)) {
		const s = slugify(name) || 'my-machine';
		return {
			ok: false,
			message: `Use letters, numbers, dots, dashes or underscores, starting with a letter or number. Try “${s}”.`,
			suggestion: s
		};
	}
	const lower = new Set(Array.from(taken, (t) => t.toLowerCase()));
	if (lower.has(name.toLowerCase())) {
		const s = firstFree(name, lower);
		return {
			ok: false,
			message: `You already have a machine named “${name}”. Try “${s}”.`,
			suggestion: s
		};
	}
	return { ok: true, message: 'Looks good.' };
}

/** `base-1` to `base-N` for batch creation, as labd names them. */
export function batchNames(base: string, count: number): string[] {
	return Array.from({ length: count }, (_, i) => `${base.trim()}-${i + 1}`);
}

/** Check the base name of several machines created at once: each `base-i` must be valid and free. */
export function checkBatchNames(raw: string, count: number, taken: Iterable<string>): NameCheck {
	const base = raw.trim();
	const max = MACHINE_NAME_MAX - `-${count}`.length;
	if (base.length > max) {
		const s = slugify(base, max);
		return {
			ok: false,
			message: `Use ${max} characters or fewer, so “-${count}” still fits. Try “${s}”.`,
			suggestion: s
		};
	}
	const one = checkMachineName(base, []);
	if (!one.ok) return one;
	const lower = new Set(Array.from(taken, (t) => t.toLowerCase()));
	const clash = batchNames(base, count).filter((n) => lower.has(n.toLowerCase()));
	if (clash.length) {
		let i = 2;
		while (batchNames(`${base}${i}`, count).some((n) => lower.has(n.toLowerCase()))) i++;
		const s = `${base}${i}`;
		return {
			ok: false,
			message: `You already have ${clash.map((n) => `“${n}”`).join(', ')}. Try “${s}”.`,
			suggestion: s
		};
	}
	const names = batchNames(base, count);
	return {
		ok: true,
		message: `Creates ${names[0]} to ${names[names.length - 1]}.`
	};
}

export function checkSnapshotName(raw: string, taken: Iterable<string> = []): NameCheck {
	const name = raw.trim();
	if (!name) return { ok: false, message: 'Enter a name, like before-update.' };
	if (name.length > SNAPSHOT_NAME_MAX || !/^[A-Za-z0-9._-]+$/.test(name)) {
		const s = slugify(name, SNAPSHOT_NAME_MAX) || 'snapshot';
		return {
			ok: false,
			message: `Use up to ${SNAPSHOT_NAME_MAX} letters, numbers, dots, dashes or underscores. Try “${s}”.`,
			suggestion: s
		};
	}
	const set = new Set(taken);
	if (set.has(name)) {
		const s = firstFree(name, set);
		return {
			ok: false,
			message: `A snapshot named “${name}” already exists. Try “${s}”.`,
			suggestion: s
		};
	}
	return { ok: true, message: '' };
}

/** A timestamped snapshot name, e.g. "before-going-back-1208-1044". */
export function stampedName(prefix: string, d = new Date()): string {
	const p = (n: number) => String(n).padStart(2, '0');
	return `${prefix}-${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}`;
}
