// Typed API client for built-in invite-only local auth, TOTP 2FA, OIDC, sessions, invites,
// and admin user offboarding/reset actions.
import { request } from './client.js';
import type { AcceptInviteRequest } from './types/AcceptInviteRequest.js';
import type { AuthSessionInfo } from './types/AuthSessionInfo.js';
import type { AuthStatusResponse } from './types/AuthStatusResponse.js';
import type { BootstrapRequest } from './types/BootstrapRequest.js';
import type { ChangePasswordRequest } from './types/ChangePasswordRequest.js';
import type { CreateInviteRequest } from './types/CreateInviteRequest.js';
import type { CreateInviteResponse } from './types/CreateInviteResponse.js';
import type { LoginRequest } from './types/LoginRequest.js';
import type { LoginResponse } from './types/LoginResponse.js';
import type { ResetPasswordRequest } from './types/ResetPasswordRequest.js';
import type { SetUserDisabledRequest } from './types/SetUserDisabledRequest.js';
import type { TotpConfirmRequest } from './types/TotpConfirmRequest.js';
import type { TotpConfirmResponse } from './types/TotpConfirmResponse.js';
import type { TotpDisableRequest } from './types/TotpDisableRequest.js';
import type { TotpSetupResponse } from './types/TotpSetupResponse.js';
import type { TotpVerifyRequest } from './types/TotpVerifyRequest.js';
import type { UserInvite } from './types/UserInvite.js';
import type { UserSecurityStatus } from './types/UserSecurityStatus.js';

const enc = encodeURIComponent;

export const OIDC_LOGIN_URL = '/api/auth/oidc/login';

export const authApi = {
	// Public endpoints (no session required)
	status: (signal?: AbortSignal) =>
		request<AuthStatusResponse>('GET', '/auth/status', undefined, signal),
	bootstrap: (req: BootstrapRequest) =>
		request<LoginResponse, BootstrapRequest>('POST', '/auth/bootstrap', req),
	login: (req: LoginRequest) => request<LoginResponse, LoginRequest>('POST', '/auth/login', req),
	verifyTotp: (req: TotpVerifyRequest) =>
		request<LoginResponse, TotpVerifyRequest>('POST', '/auth/totp/verify', req),
	acceptInvite: (req: AcceptInviteRequest) =>
		request<LoginResponse, AcceptInviteRequest>('POST', '/auth/invites/accept', req),
	confirmPasswordReset: (req: ResetPasswordRequest) =>
		request<LoginResponse, ResetPasswordRequest>('POST', '/auth/password-reset/confirm', req),

	// Signed-in user session & security
	logout: () => request<void>('POST', '/auth/logout'),
	sessions: (signal?: AbortSignal) =>
		request<AuthSessionInfo[]>('GET', '/auth/sessions', undefined, signal),
	revokeSession: (id: string) => request<void>('DELETE', `/auth/sessions/${enc(id)}`),
	meSecurity: (signal?: AbortSignal) =>
		request<UserSecurityStatus>('GET', '/auth/me/security', undefined, signal),
	changePassword: (req: ChangePasswordRequest) =>
		request<void, ChangePasswordRequest>('POST', '/auth/password', req),
	totpSetup: () => request<TotpSetupResponse>('POST', '/auth/totp/setup'),
	totpConfirm: (req: TotpConfirmRequest) =>
		request<TotpConfirmResponse, TotpConfirmRequest>('POST', '/auth/totp/confirm', req),
	totpDisable: (req: TotpDisableRequest) =>
		request<void, TotpDisableRequest>('POST', '/auth/totp/disable', req),

	// Admin invite & user offboarding endpoints
	invites: (signal?: AbortSignal) =>
		request<UserInvite[]>('GET', '/auth/invites', undefined, signal),
	createInvite: (req: CreateInviteRequest) =>
		request<CreateInviteResponse, CreateInviteRequest>('POST', '/auth/invites', req),
	revokeInvite: (id: string) => request<void>('DELETE', `/auth/invites/${enc(id)}`),
	disableUser: (id: string) =>
		request<UserSecurityStatus, SetUserDisabledRequest>('POST', `/users/${enc(id)}/disable`, {
			disabled: true
		}),
	enableUser: (id: string) => request<UserSecurityStatus>('POST', `/users/${enc(id)}/enable`),
	adminResetTotp: (id: string) =>
		request<UserSecurityStatus>('POST', `/users/${enc(id)}/reset-totp`),
	adminResetPassword: (id: string) =>
		request<CreateInviteResponse>('POST', `/users/${enc(id)}/reset-password`)
};
