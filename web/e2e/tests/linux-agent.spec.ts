// The ControlUp agent on a Linux machine, against labd-e2e's scripted Ubuntu guest:
// install with ControlUp's install script, check, collect logs (files + journal), uninstall,
// and a failed install that says why. Fixture: linux-agent.json.
import { expect, loginAs, resetFixture, test, USERS } from '../support';
import type { APIRequestContext, Page } from '@playwright/test';

const main = (page: Page) => page.getByRole('main');

async function uploadScript(request: APIRequestContext, profileId: string) {
	const r = await request.put(
		`/api/agent-profiles/${profileId}/installers/linux?file_name=sip-install-v2.sh`,
		{
			headers: { 'x-testlab-test-user': USERS.admin, 'content-type': 'application/octet-stream' },
			data: Buffer.from('#!/bin/sh\n# ControlUp Edge DX Linux Agent Installer\n')
		}
	);
	expect(r.ok(), await r.text()).toBeTruthy();
}

test('Linux: install, check status, collect logs, uninstall', async ({ page, request }) => {
	const ids = await resetFixture(request, 'linux-agent');
	const profileId = ids.agent_profiles['Linux tenant'];
	expect(profileId).toBeDefined();
	if (profileId) await uploadScript(request, profileId);
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-ubuntu']}?tab=agent`);

	await main(page).getByLabel('Agent profile').selectOption({ label: 'Linux tenant, automatic' });
	// Start on first boot is Windows-only.
	await expect(page.getByRole('group', { name: 'For a base image' })).toHaveCount(0);
	await expect(
		main(page).getByText('Zips the agent’s log files and its systemd journal for download.')
	).toBeVisible();
	await main(page).getByRole('button', { name: 'Install agent' }).click();

	await expect(
		page
			.getByRole('tabpanel', { name: 'Agent' })
			.getByText('ControlUp Edge DX agent installed and running.')
	).toBeVisible({ timeout: 15_000 });
	await expect(
		main(page).getByText('ControlUp Edge DX Service (avaceesip.service): Running')
	).toBeVisible();
	await expect(
		main(page).getByRole('definition').filter({ hasText: 'Linux tenant' })
	).toBeVisible();
	// Members never see the tenant.
	await expect(main(page)).not.toContainText('linux.example.com');

	await main(page).getByRole('button', { name: 'Check status' }).click();
	await expect(main(page).getByRole('button', { name: 'Check status' })).toBeEnabled({
		timeout: 15_000
	});
	await expect(
		page
			.getByRole('tabpanel', { name: 'Agent' })
			.getByText('ControlUp Edge DX agent installed and running.')
	).toBeVisible();

	await main(page).getByRole('button', { name: 'Collect logs' }).click();
	await expect(main(page).getByRole('link', { name: 'Download the newest logs' })).toBeVisible({
		timeout: 15_000
	});

	await main(page).getByRole('button', { name: 'Uninstall' }).click();
	await page
		.getByRole('alertdialog', { name: 'Remove the agent from max-ubuntu?' })
		.getByRole('button', { name: 'Uninstall' })
		.click();
	await expect(
		main(page)
			.getByText('The agent isn’t installed.')
			.or(main(page).getByText("The agent isn't installed."))
	).toBeVisible({ timeout: 15_000 });
	await expect(main(page).getByRole('button', { name: 'Install agent' })).toBeVisible();
});

test('Linux: a failed install says why and can be tried again', async ({ page, request }) => {
	const ids = await resetFixture(request, 'linux-agent');
	await loginAs(page, 'member');
	await page.goto(`/machines/${ids.machines['max-ubuntu']}?tab=agent`);
	// "Download latest" can't reach ControlUp from labd-e2e (its proxy is a dead port).
	await main(page).getByLabel('Agent profile').selectOption({ label: 'Linux download, automatic' });
	await main(page).getByRole('button', { name: 'Install agent' }).click();
	await expect(
		main(page)
			.getByRole('status')
			.filter({
				hasText:
					/^The install failed: .*Couldn't download the agent installer from https:\/\/downloads\.example\.invalid\//
			})
	).toBeVisible({ timeout: 15_000 });
	await expect(
		page.getByRole('tabpanel', { name: 'Agent' }).getByText('Install failed', { exact: true })
	).toBeVisible();
	await expect(main(page).getByRole('button', { name: 'Try installing again' })).toBeVisible();
});

test('admin: switching Linux to Automatic fills in the install script command', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/agents');
	const edit = page.getByRole('region', { name: 'Edit “Lab tenant”' });
	await edit
		.getByRole('group', { name: 'Install method for Linux' })
		.getByRole('button', { name: 'Automatic' })
		.click();
	await expect(edit.getByText('Installer (install script or .deb)')).toBeVisible();
	await expect(edit.locator('#cmd-linux')).toHaveValue(
		'/bin/sh "{installer}" -t "{tenant}" -d "{code}"'
	);
	await expect(
		edit
			.getByRole('group', { name: 'Where the Linux installer comes from' })
			.getByRole('button', { name: 'Download latest from ControlUp' })
	).toHaveAttribute('aria-pressed', 'true');
	await edit.getByRole('button', { name: 'Save profile' }).click();
	await expect(
		page.getByRole('region', { name: 'Notifications' }).getByText('Profile “Lab tenant” saved')
	).toBeVisible();

	// labd refuses a command the install script can't take.
	await edit.locator('#cmd-linux').fill('/bin/sh "{installer}" -t "{tenant}"');
	await edit.getByRole('button', { name: 'Save profile' }).click();
	// Validation error is attached to the command field itself, with labd's hint.
	await expect(edit.locator('#cmd-linux')).toHaveAttribute('aria-invalid', 'true');
	await expect(edit.getByRole('alert')).toContainText(
		/The Linux install command won't work: it doesn't pass the registration code/
	);
});
