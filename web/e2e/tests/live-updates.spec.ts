// Live updates between people: two browsers (contexts), two users. What one does shows up on
// the other's open page without a reload (labd's event stream).
import { expect, loginAs, test } from '../support';
import type { Page } from '@playwright/test';

const status = (page: Page, label: string) =>
	page.getByRole('main').getByText(`Status: ${label}`, { exact: true });

test('an admin stops a shared machine; the member’s open page follows', async ({
	page,
	pageAs,
	seeded
}) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['olga-shared']}`);
	await expect(status(page, 'Running')).toBeVisible();
	await expect(page.getByRole('button', { name: 'Stop', exact: true })).toBeVisible();

	const admin = await pageAs('admin');
	await admin.goto(`/machines/${seeded.machines['olga-shared']}`);
	await admin.getByRole('button', { name: 'Stop', exact: true }).click();
	await expect(status(admin, 'Stopped')).toBeVisible({ timeout: 10_000 });

	// The member's page, untouched: stopped, and Start is offered.
	await expect(status(page, 'Stopped')).toBeVisible({ timeout: 10_000 });
	await expect(page.getByRole('button', { name: 'Start' })).toBeEnabled();
});

test('sharing and unsharing shows up in the member’s list and on the open page', async ({
	page,
	pageAs,
	seeded
}) => {
	await loginAs(page, 'member');
	await page.goto('/');
	const whose = page.getByRole('group', { name: 'Whose machines' });
	await whose.getByRole('button', { name: /^Team/ }).click();
	const list = page.getByRole('main');
	await expect(list.getByRole('link', { name: 'olga-shared' })).toBeVisible();
	await expect(list.getByRole('link', { name: 'olga-private' })).toBeVisible();

	// Olga shares olga-private from her own browser.
	const olga = await pageAs('olga');
	await olga.goto(`/machines/${seeded.machines['olga-private']}`);
	await olga.getByRole('button', { name: 'More actions' }).click();
	await olga.getByRole('menuitem', { name: 'Share', exact: true }).click();
	await expect(
		olga.getByRole('region', { name: 'Notifications' }).getByText('olga-private is shared')
	).toBeVisible();

	// The member's list marks it shared without a reload, and its page lets them use it.
	const card = list
		.getByRole('article')
		.filter({ has: page.getByRole('link', { name: 'olga-private', exact: true }) });
	await expect(card.getByText('Shared', { exact: true })).toBeVisible({ timeout: 10_000 });
	await card.getByRole('link', { name: 'olga-private', exact: true }).click();
	await expect(page.getByRole('heading', { level: 1, name: 'olga-private' })).toBeVisible();
	await expect(page.getByRole('button', { name: 'Stop', exact: true })).toBeVisible();

	// Olga stops sharing it while the member has it open: the page takes the controls away.
	await olga.getByRole('button', { name: 'More actions' }).click();
	await olga.getByRole('menuitem', { name: /Stop sharing/ }).click();
	await expect(
		olga
			.getByRole('region', { name: 'Notifications' })
			.getByText('olga-private is no longer shared')
	).toBeVisible();
	await expect(page.getByText('Not shared. Only Olga and admins can open or use it.')).toBeVisible({
		timeout: 10_000
	});
	await expect(page.getByRole('button', { name: 'Stop', exact: true })).toHaveCount(0);
});
