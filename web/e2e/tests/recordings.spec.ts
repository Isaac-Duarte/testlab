// Read-only live viewing, active viewer badges, and Guacamole `.guac` session recording player.
import { expect, expectNoOverflow, loginAs, resetFixture, test } from '../support';

test('shows active viewer badge, Watch (read-only) mode, and plays/scrubs/deletes recordings', async ({
	page,
	request
}) => {
	const seeded = await resetFixture(request, 'recordings');
	const mid = seeded.machines['ai-runner']!;
	await loginAs(page, 'admin');

	// Machine detail shows active viewer badge, Watch (read-only) button, and Recordings tab count.
	await page.goto(`/machines/${mid}`);
	await expect(page.getByText('2 viewers')).toBeVisible();
	const watchLink = page.getByRole('link', { name: 'Watch (read-only)' });
	await expect(watchLink).toBeVisible();
	await expect(watchLink).toHaveAttribute('href', `/machines/${mid}/console?watch=1`);
	await expectNoOverflow(page);

	// Open Recordings tab and play the first seeded `.guac` recording in Guacamole.SessionRecording.
	await page.getByRole('tab', { name: /Recordings\s*2/ }).click();
	await expect(page.getByText('Size limit reached')).toBeVisible();
	await page.getByRole('button', { name: 'Play' }).first().click();

	const player = page.getByRole('region', { name: 'Session recording player' });
	await expect(player).toBeVisible();
	await expect(player.getByText('00:00 / 00:12')).toBeVisible({ timeout: 10_000 });
	await expect(player.locator('canvas').first()).toBeVisible();

	// Playback speed toggle and Play/Pause button work cleanly.
	await player.getByRole('button', { name: '2×' }).click();
	await expect(player.getByRole('button', { name: '2×' })).toHaveAttribute('aria-pressed', 'true');
	await player.getByRole('button', { name: 'Play recording' }).click();
	await expect(player.getByRole('button', { name: 'Pause recording' })).toBeVisible();
	await player.getByRole('button', { name: 'Pause recording' }).click();
	await expectNoOverflow(page);

	// Delete the second recording as owner/admin.
	await page.getByRole('button', { name: 'Delete recording' }).nth(1).click();
	await page
		.getByRole('alertdialog', { name: 'Delete recording?' })
		.getByRole('button', { name: 'Delete recording' })
		.click();
	await expect(page.getByRole('tab', { name: /Recordings\s*1/ })).toBeVisible();

	// Watch (read-only) console hides input controls and shows Read-only badge + Record toggle.
	await page.goto(`/machines/${mid}/console?watch=1`);
	const bar = page.getByRole('toolbar', { name: 'Remote console' });
	await expect(bar.getByText('Read-only')).toBeVisible();
	await expect(bar.getByRole('button', { name: 'Record' })).toBeVisible();
	await expect(bar.getByRole('button', { name: 'Clipboard' })).toHaveCount(0);
	await expect(bar.getByRole('button', { name: 'Send Ctrl+Alt+Del' })).toHaveCount(0);
});
