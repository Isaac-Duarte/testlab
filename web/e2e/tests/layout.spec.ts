// Layout regressions that unit tests can't see: forms, dialogs, and help text fit at desktop and phone widths.
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';

for (const width of WIDTHS) {
	test(`software pack editor dialog: nothing overflows at ${width}px (help text wraps)`, async ({
		page
	}) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');
		await page.goto('/admin/software');
		await expect(page.getByRole('heading', { level: 1, name: 'Software' })).toBeVisible();
		await expectNoOverflow(page);

		await page.getByRole('button', { name: 'New pack' }).first().click();
		const dialog = page.getByRole('dialog', { name: 'New software pack' });
		await expect(dialog).toBeVisible();
		await expect(dialog.locator('.help').first()).toBeVisible();
		await expectNoOverflow(page, dialog);

		// Inject a long unbreakable value into every help text to verify wrapping never overflows.
		await dialog.locator('.help').evaluateAll((els) => {
			for (const el of els) {
				const code = document.createElement('code');
				code.className = 'mono';
				code.textContent =
					'dex-0123456789abcdef0123456789abcdef.sip.example.com/very/long/unbroken/value';
				el.append(' e.g. ', code, '.');
			}
		});
		await expectNoOverflow(page, dialog);
	});
}
