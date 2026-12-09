// Archive and restore (WP-18): the round trip, what a member sees of someone else's archived
// machine, and the archive drive being unplugged or full (fake mode simulates the drive:
// fixture `archive-drive`, `setArchiveDrive`).
import {
	expect,
	expectNoOverflow,
	loginAs,
	resetFixture,
	setArchiveDrive,
	test,
	USERS,
	waitForJobs,
	WIDTHS,
	type Seeded
} from '../support';
import type { APIRequestContext, Page } from '@playwright/test';

let seeded: Seeded;
test.beforeEach(async ({ request }) => {
	seeded = await resetFixture(request, 'archive-drive');
});

const toasts = (page: Page) => page.getByRole('region', { name: 'Notifications' });
const status = (page: Page, label: string) =>
	page.getByRole('main').getByText(`Status: ${label}`, { exact: true });

async function open(page: Page, name: string) {
	await page.goto(`/machines/${seeded.machines[name]}`);
	await expect(page.getByRole('heading', { level: 1, name })).toBeVisible();
}

/** Archive through the API, as its owner, and wait for it. */
async function archiveByApi(request: APIRequestContext, name: string, owner: string) {
	const r = await request.post(`/api/machines/${seeded.machines[name]}/archive`, {
		headers: { 'x-testlab-test-user': owner }
	});
	expect(r.status(), await r.text()).toBe(202);
	await waitForJobs(request);
}

test('archive a running machine, find it under Archived, restore and start it', async ({
	page
}) => {
	await loginAs(page, 'member');
	await open(page, 'max-server');
	await page.getByRole('button', { name: 'Archive…' }).click();

	const dialog = page.getByRole('alertdialog', { name: 'Archive max-server?' });
	await expect(dialog).toContainText('Stops the machine first. Save any open work.');
	await expect(dialog).toContainText('Its snapshot “clean” is folded into the archived disk');
	// The drive is there: no warning.
	await expect(dialog.getByRole('note')).toHaveCount(0);
	await dialog.getByRole('button', { name: 'Keep it on the host' }).click();
	await expect(dialog).toBeHidden();
	await expect(status(page, 'Running')).toBeVisible();

	await page.getByRole('button', { name: 'Archive…' }).click();
	await dialog.getByRole('button', { name: 'Archive machine' }).click();
	await expect(toasts(page).getByText('max-server is archived')).toBeVisible({ timeout: 15_000 });

	// The page becomes the archived view.
	const panel = page.getByRole('region', { name: 'This machine is archived' });
	await expect(panel).toBeVisible();
	// Where it is on the host is for admins only (WP-23).
	await expect(panel.getByText('Where', { exact: true })).toHaveCount(0);
	await expect(panel.getByText('clean', { exact: true })).toBeVisible();
	await expect(page.getByRole('button', { name: 'Start' })).toHaveCount(0);
	await expect(page.getByRole('link', { name: 'Open terminal' })).toHaveCount(0);

	// Machines: listed under Archived, not under Mine.
	await page.goto('/');
	const whose = page.getByRole('group', { name: 'Whose machines' });
	await expect(whose.getByRole('button', { name: /^Archived/ })).toContainText('1');
	await expect(page.getByRole('main').getByRole('link', { name: 'max-server' })).toHaveCount(0);
	await whose.getByRole('button', { name: /^Archived/ }).click();
	await page.getByRole('main').getByRole('link', { name: 'max-server' }).click();

	// Restore, and start it.
	await page
		.getByRole('region', { name: 'This machine is archived' })
		.getByRole('button', { name: 'Restore…' })
		.click();
	const restore = page.getByRole('dialog', { name: 'Restore max-server?' });
	await expect(restore).toContainText(
		'Snapshots aren’t restored; they were folded into the disk when archived.'
	);
	await restore.getByRole('checkbox', { name: /Start it afterwards/ }).check();
	await restore.getByRole('button', { name: 'Restore and start' }).click();
	await expect(toasts(page).getByText('max-server is back and running')).toBeVisible({
		timeout: 15_000
	});
	await expect(status(page, 'Running')).toBeVisible();
	await expect(page.getByRole('region', { name: 'This machine is archived' })).toHaveCount(0);
});

test('a member sees someone else’s archived machine, but can’t restore or delete it', async ({
	page,
	request
}) => {
	await archiveByApi(request, 'olga-shared', USERS.olga);
	await loginAs(page, 'member');
	await open(page, 'olga-shared');
	const panel = page.getByRole('region', { name: 'This machine is archived' });
	await expect(panel).toContainText('doesn’t count toward Olga’s disk quota');
	await expect(
		panel.getByText('Only Olga (the owner) and admins can restore or delete it.')
	).toBeVisible();
	await expect(page.getByRole('main').getByRole('button', { name: /Restore|Delete/ })).toHaveCount(
		0
	);

	// The admin can.
	await loginAs(page, 'admin');
	await page.reload();
	await expect(panel.getByRole('button', { name: 'Restore…' })).toBeEnabled();
	await expect(panel.getByRole('button', { name: 'Delete…' })).toBeEnabled();
});

test('archive drive unplugged: said up front, archiving and restoring refused with the fix', async ({
	page,
	request
}) => {
	await archiveByApi(request, 'max-stopped', USERS.member);
	await setArchiveDrive(request, 'unplugged');
	await loginAs(page, 'member');

	// Archiving another machine: the dialog warns first; labd refuses if you try anyway.
	await open(page, 'max-server');
	await page.getByRole('button', { name: 'Archive…' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Archive max-server?' });
	// A member is told to ask an admin: no host path, no sudo (WP-23).
	await expect(dialog.getByRole('note')).toContainText(
		"The drive for the archive isn't connected. Ask an admin to connect it."
	);
	await expect(dialog).not.toContainText('sudo');
	await dialog.getByRole('button', { name: 'Archive machine' }).click();
	await expect(toasts(page).getByText('Couldn’t archive max-server')).toBeVisible();
	await expect(toasts(page).getByText(/The drive for the archive isn't connected/)).toBeVisible();
	await page.keyboard.press('Escape');
	await expect(status(page, 'Running')).toBeVisible();

	// The archived one says it can't come back now; Restore says why.
	await open(page, 'max-stopped');
	const panel = page.getByRole('region', { name: 'This machine is archived' });
	await expect(panel.getByRole('status')).toContainText(
		"The drive for the archive isn't connected"
	);
	await panel.getByRole('button', { name: 'Restore…' }).click();
	const restore = page.getByRole('dialog', { name: 'Restore max-stopped?' });
	await expect(restore.getByRole('note')).toContainText("isn't connected");
	await restore.getByRole('button', { name: 'Restore machine' }).click();
	await expect(toasts(page).getByText('Couldn’t restore max-stopped')).toBeVisible();
	await expect(restore).toBeVisible();

	// Plugged back in: it restores.
	await setArchiveDrive(request, 'connected');
	await page.reload();
	await expect(panel.getByRole('status')).toHaveCount(0);
	await panel.getByRole('button', { name: 'Restore…' }).click();
	await restore.getByRole('button', { name: 'Restore machine' }).click();
	await expect(toasts(page).getByText('max-stopped is back')).toBeVisible({ timeout: 15_000 });
	await expect(status(page, 'Stopped')).toBeVisible();
});

test('archive drive unplugged: an admin gets the path and the command', async ({
	page,
	request
}) => {
	await archiveByApi(request, 'max-stopped', USERS.member);
	await setArchiveDrive(request, 'unplugged');
	await loginAs(page, 'admin');
	await open(page, 'max-server');
	await page.getByRole('button', { name: 'Archive…' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Archive max-server?' });
	await expect(dialog.getByRole('note')).toContainText(
		"isn't connected, so the archive can't be used"
	);
	await expect(dialog.getByRole('note')).toContainText('Plug it in, then run `sudo mount');
	await page.keyboard.press('Escape');
	await open(page, 'max-stopped');
	const panel = page.getByRole('region', { name: 'This machine is archived' });
	await expect(
		panel.getByRole('definition').filter({ hasText: /testlab-archive\/machines\/max-stopped-/ })
	).toBeVisible();
});

test('archive drive full: refused with how much room it needs', async ({ page, request }) => {
	await setArchiveDrive(request, 'full');
	await loginAs(page, 'member');
	await open(page, 'max-server');
	await page.getByRole('button', { name: 'Archive…' }).click();
	await page
		.getByRole('alertdialog', { name: 'Archive max-server?' })
		.getByRole('button', { name: 'Archive machine' })
		.click();
	await expect(toasts(page).getByText('Couldn’t archive max-server')).toBeVisible();
	await expect(
		toasts(page).getByText(
			/^Archiving max-server needs about .* free on the archive, but only [\d.]+ GB is free there\.$/
		)
	).toBeVisible();
	await expect(toasts(page).getByText('Ask an admin to free up space there.')).toBeVisible();
	await expect(status(page, 'Running')).toBeVisible();
});

for (const width of WIDTHS) {
	test(`archived page, dialogs and the Archived list fit at ${width}px`, async ({
		page,
		request
	}) => {
		await page.setViewportSize({ width, height: 900 });
		await archiveByApi(request, 'max-stopped', USERS.member);
		await setArchiveDrive(request, 'unplugged');
		await loginAs(page, 'member');
		await open(page, 'max-stopped');
		await expect(
			page.getByRole('region', { name: 'This machine is archived' }).getByRole('status')
		).toBeVisible();
		await expectNoOverflow(page);
		await page
			.getByRole('region', { name: 'This machine is archived' })
			.getByRole('button', { name: 'Restore…' })
			.click();
		await expectNoOverflow(page, page.getByRole('dialog', { name: 'Restore max-stopped?' }));
		await page.keyboard.press('Escape');

		await open(page, 'max-server');
		await page.getByRole('button', { name: 'Archive…' }).click();
		await expectNoOverflow(page, page.getByRole('alertdialog', { name: 'Archive max-server?' }));
		await page.keyboard.press('Escape');

		await page.goto('/');
		await page
			.getByRole('group', { name: 'Whose machines' })
			.getByRole('button', { name: /^Archived/ })
			.click();
		await expect(page.getByRole('main').getByRole('link', { name: 'max-stopped' })).toBeVisible();
		await expectNoOverflow(page);
	});
}
