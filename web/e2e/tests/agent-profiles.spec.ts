// Agent profiles: create, edit, use in the New machine wizard, delete; what bad input says;
// what members see (names and methods, never tenants or codes).
import AxeBuilder from '@axe-core/playwright';
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';
import type { Page } from '@playwright/test';

const toasts = (page: Page) => page.getByRole('region', { name: 'Notifications' });
const tiles = (page: Page) => page.getByRole('region', { name: 'Profiles' });
const tile = (page: Page, name: string) =>
	tiles(page).getByRole('button', { name: new RegExp(`^${name}`) });

async function newProfile(page: Page, p: { name: string; tenant: string; code: string }) {
	await page.getByRole('button', { name: 'New profile' }).click();
	const form = page.getByRole('region', { name: 'New profile' });
	await form.getByLabel('Profile name').fill(p.name);
	await form.getByLabel('Tenant').fill(p.tenant);
	await form.getByLabel('Registration code').fill(p.code);
	return form;
}

test('create a profile, edit it, use it for a new machine; a used profile can’t be deleted', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/agents');
	const form = await newProfile(page, {
		name: 'Field demo',
		tenant: 'field-demo.example.com',
		code: 'E2E-CODE-0002'
	});
	// Ubuntu machines get guided steps.
	await page
		.getByRole('group', { name: 'Install method for Linux' })
		.getByRole('button', { name: 'Guided' })
		.click();
	await page.getByRole('button', { name: 'Add step' }).first().click();
	await form
		.getByRole('textbox', { name: 'Step 1' })
		.fill('Run `sudo ./install.sh` from the **agent** share.');
	await form.getByRole('button', { name: 'Create profile' }).click();

	await expect(toasts(page).getByText('Profile “Field demo” saved')).toBeVisible();
	const edit = page.getByRole('region', { name: 'Edit “Field demo”' });
	await expect(edit).toBeVisible();
	await expect(tile(page, 'Field demo')).toHaveAttribute('aria-pressed', 'true');
	await expect(tile(page, 'Field demo')).toContainText('field-demo.example.com, Windows, Linux');
	await expect(tile(page, 'Field demo')).toContainText('Not used yet');
	// The code is stored and hidden.
	await expect(edit.getByRole('textbox', { name: 'Registration code, hidden' })).toBeVisible();

	// Edit: a changed tenant; Undo is offered while unsaved, and switching asks via a dialog.
	await edit.getByLabel('Tenant').fill('field-demo-2.example.com');
	await expect(edit.getByText('Unsaved changes')).toBeVisible();
	await expect(edit.getByRole('button', { name: 'Undo changes' })).toBeVisible();
	await page.getByRole('button', { name: 'New profile' }).click();
	const discardDialog = page.getByRole('alertdialog', { name: 'Discard unsaved changes?' });
	await expect(discardDialog).toBeVisible();
	await discardDialog.getByRole('button', { name: 'Keep editing' }).click();
	await expect(discardDialog).toBeHidden();
	await expect(edit.getByLabel('Tenant')).toHaveValue('field-demo-2.example.com');
	await edit.getByRole('button', { name: 'Save profile' }).click();
	await expect(toasts(page).getByText('Profile “Field demo” saved')).toHaveCount(2);
	await expect(tile(page, 'Field demo')).toContainText('field-demo-2.example.com');
	await expect(edit.getByText('Unsaved changes')).toHaveCount(0);
	await page.reload();
	await tile(page, 'Field demo').click();
	await expect(
		page.getByRole('region', { name: 'Edit “Field demo”' }).getByLabel('Tenant')
	).toHaveValue('field-demo-2.example.com');

	// A member picks it in the wizard; Lab tenant (no Linux method) can't be picked for Ubuntu.
	await loginAs(page, 'member');
	await page.goto('/machines/new');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: 'Next: agent' }).click();
	const agents = page.getByRole('radiogroup', { name: 'Software packs' });
	await expect(agents.getByRole('radio', { name: /^Lab tenant/ })).toHaveAttribute(
		'aria-disabled',
		'true'
	);
	await expect(agents.getByRole('radio', { name: /^Lab tenant/ })).toContainText(
		'Not available on Ubuntu Server 24.04.'
	);
	const demo = agents.getByRole('radio', { name: /^Field demo/ });
	await demo.click();
	await expect(demo).toBeChecked();
	await expect(demo).toContainText('Guided');
	// Members never see the tenant.
	await expect(demo).not.toContainText('field-demo');
	await page.getByRole('button', { name: 'Next: review and name' }).click();
	await expect(page.getByRole('definition').filter({ hasText: 'Field demo' })).toBeVisible();
	await page.getByLabel(/Machine name/).fill('e2e-with-agent');
	await page.getByRole('button', { name: 'Create machine' }).click();
	await expect(page.getByRole('heading', { name: 'e2e-with-agent is ready' })).toBeVisible({
		timeout: 15_000
	});

	// Back as admin: it's in use, so it can't be deleted.
	await loginAs(page, 'admin');
	await page.goto('/agents');
	await expect(tile(page, 'Field demo')).toContainText('Used by 1 machine');
	await tile(page, 'Field demo').click();
	await expect(
		page
			.getByRole('region', { name: 'Edit “Field demo”' })
			.getByRole('button', { name: 'Delete profile' })
	).toBeDisabled();
});

test('delete a profile: asks first, then it’s gone', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/agents');
	const edit = page.getByRole('region', { name: 'Edit “Lab tenant”' });
	await edit.getByRole('button', { name: 'Delete profile' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Delete “Lab tenant”?' });
	await expect(dialog).toContainText('Existing agents keep running.');
	await dialog.getByRole('button', { name: 'Keep it' }).click();
	await expect(dialog).toBeHidden();
	await expect(tile(page, 'Lab tenant')).toBeVisible();

	await edit.getByRole('button', { name: 'Delete profile' }).click();
	await dialog.getByRole('button', { name: 'Delete profile' }).click();
	await expect(toasts(page).getByText('Profile “Lab tenant” deleted')).toBeVisible();
	await expect(tiles(page).getByRole('button')).toHaveCount(0);
	await expect(
		tiles(page).getByText('No profiles yet. Create one to install the agent on new machines.')
	).toBeVisible();

	// The wizard has nothing to offer now.
	await page.goto('/machines/new');
	await page.getByRole('button', { name: 'Next: size' }).click();
	await page.getByRole('button', { name: 'Next: agent' }).click();
	await expect(
		page.getByText(
			'No agent profile supports Ubuntu Server 24.04 yet. An admin can add one under Agent profiles.'
		)
	).toBeVisible();
	await expect(page.getByRole('radio', { name: /^No agent/ })).toBeChecked();
});

test('bad input says what’s wrong before saving; labd’s refusal is shown too', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/agents');
	const form = await newProfile(page, {
		name: 'Pasted tenant',
		tenant: 'https://lab.example.com',
		code: 'E2E-CODE-0003'
	});
	const create = form.getByRole('button', { name: 'Create profile' });
	const problem = form.getByRole('status');
	const TENANT =
		'Enter the tenant as the management console shows it, without https://, slashes or spaces.';

	// A pasted URL, a trailing slash, spaces.
	await expect(problem).toHaveText(TENANT);
	await expect(create).toBeDisabled();
	await form.getByLabel('Tenant').fill('lab.example.com/');
	await expect(problem).toHaveText(TENANT);
	await form.getByLabel('Tenant').fill('lab example com');
	await expect(problem).toHaveText(TENANT);
	await expect(create).toBeDisabled();

	// Other fields.
	await form.getByLabel('Tenant').fill('lab-2.example.com');
	await form.getByLabel('Proxy (optional)').fill('http://proxy.example.com:8080');
	await expect(problem).toHaveText('Use host:port for the proxy, like proxy.example.com:8080.');
	await form.getByLabel('Proxy (optional)').fill('');
	await form.getByLabel(/Proxy test IP/).fill('192.0.2.10');
	await expect(problem).toHaveText('A proxy test IP needs a proxy too.');
	await form.getByLabel(/Proxy test IP/).fill('');
	await form.getByLabel('Profile name').fill('   ');
	// A new profile says which required fields are still empty.
	await expect(problem).toHaveText('Needs a name.');
	// Names are capped at labd's limit (64 characters).
	await form.getByLabel('Profile name').fill('x'.repeat(80));
	await expect(form.getByLabel('Profile name')).toHaveValue('x'.repeat(64));
	await form.getByLabel('Profile name').fill('Pasted tenant');
	await expect(problem).toHaveCount(0);
	await expect(form.getByText('Unsaved changes')).toBeVisible();
	await expect(create).toBeEnabled();

	// Something only labd catches (an underscore isn't valid in a host name): it's shown on
	// the Tenant field itself, not in a toast over the Save button; nothing is created.
	await form.getByLabel('Tenant').fill('lab_tenant.example.com');
	await create.click();
	const tenant = form.getByLabel('Tenant');
	await expect(tenant).toHaveAttribute('aria-invalid', 'true');
	await expect(tenant).toBeFocused();
	await expect(form.getByRole('alert')).toContainText("That tenant doesn't look right.");
	await expect(form.getByRole('alert')).toContainText(/without spaces, quotes or https:\/\//);
	await expect(toasts(page).getByText('Couldn’t create the profile')).toHaveCount(0);
	await expect(tile(page, 'Pasted tenant')).toContainText('Not saved yet');
	await expect(form).toBeVisible();
	expect(await (await page.request.get('/api/agent-profiles')).text()).not.toContain(
		'Pasted tenant'
	);
});

test('a member sees names and methods, never tenants or codes', async ({ page }) => {
	await loginAs(page, 'member');
	await page.goto('/agents');
	const list = page.getByRole('list', { name: 'Profiles' });
	const item = list.getByRole('listitem').filter({ hasText: 'Lab tenant' });
	await expect(item).toContainText('Windows: automatic');
	await expect(item).toContainText('Linux: not available');
	const main = page.getByRole('main');
	await expect(main).not.toContainText('lab.example.com');
	await expect(main).not.toContainText('E2E-CODE-0001');
	await expect(main.getByRole('textbox')).toHaveCount(0);
	await expect(main.getByRole('button')).toHaveCount(0);
	// The API doesn't send them either.
	const r = await page.request.get('/api/agent-profiles');
	const body = await r.text();
	expect(body).toContain('Lab tenant');
	expect(body).not.toContain('lab.example.com');
	expect(body).not.toContain('E2E-CODE-0001');
});

for (const width of WIDTHS) {
	test(`new-profile form and a validation message fit at ${width}px`, async ({ page }) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');
		await page.goto('/agents');
		const form = await newProfile(page, {
			name: 'Pasted tenant with a long name for small screens',
			tenant: 'https://emea-field-engineering.tenants.example.com/',
			code: 'E2E-CODE-0004'
		});
		await expect(form.getByRole('status')).toContainText('without https://');
		await expectNoOverflow(page, page.getByRole('main'));
	});
}

test('labd’s refusal marks the field, with one full stop per sentence', async ({ page }) => {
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
	const r = await new AxeBuilder({ page })
		.withTags(['wcag2a', 'wcag2aa', 'wcag21a', 'wcag21aa'])
		.analyze();
	expect(r.violations.flatMap((v) => v.nodes.map((n) => `${v.id}: ${n.target.join(' ')}`))).toEqual(
		[]
	);

	// Fixing the field clears its error.
	await cmd.fill('msiexec /i "{installer}" /qn');
	await expect(cmd).not.toHaveAttribute('aria-invalid', 'true');
	await expect(err).toHaveCount(0);
});

test('a new profile says what it still needs; no “go to Agent profiles” hint here', async ({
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
