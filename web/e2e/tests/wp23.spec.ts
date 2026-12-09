// WP-23 polish: team defaults, the Snapshots tab's words, the wizard's minimum size and
// its step indicator on a phone.
import { expect, expectNoOverflow, loginAs, test } from '../support';

test('an admin changes the default quota; the audit log says so in words', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/team');
	const card = page.getByRole('region', { name: 'Team defaults' });
	await expect(card.getByText('Audit log kept:')).toBeVisible();
	await expect(card).toContainText('1 year');
	await card.getByRole('button', { name: 'Change team defaults' }).click();
	await card.getByLabel('vCPU').fill('6');
	await card.getByLabel('Keep the audit log for (days)').fill('10');
	await expect(card.getByText('Keep the audit log from 30 to 3650 days.')).toBeVisible();
	await expect(card.getByRole('button', { name: 'Save' })).toBeDisabled();
	await card.getByLabel('Keep the audit log for (days)').fill('730');
	await card.getByRole('button', { name: 'Save' }).click();
	await expect(card).toContainText(/New members get:\s*6 vCPU/);
	await expect(card).toContainText('2 years');
	const audit = page.getByRole('table', { name: 'Audit log' });
	await expect(audit.getByText('Changed team defaults').first()).toBeVisible();
	await expect(page.getByRole('main')).not.toContainText('team.settings');

	// Members see the defaults but can't change them.
	await loginAs(page, 'member');
	await page.goto('/team');
	await expect(page.getByRole('button', { name: 'Change team defaults' })).toHaveCount(0);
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

test('the wizard names the minimum size, and a custom size below it blocks Next', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto('/machines/new');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: /Advanced options/ }).click();
	await expect(
		page.getByText('Ubuntu Server 24.04 needs at least 1 vCPU, 1 GB RAM and 8 GB disk.')
	).toBeVisible();
	await page.getByLabel('RAM (GB)').fill('0.5');
	await expect(page.getByRole('button', { name: 'Next: agent' })).toBeDisabled();
});

test('the step indicator is one compact row on a phone', async ({ page }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	await loginAs(page, 'member');
	await page.goto('/machines/new');
	const steps = page.getByRole('list', { name: 'Steps' });
	await expect(steps.getByText('Step 1 of 4')).toBeVisible();
	const box = await steps.boundingBox();
	expect(box!.height).toBeLessThan(60);
	// The other steps' labels are still there for screen readers.
	await expect(steps.getByRole('listitem')).toHaveCount(4);
	await expectNoOverflow(page, page.getByRole('main'));
	await page.getByRole('button', { name: 'Next: size' }).click();
	await expect(steps.getByText('Step 2 of 4')).toBeVisible();
	await expect(steps.getByRole('button', { name: /Done:/ })).toHaveCount(1);
});
