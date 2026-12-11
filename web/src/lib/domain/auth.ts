// Pure helpers for local invite-only authentication, URL fragment tokens, and TOTP 2FA.

export const MIN_PASSWORD_LEN = 12;

/**
 * Extract a single-use token from a URL fragment (`#token=...`), never from path segments
 * or query strings (which appear in server/proxy access logs).
 */
export function parseFragmentToken(hash: string): string | null {
	const raw = hash.startsWith('#') ? hash.slice(1) : hash;
	if (!raw) return null;
	// Support both `#token=abc` and `#foo=1&token=abc`.
	const params = new URLSearchParams(raw);
	const token = params.get('token')?.trim();
	return token && token.length > 0 ? token : null;
}

/** Remove the `#token=...` fragment from the browser address bar once read into state. */
export function clearFragmentToken(): void {
	if (typeof window === 'undefined' || !window.location.hash) return;
	const clean = `${window.location.pathname}${window.location.search}`;
	window.history.replaceState(window.history.state, '', clean);
}

/** Resolve a server-returned relative invite/reset URL (e.g. `/invite#token=...`) to a full copyable URL. */
export function resolveInviteUrl(inviteUrl: string, origin?: string): string {
	if (/^https?:\/\//i.test(inviteUrl)) return inviteUrl;
	const base = origin ?? (typeof window !== 'undefined' ? window.location.origin : '');
	if (!base) return inviteUrl;
	return `${base.replace(/\/+$/, '')}${inviteUrl.startsWith('/') ? '' : '/'}${inviteUrl}`;
}

/** Validate a new password against the 12-character minimum policy. */
export function passwordProblem(password: string): string {
	if (password.length < MIN_PASSWORD_LEN) {
		return `Use at least ${MIN_PASSWORD_LEN} characters.`;
	}
	return '';
}

/** Format a Base32 TOTP secret in readable 4-character groups for manual authenticator entry. */
export function formatBase32Groups(secret: string): string {
	const clean = secret.replace(/\s+/g, '').toUpperCase();
	return clean.replace(/(.{4})(?=.)/g, '$1 ');
}

/** Normalize a 6-digit TOTP or recovery code input before submission. */
export function normalizeOtpInput(raw: string): string {
	return raw.trim();
}
