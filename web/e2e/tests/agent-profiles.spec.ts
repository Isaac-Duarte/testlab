// ADR-0008 Software Packs & Pack Profiles: create, edit, use in the New machine wizard,
// delete; secret masking for non-admins; accessible file inputs and layout at desktop/phone widths.
import AxeBuilder from '@axe-core/playwright';
import type { APIRequestContext, Page } from '@playwright/test';
import { expect, expectNoOverflow, loginAs, test, USERS, WIDTHS } from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

const toasts = (page: Page) => page.getByRole('region', { name: 'Notifications' });

async function seedLinuxPack(request: APIRequestContext) {
	const r = await request.post('/api/packs', {
		headers: { 'x-testlab-test-user': USERS.admin },
		data: {
			manifest: {
				schema_version: 1,
				slug: 'demo-agent',
				name: 'Demo Agent',
				version: '1.2.3',
				description: 'Vendor-neutral demo pack for E2E tests.',
				category: 'endpoint-agent',
				params: [
					{ key: 'tenant', label: 'Tenant', kind: 'string', required: true },
					{ key: 'reg_code', label: 'Registration code', kind: 'secret', required: true }
				],
				os: {
					linux: {
						mode: 'guided',
						guided: {
							steps: ['Run `sudo ./install.sh` from the **demo** bundle.']
						}
					}
				},
				health: { on_revert: true, on_boot: false }
			}
		}
	});
	expect(r.ok(), await r.text()).toBeTruthy();
	return (await r.json()) as { id: string; slug: string; name: string };
}

test('admin creates a software pack and profile, member selects it in the wizard, admin deletes it', async ({
	page,
	request
}) => {
	const pack = await seedLinuxPack(request);

	await loginAs(page, 'admin');
	await page.goto('/admin/software?tab=profiles');
	await expect(page.getByRole('heading', { level: 1, name: 'Software' })).toBeVisible();
	await page.getByRole('button', { name: 'New profile' }).first().click();

	const dialog = page.getByRole('dialog', { name: 'New pack profile' });
	await expect(dialog).toBeVisible();
	await dialog.getByLabel('Profile name').fill('Lab tenant');
	await dialog.getByLabel(/^Tenant/).fill('lab.example.com');
	await dialog.getByLabel(/^Registration code/).fill('E2E-SECRET-0001');
	await dialog.getByRole('button', { name: 'Create profile' }).click();

	await expect(dialog).toBeHidden();
	await expect(toasts(page).getByText('Created profile “Lab tenant”')).toBeVisible();
	await expect(page.getByText('Lab tenant', { exact: true })).toBeVisible();
	await expect(page.getByText('1 secret sealed')).toBeVisible();

	// Members never receive sealed secrets from the API.
	const memberProfiles = await request.get('/api/pack-profiles', {
		headers: { 'x-testlab-test-user': USERS.member }
	});
	expect(memberProfiles.ok()).toBeTruthy();
	const body = await memberProfiles.text();
	expect(body).toContain('Lab tenant');
	expect(body).not.toContain('E2E-SECRET-0001');

	// Member selects the pack in the New machine wizard and creates a machine.
	await loginAs(page, 'member');
	await page.goto('/machines/new');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: 'Next: software' }).click();
	const packBox = page.getByRole('checkbox', { name: /Demo Agent/ });
	await packBox.check();
	await expect(packBox).toBeChecked();
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await expect(page.getByRole('definition').filter({ hasText: 'Demo Agent' })).toBeVisible();
	await page.getByLabel(/Machine name/).fill('e2e-with-pack');
	await page.getByRole('button', { name: 'Create machine' }).click();
	await expect(page.getByRole('heading', { name: 'e2e-with-pack is ready' })).toBeVisible({
		timeout: 15_000
	});

	// Admin deletes the profile, then deletes the pack.
	await loginAs(page, 'admin');
	await page.goto('/admin/software?tab=profiles');
	const profCard = page.getByRole('article').filter({ hasText: 'Lab tenant' });
	await profCard.getByRole('button', { name: 'Delete' }).click();
	const delProf = page.getByRole('alertdialog', { name: 'Delete profile “Lab tenant”?' });
	await delProf.getByRole('button', { name: 'Delete profile' }).click();
	await expect(toasts(page).getByText('Deleted profile “Lab tenant”')).toBeVisible();

	await page.goto('/admin/software');
	const packCard = page.getByRole('article').filter({ hasText: pack.name });
	await packCard.getByRole('button', { name: 'Delete' }).click();
	const delPack = page.getByRole('alertdialog', { name: `Delete pack “${pack.name}”?` });
	await delPack.getByRole('button', { name: 'Delete pack' }).click();
	await expect(toasts(page).getByText(`Deleted ${pack.name}`)).toBeVisible();
});

for (const width of WIDTHS) {
	test(`admin software packs and TOML import dialog fit and pass axe at ${width}px`, async ({
		page,
		request
	}) => {
		await seedLinuxPack(request);
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');
		await page.goto('/admin/software');
		await expect(
			page.getByRole('tabpanel', { name: 'Packs' }).getByText('Demo Agent')
		).toBeVisible();
		await expectNoOverflow(page);

		// Open Import TOML dialog and verify the file input is keyboard-focusable (sr-only, not display:none).
		await page.getByRole('button', { name: 'Import TOML' }).click();
		const importDialog = page.getByRole('dialog', { name: 'Import software pack TOML' });
		await expect(importDialog).toBeVisible();
		const fileInput = importDialog.locator('input[type="file"]');
		await expect(fileInput).toHaveClass(/sr-only/);
		await expect(fileInput).not.toHaveCSS('display', 'none');
		await expectNoOverflow(page, importDialog);

		const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
		expect(
			r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))
		).toEqual([]);
	});
}
