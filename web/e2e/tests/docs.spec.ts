// The docs site (docs-site/, served by labd under /docs/, WP-16): it's there, nothing loads
// from outside (support.ts aborts any such request, and we check none was attempted), search
// works offline, the theme follows the app's, axe passes, and Help links into it.
// Needs a docs build (`npm run build` in docs-site/; ./ci.sh does it before these tests).
import AxeBuilder from '@axe-core/playwright';
import { WIDTHS } from '../screens';
import { expect, loginAs, test } from '../support';

const PAGES = [
	'/docs/',
	'/docs/quick-start/',
	'/docs/machines/create/',
	'/docs/admin/install/',
	'/docs/reference/labctl/'
];
const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

test('docs pages load with nothing from outside', async ({ page, baseURL }) => {
	const outside: string[] = [];
	page.on('request', (r) => {
		if (!r.url().startsWith(baseURL!) && !r.url().startsWith('data:')) outside.push(r.url());
	});
	for (const p of PAGES) {
		const r = await page.goto(p);
		expect(r?.status(), p).toBe(200);
		await expect(page.getByRole('heading', { level: 1 })).toBeVisible();
	}
	expect(outside).toEqual([]);
	// Unknown pages are the docs' 404, not the app.
	expect((await page.goto('/docs/no-such-page/'))?.status()).toBe(404);
	// Bare /docs and a page without its slash are redirected.
	await page.goto('/docs');
	await expect(page).toHaveURL(/\/docs\/$/);
	await page.goto('/docs/quick-start');
	await expect(page).toHaveURL(/\/docs\/quick-start\/$/);
});

test('search works offline', async ({ page }) => {
	await page.goto('/docs/');
	await page.getByRole('button', { name: 'Search' }).click();
	const dialog = page.getByRole('dialog', { name: 'Search' });
	await dialog.getByRole('textbox', { name: 'Search' }).fill('snapshot');
	await expect(
		dialog.getByRole('link', { name: /Snapshots and Reset to clean/ }).first()
	).toBeVisible({ timeout: 10_000 });
});

test('the docs follow the app’s theme, and the docs’ picker sets it', async ({ page }) => {
	await page.goto('/docs/');
	await expect(page.locator('html')).toHaveAttribute('data-theme', 'dark'); // the app's default
	await page.evaluate(() => localStorage.setItem('testlab-theme', 'light'));
	await page.reload();
	await expect(page.locator('html')).toHaveAttribute('data-theme', 'light');
	await page.getByRole('combobox', { name: 'Select theme' }).first().selectOption('dark');
	expect(await page.evaluate(() => localStorage.getItem('testlab-theme'))).toBe('dark');
});

for (const theme of ['dark', 'light'] as const) {
	for (const w of WIDTHS) {
		test(`axe: docs pages (${theme}, ${w.name})`, async ({ page }) => {
			await page.setViewportSize({ width: w.width, height: w.height });
			await page.addInitScript((t) => localStorage.setItem('testlab-theme', t), theme);
			const found: string[] = [];
			for (const p of PAGES) {
				await page.goto(p);
				await page.evaluate(() => document.fonts.ready.then(() => undefined));
				const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
				for (const v of r.violations)
					for (const n of v.nodes)
						found.push(`${p}: ${v.id} (${v.impact}) ${v.help}: ${n.target.join(' ')}`);
			}
			expect(found).toEqual([]);
		});
	}
}

test('Help links into the docs, and Learn more opens the matching page', async ({
	page,
	context
}) => {
	await loginAs(page, 'member');
	await page.goto('/help');
	await page.getByRole('link', { name: 'Open the docs' }).click();
	await expect(page).toHaveURL(/\/docs\/$/);
	await expect(page.getByRole('heading', { level: 1, name: 'Testlab docs' })).toBeVisible();

	await page.goto('/machines/new');
	await page.getByRole('button', { name: /Next: size/ }).click();
	const [tab] = await Promise.all([
		context.waitForEvent('page'),
		page
			.getByRole('link', { name: 'Learn more about sizes and quotas (opens in a new tab)' })
			.click()
	]);
	await expect(tab).toHaveURL(/\/docs\/machines\/create\/#sizes$/);
	await expect(tab.getByRole('heading', { level: 2, name: 'Sizes' })).toBeVisible();
});
