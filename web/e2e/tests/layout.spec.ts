// Layout regressions that unit tests can't see.
import { expect, loginAs, test } from '../support';
import type { Locator } from '@playwright/test';

/** Elements under `root` wider than their box (scrollWidth > clientWidth), or sticking out of `root`. */
async function overflowing(root: Locator): Promise<string[]> {
	return root.evaluate((form) => {
		const bad: string[] = [];
		const name = (el: Element) =>
			`${el.tagName.toLowerCase()}${el.id ? '#' + el.id : ''}${el.className && typeof el.className === 'string' ? '.' + el.className.trim().split(/\s+/).join('.') : ''} "${(el.textContent ?? '').trim().slice(0, 40)}"`;
		const right = form.getBoundingClientRect().right + 0.5;
		// The form itself and every help text must fit its own box.
		for (const el of [form, ...form.querySelectorAll('.help')]) {
			if (el.scrollWidth > el.clientWidth)
				bad.push(`${name(el)}: scrollWidth ${el.scrollWidth} > clientWidth ${el.clientWidth}`);
		}
		// Nothing may stick out of the form on the right (text fields scroll inside themselves).
		for (const el of form.querySelectorAll('*')) {
			const r = el.getBoundingClientRect();
			if (r.width && r.right > right)
				bad.push(`${name(el)}: right edge ${Math.round(r.right)} > form ${Math.round(right)}`);
		}
		return bad;
	});
}

for (const width of [1280, 390]) {
	test(`agent profile form: nothing overflows at ${width}px (help text wraps)`, async ({
		page
	}) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');
		await page.goto('/agents');
		await page.getByRole('button', { name: /Lab tenant/ }).click();
		const form = page.getByRole('region', { name: 'Edit “Lab tenant”' });
		await expect(form.getByLabel('Tenant')).toHaveValue('lab.example.com');
		// Help texts are there (and long ones too: the command placeholders, the Markdown hint).
		await expect(form.locator('.help').first()).toBeVisible();
		expect(await form.locator('.help').count()).toBeGreaterThan(5);
		expect(await overflowing(form)).toEqual([]);

		// The bug was in how .help lays out (a flex row), shown by a long tenant example: give
		// every help text a long unbreakable value, as copy or user data may, and check again.
		await form.locator('.help').evaluateAll((els) => {
			for (const el of els) {
				const code = document.createElement('code');
				code.className = 'mono';
				code.textContent =
					'dex-0123456789abcdef0123456789abcdef.sip.example.com/very/long/unbroken/value';
				el.append(' e.g. ', code, '.');
			}
		});
		expect(await overflowing(form)).toEqual([]);

		// The new-profile form has the same fields, empty.
		await page.getByRole('button', { name: 'New profile' }).click();
		const fresh = page.getByRole('region', { name: 'New profile' });
		await expect(fresh.getByLabel('Profile name')).toBeVisible();
		expect(await overflowing(fresh)).toEqual([]);
	});
}
