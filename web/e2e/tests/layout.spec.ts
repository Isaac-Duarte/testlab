// Layout regressions that unit tests can't see: forms, dialogs, and help text fit at desktop and phone widths.
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';

for (const width of WIDTHS) {
	test(`software pack workspace: nothing overflows at ${width}px (help text wraps)`, async ({
		page
	}) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');
		await page.goto('/admin/software');
		await expect(page.getByRole('heading', { level: 1, name: 'Software' })).toBeVisible();
		await expectNoOverflow(page);

		await page.getByRole('link', { name: 'New pack' }).first().click();
		await expect(page.getByRole('heading', { level: 1, name: 'New software pack' })).toBeVisible();
		await expect(page.locator('.help').first()).toBeVisible();
		await expectNoOverflow(page);

		// Inject a long unbreakable value into every help text to verify wrapping never overflows.
		await page.locator('.help').evaluateAll((els) => {
			for (const el of els) {
				const code = document.createElement('code');
				code.className = 'mono';
				code.textContent =
					'dex-0123456789abcdef0123456789abcdef.sip.example.com/very/long/unbroken/value';
				el.append(' e.g. ', code, '.');
			}
		});
		await expectNoOverflow(page);
	});
}
