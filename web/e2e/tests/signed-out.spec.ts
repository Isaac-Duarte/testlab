// No identity or expired Cloudflare Access session: sign-in screen, and nothing else.
import { expect, loginAs, logout, test } from '../support';

test('without an identity, Testlab asks to sign in through Cloudflare Access', async ({ page }) => {
	await page.goto('/');
	await expect(
		page.getByRole('heading', { level: 1, name: 'Couldn’t identify you' })
	).toBeVisible();
	await expect(page.getByText('Sign in through Cloudflare Access to open Testlab.')).toBeVisible();
	await expect(page.getByRole('navigation', { name: 'Main' })).toHaveCount(0);
	await expect(page.getByText('ada-server')).toHaveCount(0);

	// Deep links too.
	await page.goto('/team');
	await expect(
		page.getByRole('heading', { level: 1, name: 'Couldn’t identify you' })
	).toBeVisible();

	// Once there is an identity, Sign in reloads and gets in.
	await loginAs(page, 'member');
	await page.getByRole('button', { name: 'Sign in' }).click();
	await expect(page.getByRole('heading', { level: 1, name: 'Team and capacity' })).toBeVisible();

	await logout(page);
	await page.reload();
	await expect(
		page.getByRole('heading', { level: 1, name: 'Couldn’t identify you' })
	).toBeVisible();
});

test('a 302 redirect on /api/me surfaces the session-expired screen', async ({ page }) => {
	await page.route('**/api/me', (route) =>
		route.fulfill({
			status: 302,
			headers: { location: 'https://example.cloudflareaccess.com/cdn-cgi/access/login' }
		})
	);
	await page.goto('/');
	await expect(page.getByRole('heading', { level: 1, name: 'Your session expired' })).toBeVisible();
	await expect(
		page.getByText(
			'Your Cloudflare Access session expired. Sign in again to continue using Testlab.'
		)
	).toBeVisible();
	await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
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
