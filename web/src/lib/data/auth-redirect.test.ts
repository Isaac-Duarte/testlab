import { describe, expect, it } from 'vitest';
import type { AuthStatusResponse } from '#lib/api/types/AuthStatusResponse.js';
import { buildLoginHref, signedOutRedirectTarget } from './auth-redirect.js';

const baseCfg: AuthStatusResponse = {
	modes: [],
	bootstrap_required: false,
	local_enabled: false,
	oidc_enabled: false,
	cloudflare_access_enabled: false,
	allow_insecure_lan_cookie: false
};

describe('auth-redirect', () => {
	it('preserves pathname and search in ?next= except for root /', () => {
		expect(buildLoginHref(new URL('https://lab.example/'))).toBe('/login');
		expect(buildLoginHref(new URL('https://lab.example/machines/m1/console?watch=1'))).toBe(
			'/login?next=%2Fmachines%2Fm1%2Fconsole%3Fwatch%3D1'
		);
	});

	it('redirects to /bootstrap when bootstrap_required is true', () => {
		const url = new URL('https://lab.example/machines/m1/console');
		expect(
			signedOutRedirectTarget({ ...baseCfg, bootstrap_required: true, local_enabled: true }, url)
		).toBe('/bootstrap');
	});

	it('redirects to /login?next=... when local or OIDC auth is enabled', () => {
		const url = new URL('https://lab.example/machines/m1/console?record=1');
		expect(signedOutRedirectTarget({ ...baseCfg, local_enabled: true }, url)).toBe(
			'/login?next=%2Fmachines%2Fm1%2Fconsole%3Frecord%3D1'
		);
		expect(signedOutRedirectTarget({ ...baseCfg, oidc_enabled: true }, url)).toBe(
			'/login?next=%2Fmachines%2Fm1%2Fconsole%3Frecord%3D1'
		);
	});

	it('returns null when auth status is unloaded or CF Access only', () => {
		const url = new URL('https://lab.example/machines/m1/console');
		expect(signedOutRedirectTarget(undefined, url)).toBeNull();
		expect(
			signedOutRedirectTarget({ ...baseCfg, cloudflare_access_enabled: true }, url)
		).toBeNull();
	});
});
