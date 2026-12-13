// Real people have long names, logins, machine names, tenants and notes: with the
// `long-values` fixture, nothing may overflow its card, row, button or badge, or scroll the
// page sideways, at desktop and phone widths, on every page and tab that shows them
// (expectNoOverflow). long-values.spec.ts has the checks for specific fixes.
import { LONG } from '../screens';
import {
	expect,
	expectNoOverflow,
	loginAs,
	resetFixture,
	test,
	WIDTHS,
	type Seeded
} from '../support';
import type { Page } from '@playwright/test';

const ADMIN = LONG.admin;
const MEMBER = LONG.owner;
const SHARED = LONG.shared;
const STOPPED = LONG.unbroken;

let seeded: Seeded;
test.beforeEach(async ({ request }) => {
	seeded = await resetFixture(request, 'long-values');
});

const main = (page: Page) => page.getByRole('main');

for (const width of WIDTHS) {
	test.describe(`at ${width}px`, () => {
		test.beforeEach(async ({ page }) => {
			await page.setViewportSize({ width, height: 900 });
		});

		test('Machines list: cards, tabs and the shell', async ({ page }) => {
			await loginAs(page, MEMBER);
			await page.goto('/');
			await expect(main(page).getByRole('link', { name: SHARED })).toBeVisible();
			await expectNoOverflow(page);
			await page
				.getByRole('group', { name: 'Whose machines' })
				.getByRole('button', { name: /^Team/ })
				.click();
			await expect(main(page).getByRole('link', { name: STOPPED })).toBeVisible();
			await expectNoOverflow(page);
			await loginAs(page, ADMIN);
			await page.goto('/?view=team');
			await expect(
				main(page).getByRole('link', { name: 'contractor-private-sandbox-for-escalation-esc-0' })
			).toBeVisible();
			await expectNoOverflow(page);
		});

		test('Machine page: every tab', async ({ page }) => {
			await loginAs(page, MEMBER);
			// A long snapshot description too.
			const id = seeded.machines[SHARED];
			const r = await page.request.post(`/api/machines/${id}/snapshots`, {
				headers: { 'x-testlab-test-user': MEMBER },
				data: {
					name: 'after-agent-install-and-first-successful-registration',
					description:
						'Agent installed from https://downloads.example.com/agents/windows/agent-manager-setup-very-long-file-name-v9.9.9.msi, registered and verified in the console.'
				}
			});
			expect(r.ok()).toBe(true);
			await page.goto(`/machines/${id}`);
			await expect(page.getByRole('heading', { level: 1, name: SHARED })).toBeVisible();
			await expectNoOverflow(page);
			for (const tab of ['Snapshots', 'Software', 'Activity']) {
				await page.getByRole('tab', { name: new RegExp(`^${tab}`) }).click();
				await expect(page.getByRole('tab', { name: new RegExp(`^${tab}`) })).toHaveAttribute(
					'aria-selected',
					'true'
				);
				await page.waitForTimeout(200);
				await expectNoOverflow(page);
			}
		});

		test('Machine page: a stopped machine, as the admin', async ({ page }) => {
			await loginAs(page, ADMIN);
			await page.goto(`/machines/${seeded.machines[STOPPED]}`);
			await expect(page.getByRole('heading', { level: 1, name: STOPPED })).toBeVisible();
			await expectNoOverflow(page);
		});

		test('New machine wizard: every step', async ({ page }) => {
			await loginAs(page, MEMBER);
			await page.goto('/machines/new');
			await expect(page.getByRole('heading', { name: 'Choose an operating system' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('button', { name: 'Next: size' }).click();
			await expectNoOverflow(page);
			await page.getByRole('button', { name: 'Next: software' }).click();
			await expect(page.getByRole('heading', { name: 'Software packs' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('button', { name: 'Next: review and name' }).click();
			await page
				.getByLabel(/Machine name/)
				.fill('quality-assurance-regression-ubuntu-noble-2404-x');
			await expectNoOverflow(page);
		});

		test('Software and Nodes pages fit without overflow', async ({ page }) => {
			await loginAs(page, ADMIN);
			await page.goto('/software');
			await expect(page.getByRole('heading', { level: 1, name: 'Software' })).toBeVisible();
			await expectNoOverflow(page);
			await page.goto('/admin/nodes');
			await expect(page.getByRole('heading', { level: 1, name: 'Compute nodes' })).toBeVisible();
			await expectNoOverflow(page);

			await loginAs(page, MEMBER);
			await page.goto('/settings/security');
			await expect(page.getByRole('heading', { level: 1, name: 'Security' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('tab', { name: /^Active sessions/ }).click();
			await expectNoOverflow(page);
		});

		test('Team and System: people, groups, quotas, health, retention, alerts, and audit log', async ({
			page
		}) => {
			await loginAs(page, ADMIN);
			await page.goto('/admin/team');
			await expect(page.getByRole('table', { name: 'People and quotas' })).toBeVisible();
			await expectNoOverflow(page);
			await page
				.getByRole('button', {
					name: /^Edit Maximiliane Alexandra Theodora von Hohenzollern-Sigmaringen/
				})
				.click();
			await expectNoOverflow(page);
			await page.getByRole('tab', { name: /^Groups/ }).click();
			await expect(page.getByRole('region', { name: 'Project groups' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('tab', { name: 'Default quotas' }).click();
			await expect(page.getByRole('region', { name: 'Default quotas' })).toBeVisible();
			await expectNoOverflow(page);

			await page.goto('/admin/system');
			await expect(page.getByRole('region', { name: 'Control plane health' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('tab', { name: 'Lifecycle & retention' }).click();
			await expect(page.getByRole('region', { name: 'Data retention & cleanup' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('tab', { name: /^Alerts/ }).click();
			await expect(page.getByRole('region', { name: 'Webhooks' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('tab', { name: 'Audit log' }).click();
			await expect(page.getByRole('table', { name: 'Audit log' })).toBeVisible();
			await expectNoOverflow(page);
		});

		test('Images and Help', async ({ page }) => {
			await loginAs(page, ADMIN);
			await page.goto('/images');
			await expect(page.getByRole('tablist', { name: 'Image library sections' })).toBeVisible();
			await expectNoOverflow(page);
			await page.getByRole('tab', { name: /^Library files/ }).click();
			await expect(page.getByRole('heading', { name: 'Files in the library' })).toBeVisible();
			await expectNoOverflow(page);
			await page.goto('/help');
			await expect(page.getByRole('heading', { level: 1 })).toBeVisible();
			await expectNoOverflow(page);
		});

		test('Console toolbar with a long machine name', async ({ page }) => {
			await loginAs(page, MEMBER);
			await page.goto(`/machines/${seeded.machines[STOPPED]}/console`);
			await expect(
				page.getByRole('alert').getByRole('heading', { name: `${STOPPED} isn’t running` })
			).toBeVisible();
			await expectNoOverflow(page);
		});
	});
}
