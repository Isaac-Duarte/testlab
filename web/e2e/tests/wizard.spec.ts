// New machine wizard: OS, size (presets, Advanced, Custom), review, create.
import { expect, loginAs, test } from '../support';

// Linux presets (lab-core `Resources::preset`).
const LINUX = {
	Small: { vcpus: 2, ramGb: 2, diskGb: 24 },
	Medium: { vcpus: 4, ramGb: 4, diskGb: 40 },
	Large: { vcpus: 8, ramGb: 16, diskGb: 80 }
};

test.beforeEach(async ({ page }) => {
	await loginAs(page, 'member');
	await page.goto('/machines/new');
	await expect(page.getByRole('heading', { name: 'Choose an operating system' })).toBeVisible();
});

test('unavailable systems are shown, disabled, with the reason', async ({ page }) => {
	const windows = page.getByRole('radio', { name: /^Windows 11/ });
	await expect(windows).toBeDisabled();
	// The fixture has the Windows installer but no base image.
	await expect(windows).toHaveAccessibleDescription(
		'An admin needs to build the Windows 11 base image first.'
	);
	const desktop = page.getByRole('radio', { name: /^Ubuntu Desktop/ });
	await expect(desktop).toBeDisabled();
	await expect(desktop).toHaveAccessibleDescription(
		'An admin needs to build the Ubuntu Desktop 24.04 base image first.'
	);
	// The one ready system is picked, and Next is on.
	await expect(page.getByRole('radio', { name: /^Ubuntu Server/ })).toBeChecked();
	await expect(page.getByRole('button', { name: 'Next: size' })).toBeEnabled();
});

test('Advanced size fields follow the chosen preset (regression: db90c27)', async ({ page }) => {
	await page.getByRole('button', { name: 'Next: size' }).click();
	await expect(page.getByRole('heading', { name: 'Choose a size' })).toBeVisible();
	await page.getByRole('button', { name: /Advanced options/ }).click();
	const cpu = page.getByLabel('vCPU');
	const ram = page.getByLabel('RAM (GB)');
	const disk = page.getByLabel('Disk (GB)');
	// Medium is the default; then every preset, in an order that changes every field.
	for (const name of ['Medium', 'Large', 'Small', 'Medium'] as const) {
		await page.getByRole('radio', { name: new RegExp(`^${name}`) }).click();
		await expect(page.getByRole('radio', { name: new RegExp(`^${name}`) })).toBeChecked();
		await expect(cpu).toHaveValue(String(LINUX[name].vcpus));
		await expect(ram).toHaveValue(String(LINUX[name].ramGb));
		await expect(disk).toHaveValue(String(LINUX[name].diskGb));
	}
});

test('editing Advanced switches to Custom; out-of-range values block Next', async ({ page }) => {
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('radio', { name: /^Small/ }).click();
	await page.getByRole('button', { name: /Advanced options/ }).click();
	const next = page.getByRole('button', { name: 'Next: agent' });

	await page.getByLabel('vCPU').fill('3');
	const custom = page.getByRole('radio', { name: /^Custom/ });
	await expect(custom).toBeChecked();
	await expect(page.getByRole('radio', { name: /^Small/ })).not.toBeChecked();
	// Custom starts from Small's other values.
	await expect(page.getByLabel('RAM (GB)')).toHaveValue('2');
	await expect(next).toBeEnabled();

	await page.getByLabel('vCPU').fill('99');
	await expect(page.getByText('vCPU must be between 1 and 64.')).toBeVisible();
	await expect(next).toBeDisabled();
	await page.getByLabel('vCPU').fill('3');
	await page.getByLabel('Disk (GB)').fill('2');
	await expect(page.getByText('Disk must be between 8 and 4096 GB.')).toBeVisible();
	await expect(next).toBeDisabled();
	await page.getByLabel('Disk (GB)').fill('30');
	await expect(page.getByText(/must be between/)).toHaveCount(0);
	await expect(next).toBeEnabled();
});

test('review shows the chosen size, and create shows progress then the finished view', async ({
	page
}) => {
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('radio', { name: /^Large/ }).click();
	await page.getByRole('button', { name: 'Next: agent' }).click();
	await expect(page.getByRole('heading', { name: 'ControlUp agent' })).toBeVisible();
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await expect(page.getByRole('heading', { name: 'Review and name' })).toBeVisible();

	const size = page.getByRole('definition').filter({ hasText: 'vCPU' });
	await expect(size).toHaveText('16 GB RAM, 8 vCPU, disk up to 80 GB');
	await expect(
		page.getByRole('definition').filter({ hasText: /^Ubuntu Server 24.04$/ })
	).toBeVisible();

	const name = page.getByLabel(/Machine name/);
	await name.fill('e2e-wizard');
	await expect(name).toHaveAttribute('aria-invalid', 'false');
	await page.getByRole('button', { name: 'Create machine' }).click();

	// Progress first (each fake step takes ~0.7 s), then the finished view.
	await expect(page.getByRole('heading', { name: 'Creating e2e-wizard' })).toBeVisible();
	await expect(
		page.getByRole('main').getByRole('progressbar', { name: 'Creating e2e-wizard' })
	).toBeVisible();
	await expect(page.getByRole('heading', { name: 'e2e-wizard is ready' })).toBeVisible({
		timeout: 15_000
	});
	await expect(page.getByText('It’s ready to use.')).toBeVisible();
	await expect(page.getByRole('link', { name: 'Open terminal' })).toBeVisible();

	// And it's on the Machines page.
	await page.getByRole('link', { name: 'Details' }).click();
	await expect(page.getByRole('heading', { level: 1, name: 'e2e-wizard' })).toBeVisible();
	await expect(page.getByText('16 GB, 8 vCPU', { exact: false })).toBeVisible();
});
