// Base images made from machines: Make base image… on the machine page, the
// "Made from machines" section on Images, and starting from one in New machine.
import AxeBuilder from '@axe-core/playwright';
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

	await page.goto('/images?tab=custom');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await expect(made.getByText('Win11 e2e image', { exact: true })).toBeVisible();
	await expect(made.getByText('Made by the browser test.')).toBeVisible();
	// Not mixed into the catalog files.
	await page.getByRole('tab', { name: /^Library files/ }).click();
	await expect(
		page.getByRole('table', { name: 'Files in the library' }).getByText('Win11 e2e image')
	).toHaveCount(0);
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

test('the owner makes a base image from a running Linux machine', async ({ page }) => {
	await loginAs(page, 'member');
	await open(page, ids, 'max-server');
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: /Make base image…/ }).click();

	const dialog = page.getByRole('dialog', { name: 'Make a base image from max-server' });
	await expect(dialog).toBeVisible();
	await expect(
		dialog.getByText('Takes a safety snapshot of max-server, including what’s running.')
	).toBeVisible();
	await expect(dialog.getByText(/Generalizes Linux with cloud-init/)).toBeVisible();
	await expect(dialog.getByText(/Installed packages, files and settings stay\./)).toBeVisible();
	await expect(
		dialog.getByText(/Puts max-server back exactly as it was \(running\)/)
	).toBeVisible();
	await expect(dialog.getByText(/Takes about 3 min, longer on a busy host\./)).toBeVisible();
	await dialog.getByLabel('Image name').fill('Ubuntu e2e image');
	await dialog.getByLabel(/Description/).fill('Docker and test tools.');
	await dialog.getByRole('button', { name: 'Make base image' }).click();
	await expect(dialog).toBeHidden();

	await expect(toast(page, 'Base image “Ubuntu e2e image” is ready')).toBeVisible({
		timeout: 20_000
	});
	await expect(page.getByRole('main').getByText('Status: Running', { exact: true })).toBeVisible();

	await page.goto('/images?tab=custom');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await expect(made.getByText('Ubuntu e2e image', { exact: true })).toBeVisible();
	await expect(made.getByText('Docker and test tools.')).toBeVisible();

	await page.goto('/machines/new?os=ubuntu-24.04-server');
	await expect(
		page
			.getByRole('radiogroup', { name: 'Start from' })
			.getByRole('radio', { name: /^Ubuntu e2e image/ })
	).toBeVisible();
});

test('managed Windows and Linux machines of yours offer Make base image; imported and others’ don’t', async ({
	page
}) => {
	await loginAs(page, 'member');
	for (const name of ['max-win', 'max-server']) {
		await open(page, ids, name);
		await page.getByRole('button', { name: 'More actions' }).click();
		await expect(page.getByRole('menuitem', { name: /Make base image…/ })).toBeVisible();
		await page.keyboard.press('Escape');
	}

	// Imported machine: does not offer Make base image.
	await open(page, ids, 'max-imported');
	await page.getByRole('button', { name: 'More actions' }).click();
	await expect(page.getByRole('menuitem', { name: /Make base image/ })).toHaveCount(0);
	await page.keyboard.press('Escape');

	// Someone else's private machine: access is denied (olga can't view or manage it).
	await loginAs(page, 'olga');
	await page.goto(`/machines/${ids.machines['max-win']}`);
	await expect(page.getByRole('alert')).toContainText("You don't have access to this machine");
	await expect(page.getByRole('button', { name: 'More actions' })).toHaveCount(0);
});

test('the Software tab renders cleanly and offers Make base image via More actions', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-win']}?tab=software`);
	await expect(page.getByRole('tabpanel', { name: 'Software' })).toBeVisible();
	await expect(page.getByRole('heading', { name: 'Software packs' })).toBeVisible();
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: /Make base image…/ }).click();
	await expect(page.getByRole('dialog', { name: 'Make a base image from max-win' })).toBeVisible();
});

test('images: the creator edits their own, others only see it', async ({ page }) => {
	await loginAs(page, 'member');
	await page.goto('/images?tab=custom');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await expect(made.getByText('Win11 with Office', { exact: true })).toBeVisible();
	await expect(made.getByText(/from max-win, by Max Member/)).toBeVisible();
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
	await page.getByRole('button', { name: 'Next: software' }).click();
	await expect(page.getByRole('heading', { name: 'Software packs' })).toBeVisible();
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await expect(
		page.getByText('Windows 11, from the base image Win11 with Office').first()
	).toBeVisible();
	await page.getByRole('button', { name: 'Create machine' }).click();
	await expect(page.getByText(/It’s (on its way|ready to use)\./)).toBeVisible({ timeout: 10_000 });

	// The image is in use now: it can't be deleted.
	await loginAs(page, 'member');
	await page.goto('/images?tab=custom');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await expect(made.getByText('Used by 1 machine')).toBeVisible();
});

test('New machine from it opens the wizard with the image picked', async ({ page }) => {
	await loginAs(page, 'olga');
	await page.goto('/images?tab=custom');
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
		await page.goto('/images?tab=custom');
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

		await page.goto(`/machines/${ids.machines['max-win']}?tab=software`);
		await expect(page.getByRole('tabpanel', { name: 'Software' })).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));

		await page.goto('/machines/new');
		await page.getByRole('radio', { name: /^Windows 11/ }).click();
		await page
			.getByRole('radiogroup', { name: 'Start from' })
			.getByRole('radio', { name: /^Win11 with Office/ })
			.click();
		await expectNoOverflow(page, page.getByRole('main'));
		await page.getByRole('button', { name: 'Next: size' }).click();
		await page.getByRole('button', { name: 'Next: software' }).click();
		await page.getByRole('button', { name: 'Next: review and name' }).click();
		await expect(
			page.getByText('Windows 11, from the base image Win11 with Office').first()
		).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));
	});
}

test.describe('custom base images and software tab accessibility', () => {
	const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

	async function noAxeViolations(page: Page) {
		const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
		expect(
			r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))
		).toEqual([]);
	}

	let stateIds: Seeded;
	test.beforeEach(async ({ request }) => {
		stateIds = await resetFixture(request, 'machine-states');
	});

	test('custom base images list cleanly and legacy ?tab=agent maps to Software tab', async ({
		page
	}) => {
		await loginAs(page, 'member');
		await page.goto('/images?tab=custom');
		const made = page.getByRole('region', { name: 'Made from machines' });
		await expect(made.getByText('Win11 first boot', { exact: true })).toBeVisible();
		await expect(made.getByText('Win11 registered', { exact: true })).toBeVisible();
		await noAxeViolations(page);

		await page.goto(`/machines/${stateIds.machines['max-win']}?tab=agent`);
		await expect(page.getByRole('tab', { name: /^Software/ })).toHaveAttribute(
			'aria-selected',
			'true'
		);
		await expect(page.getByRole('tabpanel', { name: 'Software' })).toBeVisible();
		await noAxeViolations(page);
	});
});
