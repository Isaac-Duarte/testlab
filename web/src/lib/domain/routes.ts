// Paths people guess or remember from older builds, and where they really live.
// Anything else unknown gets the not-found page inside the app shell.

/** Lower-case path (no trailing slash) → real route. */
const ALIASES: Record<string, string> = {
	'/agent-profiles': '/agents',
	'/agent': '/agents',
	'/profiles': '/agents',
	'/machines': '/',
	'/machine': '/',
	'/new': '/machines/new',
	'/new-machine': '/machines/new',
	'/machine/new': '/machines/new',
	'/create': '/machines/new',
	'/image': '/images',
	'/team-and-capacity': '/team',
	'/capacity': '/team',
	'/settings': '/team',
	'/admin': '/team',
	'/users': '/team',
	'/api-tokens': '/tokens',
	'/token': '/tokens',
	'/account': '/tokens',
	'/tour': '/help'
};

/**
 * Where an unknown path should go instead, or null for "not found". Keeps the query and
 * hash; `/machine/<id>` (singular) goes to that machine.
 */
export function aliasFor(pathname: string, search = '', hash = ''): string | null {
	const path = (pathname.replace(/\/+$/, '') || '/').toLowerCase();
	const one = /^\/machine\/([^/]+)(\/console)?$/i.exec(pathname.replace(/\/+$/, ''));
	if (one?.[1] && one[1].toLowerCase() !== 'new')
		return `/machines/${one[1]}${one[2] ?? ''}${search}${hash}`;
	const to = ALIASES[path];
	return to ? `${to}${search}${hash}` : null;
}
