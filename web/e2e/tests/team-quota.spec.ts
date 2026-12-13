// Team: an admin changes a member's quota, and the member's New machine wizard follows it.
import { expect, loginAs, test } from '../support';
import type { Page } from '@playwright/test';

const people = (page: Page) => page.getByRole('table', { name: 'People and quotas' });
const row = (page: Page, name: string) => people(page).getByRole('row').filter({ hasText: name });

async function setQuota(
	page: Page,
	who: string,
	field: 'RAM limit in GB' | 'Running machines limit' | 'Disk limit in GB' | 'vCPU limit',
	value: string
) {
	await page.getByRole('button', { name: `Edit ${who}’s role and quota` }).click();
	await page.getByRole('spinbutton', { name: `${field} for ${who}` }).fill(value);
	await row(page, who).getByRole('button', { name: 'Save' }).click();
	await expect(row(page, who).getByRole('button', { name: 'Save' })).toHaveCount(0);
}

async function sizeStep(page: Page) {
	await page.goto('/machines/new');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await expect(page.getByRole('heading', { name: 'Choose a size' })).toBeVisible();
}

test('a lower RAM quota disables the sizes that no longer fit, with the reason', async ({
	page
}) => {
	// Before: every size fits Max's default quota.
	await loginAs(page, 'member');
	await sizeStep(page);
	await expect(page.getByRole('radio', { name: /^Large/ })).toBeEnabled();

	// Max runs max-server (2 GB). The admin allows 4 GB.
	await loginAs(page, 'admin');
	await page.goto('/admin/team');
	await setQuota(page, 'Max Member', 'RAM limit in GB', '4');
	await expect(row(page, 'Max Member')).toContainText('4 GB');
	await expect(row(page, 'Max Member')).toContainText('2 GB in use');

	// Small (2 GB) still fits; Medium (4 GB) and Large (16 GB) don't, and say why.
	await loginAs(page, 'member');
	await sizeStep(page);
	await expect(page.getByRole('radio', { name: /^Small/ })).toBeChecked();
	for (const name of ['Medium', 'Large']) {
		const card = page.getByRole('radio', { name: new RegExp(`^${name}`) });
		await expect(card).toHaveAttribute('aria-disabled', 'true');
		await expect(card).toContainText('Over your quota');
	}
	await expect(page.getByRole('radio', { name: /^Medium/ })).toHaveAccessibleDescription(
		/Your running machines would use 6 GB of your 4 GB quota\./
	);
	await expect(page.getByRole('button', { name: 'Next: software' })).toBeEnabled();

	// Custom, bigger than the quota: explained, and Next is off.
	await page.getByRole('button', { name: /Advanced options/ }).click();
	await page.getByLabel('RAM (GB)').fill('8');
	await expect(
		page.getByRole('main').getByText('Over your quota. Stop a machine or ask an admin for more.')
	).toBeVisible();
	await expect(page.getByRole('button', { name: 'Next: software' })).toBeDisabled();
});

test('one running machine at most: every size is over quota until one is stopped', async ({
	page,
	seeded
}) => {
	await loginAs(page, 'admin');
	await page.goto('/admin/team');
	await setQuota(page, 'Max Member', 'Running machines limit', '1');
	await expect(row(page, 'Max Member')).toContainText('1 running');

	await loginAs(page, 'member');
	await sizeStep(page);
	for (const name of ['Small', 'Medium', 'Large']) {
		await expect(page.getByRole('radio', { name: new RegExp(`^${name}`) })).toHaveAttribute(
			'aria-disabled',
			'true'
		);
	}
	await expect(page.getByRole('button', { name: 'Next: software' })).toBeDisabled();
	await expect(
		page
			.getByRole('radio', { name: /^Small/ })
			.locator('..')
			.getByRole('link', { name: 'Show my running machines' })
	).toBeVisible();

	// Stop max-server, and Small fits again.
	await page.goto(`/machines/${seeded.machines['max-server']}`);
	await page.getByRole('button', { name: 'Stop', exact: true }).click();
	await expect(
		page.getByRole('region', { name: 'Notifications' }).getByText('max-server is stopped')
	).toBeVisible({ timeout: 10_000 });
	await sizeStep(page);
	await expect(page.getByRole('radio', { name: /^Small/ })).toBeEnabled();
	await expect(page.getByRole('button', { name: 'Next: software' })).toBeEnabled();
});

test('an admin changes the default quota and audit retention; the audit log says so in words', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/admin/team?tab=defaults');
	const card = page.getByRole('region', { name: 'Default quotas' });
	await card.getByRole('button', { name: 'Change default quotas' }).click();
	await card.getByLabel('vCPU').fill('6');
	await card.getByRole('button', { name: 'Save' }).click();
	await expect(card).toContainText(/New members get:\s*6 vCPU/);

	await page.goto('/admin/system?tab=lifecycle');
	const ret = page.getByRole('region', { name: 'Data retention & cleanup' });
	await expect(ret.getByText('Audit log:')).toBeVisible();
	await expect(ret).toContainText('1 year');
	await ret.getByRole('button', { name: 'Change data retention' }).click();
	await ret.getByLabel('Audit log (days)').fill('10');
	await expect(ret.getByText('Keep the audit log from 30 to 3650 days.')).toBeVisible();
	await expect(ret.getByRole('button', { name: 'Save' })).toBeDisabled();
	await ret.getByLabel('Audit log (days)').fill('730');
	await ret.getByRole('button', { name: 'Save' }).click();
	await expect(ret).toContainText('2 years');

	await page.getByRole('tab', { name: 'Audit log' }).click();
	const audit = page.getByRole('table', { name: 'Audit log' });
	await expect(audit.getByText('Changed team defaults').first()).toBeVisible();
	await expect(page.getByRole('main')).not.toContainText('team.settings');

	// Members see neither default quotas nor system retention editors.
	await loginAs(page, 'member');
	await page.goto('/admin/team?tab=defaults');
	await expect(page.getByRole('button', { name: 'Change default quotas' })).toHaveCount(0);
});

test('disabling a user persists across reload and toggles the menu action', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/admin/team');

	const memberRow = row(page, 'Max Member');
	await expect(memberRow).toBeVisible();
	await expect(memberRow.getByText('Disabled', { exact: true })).toHaveCount(0);

	// Active account menu shows Disable account… and not Enable account.
	await memberRow.getByRole('button', { name: 'Actions for Max Member' }).click();
	await expect(page.getByRole('menuitem', { name: /Disable account/ })).toBeVisible();
	await expect(page.getByRole('menuitem', { name: 'Enable account' })).toHaveCount(0);
	await page.getByRole('menuitem', { name: /Disable account/ }).click();

	const dialog = page.getByRole('alertdialog', { name: 'Disable Max Member?' });
	await expect(dialog).toBeVisible();
	await dialog.getByRole('button', { name: 'Disable account' }).click();
	await expect(memberRow.getByText('Disabled', { exact: true })).toBeVisible();

	// Reload: Disabled badge and Enable-only menu persist from authoritative User.disabled.
	await page.reload();
	const reloadedRow = row(page, 'Max Member');
	await expect(reloadedRow.getByText('Disabled', { exact: true })).toBeVisible();
	await reloadedRow.getByRole('button', { name: 'Actions for Max Member' }).click();
	await expect(page.getByRole('menuitem', { name: 'Enable account' })).toBeVisible();
	await expect(page.getByRole('menuitem', { name: /Disable account/ })).toHaveCount(0);

	// Re-enable and reload: Disabled badge clears and Disable-only menu returns.
	await page.getByRole('menuitem', { name: 'Enable account' }).click();
	await expect(reloadedRow.getByText('Disabled', { exact: true })).toHaveCount(0);
	await page.reload();
	const enabledRow = row(page, 'Max Member');
	await expect(enabledRow.getByText('Disabled', { exact: true })).toHaveCount(0);
	await enabledRow.getByRole('button', { name: 'Actions for Max Member' }).click();
	await expect(page.getByRole('menuitem', { name: /Disable account/ })).toBeVisible();
	await expect(page.getByRole('menuitem', { name: 'Enable account' })).toHaveCount(0);
});
