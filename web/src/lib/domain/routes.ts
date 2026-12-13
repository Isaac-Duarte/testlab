// Paths people guess or remember from older builds, and where they really live.
// Anything else unknown gets the not-found page inside the app shell.

/** Lower-case path (no trailing slash) → real route. */
const ALIASES: Record<string, string> = {
	'/agents': '/software',
	'/agent-profiles': '/software',
	'/agent': '/software',
	'/profiles': '/software',
	'/packs': '/software',
	'/admin/software': '/software',
	'/nodes': '/admin/nodes',
	'/machines': '/',
	'/machine': '/',
	'/new': '/machines/new',
	'/new-machine': '/machines/new',
	'/machine/new': '/machines/new',
	'/create': '/machines/new',
	'/image': '/images',
	'/team': '/admin/team',
	'/team-and-capacity': '/admin/team',
	'/capacity': '/admin/system',
	'/system': '/admin/system',
	'/health': '/admin/system',
	'/admin/health': '/admin/system',
	'/admin': '/admin/team',
	'/admin/users': '/admin/team',
	'/users': '/admin/team',
	'/settings': '/settings/security',
	'/security': '/settings/security',
	'/api-tokens': '/tokens',
	'/token': '/tokens',
	'/account': '/settings/security',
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
	const adminSw = /^\/admin\/software(\/.*)$/i.exec(pathname.replace(/\/+$/, ''));
	if (adminSw?.[1]) return `/software${adminSw[1]}${search}${hash}`;
	const to = ALIASES[path];
	return to ? `${to}${search}${hash}` : null;
}
