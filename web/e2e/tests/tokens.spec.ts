// Scoped API tokens UI: create, show secret once, list active/revoked, revoke, audit log, a11y.
import AxeBuilder from '@axe-core/playwright';
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

test('a user can create, view once, list, and revoke a scoped API token', async ({
	page,
	request
}) => {
	const errors: string[] = [];
	page.on('pageerror', (err) => errors.push(`pageerror: ${err.message}`));
	page.on('console', (msg) => {
		if (msg.type() === 'error') errors.push(`console.error: ${msg.text()}`);
	});

	await loginAs(page, 'admin');
	await page.goto('/');
	await page
		.getByRole('navigation', { name: 'Main' })
		.getByRole('link', { name: 'API tokens' })
		.click();
	await expect(page.getByRole('heading', { level: 1, name: 'API tokens' })).toBeVisible();
	await expect(page.getByText('No API tokens yet.')).toBeVisible();
	await expectNoOverflow(page);

	// Create a new scoped token with machine_prefix and custom expiry.
	await page.getByRole('main').getByRole('button', { name: 'New token' }).first().click();
	await page.getByLabel('Token name').fill('claude-code-laptop');
	await page.getByRole('checkbox', { name: /lab:vm/ }).check();
	await page.getByLabel('Machine name prefix (optional)').fill('ai-');
	await page.getByLabel('Expires in (days)').fill('30');
	await page.getByRole('button', { name: 'Create token' }).click();

	// Plaintext secret is shown once with a warning, Copy button, and Done dismiss button.
	const banner = page.getByRole('region', { name: 'Copy this token now' });
	await expect(banner).toBeVisible();
	await expect(banner.getByRole('button', { name: 'Copy' })).toBeVisible();
	const secret = (await banner.locator('pre').textContent())?.trim() ?? '';
	expect(secret).toMatch(/^lab_[0-9a-f]{8}_/);
	await expectNoOverflow(page);

	// Token appears in the table as Active with scopes and prefix restriction.
	const table = page.getByRole('table', { name: 'API tokens' });
	await expect(table.getByText('claude-code-laptop')).toBeVisible();
	await expect(table.getByText('Active', { exact: true })).toBeVisible();
	await expect(table.getByText('prefix: ai-')).toBeVisible();
	await expect(table.getByText('lab:read', { exact: true })).toBeVisible();
	await expect(table.getByText('lab:vm', { exact: true })).toBeVisible();

	// Reloading hides the one-time secret banner permanently while the token persists without leaking.
	await page.reload();
	await expect(page.getByRole('region', { name: 'Copy this token now' })).toHaveCount(0);
	await expect(table.getByText('claude-code-laptop')).toBeVisible();
	await expect(page.getByText(secret)).toHaveCount(0);

	// Dismissing the one-time secret banner via Done also clears it cleanly.
	await page.getByRole('main').getByRole('button', { name: 'New token' }).first().click();
	await page.getByLabel('Token name').fill('ci-readonly');
	await page.getByRole('button', { name: 'Create token' }).click();
	const secondBanner = page.getByRole('region', { name: 'Copy this token now' });
	await expect(secondBanner).toBeVisible();
	await secondBanner.getByRole('button', { name: 'Done' }).click();
	await expect(page.getByRole('region', { name: 'Copy this token now' })).toHaveCount(0);

	// Revoke the first token via the confirmation dialog.
	await table.getByRole('button', { name: 'Revoke claude-code-laptop' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Revoke “claude-code-laptop”?' });
	await expect(dialog).toBeVisible();
	await dialog.getByRole('button', { name: 'Revoke token' }).click();

	await expect(table.getByText('Revoked', { exact: true })).toBeVisible();
	await expect(table.getByRole('button', { name: 'Revoke claude-code-laptop' })).toHaveCount(0);
	await expectNoOverflow(page);

	// The API reflects the revoked state without ever exposing any secret again.
	const listRes = await request.get('/api/tokens', {
		headers: { 'X-Testlab-Test-User': 'admin@example.com' }
	});
	expect(listRes.status()).toBe(200);
	const listed = (await listRes.json()) as {
		name: string;
		revoked_at: string | null;
		secret?: string;
	}[];
	expect(listed).toHaveLength(2);
	const revokedToken = listed.find((t) => t.name === 'claude-code-laptop');
	const activeToken = listed.find((t) => t.name === 'ci-readonly');
	expect(revokedToken?.revoked_at).not.toBeNull();
	expect(revokedToken?.secret).toBeUndefined();
	expect(activeToken?.revoked_at).toBeNull();
	expect(activeToken?.secret).toBeUndefined();

	// Audit log shows both actions in plain words.
	await page.goto('/admin/system?tab=audit');
	const audit = page.getByRole('table', { name: 'Audit log' });
	await expect(audit.getByText('Created API token').first()).toBeVisible();
	await expect(audit.getByText('Revoked API token')).toBeVisible();

	expect(errors).toEqual([]);
});

for (const width of WIDTHS) {
	test(`API tokens page fits and passes axe at ${width}px`, async ({ page }) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'member');
		await page.goto('/tokens');
		await expect(page.getByRole('heading', { level: 1, name: 'API tokens' })).toBeVisible();
		await page.getByRole('main').getByRole('button', { name: 'New token' }).first().click();
		await expect(page.getByLabel('Token name')).toBeVisible();
		await expectNoOverflow(page);
		const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
		expect(
			r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))
		).toEqual([]);
	});
}
