// No identity: the "Couldn't identify you" screen, and nothing else.
import { expect, loginAs, logout, test } from '../support';

test('without an identity, Testlab says it couldn’t identify you', async ({ page }) => {
	await page.goto('/');
	await expect(
		page.getByRole('heading', { level: 1, name: 'Couldn’t identify you' })
	).toBeVisible();
	await expect(
		page.getByText(
			'Open Testlab from a device on the tailnet, using the address your admin gave you.'
		)
	).toBeVisible();
	await expect(page.getByRole('navigation', { name: 'Main' })).toHaveCount(0);
	await expect(page.getByText('ada-server')).toHaveCount(0);

	// Deep links too.
	await page.goto('/team');
	await expect(
		page.getByRole('heading', { level: 1, name: 'Couldn’t identify you' })
	).toBeVisible();

	// Once there is an identity, Try again gets in.
	await loginAs(page, 'member');
	await page.getByRole('button', { name: 'Try again' }).click();
	await expect(page.getByRole('heading', { level: 1, name: 'Team and capacity' })).toBeVisible();

	await logout(page);
	await page.reload();
	await expect(
		page.getByRole('heading', { level: 1, name: 'Couldn’t identify you' })
	).toBeVisible();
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
