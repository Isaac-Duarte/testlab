// No identity or expired Cloudflare Access session: sign-in screen, and nothing else.
import { expect, loginAs, logout, test } from '../support';

const PROXY_ONLY_AUTH_STATUS = {
	modes: ['cloudflare_access'],
	local_enabled: false,
	oidc_enabled: false,
	cloudflare_access_enabled: true,
	bootstrap_required: false,
	allow_insecure_lan_cookie: false
};

test('without an identity under proxy-only auth, Testlab asks to sign in', async ({ page }) => {
	await page.route('**/api/auth/status', (route) =>
		route.fulfill({
			status: 200,
			contentType: 'application/json',
			body: JSON.stringify(PROXY_ONLY_AUTH_STATUS)
		})
	);
	await page.goto('/');
	await expect(page.getByRole('heading', { level: 1, name: 'Sign in required' })).toBeVisible();
	await expect(
		page.getByText(
			'Sign in required. Open Testlab through Cloudflare Access, or reload to sign in again.'
		)
	).toBeVisible();
	await expect(page.getByRole('navigation', { name: 'Main' })).toHaveCount(0);
	await expect(page.getByText('ada-server')).toHaveCount(0);

	// Deep links too.
	await page.goto('/admin/team');
	await expect(page.getByRole('heading', { level: 1, name: 'Sign in required' })).toBeVisible();

	// Once there is an identity, Sign in reloads and gets in.
	await loginAs(page, 'member');
	await page.getByRole('button', { name: 'Sign in' }).click();
	await expect(page.getByRole('heading', { level: 1, name: 'Team and invites' })).toBeVisible();

	await logout(page);
	await page.reload();
	await expect(page.getByRole('heading', { level: 1, name: 'Sign in required' })).toBeVisible();
});

test('a 302 redirect on /api/me surfaces the session-expired screen under proxy-only auth', async ({
	page
}) => {
	await page.route('**/api/auth/status', (route) =>
		route.fulfill({
			status: 200,
			contentType: 'application/json',
			body: JSON.stringify(PROXY_ONLY_AUTH_STATUS)
		})
	);
	await page.route('**/api/me', (route) =>
		route.fulfill({
			status: 302,
			headers: { location: 'https://example.cloudflareaccess.com/cdn-cgi/access/login' }
		})
	);
	await page.goto('/');
	await expect(page.getByRole('heading', { level: 1, name: 'Session expired' })).toBeVisible();
	await expect(
		page.getByText(
			'Sign in required. Open Testlab through Cloudflare Access, or reload to sign in again.'
		)
	).toBeVisible();
	await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
});

test('signed-out console redirects to /login?next=... when local auth is enabled', async ({
	page,
	seeded
}) => {
	const consolePath = `/machines/${seeded.machines['max-server']}/console?watch=1`;
	await page.goto(consolePath);
	await expect(page).toHaveURL(`/login?next=${encodeURIComponent(consolePath)}`);
	await expect(page.getByRole('heading', { level: 1, name: 'Sign in' })).toBeVisible();
});

test('signed-out console shows Sign in required under proxy-only auth', async ({
	page,
	seeded
}) => {
	await page.route('**/api/auth/status', (route) =>
		route.fulfill({
			status: 200,
			contentType: 'application/json',
			body: JSON.stringify(PROXY_ONLY_AUTH_STATUS)
		})
	);
	await page.goto(`/machines/${seeded.machines['max-server']}/console`);
	await expect(page.getByRole('heading', { level: 1, name: 'Sign in required' })).toBeVisible();
	await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
	await expect(page.getByRole('link', { name: 'Back to machines' })).toBeVisible();
});

test('the API refuses requests without an identity', async ({ request }) => {
	const r = await request.get('/api/me');
	expect(r.status()).toBe(401);
	expect(await r.json()).toMatchObject({
		code: 'unauthenticated',
		message: 'Couldn’t identify you'.replace('’', "'")
	});
	const ok = await request.get('/api/me', {
		headers: { 'X-Testlab-Test-User': 'member@example.com' }
	});
	expect(ok.status()).toBe(200);
	expect(await ok.json()).toMatchObject({
		login: 'member@example.com',
		role: 'member',
		display_name: 'Max Member'
	});
});
