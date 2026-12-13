// Long, realistic values (fixtures/long-values.json): names, logins, machine names, tenants,
// profile fields, notes. Each test guards a layout fix; screenshots.spec.ts has the pictures.
// Layout checks measure elements, so some select by class (see README.md).
import type { Page } from '@playwright/test';
import { LONG, SCREENS, WIDTHS, signIn } from '../screens';
import { expect, findOverflow, loginAs, resetFixture, test } from '../support';

/** How far the page scrolls sideways (0 = not at all). */
const sideScroll = (page: Page) =>
	page.evaluate(() =>
		Math.max(0, document.documentElement.scrollWidth - document.documentElement.clientWidth)
	);

test('long values: nothing overflows on any long-values screen, desktop or phone', async ({
	page,
	request
}) => {
	test.setTimeout(90_000);
	const seeded = await resetFixture(request, 'long-values');
	for (const w of WIDTHS) {
		await page.setViewportSize({ width: w.width, height: w.height });
		for (const s of SCREENS.filter((x) => x.fixture === 'long-values')) {
			await signIn(page, s.who);
			await s.open(page, seeded);
			expect(await findOverflow(page), `${s.name} at ${w.width}px`).toEqual([]);
		}
	}
});

test('a long unbroken machine name ends in an ellipsis in the breadcrumb (phone)', async ({
	page,
	request
}) => {
	const seeded = await resetFixture(request, 'long-values');
	await page.setViewportSize({ width: 390, height: 844 });
	await loginAs(page, LONG.owner);
	await page.goto(`/machines/${seeded.machines[LONG.unbroken]}`);
	const current = page
		.getByRole('navigation', { name: 'Breadcrumb' })
		.locator('[aria-current="page"]');
	await expect(current).toHaveText(LONG.unbroken);
	await expect(current).toHaveAttribute('title', LONG.unbroken);
	const m = await current.evaluate((el) => ({
		cut: el.scrollWidth > el.clientWidth,
		ellipsis: getComputedStyle(el).textOverflow,
		right: el.getBoundingClientRect().right,
		vw: document.documentElement.clientWidth
	}));
	expect(m).toMatchObject({ cut: true, ellipsis: 'ellipsis' });
	expect(m.right).toBeLessThanOrEqual(m.vw);
	expect(await sideScroll(page)).toBe(0);
});

test('read-only notes with a long URL wrap inside their card (phone)', async ({
	page,
	request
}) => {
	const seeded = await resetFixture(request, 'long-values');
	await page.setViewportSize({ width: 390, height: 844 });
	await loginAs(page, LONG.viewer);
	await page.goto(`/machines/${seeded.machines[LONG.shared]}`);
	const notes = page.getByText(/^Repro for the proxy regression/);
	await expect(notes).toBeVisible();
	const m = await notes.evaluate((el) => ({
		fits: el.scrollWidth <= el.clientWidth,
		right: el.getBoundingClientRect().right,
		cardRight: el.closest('.card')!.getBoundingClientRect().right
	}));
	expect(m.fits).toBe(true);
	expect(m.right).toBeLessThanOrEqual(m.cardRight);
});

test('a long display name in the sidebar is one line with an ellipsis, full name and login on hover', async ({
	page,
	request
}) => {
	await resetFixture(request, 'long-values');
	await loginAs(page, LONG.owner);
	await page.goto('/');
	const name = page
		.getByText('Maximiliane Alexandra Theodora von Hohenzollern-Sigmaringen', { exact: true })
		.and(page.locator('[title]'));
	await expect(name).toHaveAttribute(
		'title',
		`Maximiliane Alexandra Theodora von Hohenzollern-Sigmaringen (${LONG.owner})`
	);
	const m = await name.evaluate((el) => ({
		cut: el.scrollWidth > el.clientWidth,
		ellipsis: getComputedStyle(el).textOverflow,
		lines: Math.round(
			el.getBoundingClientRect().height / parseFloat(getComputedStyle(el).lineHeight)
		)
	}));
	expect(m).toEqual({ cut: true, ellipsis: 'ellipsis', lines: 1 });
});

test('Team storage: on a phone the free space wraps below instead of squeezing the path and help text', async ({
	page
}) => {
	await page.setViewportSize({ width: 390, height: 844 });
	await loginAs(page, 'admin');
	await page.goto('/admin/team?tab=host');
	const rows = page.locator('ul.locs > li');
	await expect(rows).toHaveCount(3);
	for (const row of await rows.all()) {
		const text = row.locator('.what');
		const box = (await text.boundingBox())!;
		const rowBox = (await row.boundingBox())!;
		// Before the fix the text column was about 90px wide (one word per line).
		expect(box.width).toBeGreaterThan(rowBox.width * 0.6);
	}
});

test('phone top bar keeps its height on a short page', async ({ page }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	await loginAs(page, 'member');
	await page.goto('/admin/software');
	await expect(page.getByRole('heading', { level: 1, name: 'Software' })).toBeVisible();
	// The page is shorter than the viewport; the bar used to take a share of the spare height.
	const m = await page.evaluate(() => ({
		rail: document.querySelector('.side-rail')!.getBoundingClientRect().height,
		bar: document.querySelector('.side-rail > .side')!.getBoundingClientRect().height
	}));
	expect(m.rail).toBeLessThanOrEqual(m.bar + 1);
});
