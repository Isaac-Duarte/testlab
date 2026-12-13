import type { AuthStatusResponse } from '#lib/api/types/AuthStatusResponse.js';

/** Build the `/login` URL preserving the current path and query string in `?next=`. */
export function buildLoginHref(url: Pick<URL, 'pathname' | 'search'>): string {
	const next = `${url.pathname}${url.search}`;
	return next && next !== '/' ? `/login?next=${encodeURIComponent(next)}` : '/login';
}

/**
 * Where a signed-out visitor should be redirected based on the server's auth config.
 * Returns `null` when auth status is not loaded or no browser sign-in method is enabled.
 */
export function signedOutRedirectTarget(
	cfg: AuthStatusResponse | undefined,
	url: Pick<URL, 'pathname' | 'search'>
): string | null {
	if (!cfg) return null;
	if (cfg.bootstrap_required) return '/bootstrap';
	if (cfg.local_enabled || cfg.oidc_enabled) return buildLoginHref(url);
	return null;
}
