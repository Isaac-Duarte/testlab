// New machine wizard: OS, size (presets, Advanced, Custom), review, create.
import { expect, expectNoOverflow, loginAs, resetFixture, test } from '../support';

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

test('only available systems are shown; unavailable systems and empty groups are hidden', async ({
	page
}) => {
	// The fixture has only Ubuntu Server ready; Windows 11, Ubuntu Desktop and macOS 15 aren't.
	await expect(page.getByRole('radio')).toHaveCount(1);
	await expect(page.getByRole('radio', { name: /^Ubuntu Server/ })).toBeChecked();
	await expect(page.getByRole('radio', { name: /^Windows 11/ })).toHaveCount(0);
	await expect(page.getByRole('radio', { name: /^Ubuntu Desktop/ })).toHaveCount(0);
	await expect(page.getByRole('radio', { name: /^macOS/ })).toHaveCount(0);
	await expect(page.getByText(/An admin needs/)).toHaveCount(0);
	// Empty OS group headings are hidden too.
	await expect(page.getByRole('heading', { name: 'Linux', exact: true })).toBeVisible();
	await expect(page.getByRole('heading', { name: 'Windows', exact: true })).toHaveCount(0);
	await expect(page.getByRole('heading', { name: 'Mac', exact: true })).toHaveCount(0);
	await expect(page.getByRole('button', { name: 'Next: size' })).toBeEnabled();
});

test('zero available systems shows a clean empty state and disables Next', async ({
	page,
	request
}) => {
	await resetFixture(request, 'empty');
	await loginAs(page, 'admin');
	await page.goto('/machines/new');
	await expect(page.getByRole('heading', { name: 'Choose an operating system' })).toBeVisible();
	await expect(page.getByRole('radio')).toHaveCount(0);
	const adminNote = page.getByRole('note');
	await expect(adminNote).toContainText('No operating systems are available yet.');
	await expect(adminNote.getByRole('link', { name: 'Images' })).toHaveAttribute('href', '/images');
	await expect(page.getByRole('button', { name: 'Next: size' })).toBeDisabled();

	await loginAs(page, 'member');
	await page.goto('/machines/new');
	await expect(page.getByRole('radio')).toHaveCount(0);
	await expect(page.getByRole('note')).toContainText(
		'Ask an admin to prepare a base image on the Images page.'
	);
	await expect(page.getByRole('button', { name: 'Next: size' })).toBeDisabled();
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
	const next = page.getByRole('button', { name: 'Next: software' });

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
	await page.getByRole('button', { name: 'Next: software' }).click();
	await expect(page.getByRole('heading', { name: 'Software packs' })).toBeVisible();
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

test('the wizard names the minimum size, and a custom size below it blocks Next', async ({
	page
}) => {
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: /Advanced options/ }).click();
	await expect(
		page.getByText('Ubuntu Server 24.04 needs at least 1 vCPU, 1 GB RAM and 8 GB disk.')
	).toBeVisible();
	await page.getByLabel('RAM (GB)').fill('0.5');
	await expect(page.getByRole('button', { name: 'Next: software' })).toBeDisabled();
});

test('the step indicator is one compact row on a phone', async ({ page }) => {
	await page.setViewportSize({ width: 390, height: 844 });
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

test('automatic deletion with labd’s 1–365 day limits, reflected in the review', async ({
	page,
	request
}) => {
	await resetFixture(request, 'machine-states');
	await loginAs(page, 'admin');
	await page.goto('/machines/new?os=ubuntu-24.04-server');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: /Advanced options/ }).click();
	const exp = page.getByLabel('Delete automatically');
	await expect(exp).toBeEnabled();
	await expect(page.locator('.field').filter({ has: exp })).not.toContainText('Coming soon');
	await exp.selectOption('custom');
	const days = page.getByLabel('Days until it deletes itself');
	const next = page.getByRole('button', { name: 'Next: software' });
	for (const bad of ['0', '366']) {
		await days.fill(bad);
		await expect(page.getByText('Pick a whole number of days from 1 to 365.')).toBeVisible();
		await expect(days).toHaveAttribute('aria-invalid', 'true');
		await expect(next).toBeDisabled();
	}
	await days.fill('10');
	await expect(next).toBeEnabled();
	await expect(page.getByRole('button', { name: /Advanced options/ })).toContainText(
		'deletes itself after 10 days'
	);
	await next.click();
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await expect(page.getByRole('main').locator('dl')).toContainText('deletes itself after 10 days');
	await page.getByLabel(/Machine name/).fill('e2e-expiring');
	await page.getByRole('button', { name: 'Create machine' }).click();
	await expect(page.getByRole('heading', { name: 'e2e-expiring is ready' })).toBeVisible({
		timeout: 15_000
	});
	const ms = (await (await page.request.get('/api/machines')).json()) as {
		name: string;
		expires_at: string | null;
	}[];
	const at = Date.parse(ms.find((m) => m.name === 'e2e-expiring')!.expires_at!);
	const days10 = Date.now() + 10 * 86_400_000;
	expect(Math.abs(at - days10)).toBeLessThan(10 * 60_000);
});

test('size wording fits the system and software step offers clean snapshot', async ({
	page,
	request
}) => {
	await resetFixture(request, 'machine-states');
	await loginAs(page, 'admin');
	await page.goto('/machines/new?os=win11-24h2');
	await page.getByRole('button', { name: 'Next: size' }).click();
	const sizes = page.getByRole('radiogroup', { name: 'Machine size' });
	await expect(sizes).not.toContainText('server with no desktop');
	await expect(sizes.getByRole('radio', { name: /Small/ })).toContainText(
		'Light use: one app, short tests.'
	);
	await page.getByRole('button', { name: 'Next: software' }).click();
	await expect(page.getByRole('heading', { name: 'Software packs' })).toBeVisible();
	await expect(
		page.getByRole('checkbox', { name: /Take a “clean” snapshot right after setup/ })
	).toBeChecked();

	await page.goto('/machines/new?os=ubuntu-24.04-server');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await expect(
		page.getByRole('radiogroup', { name: 'Machine size' }).getByRole('radio', { name: /Small/ })
	).toContainText('Fine for a server with no desktop.');
});
