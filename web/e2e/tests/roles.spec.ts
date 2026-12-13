// Member vs admin: what each can see and do, and what a member is told when they can't.
import { expect, loginAs, test } from '../support';

test('a member has no admin navigation', async ({ page }) => {
	await loginAs(page, 'member');
	await page.goto('/');
	const nav = page.getByRole('complementary', { name: 'Testlab navigation' });
	await expect(
		nav.getByRole('navigation', { name: 'Main' }).getByRole('link', { name: /^Machines/ })
	).toBeVisible();
	await expect(nav.getByText('Member', { exact: true })).toBeVisible();
	await expect(nav.getByRole('link', { name: 'Nodes' })).toHaveCount(0);
	await expect(nav.getByRole('link', { name: 'Software' })).toHaveCount(0);
	await expect(nav.getByRole('link', { name: 'Team', exact: true })).toHaveCount(0);
	await expect(nav.getByRole('link', { name: 'System', exact: true })).toHaveCount(0);
});

test('an admin has admin navigation', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/');
	const nav = page.getByRole('complementary', { name: 'Testlab navigation' });
	await expect(nav.getByText('Admin', { exact: true }).first()).toBeVisible();
	await expect(nav.getByRole('link', { name: 'Nodes' })).toBeVisible();
	await expect(nav.getByRole('link', { name: 'Software' })).toBeVisible();
	await expect(nav.getByRole('link', { name: 'Team', exact: true })).toBeVisible();
	await expect(nav.getByRole('link', { name: 'System', exact: true })).toBeVisible();
});

test('Images: actions are for admins only', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/images');
	await expect(page.getByRole('tablist', { name: 'Image library sections' })).toBeVisible();
	// The Windows systems still need their drivers disc: admins can add it (one button each).
	await expect(page.getByRole('button', { name: 'Download', exact: true }).first()).toBeVisible();
	await expect(page.getByRole('button', { name: 'Use a file on the host…' }).first()).toBeVisible();
	await page.getByRole('tab', { name: /^Library files/ }).click();
	await expect(page.getByRole('heading', { name: 'Files in the library' })).toBeVisible();
	await expect(page.getByRole('button', { name: /^Delete Ubuntu Server/ })).toBeVisible();

	await loginAs(page, 'member');
	await page.reload();
	await expect(page.getByRole('heading', { name: 'Files in the library' })).toBeVisible();
	await expect(page.getByText('Only admins can add, build or delete images.')).toBeVisible();
	const main = page.getByRole('main');
	await expect(main.getByRole('button', { name: /^Delete / })).toHaveCount(0);
	await page.getByRole('tab', { name: /^OS setup/ }).click();
	await expect(
		main.getByRole('button', {
			name: /Build base image|Download|Add the file|Use a file on the host/
		})
	).toHaveCount(0);
});

test('Software management is for admins only', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/admin/software');
	await expect(page.getByRole('heading', { level: 1, name: 'Software' })).toBeVisible();
	await expect(page.getByRole('tab', { name: /^Packs/ })).toBeVisible();
	await expect(page.getByRole('tab', { name: /^Runbooks/ })).toBeVisible();

	await loginAs(page, 'member');
	await page.reload();
	await expect(
		page.getByText('Admins only. Ask an admin to add software packs, profiles, or runbooks.')
	).toBeVisible();
	await expect(page.getByRole('tab', { name: /^Packs/ })).toHaveCount(0);
});

test('Team: quotas are edited by admins only', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/admin/team');
	await expect(page.getByRole('table', { name: 'People and quotas' })).toBeVisible();
	await page.getByRole('button', { name: 'Edit Max Member’s role and quota' }).click();
	await expect(
		page.getByRole('spinbutton', { name: 'RAM limit in GB for Max Member' })
	).toBeEditable();

	await loginAs(page, 'member');
	await page.reload();
	await expect(
		page.getByText('Admins only. Ask an admin for more quota or a different role.')
	).toBeVisible();
	await expect(page.getByRole('table', { name: 'People and quotas' })).toHaveCount(0);
	await expect(page.getByRole('button', { name: /role and quota/ })).toHaveCount(0);

	await page.goto('/admin/system');
	await expect(
		page.getByText(
			'Admins only. Ask an admin to view system health, retention, alerts, or the audit log.'
		)
	).toBeVisible();
	await expect(page.getByRole('table', { name: 'Audit log' })).toHaveCount(0);
});

test("a member can't use someone else's unshared machine", async ({ page, seeded }) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['olga-private']}`);
	await expect(page.getByRole('heading', { level: 1, name: 'olga-private' })).toBeVisible();
	await expect(
		page.getByText('Not shared. Only Olga and admins can open or use it.')
	).toBeVisible();
	const main = page.getByRole('main');
	for (const name of ['Start', 'Stop', 'Take snapshot', 'More actions', 'Delete machine…']) {
		await expect(main.getByRole('button', { name, exact: true })).toHaveCount(0);
	}
	await expect(main.getByRole('link', { name: 'Open terminal' })).toHaveCount(0);

	// Going straight to its console: labd refuses, and the page says why.
	await page.goto(`/machines/${seeded.machines['olga-private']}/console`);
	const refusal = page.getByRole('alert');
	await expect(refusal.getByRole('heading', { name: 'You can’t open olga-private' })).toBeVisible();
	await expect(refusal).toContainText(
		"Only olga@example.com (the owner) or an admin can open this machine's console; it isn't shared."
	);
	await expect(refusal).toContainText(
		'Ask olga@example.com to share it, or create your own machine.'
	);
});

test('a member can use a shared machine but not manage it', async ({ page, seeded }) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['olga-shared']}`);
	await expect(page.getByRole('heading', { level: 1, name: 'olga-shared' })).toBeVisible();
	await expect(page.getByRole('note').filter({ hasText: 'Shared by Olga.' })).toContainText(
		'Deleting, going back to a snapshot and sharing are limited to Olga and admins.'
	);
	await expect(page.getByRole('button', { name: 'Stop', exact: true })).toBeVisible();
	await page.getByRole('button', { name: 'More actions' }).click();
	await expect(page.getByRole('menuitem', { name: 'Restart' })).toBeVisible();
	await expect(page.getByRole('menuitem', { name: /Delete machine/ })).toHaveCount(0);
	await expect(page.getByRole('menuitem', { name: /Share|Stop sharing/ })).toHaveCount(0);
});
