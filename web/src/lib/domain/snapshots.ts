// Words for the Snapshots tab: the "Now" row, who took each snapshot, and clean snapshot copy.
import type { Snapshot } from '#lib/api/types/Snapshot.js';
import { gb } from './format.js';

export const CLEAN_MEANS =
	'Clean is the machine right after setup (or import), before later software installs and changes.';
/** For machines whose base image carries baked-in software packs: clean keeps them. */
export const CLEAN_MEANS_WITH_PACKS =
	'Clean is the machine right after setup, with the software baked into its base image, before later changes.';

/**
 * The "Now" row's lines: what the current state is based on (when there's something to
 * say), and the fixed sub-line. Never the same sentence twice.
 */
export function nowLines(
	current: Pick<Snapshot, 'name'> | undefined,
	count: number
): { line: string | null; sub: string } {
	const sub = 'The machine as it is right now';
	if (current)
		return { line: `Started from “${current.name}”. Later changes aren’t in any snapshot.`, sub };
	if (count) return { line: 'Not saved in any snapshot.', sub };
	return { line: null, sub };
}

/**
 * "by Dana Kim, 1.2 GB": who took it (display name when known, "you" for yourself) and its
 * size, each only when known.
 */
export function snapshotMeta(
	s: Pick<Snapshot, 'created_by' | 'size_bytes'>,
	meLogin: string,
	nameOfLogin: (login: string) => string
): string {
	const by = s.created_by
		? `by ${s.created_by === meLogin ? 'you' : nameOfLogin(s.created_by)}`
		: '';
	const size =
		s.size_bytes !== null && s.size_bytes !== undefined
			? gb(Math.max(1, Math.round(s.size_bytes / 1048576)))
			: '';
	return [by, size].filter(Boolean).join(', ');
}
