// Machine Software tab & standalone Runbooks on a Linux machine:
// guided checklist pack completion, runbook default parameter seeding, and axe compliance.
import AxeBuilder from '@axe-core/playwright';
import type { APIRequestContext } from '@playwright/test';
import { expect, expectNoOverflow, loginAs, resetFixture, test, USERS } from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

async function seedGuidedLinuxPackAndRunbook(request: APIRequestContext) {
	const packRes = await request.post('/api/packs', {
		headers: { 'x-testlab-test-user': USERS.admin },
		data: {
			manifest: {
				schema_version: 1,
				slug: 'linux-tools',
				name: 'Linux Diagnostics',
				version: '1.0.0',
				description: 'Guided checklist pack for Linux.',
				category: 'diagnostics',
				params: [],
				os: {
					linux: {
						mode: 'guided',
						guided: {
							steps: ['Check `systemctl status` inside the guest.', 'Verify network DNS.']
						}
					}
				},
				health: { on_revert: false, on_boot: false }
			}
		}
	});
	expect(packRes.ok(), await packRes.text()).toBeTruthy();
	const pack = (await packRes.json()) as { id: string; slug: string; name: string };

	const rbRes = await request.post('/api/runbooks', {
		headers: { 'x-testlab-test-user': USERS.admin },
		data: {
			manifest: {
				schema_version: 1,
				slug: 'linux-diag',
				name: 'Linux quick check',
				description: 'Collect basic guest diagnostics.',
				category: 'diagnostics',
				confirm: false,
				safety_snapshot: false,
				params: [{ key: 'target', label: 'Target host', kind: 'string', default: 'localhost' }],
				os: {
					linux: {
						shell: 'bash',
						script: 'echo "ok"'
					}
				}
			}
		}
	});
	expect(rbRes.ok(), await rbRes.text()).toBeTruthy();
	return { pack };
}

test('Linux machine Software tab: guided checklist completion and runbook default param seeding', async ({
	page,
	request
}) => {
	const ids = await resetFixture(request, 'linux-agent');
	const { pack } = await seedGuidedLinuxPackAndRunbook(request);

	// Attach the guided pack to the machine by recording step 0.
	const stepRes = await request.post(
		`/api/machines/${ids.machines['max-ubuntu']}/packs/${pack.id}/guided-step`,
		{
			headers: { 'x-testlab-test-user': USERS.member },
			data: { step_index: 0, done: true }
		}
	);
	expect(stepRes.ok(), await stepRes.text()).toBeTruthy();

	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-ubuntu']}?tab=software`);
	const panel = page.getByRole('tabpanel', { name: 'Software' });
	await expect(panel.getByRole('heading', { name: 'Software packs' })).toBeVisible();

	// Verify Runbooks section auto-selects the first compatible runbook AND seeds its default param.
	const runbooks = page.getByRole('region', { name: 'Runbooks' });
	await expect(runbooks.getByText('Linux quick check')).toBeVisible();
	await expect(runbooks.getByLabel('Target host')).toHaveValue('localhost');

	// Verify the guided pack card shows 1 of 2 done, then Mark all done completes it.
	await expect(panel.getByText('Linux Diagnostics')).toBeVisible({ timeout: 15_000 });
	await expect(panel.getByText('Guided checklist (1 of 2)')).toBeVisible();
	await panel.getByRole('button', { name: 'Mark all done' }).click();
	await expect(panel.getByText('Guided checklist (2 of 2)')).toBeVisible({ timeout: 10_000 });

	await expectNoOverflow(page);
	const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);
});

test('Linux machine Software tab surfaces runbook fetch errors instead of hiding them', async ({
	page,
	request
}) => {
	const ids = await resetFixture(request, 'linux-agent');
	await page.route('**/api/runbooks', (route) =>
		route.fulfill({
			status: 500,
			contentType: 'application/json',
			body: JSON.stringify({ code: 'internal', message: 'runbook store offline', hint: null })
		})
	);
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-ubuntu']}?tab=software`);
	const runbooks = page.getByRole('region', { name: 'Runbooks' });
	await expect(runbooks.getByText('Couldn’t load runbooks')).toBeVisible();
	await expect(runbooks.getByText('No runbooks configured')).toHaveCount(0);
});
