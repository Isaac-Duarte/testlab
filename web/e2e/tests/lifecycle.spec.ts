// "Deletes itself" (expiry) and idle hibernation / auto-stop, as people see them. The `lifecycle`
// fixture has a machine that expires tomorrow, one idle for 3 h 35 min (hibernates in 25 min with
// the default 4 h), and one with Keep running on.
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import {
	expect,
	loginAs,
	resetFixture,
	runLifecyclePass,
	test,
	waitForJobs,
	type Seeded
} from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];

const card = (page: Page, name: string) => page.getByRole('article', { name });
const toast = (page: Page, title: string | RegExp) =>
	page.getByRole('region', { name: 'Notifications' }).getByText(title, { exact: true });
const detail = (page: Page, label: string) =>
	page
		.getByRole('main')
		.locator('dl > div')
		.filter({ has: page.getByText(label, { exact: true }) })
		.locator('dd');

async function open(page: Page, ids: Seeded, name: string) {
	await page.goto(`/machines/${ids.machines[name]}`);
	await expect(page.getByRole('heading', { level: 1, name })).toBeVisible();
}

async function noAxeViolations(page: Page) {
	const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);
}

test('cards warn before a machine deletes itself or hibernates for being idle', async ({
	page,
	request
}) => {
	await resetFixture(request, 'lifecycle');
	await loginAs(page, 'member');
	await page.goto('/');
	await expect(card(page, 'max-expiring').getByText('Deletes itself tomorrow')).toBeVisible();
	await expect(
		card(page, 'max-idle').getByText(/^Hibernates in (24|25) min if idle$/)
	).toBeVisible();
	// Keep running: no countdown; far from the limit: none either.
	await expect(card(page, 'max-long-test').getByText(/if idle/)).toHaveCount(0);
	await expect(card(page, 'max-expiring').getByText(/if idle/)).toHaveCount(0);
	await noAxeViolations(page);
});

test('the owner changes and clears the date; the details say when', async ({ page, request }) => {
	const ids = await resetFixture(request, 'lifecycle');
	await loginAs(page, 'member');
	await open(page, ids, 'max-expiring');
	await expect(detail(page, 'Deletes itself')).toContainText('tomorrow');
	await expect(detail(page, 'Hibernates when idle')).toHaveText('After 4 h without use');

	await page.getByRole('button', { name: 'Change deletion date' }).click();
	await page.getByLabel('Delete it automatically').selectOption({ label: 'In 30 days' });
	await noAxeViolations(page);
	await page.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(toast(page, /^max-expiring deletes itself on /)).toBeVisible();
	await expect(detail(page, 'Deletes itself')).toContainText('in 30 days');

	await page.getByRole('button', { name: 'Change deletion date' }).click();
	await page.getByLabel('Delete it automatically').selectOption({ label: 'Never' });
	await page.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(toast(page, 'max-expiring no longer deletes itself')).toBeVisible();
	await expect(detail(page, 'Deletes itself')).toHaveText('Never');
	await expect(page.getByRole('button', { name: 'Set a deletion date' })).toBeVisible();
});

test('Keep running stops the idle countdown', async ({ page, request }) => {
	const ids = await resetFixture(request, 'lifecycle');
	await loginAs(page, 'member');
	await open(page, ids, 'max-idle');
	await expect(detail(page, 'Hibernates when idle')).toHaveText(/^In (24|25) min, if still idle$/);
	const keep = page.getByRole('checkbox', { name: /Keep running/ });
	await expect(keep).not.toBeChecked();
	await keep.check();
	await expect(toast(page, 'max-idle keeps running when idle')).toBeVisible();
	await expect(detail(page, 'Hibernates when idle')).toHaveText('Never (Keep running is on)');
	await page.goto('/');
	await expect(card(page, 'max-idle').getByText(/if idle/)).toHaveCount(0);
});

test('people who can only use a machine see the dates but can’t change them', async ({
	page,
	request
}) => {
	const ids = await resetFixture(request, 'lifecycle');
	await loginAs(page, 'member');
	await open(page, ids, 'olga-shared');
	await expect(detail(page, 'Deletes itself')).toContainText('in 7 days');
	await expect(page.getByRole('checkbox', { name: /Keep running/ })).toHaveCount(0);
	await expect(page.getByRole('button', { name: /deletion date/ })).toHaveCount(0);
});

test('admins switch automatic cleanup on the System page', async ({ page, request }) => {
	const ids = await resetFixture(request, 'lifecycle');
	await loginAs(page, 'admin');
	await page.goto('/admin/system?tab=lifecycle');
	const section = page.getByRole('region', { name: 'Automatic cleanup' });
	await expect(section.getByText('hibernated after 4 h')).toBeVisible();
	await section.getByRole('button', { name: 'Change' }).click();
	await section.getByRole('checkbox', { name: /Delete machines when their date passes/ }).uncheck();
	await section.getByLabel('Hibernate idle machines after (hours)').fill('0');
	await noAxeViolations(page);
	await section.getByRole('button', { name: 'Save' }).click();
	await expect(toast(page, 'Automatic cleanup saved')).toBeVisible();
	await expect(section.getByText('kept (automatic deletion is off)')).toBeVisible();
	await expect(section.getByText('never hibernated or stopped')).toBeVisible();

	// Cards stop warning, and the machine page says why.
	await page.goto('/?view=team');
	await expect(card(page, 'max-expiring').getByText(/Deletes itself/)).toHaveCount(0);
	await expect(card(page, 'max-idle').getByText(/if idle/)).toHaveCount(0);
	await open(page, ids, 'max-expiring');
	await expect(detail(page, 'Deletes itself')).toContainText('(automatic deletion is off)');
	await expect(detail(page, 'Hibernates when idle')).toHaveText('Never (off for everyone)');
});

test('a machine hibernated for being idle says so until it resumes', async ({ page, request }) => {
	const ids = await resetFixture(request, 'machine-states');
	await runLifecyclePass(request);
	await waitForJobs(request, 'member');
	await loginAs(page, 'member');
	await page.goto('/');
	const cardEl = page.getByRole('article', { name: 'max-idle' });
	await expect(cardEl.getByText('Hibernated after 4 h idle. Uses no RAM.')).toBeVisible({
		timeout: 10_000
	});
	// Someone else's stop doesn't claim idleness.
	await expect(page.getByRole('article', { name: 'max-win-plain' })).not.toContainText('idle.');
	await page.goto(`/machines/${ids.machines['max-idle']}`);
	await expect(page.getByRole('main').getByText(/Hibernated after 4 h idle, since/)).toBeVisible();
	await page.getByRole('button', { name: 'Resume', exact: true }).click();
	await expect(toast(page, 'max-idle is running')).toBeVisible({
		timeout: 10_000
	});
	await page.goto('/');
	await expect(page.getByRole('article', { name: 'max-idle' })).not.toContainText('idle.');
});

test('hibernate, resume, and discard saved state on a machine', async ({ page, request }) => {
	const ids = await resetFixture(request, 'lifecycle');
	await loginAs(page, 'member');
	await open(page, ids, 'max-expiring');

	await page.getByRole('button', { name: 'Hibernate', exact: true }).click();
	await expect(toast(page, 'max-expiring is hibernated')).toBeVisible({ timeout: 10_000 });
	await expect(page.getByRole('button', { name: 'Resume', exact: true })).toBeVisible();
	await expect(
		page.getByRole('button', { name: 'Discard saved state', exact: true })
	).toBeVisible();
	await noAxeViolations(page);

	await page.getByRole('button', { name: 'Resume', exact: true }).click();
	await expect(toast(page, 'max-expiring is running')).toBeVisible({ timeout: 10_000 });
	await expect(page.getByRole('button', { name: 'Hibernate', exact: true })).toBeVisible();

	await page.getByRole('button', { name: 'Hibernate', exact: true }).click();
	await expect(toast(page, 'max-expiring is hibernated')).toBeVisible({ timeout: 10_000 });
	await page.getByRole('button', { name: 'Discard saved state', exact: true }).click();
	await page
		.getByRole('alertdialog', { name: 'Discard saved state for max-expiring?' })
		.getByRole('button', { name: 'Discard saved state', exact: true })
		.click();
	await expect(toast(page, 'max-expiring is stopped')).toBeVisible({ timeout: 10_000 });
	await expect(page.getByRole('button', { name: 'Start', exact: true })).toBeVisible();
});

test('admins switch idle action to stop and idle machines stop', async ({ page, request }) => {
	const ids = await resetFixture(request, 'machine-states');
	await loginAs(page, 'admin');
	await page.goto('/admin/system?tab=lifecycle');
	const section = page.getByRole('region', { name: 'Automatic cleanup' });
	await section.getByRole('button', { name: 'Change' }).click();
	await section.getByLabel('Idle action').selectOption('stop');
	await noAxeViolations(page);
	await section.getByRole('button', { name: 'Save' }).click();
	await expect(toast(page, 'Automatic cleanup saved')).toBeVisible();
	await expect(section.getByText('stopped after 4 h')).toBeVisible();

	await runLifecyclePass(request);
	await waitForJobs(request, 'admin');
	await page.goto('/?view=team');
	const cardEl = page.getByRole('article', { name: 'max-idle' });
	await expect(cardEl.getByText('Stopped after 4 h idle. Uses no RAM.')).toBeVisible({
		timeout: 10_000
	});
	await open(page, ids, 'max-idle');
	await expect(page.getByRole('main').getByText(/Stopped after 4 h idle, since/)).toBeVisible();
});
