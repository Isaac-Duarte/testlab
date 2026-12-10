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

test('boot 515 auto-retries gently, connects once ready, and inactivity disconnect never loops', async ({
	page,
	seeded
}) => {
	await loginAs(page, 'member');
	let wsAttempts = 0;
	let sendIdleClose: (() => void) | null = null;
	await page.routeWebSocket(/\/api\/console\/ws/, (ws) => {
		wsAttempts += 1;
		if (wsAttempts === 1) {
			// First attempt: guest desktop still booting -> Guacamole 515 (UPSTREAM_ERROR).
			ws.send('0.,36.00000000-0000-0000-0000-000000000001;');
			ws.send('5.error,18.Upstream not ready,3.515;');
			void ws.close({ code: 1011, reason: '515' });
			return;
		}
		// Second attempt: desktop is ready and connects cleanly.
		ws.send('0.,36.00000000-0000-0000-0000-000000000002;4.size,1.0,4.1280,3.800;4.sync,1.1;');
		ws.onMessage((msg) => {
			if (typeof msg === 'string' && msg.includes('4.ping,')) ws.send(msg);
		});
		sendIdleClose = () => {
			ws.send('5.error,44.Disconnected after 30 minutes of inactivity.,3.522;');
			void ws.close({ code: 1000, reason: '522' });
		};
	});

	await page.goto(`/machines/${seeded.machines['max-server']}/console`);
	// Calm boot-wait state with Retry now / Cancel while waiting for attempt 1 of 12.
	await expect(page.getByText('Waiting for the terminal to finish starting…')).toBeVisible();
	await expect(page.getByText(/Attempt 1 of 12/)).toBeVisible();
	await expect(page.getByRole('button', { name: 'Cancel' })).toBeVisible();
	await page.getByRole('button', { name: 'Retry now' }).click();

	// Second attempt connects.
	await expect(toolbar(page).getByRole('status')).toHaveText('Connected');

	// Server disconnects for inactivity (522) -> dedicated idle state, no auto-reconnect loop.
	sendIdleClose!();
	const idleDialog = page.getByRole('alertdialog', {
		name: 'Disconnected after 30 minutes of inactivity'
	});
	await expect(idleDialog).toBeVisible();
	await expect(idleDialog).toContainText('may hibernate or stop automatically if it stays idle');
	await expect(idleDialog.getByRole('button', { name: 'Reconnect' })).toBeVisible();
	await expect(toolbar(page).getByRole('status')).toHaveText('Disconnected');
	// Still only 2 WebSocket attempts (no auto-reconnect after idle timeout).
	await page.waitForTimeout(500);
	expect(wsAttempts).toBe(2);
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
