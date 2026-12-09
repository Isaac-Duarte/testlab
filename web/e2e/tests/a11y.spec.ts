// axe (WCAG 2.1 A and AA rules) on the key screens, desktop and phone, dark (the default)
// and light theme. Exceptions are made in the markup, per element, with a comment (none yet).
import AxeBuilder from '@axe-core/playwright';
import { SCREENS, WIDTHS, settled, signIn, useLightTheme } from '../screens';
import { expect, resetFixture, test } from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

for (const theme of ['dark', 'light'] as const) {
	for (const w of WIDTHS) {
		test(`axe: key screens have no WCAG 2.1 A/AA violations (${theme}, ${w.name})`, async ({
			page,
			request,
			seeded
		}) => {
			test.setTimeout(120_000);
			await page.setViewportSize({ width: w.width, height: w.height });
			if (theme === 'light') await useLightTheme(page);
			const found: string[] = [];
			// Reset only when the fixture changes (the screens don't change anything).
			let ids = seeded;
			for (const s of SCREENS) {
				if (s.fixture !== ids.fixture) ids = await resetFixture(request, s.fixture);
				await signIn(page, s.who);
				await s.open(page, ids);
				await settled(page);
				const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
				for (const v of r.violations) {
					for (const n of v.nodes)
						found.push(`${s.name}: ${v.id} (${v.impact}) ${v.help}: ${n.target.join(' ')}`);
				}
			}
			expect(found).toEqual([]);
		});
	}
}
