// Network conditions (badges, the machine page's Network section) and creating
// several machines at once. The `network` fixture: Max has an offline, a slow (Slow WAN), a
// stopped isolated (group lab1) and a normal machine, 3 running of his 5; Olga's private
// machine is offline.
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import { expect, expectNoOverflow, loginAs, resetFixture, test, type Seeded } from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

const card = (page: Page, name: string) => page.getByRole('article', { name });
const toast = (page: Page, title: string | RegExp) =>
	page.getByRole('region', { name: 'Notifications' }).getByText(title, { exact: true });
const network = (page: Page) => page.getByRole('region', { name: 'Network' });

async function noAxeViolations(page: Page) {
	const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);
}

async function open(page: Page, ids: Seeded, name: string) {
	await page.goto(`/machines/${ids.machines[name]}`);
	await expect(page.getByRole('heading', { level: 1, name })).toBeVisible();
}

test('cards show the network condition; normal shows nothing', async ({ page, request }) => {
	await resetFixture(request, 'network');
	await loginAs(page, 'member');
	await page.goto('/');
	await expect(card(page, 'max-offline').getByTestId('net-badge')).toHaveText('Network: Offline');
	await expect(card(page, 'max-slow').getByTestId('net-badge')).toHaveText('Network: Slow WAN');
	await expect(card(page, 'max-slow').getByTestId('net-badge')).toHaveAttribute(
		'title',
		'Network: Slow WAN (300 ms ±20 ms, 2 Mbit/s)'
	);
	await expect(card(page, 'max-isolated').getByTestId('net-badge')).toHaveText('Network: Isolated');
	await expect(card(page, 'max-normal').getByTestId('net-badge')).toHaveCount(0);
	await noAxeViolations(page);
	await page.setViewportSize({ width: 390, height: 844 });
	await expectNoOverflow(page);
});

test('change the network live from the machine page, then back to normal', async ({
	page,
	request,
	pageAs
}) => {
	const ids = await resetFixture(request, 'network');
	await loginAs(page, 'member');
	await open(page, ids, 'max-normal');
	await expect(network(page).getByTestId('net-current')).toContainText('Normal');

	await network(page).getByRole('button', { name: 'Change network…' }).click();
	const pick = network(page).getByLabel('Network condition');
	await pick.selectOption({ label: 'Lossy (40 ms ±10 ms, 5% loss)' });
	await expect(
		network(page).getByText('40 ms ±10 ms, 5% loss. Adds latency, packet loss or a bandwidth cap.')
	).toBeVisible();
	await noAxeViolations(page);
	await network(page).getByRole('button', { name: 'Apply' }).click();
	await expect(toast(page, 'max-normal: Lossy (40 ms ±10 ms, 5% loss)')).toBeVisible();
	await expect(network(page).getByTestId('net-current')).toContainText(
		'Lossy (40 ms ±10 ms, 5% loss) In effect now.'
	);
	await expect(page.getByRole('main').getByTestId('net-badge').first()).toHaveText(
		'Network: Lossy'
	);

	// Custom values: bounds are checked before labd is asked.
	await network(page).getByRole('button', { name: 'Change network…' }).click();
	await pick.selectOption({ label: 'Custom…' });
	await network(page).getByLabel('Latency (ms)').fill('9000');
	await expect(network(page).getByText('Latency must be 0 to 5000 ms.')).toBeVisible();
	await expect(network(page).getByRole('button', { name: 'Apply' })).toBeDisabled();
	await network(page).getByLabel('Latency (ms)').fill('250');
	await network(page).getByLabel('Bandwidth (kbit/s)').fill('512');
	await page.setViewportSize({ width: 390, height: 844 });
	await expectNoOverflow(page);
	await noAxeViolations(page);
	await network(page).getByRole('button', { name: 'Apply' }).click();
	await expect(toast(page, 'max-normal: Custom (250 ms, 512 kbit/s)')).toBeVisible();

	await network(page).getByRole('button', { name: 'Back to normal' }).click();
	await expect(toast(page, 'max-normal is back on the normal network')).toBeVisible();
	await expect(page.getByRole('main').getByTestId('net-badge')).toHaveCount(0);

	// The audit log says who changed it, from what to what.
	const admin = await pageAs('admin');
	await admin.goto('/admin/system?tab=audit');
	const log = admin.getByRole('table', { name: 'Audit log' });
	await expect(
		log.getByRole('row').filter({ hasText: 'Custom (250 ms, 512 kbit/s) to Normal' })
	).toContainText('Changed the network');
});

test('isolated takes a group; a stopped machine gets it when it starts', async ({
	page,
	request
}) => {
	const ids = await resetFixture(request, 'network');
	await loginAs(page, 'member');
	await open(page, ids, 'max-isolated');
	await expect(network(page).getByTestId('net-current')).toContainText(
		'Isolated (lab1) Takes effect when it starts.'
	);
	await network(page).getByRole('button', { name: 'Change network…' }).click();
	await expect(network(page).getByLabel('Network condition')).toHaveValue('isolated');
	await network(page).getByLabel('Group (optional)').fill('lab2');
	await network(page).getByRole('button', { name: 'Apply' }).click();
	await expect(toast(page, 'max-isolated: Isolated (lab2)')).toBeVisible();
});

test('people with view-only access see a machine’s network but can’t change it', async ({
	page,
	request
}) => {
	const ids = await resetFixture(request, 'network');
	// Grant member view-only share on olga-private so they can inspect but not control it.
	const dirResp = await request.get('/api/users/directory', {
		headers: { 'x-testlab-test-user': 'olga@example.com' }
	});
	expect(dirResp.ok()).toBe(true);
	const dir = (await dirResp.json()) as { id: string; login: string }[];
	const member = dir.find((u) => u.login === 'member@example.com');
	expect(member).toBeDefined();
	const shareResp = await request.patch(`/api/machines/${ids.machines['olga-private']}`, {
		headers: { 'x-testlab-test-user': 'olga@example.com' },
		data: { shares: [{ user_id: member!.id, access: 'view' }] }
	});
	expect(shareResp.ok()).toBe(true);

	await loginAs(page, 'member');
	await open(page, ids, 'olga-private');
	await expect(network(page).getByTestId('net-current')).toContainText('Offline');
	await expect(network(page).getByRole('button', { name: /network/ })).toHaveCount(0);
});

test('create several at once: names, network, quota, and the batch on the machines page', async ({
	page,
	request
}) => {
	await resetFixture(request, 'network');
	await loginAs(page, 'member');
	await page.goto('/machines/new');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('radio', { name: /^Small/ }).click();
	await page.getByRole('button', { name: /Advanced options/ }).click();
	await page.getByLabel('Network', { exact: true }).selectOption({ label: 'Offline' });
	await expect(
		page.getByText('Like an unplugged cable. The desktop and terminal still work.')
	).toBeVisible();
	await page.getByRole('button', { name: 'Next: software' }).click();
	await page.getByRole('button', { name: 'Next: review and name' }).click();

	await page.getByLabel('Machine name').fill('agent');
	await page.getByLabel('How many').fill('3');
	await expect(page.getByLabel('Base name')).toHaveValue('agent');
	await expect(page.getByText('Creates agent-1 to agent-3.')).toBeVisible();
	await expect(page.getByText(/Network: Offline, kept until you delete it/)).toBeVisible();
	// 3 running + 3 is over Max's 5: it says how many fit, and offers that.
	const over = page.getByRole('alert');
	await expect(over).toContainText('Only 2 of 3 fit.');
	await expect(page.getByRole('button', { name: 'Create 3 machines' })).toBeDisabled();
	await noAxeViolations(page);
	await page.setViewportSize({ width: 390, height: 844 });
	await expectNoOverflow(page);
	await over.getByRole('button', { name: 'Create 2 instead' }).click();
	await expect(page.getByText('Creates agent-1 to agent-2.')).toBeVisible();
	await page.getByRole('button', { name: 'Create 2 machines' }).click();

	await expect(page).toHaveURL(/\/\?batch=/);
	const batch = page.getByRole('region', { name: /machines: agent-1 to agent-2$/ });
	await expect(batch).toBeVisible();
	await expect(page.getByRole('region', { name: 'All 2 ready: agent-1 to agent-2' })).toBeVisible({
		timeout: 15_000
	});
	await expect(card(page, 'agent-1').getByTestId('net-badge')).toHaveText('Network: Offline');
	await expect(card(page, 'agent-2').getByTestId('net-badge')).toHaveText('Network: Offline');
	await noAxeViolations(page);
	await expectNoOverflow(page);
	await page.getByRole('button', { name: 'Dismiss' }).click();
	await expect(page.getByTestId('batch-progress')).toHaveCount(0);
});

test('How many takes 1 to 10', async ({ page, request }) => {
	await resetFixture(request, 'network');
	await loginAs(page, 'member');
	await page.goto('/machines/new');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('radio', { name: /^Small/ }).click();
	await page.getByRole('button', { name: 'Next: software' }).click();
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await page.getByLabel('Machine name').fill('max');
	await page.getByLabel('How many').fill('11');
	await expect(page.getByText('Create 1 to 10 at once.')).toBeVisible();
	await expect(page.getByRole('button', { name: 'Create machine' })).toBeDisabled();
	await page.getByLabel('How many').fill('2');
	await expect(page.getByText('Creates max-1 to max-2.')).toBeVisible();
	await expect(page.getByRole('button', { name: 'Create 2 machines' })).toBeEnabled();
});
