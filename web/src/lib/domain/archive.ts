// Archiving machines: an archived machine only exists as a compressed copy on the
// archive drive. No VM, no RAM, not in the disk quota; restore it to use it again. labd
// refuses start, stop, console and snapshots on it (409).
import type { Machine } from '#lib/api/types/Machine.js';

export function isArchived(m: Pick<Machine, 'state'>): boolean {
	return m.state === 'archived';
}

/**
 * Why Archive isn't offered right now (undefined = it is). The caller checks "can manage"
 * (owner or admin); labd checks everything again.
 */
export function archiveBlocker(
	m: Pick<Machine, 'state' | 'imported'>,
	busy = false
): string | undefined {
	if (m.state === 'archived') return 'It’s already archived.';
	if (m.imported) return 'Imported machines can’t be archived.';
	if (m.state === 'creating' || m.state === 'deleting')
		return 'It’s still being set up or removed.';
	if (m.state === 'hibernated')
		return 'Resume and stop it, or discard saved state before archiving.';
	if (busy) return 'Wait for the current job to finish.';
	return undefined;
}

/** Split a list into machines on the host and archived ones. */
export function splitArchived<T extends Pick<Machine, 'state'>>(
	list: readonly T[]
): { onHost: T[]; archived: T[] } {
	const onHost: T[] = [];
	const archived: T[] = [];
	for (const m of list) (isArchived(m) ? archived : onHost).push(m);
	return { onHost, archived };
}

/** What happens to its snapshots: folded into the archived disk, names kept for reference. */
export function snapshotFate(names: readonly string[] | undefined): string {
	if (!names)
		return 'Its snapshots are folded into the archived disk, which is kept exactly as it is now.';
	if (names.length === 0) return 'It has no snapshots.';
	const shown = names.slice(0, 3).map((n) => `“${n}”`);
	const more = names.length > 3 ? ` and ${names.length - 3} more` : '';
	const what =
		names.length === 1
			? `Its snapshot ${shown[0]} is`
			: `Its ${names.length} snapshots (${shown.join(', ')}${more}) are`;
	return `${what} folded into the archived disk, which is kept exactly as it is now. The names are kept for reference, but you can’t go back to them after a restore.`;
}
