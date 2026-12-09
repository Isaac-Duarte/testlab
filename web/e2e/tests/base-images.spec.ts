// Base images made from machines (WP-21): Make base image… on the machine page, the
// "Made from machines" section on Images, and starting from one in New machine.
import type { Page } from '@playwright/test';
import {
	expect,
	expectNoOverflow,
	loginAs,
	resetFixture,
	test,
	WIDTHS,
	type Seeded
} from '../support';

const toast = (page: Page, title: string) =>
	page.getByRole('region', { name: 'Notifications' }).getByText(title, { exact: true });

async function open(page: Page, seeded: Seeded, name: string) {
	await page.goto(`/machines/${seeded.machines[name]}`);
	await expect(page.getByRole('heading', { level: 1, name })).toBeVisible();
}

let ids: Seeded;
test.beforeEach(async ({ request }) => {
	ids = await resetFixture(request, 'base-images');
});

test('the owner makes a base image from a running Windows machine', async ({ page }) => {
	await loginAs(page, 'member');
	await open(page, ids, 'max-win');
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: /Make base image…/ }).click();

	const dialog = page.getByRole('dialog', { name: 'Make a base image from max-win' });
	await expect(dialog).toBeVisible();
	// Says what happens to the machine, how long and what it costs.
	await expect(
		dialog.getByText('Takes a safety snapshot of max-win, including what’s running.')
	).toBeVisible();
	await expect(dialog.getByText(/Puts max-win back exactly as it was \(running\)/)).toBeVisible();
	await expect(dialog.getByText(/Takes about 15 min, longer on a busy host\./)).toBeVisible();
	await dialog.getByLabel('Image name').fill('Win11 e2e image');
	await dialog.getByLabel(/Description/).fill('Made by the browser test.');
	await dialog.getByRole('button', { name: 'Make base image' }).click();
	await expect(dialog).toBeHidden();

	await expect(toast(page, 'Base image “Win11 e2e image” is ready')).toBeVisible({
		timeout: 20_000
	});
	await expect(page.getByRole('main').getByText('Status: Running', { exact: true })).toBeVisible();

	await page.goto('/images');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await expect(made.getByText('Win11 e2e image', { exact: true })).toBeVisible();
	await expect(made.getByText('Made by the browser test.')).toBeVisible();
	// Not mixed into the catalog files.
	await expect(page.getByRole('table').getByText('Win11 e2e image')).toHaveCount(0);
});

test('a name already in use is refused in the dialog', async ({ page }) => {
	await loginAs(page, 'member');
	await open(page, ids, 'max-win');
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: /Make base image…/ }).click();
	const dialog = page.getByRole('dialog', { name: 'Make a base image from max-win' });
	await dialog.getByLabel('Image name').fill('win11 WITH office');
	await dialog.getByRole('button', { name: 'Make base image' }).click();
	await expect(dialog.getByRole('alert').or(dialog.locator('.note.bad'))).toContainText(/already/i);
});

test('only Windows machines of yours offer Make base image', async ({ page }) => {
	await loginAs(page, 'member');
	await open(page, ids, 'max-server');
	await page.getByRole('button', { name: 'More actions' }).click();
	await expect(page.getByRole('menuitem', { name: /Restart/ })).toBeVisible();
	await expect(page.getByRole('menuitem', { name: /Make base image/ })).toHaveCount(0);
	await page.keyboard.press('Escape');

	// Someone else's machine: not even the menu item (olga can't manage it).
	await loginAs(page, 'olga');
	await page.goto(`/machines/${ids.machines['max-win']}`);
	await expect(page.getByText(/Not shared\. Only Max and admins/)).toBeVisible();
	await expect(page.getByRole('button', { name: 'More actions' })).toHaveCount(0);
});

test('the Agent tab explains Start on first boot and links to Make base image', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-win']}?tab=agent`);
	const group = page.getByRole('group', { name: 'For a base image' });
	await expect(group.getByRole('checkbox', { name: /Start on first boot/ })).toBeVisible();
	await expect(group.getByText(/registers as its own device on its first boot/)).toBeVisible();
	await group.getByRole('button', { name: 'Make base image…' }).click();
	await expect(page.getByRole('dialog', { name: 'Make a base image from max-win' })).toBeVisible();
});

test('images: the creator edits their own, others only see it', async ({ page }) => {
	await loginAs(page, 'member');
	await page.goto('/images');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await expect(made.getByText('Win11 with Office', { exact: true })).toBeVisible();
	await expect(made.getByText(/from max-win, by Max Member/)).toBeVisible();
	await expect(made.getByText(/ControlUp agent 9\.1\.0\.517/)).toBeVisible();
	// The admin's image: no edit or delete for a member.
	await expect(made.getByRole('button', { name: 'Edit Win11 dev tools' })).toHaveCount(0);

	await made.getByRole('button', { name: 'Edit Win11 with Office' }).click();
	const dialog = page.getByRole('dialog', { name: 'Edit Win11 with Office' });
	await dialog.getByLabel('Name').fill('Win11 Office 2024');
	await dialog.getByRole('button', { name: 'Save' }).click();
	await expect(dialog).toBeHidden();
	await expect(made.getByText('Win11 Office 2024', { exact: true })).toBeVisible();

	await made.getByRole('button', { name: /^Delete Win11 Office 2024/ }).click();
	await page.getByRole('alertdialog').getByRole('button', { name: 'Delete it' }).click();
	await expect(made.getByText('Win11 Office 2024', { exact: true })).toHaveCount(0);
});

test('new machine from a base image made from a machine', async ({ page }) => {
	await loginAs(page, 'olga');
	await page.goto('/machines/new');
	await page.getByRole('radio', { name: /^Windows 11/ }).click();
	const from = page.getByRole('radiogroup', { name: 'Start from' });
	await expect(from.getByRole('radio', { name: /^Fresh Windows 11/ })).toBeChecked();
	await from.getByRole('radio', { name: /^Win11 with Office/ }).click();
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: 'Next: agent' }).click();
	await expect(page.getByText(/already has the ControlUp agent/)).toBeVisible();
	await expect(page.getByRole('radio', { name: /^No agent/ })).toBeChecked();
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await expect(
		page.getByText('Windows 11, from the base image Win11 with Office').first()
	).toBeVisible();
	await page.getByRole('button', { name: 'Create machine' }).click();
	await expect(page.getByText(/It’s (on its way|ready to use)\./)).toBeVisible({ timeout: 10_000 });

	// The image is in use now: it can't be deleted.
	await loginAs(page, 'member');
	await page.goto('/images');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await expect(made.getByText('Used by 1 machine')).toBeVisible();
});

test('New machine from it opens the wizard with the image picked', async ({ page }) => {
	await loginAs(page, 'olga');
	await page.goto('/images');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await made
		.getByRole('listitem')
		.filter({ hasText: 'Win11 dev tools' })
		.getByRole('link', { name: 'New machine from it' })
		.click();
	await expect(page.getByRole('heading', { level: 1, name: 'New machine' })).toBeVisible();
	await expect(page.getByRole('radio', { name: /^Windows 11/ })).toBeChecked();
	await expect(
		page
			.getByRole('radiogroup', { name: 'Start from' })
			.getByRole('radio', { name: /^Win11 dev tools/ })
	).toBeChecked();
});

for (const width of WIDTHS) {
	test(`nothing overflows at ${width}px: Images, Make base image dialog, New machine with a base image`, async ({
		page
	}) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'member');
		await page.goto('/images');
		await expect(
			page
				.getByRole('region', { name: 'Made from machines' })
				.getByText('Win11 with Office', { exact: true })
		).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));

		await open(page, ids, 'max-win');
		await page.getByRole('button', { name: 'More actions' }).click();
		await page.getByRole('menuitem', { name: /Make base image…/ }).click();
		const dialog = page.getByRole('dialog', { name: 'Make a base image from max-win' });
		await expect(dialog).toBeVisible();
		await expectNoOverflow(page, dialog);
		await dialog.getByRole('button', { name: 'Cancel' }).click();

		await page.goto(`/machines/${ids.machines['max-win']}?tab=agent`);
		await expect(page.getByRole('group', { name: 'For a base image' })).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));

		await page.goto('/machines/new');
		await page.getByRole('radio', { name: /^Windows 11/ }).click();
		await page
			.getByRole('radiogroup', { name: 'Start from' })
			.getByRole('radio', { name: /^Win11 with Office/ })
			.click();
		await expectNoOverflow(page, page.getByRole('main'));
		await page.getByRole('button', { name: 'Next: size' }).click();
		await page.getByRole('button', { name: 'Next: agent' }).click();
		await page.getByRole('button', { name: 'Next: review and name' }).click();
		await expect(
			page.getByText('Windows 11, from the base image Win11 with Office').first()
		).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));
	});
}
