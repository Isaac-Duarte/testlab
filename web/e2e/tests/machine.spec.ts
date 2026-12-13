// Machine page: start, stop, snapshot, reset to clean, share, delete.
import { expect, loginAs, test, type Seeded } from '../support';
import type { Page } from '@playwright/test';

async function open(page: Page, seeded: Seeded, name: string) {
	await page.goto(`/machines/${seeded.machines[name]}`);
	await expect(page.getByRole('heading', { level: 1, name })).toBeVisible();
}

const status = (page: Page, label: string) =>
	page.getByRole('main').getByText(`Status: ${label}`, { exact: true });
const toast = (page: Page, title: string) =>
	page.getByRole('region', { name: 'Notifications' }).getByText(title, { exact: true });

test('start and stop', async ({ page, seeded }) => {
	await loginAs(page, 'member');
	await open(page, seeded, 'max-stopped');
	await expect(status(page, 'Stopped')).toBeVisible();

	await page.getByRole('button', { name: 'Start' }).click();
	// Visibly busy first, then running.
	await expect(
		page.getByRole('main').getByRole('status').filter({ hasText: 'Safe to leave this page.' })
	).toBeVisible();
	await expect(status(page, 'Running')).toBeVisible({ timeout: 10_000 });
	await expect(toast(page, 'max-stopped is running')).toBeVisible();

	await page.getByRole('button', { name: 'Stop', exact: true }).click();
	await expect(status(page, 'Stopped')).toBeVisible({ timeout: 10_000 });
	await expect(toast(page, 'max-stopped is stopped')).toBeVisible();
	await expect(page.getByRole('button', { name: 'Start' })).toBeEnabled();
});

test('clean says the agent is in it when the base image brought it', async ({ page, seeded }) => {
	// Fake mode can't finish a Windows clone from a base image (the guest never reports its
	// new name), so labd's answer for such a machine is stubbed; labd's side is covered
	// by its integration test for cloning a base image with baked-in packs.
	await page.route('**/api/machines/*/snapshots', async (route) => {
		const r = await route.fetch();
		const body = (await r.json()) as Array<Record<string, unknown>>;
		const snapshots = body.map((s) =>
			s.name === 'clean' ? { ...s, clean_packs: ['demo-pack'] } : s
		);
		await route.fulfill({ response: r, json: snapshots });
	});
	await loginAs(page, 'admin');
	await open(page, seeded, 'ada-server');
	await page.getByRole('tab', { name: /Snapshots/ }).click();
	await expect(
		page
			.getByRole('tabpanel')
			.getByText(
				'Clean is the machine right after setup, with the software baked into its base image, before later changes.'
			)
	).toBeVisible();
});

test('take a snapshot', async ({ page, seeded }) => {
	await loginAs(page, 'admin');
	await open(page, seeded, 'ada-server');
	await page.getByRole('button', { name: 'Take snapshot' }).first().click();
	await expect(page.getByRole('tab', { name: /Snapshots/ })).toHaveAttribute(
		'aria-selected',
		'true'
	);
	const name = page.getByLabel('Name');
	await expect(name).toHaveValue('before-change');
	// No snapshots timed on this host yet: shows the typical figure, with the caveat.
	await expect(
		page.getByText('Takes about 20 s, longer on a busy host. The machine keeps running.')
	).toBeVisible();
	await name.fill('e2e-snap');
	await page.getByLabel(/What’s about to change/).fill('Before the e2e test');
	await page.getByRole('button', { name: 'Save snapshot' }).click();
	await expect(toast(page, 'Snapshot “e2e-snap” saved')).toBeVisible({ timeout: 10_000 });
	const panel = page.getByRole('tabpanel');
	await expect(panel.getByText('e2e-snap', { exact: true })).toBeVisible();
	await expect(panel.getByText('Before the e2e test')).toBeVisible();
	await expect(page.getByRole('tab', { name: /Snapshots/ })).toContainText('3');
});

test('reset to clean asks first, then keeps the current state as a snapshot', async ({
	page,
	seeded
}) => {
	await loginAs(page, 'admin');
	await open(page, seeded, 'ada-server');
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: 'Reset to clean…' }).click();

	const dialog = page.getByRole('alertdialog', { name: 'Reset ada-server to clean?' });
	await expect(dialog).toBeVisible();
	await expect(
		dialog.getByRole('checkbox', { name: /Snapshot the current state first/ })
	).toBeChecked();
	// Changing your mind changes nothing.
	await dialog.getByRole('button', { name: 'Cancel' }).click();
	await expect(dialog).toBeHidden();

	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: 'Reset to clean…' }).click();
	await dialog.getByRole('button', { name: 'Reset to clean' }).click();
	await expect(toast(page, 'ada-server is clean again')).toBeVisible({ timeout: 15_000 });

	await page.getByRole('tab', { name: /Snapshots/ }).click();
	const panel = page.getByRole('tabpanel');
	await expect(panel.getByText(/^before-reset/)).toBeVisible();
	await expect(panel.getByText('Started from “clean”.', { exact: false })).toBeVisible();
});

test('share and stop sharing', async ({ page, seeded }) => {
	await loginAs(page, 'admin');
	await open(page, seeded, 'ada-server');
	// Details Visibility row reflects whether the machine is shared with everyone or private.
	const everyoneLine = page.getByRole('definition').filter({ hasText: 'Everyone' });
	const privateLine = page.getByRole('definition').filter({ hasText: 'Private' });
	await expect(everyoneLine).toHaveCount(0);
	await expect(privateLine).toBeVisible();

	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: 'Share', exact: true }).click();
	await expect(toast(page, 'ada-server is shared')).toBeVisible();
	await expect(everyoneLine).toBeVisible();

	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: /Stop sharing/ }).click();
	await expect(toast(page, 'ada-server is no longer shared')).toBeVisible();
	await expect(everyoneLine).toHaveCount(0);
	await expect(privateLine).toBeVisible();
});

test('delete needs the name typed exactly', async ({ page, seeded }) => {
	await loginAs(page, 'admin');
	await open(page, seeded, 'ada-server');
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: 'Delete machine…' }).click();

	const dialog = page.getByRole('alertdialog', { name: 'Delete ada-server?' });
	await expect(dialog).toBeVisible();
	const del = dialog.getByRole('button', { name: 'Delete machine' });
	const field = dialog.getByLabel('Type ada-server to confirm');
	await expect(field).toBeFocused();
	await expect(del).toBeDisabled();
	await field.fill('ada-serv');
	await expect(del).toBeDisabled();
	await field.fill('ada-server2');
	await expect(dialog.getByText('Doesn’t match the machine name.')).toBeVisible();
	await expect(del).toBeDisabled();
	await field.fill('ada-server');
	await expect(dialog.getByText('Name matches.')).toBeVisible();
	await del.click();

	await expect(page).toHaveURL('/');
	await expect(toast(page, 'ada-server was deleted')).toBeVisible({ timeout: 10_000 });
	await expect(page.getByRole('main').getByRole('link', { name: 'ada-server' })).toHaveCount(0);
});

test('snapshots: authors by name, the Now row says it once', async ({ page, seeded }) => {
	await loginAs(page, 'admin');
	await page.goto(`/machines/${seeded.machines['max-server']}`);
	await page.getByRole('tab', { name: /Snapshots/ }).click();
	const panel = page.getByRole('tabpanel');
	await expect(panel.getByText(/by Max Member/).first()).toBeVisible();
	await expect(panel).not.toContainText('by member@');
	await expect(panel.getByText('The machine as it is right now')).toHaveCount(1);
	await expect(panel).not.toContainText('agent-installed');
});

test('a member who can’t go back isn’t told what going back does', async ({ page, seeded }) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['olga-shared']}`);
	await page.getByRole('tab', { name: /Snapshots/ }).click();
	const panel = page.getByRole('tabpanel');
	await expect(
		panel.getByText(
			'You can take snapshots. Going back and deleting are limited to the owner and admins.'
		)
	).toBeVisible();
	await expect(panel.getByRole('heading', { name: 'What “go back” does' })).toHaveCount(0);

	// The owner still gets it.
	await page.goto(`/machines/${seeded.machines['max-server']}`);
	await page.getByRole('tab', { name: /Snapshots/ }).click();
	await expect(
		page.getByRole('tabpanel').getByRole('heading', { name: 'What “go back” does' })
	).toBeVisible();
});

test('rename a machine validates, checks duplicates, and updates detail and list', async ({
	page,
	seeded
}) => {
	await loginAs(page, 'member');
	await open(page, seeded, 'max-stopped');

	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: 'Rename…' }).click();

	const dialog = page.getByRole('dialog', { name: 'Rename max-stopped' });
	await expect(dialog).toBeVisible();
	const field = dialog.getByLabel('Machine name');
	const save = dialog.getByRole('button', { name: 'Rename', exact: true });
	await expect(field).toHaveValue('max-stopped');
	await expect(save).toBeDisabled();

	// Invalid characters show inline guidance and suggestion.
	await field.fill('bad name!');
	await expect(dialog.getByText(/Use letters, numbers, dots, dashes or underscores/)).toBeVisible();
	await expect(save).toBeDisabled();

	// Case-insensitive duplicate against another machine owned by the same user is rejected.
	await field.fill('MAX-SERVER');
	await expect(dialog.getByText(/You already have a machine named “MAX-SERVER”/)).toBeVisible();
	await expect(save).toBeDisabled();

	// Valid new name submits and updates heading, breadcrumb, toast, and list.
	await field.fill('max-renamed');
	await expect(save).toBeEnabled();
	await save.click();

	await expect(dialog).toBeHidden();
	await expect(toast(page, 'Renamed to max-renamed')).toBeVisible();
	await expect(page.getByRole('heading', { level: 1, name: 'max-renamed' })).toBeVisible();
	await expect(
		page.getByRole('navigation', { name: 'Breadcrumb' }).getByText('max-renamed', { exact: true })
	).toBeVisible();

	await page.goto('/');
	await expect(page.getByRole('main').getByRole('link', { name: 'max-renamed' })).toBeVisible();
	await expect(page.getByRole('main').getByRole('link', { name: 'max-stopped' })).toHaveCount(0);

	// Non-owner cannot rename a shared machine.
	await open(page, seeded, 'olga-shared');
	await page.getByRole('button', { name: 'More actions' }).click();
	await expect(page.getByRole('menuitem', { name: 'Rename…' })).toHaveCount(0);
});
