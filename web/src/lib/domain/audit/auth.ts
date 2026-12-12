import { quotaText, str } from './formatters.js';
import type { AuditContext, AuditLine } from './types.js';

export function describeAuthAudit({ entry: a, detail: d, name }: AuditContext): AuditLine | null {
	switch (a.action) {
		case 'token.create': {
			const scopes = Array.isArray(d.scopes) ? d.scopes.map(str).filter(Boolean).join(', ') : '';
			const parts = [
				str(d.token_prefix),
				scopes,
				str(d.machine_prefix) ? `prefix ${str(d.machine_prefix)}` : '',
				typeof d.expires_in_days === 'number' ? `${d.expires_in_days} days` : ''
			].filter(Boolean);
			return {
				what: 'Created API token',
				on: name,
				details: parts.join('; '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'token.revoke':
			return {
				what: 'Revoked API token',
				on: name,
				details: str(d.token_prefix),
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.bootstrap':
			return {
				what: 'Completed first-boot admin setup',
				on: str(d.login),
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.login':
			return {
				what: 'Signed in',
				on: str(d.login) || name,
				details: str(d.method),
				group: 'admin',
				tone: 'neutral'
			};
		case 'auth.oidc_login':
			return {
				what: 'Signed in with SSO',
				on: str(d.login) || name,
				details: str(d.provider),
				group: 'admin',
				tone: 'neutral'
			};
		case 'auth.logout':
			return {
				what: 'Signed out',
				on: str(d.login) || name,
				details: '',
				group: 'admin',
				tone: 'neutral'
			};
		case 'auth.session_revoke':
			return {
				what: 'Revoked a session',
				on: str(d.session_id).slice(0, 8) || name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.password_change':
			return {
				what: 'Changed password',
				on: str(d.login) || name,
				details: 'Revoked other sessions',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.password_reset':
			return {
				what: 'Reset password via reset link',
				on: str(d.login) || name,
				details: 'Revoked all sessions',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.totp_enable':
			return {
				what: 'Enabled 2FA authenticator',
				on: str(d.login) || name,
				details: '',
				group: 'admin',
				tone: 'ok'
			};
		case 'auth.totp_disable':
			return {
				what: 'Disabled 2FA authenticator',
				on: str(d.login) || name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.invite_create':
			return {
				what: d.purpose === 'password_reset' ? 'Issued password reset link' : 'Created user invite',
				on: str(d.email),
				details: str(d.role),
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.invite_revoke':
			return {
				what: 'Revoked unused invite',
				on: str(d.invite_id).slice(0, 8) || name,
				details: '',
				group: 'admin',
				tone: 'admin'
			};
		case 'auth.invite_accept':
			return {
				what: 'Accepted invite',
				on: str(d.login),
				details: str(d.role),
				group: 'admin',
				tone: 'ok'
			};
		case 'user.update': {
			const before = d.before as Record<string, unknown> | undefined;
			const after = d.after as Record<string, unknown> | undefined;
			const parts: string[] = [];
			if (before?.role !== after?.role)
				parts.push(`role ${str(before?.role)} to ${str(after?.role)}`);
			if (JSON.stringify(before?.quota) !== JSON.stringify(after?.quota))
				parts.push(`quota now ${quotaText(after?.quota)}`);
			return {
				what: 'Changed role or quota',
				on: str(d.login),
				details: parts.join('; '),
				group: 'admin',
				tone: 'admin'
			};
		}
		case 'user.disable':
			return {
				what: 'Disabled account',
				on: str(d.login),
				details: 'Revoked sessions and API tokens',
				group: 'admin',
				tone: 'err'
			};
		case 'user.enable':
			return {
				what: 'Re-enabled account',
				on: str(d.login),
				details: '',
				group: 'admin',
				tone: 'ok'
			};
		case 'user.reset_totp':
			return {
				what: 'Cleared 2FA authenticator',
				on: str(d.login),
				details: 'Revoked all sessions',
				group: 'admin',
				tone: 'admin'
			};
		case 'user.reset_password':
			return {
				what: 'Reset user password',
				on: str(d.login),
				details: 'Revoked all sessions',
				group: 'admin',
				tone: 'admin'
			};
		default:
			return null;
	}
}
