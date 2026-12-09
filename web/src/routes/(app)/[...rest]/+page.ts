// Any path no other route matches (WP-27): known aliases redirect to the real route;
// the rest get the not-found page inside the app shell.
import { redirect } from '@sveltejs/kit';
import { aliasFor } from '#lib/domain/routes.js';
import type { PageLoad } from './$types';

export const load: PageLoad = ({ url }) => {
	const to = aliasFor(url.pathname, url.search);
	if (to) redirect(307, to);
	return {};
};
