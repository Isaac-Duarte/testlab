// The first-login tour: once per person, skippable, keyboard and phone friendly,
// restartable from Help, and never in the way when the API fails.
import AxeBuilder from '@axe-core/playwright';
import { expect, loginAs, resetFixture, showTour, test, USERS } from '../support';

const TOUR = { name: /Welcome to Testlab|Machines|New machine|On a machine’s page|Help/ };

test('a new person gets the tour once; finishing it is remembered', async ({
	page,
	request,
	pageAs
}) => {
	await showTour(request, 'member');
	await loginAs(page, 'member');
	await page.goto('/');
	const dialog = page.getByRole('dialog', { name: 'Welcome to Testlab' });
	await expect(dialog).toBeVisible();
	await expect(dialog.getByText('Step 1 of 5', { exact: true })).toBeVisible();
	// Focus starts on Next, inside the dialog.
	await expect(dialog.getByRole('button', { name: 'Next' })).toBeFocused();

	for (const title of ['Machines', 'New machine', 'On a machine’s page', 'Help']) {
		await page.getByRole('dialog').getByRole('button', { name: 'Next' }).click();
		await expect(page.getByRole('dialog', { name: title })).toBeVisible();
	}
	await expect(page.getByRole('dialog').getByText('Step 5 of 5', { exact: true })).toBeVisible();
	await page.getByRole('dialog').getByRole('button', { name: 'Done' }).click();
	await expect(page.getByRole('dialog')).toHaveCount(0);
	// The dimming goes with it (a layout check, so by class).
	await expect(page.locator('.tour-dim')).toHaveCount(0);

	await expect
		.poll(async () => {
			const res = await request.get('/api/me/tour', {
				headers: { 'x-testlab-test-user': USERS.member }
			});
			return ((await res.json()) as { seen: boolean }).seen;
		})
		.toBe(true);
	// Another browser (no session memory): the server remembers.
	const other = await pageAs('member');
	const asked = other.waitForResponse('**/api/me/tour');
	await other.goto('/');
	expect(((await (await asked).json()) as { seen: boolean }).seen).toBe(true);
	await other.waitForTimeout(300);
	await expect(other.getByRole('dialog')).toHaveCount(0);
});

test('fixtures mark the tour as seen, so other tests never see it', async ({ page }) => {
	await loginAs(page, 'admin');
	const asked = page.waitForResponse('**/api/me/tour');
	await page.goto('/');
	expect(((await (await asked).json()) as { seen: boolean }).seen).toBe(true);
	await expect(page.getByRole('heading', { name: 'Machines', level: 1 })).toBeVisible();
	await page.waitForTimeout(300);
	await expect(page.getByRole('dialog')).toHaveCount(0);
});

test('keyboard: focus stays in the tour, Escape skips it for good', async ({ page, request }) => {
	await showTour(request, 'member');
	await loginAs(page, 'member');
	await page.goto('/');
	const dialog = page.getByRole('dialog', TOUR);
	await expect(dialog).toBeVisible();
	await page.keyboard.press('Enter'); // Next
	await expect(page.getByRole('dialog', { name: 'Machines' })).toBeVisible();
	// Tab cycles through the tour's buttons only.
	for (let i = 0; i < 6; i++) {
		await page.keyboard.press('Tab');
		const inside = await dialog.evaluate((d) => d.contains(document.activeElement));
		expect(inside).toBe(true);
	}
	await page.keyboard.press('Escape');
	await expect(page.getByRole('dialog')).toHaveCount(0);
	await expect
		.poll(async () => {
			const res = await request.get('/api/me/tour', {
				headers: { 'x-testlab-test-user': USERS.member }
			});
			return ((await res.json()) as { seen: boolean }).seen;
		})
		.toBe(true);
});

test('Skip tour ends it; Help restarts it', async ({ page, request }) => {
	await showTour(request, 'member');
	await loginAs(page, 'member');
	await page.goto('/');
	await page.getByRole('dialog', TOUR).getByRole('button', { name: 'Skip tour' }).click();
	await expect(page.getByRole('dialog')).toHaveCount(0);

	await page.goto('/help');
	await page.getByRole('button', { name: 'Take the tour again' }).click();
	await expect(page.getByRole('dialog', { name: 'Welcome to Testlab' })).toBeVisible();
	await page.getByRole('dialog').getByRole('button', { name: 'Next' }).click();
	// Points at the Machines link in the sidebar.
	await expect(page.getByRole('dialog', { name: 'Machines' })).toBeVisible();
	await page.getByRole('dialog').getByRole('button', { name: 'Back' }).click();
	await expect(page.getByRole('dialog', { name: 'Welcome to Testlab' })).toBeVisible();
});

test('fits a phone, has no axe violations, and sits next to what it points at on desktop', async ({
	page,
	request
}) => {
	await showTour(request, 'member');
	await loginAs(page, 'member');
	await page.setViewportSize({ width: 390, height: 844 });
	await page.goto('/');
	const dialog = page.getByRole('dialog', TOUR);
	await expect(dialog).toBeVisible();
	for (let step = 0; step < 5; step++) {
		const box = (await dialog.boundingBox())!;
		expect(box.x).toBeGreaterThanOrEqual(0);
		expect(box.x + box.width).toBeLessThanOrEqual(390);
		expect(box.y + box.height).toBeLessThanOrEqual(844);
		const r = await new AxeBuilder({ page })
			.withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'])
			.include('[role=dialog]')
			.analyze();
		expect(
			r.violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(', ')}`)
		).toEqual([]);
		if (step < 4) await dialog.getByRole('button', { name: 'Next' }).click();
	}

	// Desktop: the New machine step sits beside or below the New machine button.
	await page.setViewportSize({ width: 1280, height: 800 });
	await dialog.getByRole('button', { name: 'Back' }).click();
	await dialog.getByRole('button', { name: 'Back' }).click();
	await expect(page.getByRole('dialog', { name: 'New machine' })).toBeVisible();
	const btn = (await page
		.getByRole('main')
		.getByRole('link', { name: 'New machine' })
		.boundingBox())!;
	await expect
		.poll(async () => {
			const d = (await dialog.boundingBox())!;
			const beside =
				d.x >= btn.x + btn.width || d.y >= btn.y + btn.height || d.y + d.height <= btn.y;
			const overlaps = !(
				d.x >= btn.x + btn.width ||
				d.x + d.width <= btn.x ||
				d.y >= btn.y + btn.height ||
				d.y + d.height <= btn.y
			);
			return beside && !overlaps;
		})
		.toBe(true);
});

test('a failing tour API never blocks the app', async ({ page, request }) => {
	await showTour(request, 'member');
	await loginAs(page, 'member');
	await page.route('**/api/me/tour', (route) =>
		route.fulfill({ status: 500, body: '{"code":"internal","message":"boom"}' })
	);
	const asked = page.waitForResponse('**/api/me/tour');
	await page.goto('/');
	await asked;
	await expect(page.getByRole('heading', { name: 'Machines', level: 1 })).toBeVisible();
	await page.waitForTimeout(300);
	await expect(page.getByRole('dialog')).toHaveCount(0);
	await page.getByRole('link', { name: 'New machine' }).first().click();
	await expect(page).toHaveURL(/\/machines\/new/);
});

test('saving "seen" can fail without blocking: the tour still closes', async ({
	page,
	request
}) => {
	await showTour(request, 'member');
	await loginAs(page, 'member');
	await page.route('**/api/me/tour', (route) =>
		route.request().method() === 'PUT'
			? route.fulfill({ status: 500, body: '{"code":"internal","message":"boom"}' })
			: route.continue()
	);
	await page.goto('/');
	await page.getByRole('dialog', TOUR).getByRole('button', { name: 'Skip tour' }).click();
	await expect(page.getByRole('dialog')).toHaveCount(0);
	// Not shown again in this tab, even though the server didn't save it.
	await page.goto('/help');
	await page.goto('/');
	await expect(page.getByRole('heading', { name: 'Machines', level: 1 })).toBeVisible();
	await page.waitForTimeout(300);
	await expect(page.getByRole('dialog')).toHaveCount(0);
});

test('tour: the count matches, an admin with no image is sent to Images, the preview isn’t buttons', async ({
	page,
	request
}) => {
	await resetFixture(request, 'empty');
	await showTour(request, 'admin');
	await loginAs(page, 'admin');
	await page.goto('/');
	const first = page.getByRole('dialog', { name: 'Welcome to Testlab' });
	await expect(first).toContainText('Five short steps');
	await expect(first.getByText('Step 1 of 5', { exact: true })).toBeVisible();
	await first.getByRole('button', { name: 'Next' }).click();
	await page.getByRole('dialog').getByRole('button', { name: 'Next' }).click();
	const setup = page.getByRole('dialog', { name: 'Set up a base image' });
	await expect(setup).toContainText('On Images, download Ubuntu Server');
	// It points at Images in the navigation (the ring sits on it).
	const ring = await page.locator('.tour-dim.spot').boundingBox();
	const images = await page
		.getByRole('complementary', { name: 'Testlab navigation' })
		.getByRole('link', { name: 'Images' })
		.boundingBox();
	expect(ring).not.toBeNull();
	expect(Math.abs(ring!.y - images!.y)).toBeLessThan(10);
	await setup.getByRole('button', { name: 'Next' }).click();
	const art = page.getByRole('dialog', { name: 'On a machine’s page' });
	await expect(art.getByText('The buttons, as they look on a machine’s page')).toBeVisible();
	// Only the tour's own buttons are buttons.
	await expect(
		art.locator('.btn').filter({ hasText: /Open desktop|Take snapshot|Reset to clean/ })
	).toHaveCount(0);
	const r = await new AxeBuilder({ page })
		.withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'])
		.analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);
});
