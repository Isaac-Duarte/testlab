// Custom ISOs, Boot from ISO, optical drive attach/eject, and generic raw base images.
import { writeFileSync } from 'node:fs';
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import {
	expect,
	expectNoOverflow,
	loginAs,
	resetFixture,
	test,
	WIDTHS,
	type Seeded
} from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

async function noAxeViolations(page: Page) {
	const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);
}

let ids: Seeded;
test.beforeEach(async ({ request }) => {
	ids = await resetFixture(request, 'custom-iso');
});

test('admin adds a custom ISO from host path, edits it, and sees delete blocker when attached', async ({
	page
}, testInfo) => {
	await loginAs(page, 'admin');
	await page.goto('/images?tab=isos');

	const section = page.getByRole('region', { name: 'Custom ISOs' });
	await expect(section.getByText('Fedora Workstation 42', { exact: true })).toBeVisible();
	await expect(section.getByText('Windows 11 LTSC Eval', { exact: true })).toBeVisible();

	// Mounted ISO cannot be deleted yet.
	await section.getByRole('button', { name: /^Delete Fedora Workstation 42/ }).click();
	const blocker = page.getByRole('alertdialog', {
		name: 'Fedora Workstation 42 can’t be deleted yet'
	});
	await expect(blocker).toContainText(/Attached to/);
	await expect(blocker).toContainText(/Eject it first\./);
	await blocker.getByRole('button', { name: 'OK' }).click();

	// Open inline Add custom ISO composer; header trigger hides while open.
	await section.getByRole('button', { name: 'Add custom ISO' }).click();
	await expect(section.getByRole('button', { name: 'Add custom ISO' })).toHaveCount(0);

	const composer = page.getByRole('region', { name: 'Add custom ISO' });
	await composer.getByRole('button', { name: 'Controller local path' }).click();

	const isoFile = testInfo.outputPath('alpine-virt-3.21.iso');
	writeFileSync(isoFile, 'fake iso bytes for e2e');
	await composer.getByLabel('Controller local path').fill(isoFile);
	await expect(composer.getByLabel('Name')).toHaveValue('alpine virt 3.21');
	await composer.getByLabel('Name').fill('Alpine 3.21 Virt');
	await composer.getByLabel(/Description/).fill('Minimal Linux ISO');
	await composer.getByRole('button', { name: 'Add and check' }).click();
	await expect(composer).toBeHidden();

	await expect(section.getByText('Alpine 3.21 Virt', { exact: true })).toBeVisible({
		timeout: 10_000
	});
	await expect(section.getByText('Minimal Linux ISO')).toBeVisible();
});

test('boot from ISO in wizard uses Windows/Linux defaults and creates an ISO-booted VM', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto('/images?tab=isos');

	// Members see Custom ISOs read-only with New machine from ISO.
	const section = page.getByRole('region', { name: 'Custom ISOs' });
	await expect(section.getByRole('button', { name: 'Add custom ISO' })).toHaveCount(0);
	await section
		.getByRole('listitem')
		.filter({ hasText: 'Windows 11 LTSC Eval' })
		.getByRole('link', { name: 'New machine from ISO' })
		.click();

	await expect(page.getByRole('heading', { level: 1, name: 'New machine' })).toBeVisible();
	await expect(page.getByRole('radio', { name: /^Windows 11 LTSC Eval/ })).toBeChecked();

	// Expand hardware options: Windows ISO defaults to SATA, Secure Boot, TPM, VirtIO drivers.
	await page.getByRole('button', { name: 'Hardware & boot options' }).click();
	await expect(
		page.getByRole('group', { name: 'Disk bus' }).getByRole('button', { name: 'SATA' })
	).toHaveAttribute('aria-pressed', 'true');
	await expect(page.getByRole('checkbox', { name: /Enable Secure Boot/ })).toBeChecked();
	await expect(page.getByRole('checkbox', { name: /Enable emulated TPM 2\.0/ })).toBeChecked();
	await expect(page.getByRole('checkbox', { name: /Attach VirtIO drivers disc/ })).toBeChecked();

	// Stepper has 3 steps (System -> Size -> Review and name).
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await expect(page.getByRole('heading', { name: 'Review and name' })).toBeVisible();
	await expect(page.getByLabel('How many')).toBeDisabled();
	await page.getByLabel(/Machine name/).fill('win11-iso-test');
	await page.getByRole('button', { name: 'Create machine' }).click();

	await expect(page.getByRole('heading', { name: 'win11-iso-test is ready' })).toBeVisible({
		timeout: 15_000
	});
	await expect(page.getByRole('link', { name: 'Open console' })).toBeVisible();
});

test('machine detail shows ISO guide, supports eject/attach, and saves a raw base image', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-fedora']}`);
	await expect(page.getByRole('heading', { level: 1, name: 'max-fedora' })).toBeVisible();

	// Onboarding banner + Optical drive card visible while ISO is attached.
	await expect(page.getByText(/Installing from Fedora Workstation 42/)).toBeVisible();
	const media = page.getByRole('region', { name: 'Optical drive' });
	await expect(media.getByText('Fedora Workstation 42')).toBeVisible();

	// Eject running machine prompts confirmation, then hides the onboarding banner.
	await media.getByRole('button', { name: 'Eject' }).click();
	const confirm = page.getByRole('alertdialog', { name: 'Eject Fedora Workstation 42?' });
	await expect(confirm).toBeVisible();
	await confirm.getByRole('button', { name: 'Eject' }).click();
	await expect(media.getByText('No disc attached.')).toBeVisible({ timeout: 10_000 });
	await expect(page.getByText(/Installing from Fedora Workstation 42/)).toHaveCount(0);

	// Re-attach virtio-win via inline tray.
	await media.getByRole('button', { name: 'Attach ISO…' }).click();
	const virtioValue = await media
		.getByLabel('ISO image')
		.locator('option', { hasText: /virtio-win/ })
		.getAttribute('value');
	expect(virtioValue).toBeTruthy();
	await media.getByLabel('ISO image').selectOption(virtioValue);
	await media.getByRole('button', { name: 'Attach ISO' }).click();
	await expect(media.getByText(/virtio-win/)).toBeVisible({ timeout: 10_000 });

	// Make base image defaults to Copy disk as-is on ISO-booted VMs and warns about attached ISO.
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: /Make base image…/ }).click();
	const dialog = page.getByRole('dialog', { name: 'Make a base image from max-fedora' });
	await expect(
		dialog.getByRole('group', { name: 'Image preparation mode' }).getByRole('button', {
			name: 'Copy disk as-is'
		})
	).toHaveAttribute('aria-pressed', 'true');
	await expect(dialog.getByText(/Attached discs aren’t included/)).toBeVisible();
	await dialog.getByLabel('Image name').fill('Fedora 42 Ready');
	await dialog.getByRole('button', { name: 'Make base image' }).click();
	await expect(dialog).toBeHidden();
	await expect(
		page
			.getByRole('region', { name: 'Notifications' })
			.getByText('Base image “Fedora 42 Ready” is ready')
	).toBeVisible({ timeout: 20_000 });

	// Cloned custom-ISO base image is directly pickable under Custom base images.
	await page.goto('/machines/new');
	await page
		.getByRole('group', { name: 'Machine source' })
		.getByRole('button', { name: /^Custom base images/ })
		.click();
	await expect(page.getByRole('radio', { name: /^Fedora 42 Ready/ })).toBeVisible();
});

for (const width of WIDTHS) {
	test(`no overflow or axe violations at ${width}px across custom ISO views`, async ({ page }) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');

		await page.goto('/images?tab=isos');
		await expect(page.getByText('Fedora Workstation 42')).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));
		await noAxeViolations(page);

		await page.goto(`/machines/${ids.machines['max-fedora']}`);
		await expect(page.getByRole('region', { name: 'Optical drive' })).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));
		await noAxeViolations(page);
	});
}
