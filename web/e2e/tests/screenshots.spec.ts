// Golden screenshots of the key screens, desktop and phone. Goldens live in
// e2e/screenshots/ (generated on this host). Update them on purpose only: see README.md.
import { SCREENS, WIDTHS, normaliseVaryingText, settled, signIn } from '../screens';
import { expect, resetFixture, test } from '../support';

for (const s of SCREENS) {
	for (const w of WIDTHS) {
		test(`screenshot: ${s.name} (${w.name})`, async ({ page, request, seeded }) => {
			const ids = s.fixture === 'default' ? seeded : await resetFixture(request, s.fixture);
			await page.setViewportSize({ width: w.width, height: w.height });
			await normaliseVaryingText(page);
			await signIn(page, s.who);
			await s.open(page, ids);
			await settled(page);
			await expect(page).toHaveScreenshot(`${s.name}-${w.name}.png`, {
				fullPage: true,
				mask: s.mask?.(page) ?? []
			});
		});
	}
}
