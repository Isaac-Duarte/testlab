// VM resource resizing (stopped + running with restart) and live Overview screen preview.
import { expect, loginAs, test, type Seeded } from '../support';
import type { Page } from '@playwright/test';

async function open(page: Page, seeded: Seeded, name: string) {
	await page.goto(`/machines/${seeded.machines[name]}`);
	await expect(page.getByRole('heading', { level: 1, name })).toBeVisible();
}

const status = (page: Page, label: string) =>
	page.getByRole('main').getByText(`Status: ${label}`, { exact: true });
const toast = (page: Page, title: string) =>
	page.getByRole('region', { name: 'Notifications' }).getByText(title, { exact: true });

test('resize a stopped machine with presets, custom inputs, and disk-shrink guard', async ({
	page,
	seeded
}) => {
	await loginAs(page, 'member');
	await open(page, seeded, 'max-stopped');
	await expect(status(page, 'Stopped')).toBeVisible();

	// Open the Resize dialog from the Overview Details card.
	await page.getByRole('button', { name: 'Resize…' }).click();
	const dialog = page.getByRole('dialog', { name: 'Resize max-stopped' });
	await expect(dialog).toBeVisible();

	const submit = dialog.getByRole('button', { name: 'Resize machine' });
	await expect(submit).toBeDisabled();

	const cpuInput = dialog.getByLabel('vCPU');
	const ramInput = dialog.getByLabel('RAM (GB)');
	const diskInput = dialog.getByLabel('Disk (GB)');
	await expect(cpuInput).toHaveValue('2');
	await expect(ramInput).toHaveValue('2');
	await expect(diskInput).toHaveValue('24');

	// Disk shrink guard blocks submission with an inline alert.
	await diskInput.fill('16');
	await expect(dialog.getByRole('alert')).toHaveText('Disk can only grow (currently 24 GB).');
	await expect(submit).toBeDisabled();

	// Clicking a preset populates inputs and marks the preset pressed.
	const mediumBtn = dialog.getByRole('button', { name: /^Medium\b/ });
	await mediumBtn.click();
	await expect(mediumBtn).toHaveAttribute('aria-pressed', 'true');
	await expect(cpuInput).toHaveValue('4');
	await expect(ramInput).toHaveValue('4');
	await expect(diskInput).toHaveValue('40');
	await expect(
		dialog.getByText('The guest partition will expand automatically the next time it starts.')
	).toBeVisible();
	await expect(submit).toBeEnabled();

	// Custom inputs deselect presets and submit cleanly.
	await cpuInput.fill('3');
	await ramInput.fill('6');
	await diskInput.fill('48');
	await expect(mediumBtn).toHaveAttribute('aria-pressed', 'false');
	await expect(submit).toBeEnabled();

	await submit.click();
	await expect(dialog).toBeHidden();
	await expect(toast(page, 'max-stopped was resized')).toBeVisible({ timeout: 10_000 });

	// Overview reflects the new resources and stays stopped.
	await expect(status(page, 'Stopped')).toBeVisible();
	await expect(page.getByRole('main')).toContainText('6 GB RAM, 3 vCPU');
	await expect(page.getByRole('main')).toContainText('48 GB');

	// Reopening and picking Small preserves the grown 48 GB disk.
	await page.getByRole('button', { name: 'Resize…' }).click();
	await expect(dialog).toBeVisible();
	await dialog.getByRole('button', { name: /^Small\b/ }).click();
	await expect(cpuInput).toHaveValue('2');
	await expect(ramInput).toHaveValue('2');
	await expect(diskInput).toHaveValue('48');
	await dialog.getByRole('button', { name: 'Cancel' }).click();
	await expect(dialog).toBeHidden();
});

test('resize a running machine with stop, resize & start', async ({ page, seeded }) => {
	await loginAs(page, 'admin');
	await open(page, seeded, 'ada-server');
	await expect(status(page, 'Running')).toBeVisible();

	// Open via the More actions menu as well.
	await page.getByRole('button', { name: 'More actions' }).click();
	await page.getByRole('menuitem', { name: /^Resize…/ }).click();

	const dialog = page.getByRole('dialog', { name: 'Resize ada-server' });
	await expect(dialog).toBeVisible();
	await expect(dialog.getByText(/Resizing requires powering off ada-server/)).toBeVisible();

	const submit = dialog.getByRole('button', { name: 'Stop, resize & start' });
	await expect(submit).toBeDisabled();

	await dialog.getByRole('button', { name: /^Large\b/ }).click();
	await expect(
		dialog.getByText(/The guest partition expands automatically as it boots\./)
	).toBeVisible();
	await expect(submit).toBeEnabled();

	await submit.click();
	await expect(dialog).toBeHidden();
	await expect(toast(page, 'ada-server was resized and started')).toBeVisible({ timeout: 15_000 });
	await expect(status(page, 'Running')).toBeVisible({ timeout: 10_000 });
	await expect(page.getByRole('main')).toContainText('16 GB RAM, 8 vCPU');
	await expect(page.getByRole('main')).toContainText('80 GB');
});

test('live screen preview renders on running machine and hides when stopped', async ({
	page,
	seeded
}) => {
	await loginAs(page, 'member');
	await open(page, seeded, 'max-server');
	await expect(status(page, 'Running')).toBeVisible();

	const preview = page.locator('img[alt="Live screen preview of max-server"]');
	await expect(preview).toBeVisible({ timeout: 10_000 });
	await expect
		.poll(() => preview.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0))
		.toBe(true);

	// Manual refresh fetches a fresh screenshot while keeping the preview rendered.
	const refreshRes = page.waitForResponse(
		(res) =>
			res.url().includes(`/api/machines/${seeded.machines['max-server']}/screenshot`) &&
			res.status() === 200
	);
	await page.getByRole('button', { name: 'Refresh', exact: true }).click();
	await refreshRes;
	await expect(preview).toBeVisible();

	// Stopping the machine hides the live preview image and shows the stopped caption.
	await page.getByRole('button', { name: 'Stop', exact: true }).click();
	await expect(status(page, 'Stopped')).toBeVisible({ timeout: 10_000 });
	await expect(preview).toHaveCount(0);
	await expect(page.getByText('Screen preview appears while running.')).toBeVisible();

	// Starting it again brings the live screen preview back.
	await page.getByRole('button', { name: 'Start' }).click();
	await expect(status(page, 'Running')).toBeVisible({ timeout: 10_000 });
	await expect(preview).toBeVisible({ timeout: 10_000 });
});

test('live screen preview renders on running machine card on Machines list', async ({ page }) => {
	await loginAs(page, 'member');
	await page.goto('/');

	const runningCard = page.locator('article.machine-card', { hasText: 'max-server' });
	const stoppedCard = page.locator('article.machine-card', { hasText: 'max-stopped' });
	await expect(runningCard).toBeVisible();
	await expect(stoppedCard).toBeVisible();

	const cardImg = runningCard.locator('img.pv-img');
	await expect(cardImg).toBeVisible({ timeout: 10_000 });
	await expect
		.poll(() => cardImg.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0))
		.toBe(true);

	await expect(stoppedCard.locator('img.pv-img')).toHaveCount(0);
});
