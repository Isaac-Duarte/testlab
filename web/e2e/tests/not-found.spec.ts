// Not-found pages inside the app shell, legacy route aliases, and real 404s for API/docs.
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

async function noAxeViolations(page: Page) {
	const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);
}

test('an unknown path gets a not-found page inside the app, with a way back', async ({ page }) => {
	await loginAs(page, 'member');
	const r = await page.goto('/no-such-page');
	// labd serves the app (the app says "not found"), not a bare 404.
	expect(r?.status()).toBe(200);
	const main = page.getByRole('main');
	await expect(main.getByRole('heading', { level: 1, name: 'Page not found' })).toBeVisible();
	await expect(main.getByText('/no-such-page')).toBeVisible();
	// Inside the shell: the navigation is there.
	await expect(page.getByRole('complementary', { name: 'Testlab navigation' })).toBeVisible();
	await expect(page).toHaveTitle('Not found · Testlab');
	await main.getByRole('link', { name: 'Go to Machines' }).click();
	await expect(page).toHaveURL('/');
	await expect(page.getByRole('heading', { level: 1, name: 'Machines' })).toBeVisible();
});

test('obvious aliases go to the real page; API and docs paths stay real 404s', async ({
	page,
	seeded
}) => {
	await loginAs(page, 'admin');
	await page.goto('/agent-profiles');
	await expect(page).toHaveURL('/software');
	await expect(page.getByRole('heading', { level: 1, name: 'Software' })).toBeVisible();
	await page.goto('/admin/software');
	await expect(page).toHaveURL('/software');
	await page.goto('/team');
	await expect(page).toHaveURL('/admin/team');
	await expect(page.getByRole('heading', { level: 1, name: 'Team' })).toBeVisible();
	await page.goto('/system');
	await expect(page).toHaveURL('/admin/system');
	await expect(page.getByRole('heading', { level: 1, name: 'System' })).toBeVisible();
	await page.goto('/new-machine');
	await expect(page).toHaveURL('/machines/new');
	await page.goto(`/machine/${seeded.machines['max-server']}`);
	await expect(page.getByRole('heading', { level: 1, name: 'max-server' })).toBeVisible();

	const api = await page.request.get('/api/no-such-endpoint');
	expect(api.status()).toBe(404);
	expect(((await api.json()) as { code: string }).code).toBe('not_found');
	expect((await page.request.get('/docs/no/such/page/')).status()).toBe(404);
});

for (const width of WIDTHS) {
	test(`the not-found page fits and passes axe at ${width}px`, async ({ page }) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'member');
		await page.goto('/a/rather-long/path/that-does-not-exist-anywhere-in-testlab');
		await expect(page.getByRole('heading', { name: 'Page not found' })).toBeVisible();
		await expectNoOverflow(page);
		await noAxeViolations(page);
	});
}
