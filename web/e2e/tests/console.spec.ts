// Console page states. Fake mode has no screen to show (its guacd address is a dead port),
// so these check the toolbar and the messages around the stream, not the stream.
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';
import type { Page } from '@playwright/test';

const toolbar = (page: Page) => page.getByRole('toolbar', { name: 'Remote console' });

test('stopped: says so once, with Start; starting it from here', async ({ page, seeded }) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['max-stopped']}/console`);
	const alert = page.getByRole('alert');
	await expect(alert.getByRole('heading', { name: 'max-stopped isn’t running' })).toBeVisible();
	// Not repeated underneath, and the machine's name keeps its case.
	await expect(alert).not.toContainText('Max-stopped');
	await expect(alert.getByText(/isn['’]t running/)).toHaveCount(1);
	await expect(alert.getByText('Start it first.')).toBeVisible();
	await expect(toolbar(page).getByRole('status')).toHaveText('Disconnected');
	await expect(toolbar(page).getByText('max-stopped', { exact: true })).toBeVisible();
	// Nothing to type into yet.
	for (const name of ['Clipboard', 'Actual size'])
		await expect(toolbar(page).getByRole('button', { name })).toBeDisabled();
	await expect(alert.getByRole('link', { name: 'Back to machine' })).toHaveAttribute(
		'href',
		`/machines/${seeded.machines['max-stopped']}`
	);

	await alert.getByRole('button', { name: 'Start machine' }).click();
	await expect(
		page.getByRole('region', { name: 'Notifications' }).getByText('max-stopped is running')
	).toBeVisible({ timeout: 10_000 });
	// Then it tries to connect (and, in fake mode, keeps trying).
	await expect(
		page.getByRole('alert').getByRole('heading', { name: 'max-stopped isn’t running' })
	).toHaveCount(0);
	await expect(toolbar(page).getByRole('status')).toHaveText(/Connecting…|Reconnecting…/);
});

test('running: connecting, then Disconnect and Reconnect', async ({ page, seeded }) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['max-server']}/console`);
	await expect(
		page.getByRole('application', {
			name: 'Remote terminal of max-server. Keys you press go to the machine.'
		})
	).toBeVisible();
	await expect(toolbar(page).getByRole('status')).toHaveText(
		/Connecting…|Reconnecting… \(try \d of 5\)/
	);
	await expect(
		page.getByRole('status').filter({ hasText: /Usually a few seconds\.|Connection dropped/ })
	).toBeVisible();
	await expect(toolbar(page).getByRole('button', { name: 'Sign-in' })).toBeVisible();

	await toolbar(page).getByRole('button', { name: 'Disconnect' }).click();
	const closed = page.getByRole('alertdialog', {
		name: 'Disconnected. The machine is still running.'
	});
	await expect(closed).toContainText('You closed the console.');
	await expect(toolbar(page).getByRole('status')).toHaveText('Disconnected');
	await closed.getByRole('button', { name: 'Reconnect' }).click();
	await expect(closed).toBeHidden();
	await expect(toolbar(page).getByRole('status')).toHaveText(/Connecting…|Reconnecting…/);
});

test('when the console service can’t be reached, it retries, then says so', async ({
	page,
	seeded
}) => {
	await page.clock.install();
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['max-server']}/console`);
	await expect(toolbar(page).getByRole('status')).toHaveText(/Reconnecting… \(try 1 of 5\)/);
	// Skip the back-off waits (1, 2, 4, 8, 8 s).
	const lost = page.getByRole('alertdialog', {
		name: 'Disconnected. The machine is still running.'
	});
	await expect(async () => {
		await page.clock.runFor(9_000);
		await expect(lost).toBeVisible({ timeout: 500 });
	}).toPass({ timeout: 20_000 });
	await expect(lost).toContainText(
		'Testlab’s console service (guacd) isn’t reachable. Ask an admin to check it.'
	);
	await expect(lost).toContainText('Gave up after 5 reconnect attempts.');
	await expect(lost).not.toContainText('code 519');
	await expect(toolbar(page).getByRole('button', { name: 'Reconnect' })).toBeVisible();
});

for (const width of WIDTHS) {
	test(`toolbar and messages fit at ${width}px`, async ({ page, seeded }) => {
		await page.setViewportSize({ width, height: 800 });
		await loginAs(page, 'member');
		await page.goto(`/machines/${seeded.machines['max-stopped']}/console`);
		await expect(page.getByRole('alert')).toBeVisible();
		await expectNoOverflow(page);
		// Small screens fold the tools into More.
		if (width < 600) {
			await toolbar(page).getByRole('button', { name: 'More console actions' }).click();
			await expect(page.getByRole('menuitem', { name: 'Paste text…' })).toBeDisabled();
			await expect(page.getByRole('menuitem', { name: 'Fullscreen' })).toBeEnabled();
			await page.keyboard.press('Escape');
		} else {
			await expect(toolbar(page).getByRole('button', { name: 'Fullscreen' })).toBeVisible();
		}
		await page.goto(`/machines/${seeded.machines['max-server']}/console`);
		await expect(toolbar(page).getByRole('status')).toHaveText(/Connecting…|Reconnecting…/);
		await expectNoOverflow(page);
	});
}
