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

	await page.goto('/images');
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

test.describe('first-boot agent and base image registration state', () => {
	const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

	async function noAxeViolations(page: Page) {
		const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
		expect(
			r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))
		).toEqual([]);
	}

	async function baseId(page: Page, name: string): Promise<string> {
		const imgs = (await (await page.request.get('/api/images')).json()) as {
			id: string;
			name: string;
		}[];
		return imgs.find((i) => i.name === name)!.id;
	}

	let stateIds: Seeded;
	test.beforeEach(async ({ request }) => {
		stateIds = await resetFixture(request, 'machine-states');
	});

	test('Restart now asks first and explains the choice; Make base image is the main way on', async ({
		page
	}) => {
		await loginAs(page, 'member');
		await page.goto(`/machines/${stateIds.machines['max-win']}?tab=agent`);
		const panel = page.getByRole('tabpanel', { name: 'Agent' });
		const status = panel.getByRole('status').filter({ hasText: 'Starts on the next restart.' });
		await expect(status).toBeVisible();
		await expect(status).toContainText('For a base image, make it before restarting.');
		const make = status.getByRole('button', { name: 'Make base image…' });
		const restart = status.getByRole('button', { name: 'Restart now…' });
		// Make base image comes first and looks like the main action; Restart is the quiet one.
		const [mb, rb] = [await make.boundingBox(), await restart.boundingBox()];
		expect(mb!.x).toBeLessThan(rb!.x);
		await expect(make).toHaveClass(/btn-sec/);
		await expect(restart).toHaveClass(/btn-gh/);

		// Changing your mind restarts nothing.
		await restart.click();
		const dialog = page.getByRole('alertdialog', { name: 'Restart max-win now?' });
		await expect(dialog).toContainText(
			'Restarting starts the agent, which registers this machine with ControlUp as a device.'
		);
		await expect(dialog).toContainText('Make it first, without restarting.');
		await noAxeViolations(page);
		await dialog.getByRole('button', { name: 'Cancel' }).click();
		await expect(dialog).toBeHidden();
		await expect(status).toBeVisible();

		// From the dialog straight to Make base image.
		await restart.click();
		await dialog.getByRole('button', { name: 'Make base image…' }).click();
		await expect(
			page.getByRole('dialog', { name: 'Make a base image from max-win' })
		).toBeVisible();
		await page
			.getByRole('dialog', { name: 'Make a base image from max-win' })
			.getByRole('button', { name: 'Cancel' })
			.click();

		// Restarting on purpose.
		await restart.click();
		await dialog.getByRole('button', { name: 'Restart and register' }).click();
		await expect(toast(page, 'max-win is restarting')).toBeVisible({
			timeout: 10_000
		});
		await page.reload();
		await expect(
			page.getByRole('tabpanel', { name: 'Agent' }).getByText('Starts on the next restart.')
		).toHaveCount(0);
	});

	test('the restart dialog fits a phone', async ({ page }) => {
		await page.setViewportSize({ width: 390, height: 844 });
		await loginAs(page, 'member');
		await page.goto(`/machines/${stateIds.machines['max-win']}?tab=agent`);
		await page.getByRole('button', { name: 'Restart now…' }).click();
		const dialog = page.getByRole('alertdialog', { name: 'Restart max-win now?' });
		await expect(dialog).toBeVisible();
		await expectNoOverflow(page, dialog);
		await noAxeViolations(page);
	});

	test('base images say whether their agent starts on first boot; the wizard warns when it doesn’t', async ({
		page
	}) => {
		await loginAs(page, 'member');
		await page.goto('/images');
		const made = page.getByRole('region', { name: 'Made from machines' });
		const row = (name: string) =>
			made.getByRole('listitem').filter({ has: page.getByText(name, { exact: true }) });
		await expect(row('Win11 first boot')).toContainText(
			'ControlUp agent 2.18.1 (starts on first boot)'
		);
		await expect(row('Win11 registered')).toContainText(
			'ControlUp agent 2.18.1 (already started on max-win)'
		);
		await expect(row('Win11 registered')).not.toContainText('starts on first boot');

		// An admin (no quota; Max already runs 3) starts a machine from it.
		await loginAs(page, 'admin');
		await page.goto(`/machines/new?base=${await baseId(page, 'Win11 registered')}`);
		await page.getByRole('button', { name: 'Next: size' }).click();
		await page.getByRole('button', { name: 'Next: agent' }).click();
		await expect(
			page.getByRole('note').filter({ hasText: 'had already started on max-win' })
		).toContainText('It may not register as a new device.');
	});

	test('the Agent tab: checkbox beside its label, no “Agent profile: None”, short install message', async ({
		page
	}) => {
		await loginAs(page, 'member');
		await page.goto(`/machines/${stateIds.machines['max-win-plain']}?tab=agent`);
		const panel = page.getByRole('tabpanel', { name: 'Agent' });
		await expect(panel.getByLabel('Agent profile')).toBeVisible();
		// The picker says which profile; the facts above it don't repeat "None".
		await expect(panel.locator('dl').getByText('Agent profile', { exact: true })).toHaveCount(0);
		// Start on first boot: the box sits on the first line of its label, to its left.
		const box = await panel.getByRole('checkbox', { name: /Start on first boot/ }).boundingBox();
		const label = await panel.getByText('Start on first boot', { exact: true }).boundingBox();
		expect(box!.x + box!.width).toBeLessThanOrEqual(label!.x);
		expect(Math.abs(box!.y + box!.height / 2 - (label!.y + label!.height / 2))).toBeLessThan(8);

		// An installed agent's message is one short line from what was found.
		// With a profile, the facts name it.
		await page.goto(`/machines/${stateIds.machines['max-win']}?tab=agent`);
		await expect(page.getByRole('tabpanel', { name: 'Agent' }).locator('dl')).toContainText(
			'Lab tenant'
		);
	});
});
