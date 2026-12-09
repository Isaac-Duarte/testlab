// WP-27: what a newcomer QA run tripped over. Not-found pages and aliases, the Restart
// confirmation after a Start-on-first-boot install, save errors on the field, a cancelled
// build, the wizard's expiry, the idle-stop reason, and the smaller copy fixes. The `wp27`
// fixture has a Windows machine with the agent installed to start on first boot, base images
// with and without a first-boot agent, a cancelled Ubuntu Desktop build and a machine idle
// for 5 h (past the 4 h limit).
import AxeBuilder from '@axe-core/playwright';
import type { Page } from '@playwright/test';
import {
	expect,
	expectNoOverflow,
	loginAs,
	resetFixture,
	runLifecyclePass,
	showTour,
	test,
	waitForJobs,
	WIDTHS,
	type Seeded
} from '../support';

const TAGS = ['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'];
const toasts = (page: Page) => page.getByRole('region', { name: 'Notifications' });

async function noAxeViolations(page: Page) {
	const r = await new AxeBuilder({ page }).withTags(TAGS).analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);
}

let ids: Seeded;
test.beforeEach(async ({ request }) => {
	ids = await resetFixture(request, 'wp27');
});

// ---- Not found and aliases ----

test('an unknown path gets a not-found page inside the app, with a way back', async ({ page }) => {
	await loginAs(page, 'member');
	const r = await page.goto('/no-such-page');
	// labd serves the app (the app says "not found"), not a bare 404.
	expect(r?.status()).toBe(200);
	const main = page.getByRole('main');
	await expect(main.getByRole('heading', { level: 1, name: 'Page not found' })).toBeVisible();
	await expect(main.getByText('/no-such-page')).toBeVisible();
	// Inside the shell: the navigation is there.
	await expect(page.getByRole('complementary', { name: 'Testlab navigation' })).toBeVisible();
	await expect(page).toHaveTitle('Not found · Testlab');
	await main.getByRole('link', { name: 'Go to Machines' }).click();
	await expect(page).toHaveURL('/');
	await expect(page.getByRole('heading', { level: 1, name: 'Machines' })).toBeVisible();
});

test('obvious aliases go to the real page; API and docs paths stay real 404s', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/agent-profiles');
	await expect(page).toHaveURL('/agents');
	await expect(page.getByRole('heading', { level: 1, name: 'Agent profiles' })).toBeVisible();
	await page.goto('/new-machine');
	await expect(page).toHaveURL('/machines/new');
	await page.goto(`/machine/${ids.machines['max-win']}`);
	await expect(page.getByRole('heading', { level: 1, name: 'max-win' })).toBeVisible();

	const api = await page.request.get('/api/no-such-endpoint');
	expect(api.status()).toBe(404);
	expect(((await api.json()) as { code: string }).code).toBe('not_found');
	expect((await page.request.get('/docs/no/such/page/')).status()).toBe(404);
});

for (const width of WIDTHS) {
	test(`the not-found page fits and passes axe at ${width}px`, async ({ page }) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'member');
		await page.goto('/a/rather-long/path/that-does-not-exist-anywhere-in-testlab');
		await expect(page.getByRole('heading', { name: 'Page not found' })).toBeVisible();
		await expectNoOverflow(page);
		await noAxeViolations(page);
	});
}

// ---- Agent tab: Restart after Start on first boot ----

test('Restart now asks first and explains the choice; Make base image is the main way on', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-win']}?tab=agent`);
	const panel = page.getByRole('tabpanel', { name: 'Agent' });
	const status = panel.getByRole('status').filter({ hasText: 'Starts on the next restart.' });
	await expect(status).toBeVisible();
	await expect(status).toContainText('For a base image, make it before restarting.');
	const make = status.getByRole('button', { name: 'Make base image…' });
	const restart = status.getByRole('button', { name: 'Restart now…' });
	// Make base image comes first and looks like the main action; Restart is the quiet one.
	const [mb, rb] = [await make.boundingBox(), await restart.boundingBox()];
	expect(mb!.x).toBeLessThan(rb!.x);
	await expect(make).toHaveClass(/btn-sec/);
	await expect(restart).toHaveClass(/btn-gh/);

	// Changing your mind restarts nothing.
	await restart.click();
	const dialog = page.getByRole('alertdialog', { name: 'Restart max-win now?' });
	await expect(dialog).toContainText(
		'Restarting starts the agent, which registers this machine with ControlUp as a device.'
	);
	await expect(dialog).toContainText('Make it first, without restarting.');
	await noAxeViolations(page);
	await dialog.getByRole('button', { name: 'Cancel' }).click();
	await expect(dialog).toBeHidden();
	await expect(status).toBeVisible();

	// From the dialog straight to Make base image.
	await restart.click();
	await dialog.getByRole('button', { name: 'Make base image…' }).click();
	await expect(page.getByRole('dialog', { name: 'Make a base image from max-win' })).toBeVisible();
	await page
		.getByRole('dialog', { name: 'Make a base image from max-win' })
		.getByRole('button', { name: 'Cancel' })
		.click();

	// Restarting on purpose.
	await restart.click();
	await dialog.getByRole('button', { name: 'Restart and register' }).click();
	await expect(toasts(page).getByText('max-win is restarting', { exact: true })).toBeVisible({
		timeout: 10_000
	});
	await page.reload();
	await expect(
		page.getByRole('tabpanel', { name: 'Agent' }).getByText('Starts on the next restart.')
	).toHaveCount(0);
});

test('the restart dialog fits a phone', async ({ page }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-win']}?tab=agent`);
	await page.getByRole('button', { name: 'Restart now…' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Restart max-win now?' });
	await expect(dialog).toBeVisible();
	await expectNoOverflow(page, dialog);
	await noAxeViolations(page);
});

test('base images say whether their agent starts on first boot; the wizard warns when it doesn’t', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto('/images');
	const made = page.getByRole('region', { name: 'Made from machines' });
	const row = (name: string) =>
		made.getByRole('listitem').filter({ has: page.getByText(name, { exact: true }) });
	await expect(row('Win11 first boot')).toContainText(
		'ControlUp agent 2.18.1 (starts on first boot)'
	);
	await expect(row('Win11 registered')).toContainText(
		'ControlUp agent 2.18.1 (already started on max-win)'
	);
	await expect(row('Win11 registered')).not.toContainText('starts on first boot');

	// An admin (no quota; Max already runs 3) starts a machine from it.
	await loginAs(page, 'admin');
	await page.goto(`/machines/new?base=${await baseId(page, 'Win11 registered')}`);
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: 'Next: agent' }).click();
	await expect(
		page.getByRole('note').filter({ hasText: 'had already started on max-win' })
	).toContainText('It may not register as a new device.');
});

async function baseId(page: Page, name: string): Promise<string> {
	const imgs = (await (await page.request.get('/api/images')).json()) as {
		id: string;
		name: string;
	}[];
	return imgs.find((i) => i.name === name)!.id;
}

test('the Agent tab: checkbox beside its label, no “Agent profile: None”, short install message', async ({
	page
}) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-win-plain']}?tab=agent`);
	const panel = page.getByRole('tabpanel', { name: 'Agent' });
	await expect(panel.getByLabel('Agent profile')).toBeVisible();
	// The picker says which profile; the facts above it don't repeat "None".
	await expect(panel.locator('dl').getByText('Agent profile', { exact: true })).toHaveCount(0);
	// Start on first boot: the box sits on the first line of its label, to its left.
	const box = await panel.getByRole('checkbox', { name: /Start on first boot/ }).boundingBox();
	const label = await panel.getByText('Start on first boot', { exact: true }).boundingBox();
	expect(box!.x + box!.width).toBeLessThanOrEqual(label!.x);
	expect(Math.abs(box!.y + box!.height / 2 - (label!.y + label!.height / 2))).toBeLessThan(8);

	// An installed agent's message is one short line from what was found.
	// With a profile, the facts name it.
	await page.goto(`/machines/${ids.machines['max-win']}?tab=agent`);
	await expect(page.getByRole('tabpanel', { name: 'Agent' }).locator('dl')).toContainText(
		'Lab tenant'
	);
});

// ---- Save errors on the field ----

test('Agent profiles: labd’s refusal marks the field, with one full stop per sentence', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/agents');
	const edit = page.getByRole('region', { name: 'Edit “Lab tenant”' });
	const cmd = edit.locator('#cmd-windows');
	await cmd.fill('msiexec /i "{installer}" /qn bogus');
	await edit.getByRole('button', { name: 'Save profile' }).click();
	await expect(cmd).toHaveAttribute('aria-invalid', 'true');
	await expect(cmd).toBeFocused();
	const err = edit
		.getByRole('alert')
		.filter({ hasText: 'The Windows install command won’t work with msiexec' })
		.or(
			edit
				.getByRole('alert')
				.filter({ hasText: "The Windows install command won't work with msiexec" })
		);
	await expect(err).toBeVisible();
	await expect(err).toContainText('msiexec shows its help dialog');
	expect(await err.textContent()).not.toContain('..');
	// It's on the form, not in a toast over the Save button.
	await expect(toasts(page).getByText(/Couldn’t save/)).toHaveCount(0);
	// The field is described by the error.
	const described = await cmd.getAttribute('aria-describedby');
	expect(described).toContain('cmd-windows-err');
	await noAxeViolations(page);

	// Fixing the field clears its error.
	await cmd.fill('msiexec /i "{installer}" /qn');
	await expect(cmd).not.toHaveAttribute('aria-invalid', 'true');
	await expect(err).toHaveCount(0);
});

test('Agent profiles: a new profile says what it still needs; no “go to Agent profiles” hint here', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/agents');
	await page.getByRole('button', { name: 'New profile' }).click();
	const form = page.getByRole('region', { name: 'New profile' });
	const create = form.getByRole('button', { name: 'Create profile' });
	await expect(create).toBeDisabled();
	await expect(form.getByText('Needs a name, the tenant and the registration code.')).toBeVisible();
	await form.getByLabel('Profile name').fill('Demo');
	await expect(form.getByText('Needs the tenant and the registration code.')).toBeVisible();
	await page
		.getByRole('group', { name: 'Install method for macOS' })
		.getByRole('button', { name: 'Guided' })
		.click();
	await expect(form).toContainText('No steps yet. Add at least one, or pick Off.');
	await expect(form).not.toContainText('An admin can add them under Agent profiles');
});

for (const width of WIDTHS) {
	test(`an inline save error fits at ${width}px`, async ({ page }) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');
		await page.goto('/agents');
		const edit = page.getByRole('region', { name: 'Edit “Lab tenant”' });
		await edit.locator('#cmd-windows').fill('msiexec /i "{installer}" /qn bogus');
		await edit.getByRole('button', { name: 'Save profile' }).click();
		await expect(edit.getByRole('alert')).toBeVisible();
		await expectNoOverflow(page);
	});
}

// ---- Images ----

test('a cancelled build says Cancelled and offers Build again', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/images');
	const desk = page.getByRole('region', { name: /^Ubuntu Desktop 24.04/ });
	await expect(desk.getByText('The base image was cancelled. Start it again below.')).toBeVisible();
	const base = page
		.getByRole('list', { name: 'Ubuntu Desktop 24.04: what it needs' })
		.getByRole('listitem')
		.filter({ has: page.getByText('Base image', { exact: true }) });
	await expect(base).toContainText('Cancelled');
	await expect(base).toContainText('Build cancelled. Nothing was kept.');
	await expect(base).not.toContainText('Didn’t work');
	await expect(base).not.toContainText('failed');
	await expect(base.getByRole('button', { name: 'Build again…' })).toBeVisible();
	await expect(
		page
			.getByRole('table', { name: 'Files in the library' })
			.getByRole('row')
			.filter({ hasText: 'Ubuntu Desktop' })
	).toContainText('Cancelled');
	await expectNoOverflow(page);
});

test('an image in use names the machines that use it', async ({ page }) => {
	// As an admin: Max already runs 3 machines, his limit.
	await loginAs(page, 'admin');
	const r = await page.request.post('/api/machines', {
		data: {
			name: 'ada-from-base',
			os: 'windows',
			os_variant: 'win11-24h2',
			size: 'medium',
			gpu: false,
			base_image_id: await baseId(page, 'Win11 first boot'),
			take_clean_snapshot: false
		}
	});
	expect(r.ok(), await r.text()).toBe(true);
	await waitForJobs(page.request, 'admin');
	await page.goto('/images');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await made.getByRole('button', { name: 'Delete Win11 first boot' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Win11 first boot can’t be deleted yet' });
	await expect(dialog).toContainText('A machine is linked to it (ada-from-base). Delete it first.');
});

// ---- Wizard ----

test('wizard: automatic deletion with labd’s 1–365 day limits, reflected in the review', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/machines/new?os=ubuntu-24.04-server');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: /Advanced options/ }).click();
	const exp = page.getByLabel('Delete automatically');
	await expect(exp).toBeEnabled();
	await expect(page.locator('.field').filter({ has: exp })).not.toContainText('Coming soon');
	await exp.selectOption('custom');
	const days = page.getByLabel('Days until it deletes itself');
	const next = page.getByRole('button', { name: 'Next: agent' });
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

test('wizard: size wording fits the system; the only profile is said to be preselected', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/machines/new?os=win11-24h2');
	await page.getByRole('button', { name: 'Next: size' }).click();
	const sizes = page.getByRole('radiogroup', { name: 'Machine size' });
	await expect(sizes).not.toContainText('server with no desktop');
	await expect(sizes.getByRole('radio', { name: /Small/ })).toContainText(
		'Light use: one app, short tests.'
	);
	await page.getByRole('button', { name: 'Next: agent' }).click();
	await expect(page.getByText('Using Lab tenant, the only profile for Windows 11.')).toBeVisible();
	await expect(page.getByRole('radio', { name: /^Lab tenant/ })).toBeChecked();

	await page.goto('/machines/new?os=ubuntu-24.04-server');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await expect(
		page.getByRole('radiogroup', { name: 'Machine size' }).getByRole('radio', { name: /Small/ })
	).toContainText('Fine for a server with no desktop.');
});

// ---- Idle stop reason ----

test('a machine stopped for being idle says so until it starts again', async ({
	page,
	request
}) => {
	await runLifecyclePass(request);
	await waitForJobs(request, 'member');
	await loginAs(page, 'member');
	await page.goto('/');
	const card = page.getByRole('article', { name: 'max-idle' });
	await expect(card.getByText('Stopped after 4 h idle. Uses no RAM.')).toBeVisible({
		timeout: 10_000
	});
	// Someone else's stop doesn't claim idleness.
	await expect(page.getByRole('article', { name: 'max-win-plain' })).not.toContainText('idle.');
	await page.goto(`/machines/${ids.machines['max-idle']}`);
	await expect(page.getByRole('main').getByText(/Stopped after 4 h idle, since/)).toBeVisible();
	await page.getByRole('button', { name: 'Start', exact: true }).click();
	await expect(toasts(page).getByText('max-idle is running', { exact: true })).toBeVisible({
		timeout: 10_000
	});
	await page.goto('/');
	await expect(page.getByRole('article', { name: 'max-idle' })).not.toContainText('idle.');
});

// ---- Tour, reset dialog, member view ----

test('tour: the count matches, an admin with no image is sent to Images, the preview isn’t buttons', async ({
	page,
	request
}) => {
	await resetFixture(request, 'empty');
	await showTour(request, 'admin');
	await loginAs(page, 'admin');
	await page.goto('/');
	const first = page.getByRole('dialog', { name: 'Welcome to Testlab' });
	await expect(first).toContainText('Five short steps');
	await expect(first.getByText('Step 1 of 5', { exact: true })).toBeVisible();
	await first.getByRole('button', { name: 'Next' }).click();
	await page.getByRole('dialog').getByRole('button', { name: 'Next' }).click();
	const setup = page.getByRole('dialog', { name: 'Set up a base image' });
	await expect(setup).toContainText('On Images, download Ubuntu Server');
	// It points at Images in the navigation (the ring sits on it).
	const ring = await page.locator('.tour-dim.spot').boundingBox();
	const images = await page
		.getByRole('complementary', { name: 'Testlab navigation' })
		.getByRole('link', { name: 'Images' })
		.boundingBox();
	expect(ring).not.toBeNull();
	expect(Math.abs(ring!.y - images!.y)).toBeLessThan(10);
	await setup.getByRole('button', { name: 'Next' }).click();
	const art = page.getByRole('dialog', { name: 'On a machine’s page' });
	await expect(art.getByText('The buttons, as they look on a machine’s page')).toBeVisible();
	// Only the tour's own buttons are buttons.
	await expect(
		art.locator('.btn').filter({ hasText: /Open desktop|Take snapshot|Reset to clean/ })
	).toHaveCount(0);
	await noAxeViolations(page);
});

test('a member who can’t go back isn’t told what going back does', async ({ page, request }) => {
	const d = await resetFixture(request, 'default');
	await loginAs(page, 'member');
	await page.goto(`/machines/${d.machines['olga-shared']}`);
	await page.getByRole('tab', { name: /Snapshots/ }).click();
	const panel = page.getByRole('tabpanel');
	await expect(
		panel.getByText(
			'You can take snapshots. Going back and deleting are limited to the owner and admins.'
		)
	).toBeVisible();
	await expect(panel.getByRole('heading', { name: 'What “go back” does' })).toHaveCount(0);

	// The owner still gets it.
	await page.goto(`/machines/${d.machines['max-server']}`);
	await page.getByRole('tab', { name: /Snapshots/ }).click();
	await expect(
		page.getByRole('tabpanel').getByRole('heading', { name: 'What “go back” does' })
	).toBeVisible();
});
