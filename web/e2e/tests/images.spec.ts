// Images: each OS's checklist (ready, installer but no base image, not automated), what
// admins can do in fake mode (use a file on the host, delete, start a build), how a failed
// download is shown (fake mode has no internet), and the member's read-only view.
import { writeFileSync } from 'node:fs';
import {
	expect,
	expectNoOverflow,
	loginAs,
	resetFixture,
	test,
	waitForJobs,
	WIDTHS
} from '../support';
import type { Page } from '@playwright/test';

const card = (page: Page, os: string) => page.getByRole('region', { name: new RegExp(`^${os}`) });
const steps = (page: Page, os: string) => page.getByRole('list', { name: `${os}: what it needs` });
const step = (page: Page, os: string, label: string) =>
	steps(page, os)
		.getByRole('listitem')
		.filter({ has: page.getByText(label, { exact: true }) });
const toasts = (page: Page) => page.getByRole('region', { name: 'Notifications' });
const VIRTIO = 'virtio-win drivers and guest tools';

test('the three states: ready, installer but no base image, not automated', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/images');

	// Ready: anyone can create machines from it.
	const ubuntu = card(page, 'Ubuntu Server 24.04');
	await expect(ubuntu.getByText('Ready to use')).toBeVisible();
	await expect(ubuntu.getByText('Ready. Anyone can create machines from it.')).toBeVisible();
	await expect(
		ubuntu.getByRole('link', { name: 'New Ubuntu Server 24.04 machine' })
	).toHaveAttribute('href', '/machines/new?os=ubuntu-24.04-server');

	// Windows 11: the installer is there, the drivers disc and the base image aren't.
	const win = card(page, 'Windows 11');
	await expect(win.getByText('1 of 3 steps done.')).toBeVisible();
	await expect(step(page, 'Windows 11', 'Installer ISO')).toContainText('Ready');
	await expect(step(page, 'Windows 11', VIRTIO)).toContainText('Not added yet');
	const base = step(page, 'Windows 11', 'Base image');
	await expect(base).toContainText('Waiting');
	await expect(base).toContainText(`Can be built once the ${VIRTIO} are ready.`);
	await expect(base.getByRole('button')).toHaveCount(0);

	// Ubuntu Desktop is built on the Ubuntu Server image, which is ready.
	const desk = card(page, 'Ubuntu Desktop 24.04');
	await expect(desk.getByText('1 of 2 steps done.')).toBeVisible();
	await expect(step(page, 'Ubuntu Desktop 24.04', 'Ubuntu Server 24.04 image')).toContainText(
		'Ready'
	);
	const deskBase = step(page, 'Ubuntu Desktop 24.04', 'Base image');
	await expect(deskBase).toContainText(
		'Installs the desktop on it, about 30 min, longer on a busy host. Needs the Ubuntu archive.'
	);
	await deskBase.getByRole('button', { name: 'Build base image…' }).click();
	const dialog = page.getByRole('dialog', { name: 'Build the Ubuntu Desktop 24.04 base image?' });
	await expect(dialog).toContainText(
		'Installs the desktop on the Ubuntu Server 24.04 image in a temporary machine'
	);
	await expect(dialog).toContainText('Uses 4 GB of compute node RAM while it runs.');
	await dialog.getByRole('button', { name: 'Not now' }).click();

	// Not automated: listed with the reason, no actions.
	const later = page.getByRole('region', { name: 'Not automated yet' });
	await expect(later.getByText('macOS 26', { exact: true })).toBeVisible();
	await expect(
		later.getByText(
			'No Mac node is enrolled on this controller. Join a macOS lab-node worker to create macOS 26 machines.'
		)
	).toBeVisible();
	await expect(later.getByRole('button')).toHaveCount(0);

	// The files table lists both files with their sizes.
	await page.getByRole('tab', { name: /^Library files/ }).click();
	const files = page.getByRole('table', { name: 'Files in the library' });
	await expect(files.getByRole('row')).toHaveCount(3);
	await expect(
		files.getByRole('row').filter({ hasText: 'Installer or driver disc for Windows 11' })
	).toContainText('4.3 GB');
});

test('a download fails without internet and says why, then can be tried again', async ({
	page
}) => {
	await loginAs(page, 'admin');
	await page.goto('/images');
	const virtio = step(page, 'Windows 11', VIRTIO);
	await virtio.getByRole('button', { name: 'Download', exact: true }).click();

	// A toast that says what failed and what to do.
	await expect(toasts(page).getByText(`Couldn’t download ${VIRTIO}`)).toBeVisible({
		timeout: 10_000
	});
	await expect(toasts(page).getByText(/^Check the host's internet connection/)).toBeVisible();

	// The step says it didn't work, in a sentence (no "backend error:" log prefix), and offers it again.
	await expect(virtio).toContainText('Didn’t work');
	await expect(virtio).not.toContainText('backend error');
	await expect(virtio.getByText(/^Downloading .* failed/)).toBeVisible();
	await expect(virtio.getByRole('button', { name: 'Download again' })).toBeVisible();
	await page.getByRole('tab', { name: /^Library files/ }).click();
	const files = page.getByRole('table', { name: 'Files in the library' });
	await expect(files).not.toContainText('backend error');
	await expect(files.getByRole('row').filter({ hasText: 'Didn’t work' })).toHaveCount(1);
});

test('first run: no base images yet, and a failed Ubuntu download', async ({ page, request }) => {
	await resetFixture(request, 'empty');
	await loginAs(page, 'admin');
	await page.goto('/images');
	await expect(page.getByRole('note').filter({ hasText: 'No base images yet.' })).toContainText(
		'Ubuntu Server is quickest'
	);
	await page.getByRole('tab', { name: /^Library files/ }).click();
	await expect(
		page.getByRole('region', { name: 'Files in the library' }).getByText('No files yet.')
	).toBeVisible();
	await page.getByRole('tab', { name: /^OS setup/ }).click();
	const ubuntu = step(page, 'Ubuntu Server 24.04', 'Base image');
	// The page's one primary action.
	const download = ubuntu.getByRole('button', { name: 'Download', exact: true });
	await expect(download).toHaveClass(/btn-pri/);
	await download.click();
	await expect(ubuntu).toContainText('Didn’t work', { timeout: 10_000 });
	await expect(ubuntu).not.toContainText('backend error');
	await expect(ubuntu.getByRole('button', { name: 'Download again' })).toBeVisible();
});

test('use a file on the host: checks the path, then adds it; the base image can then be built', async ({
	page
}, testInfo) => {
	await loginAs(page, 'admin');
	await page.goto('/images');
	await step(page, 'Windows 11', VIRTIO)
		.getByRole('button', { name: 'Use controller file…' })
		.click();
	const dialog = page.getByRole('dialog', { name: `Add the ${VIRTIO} file` });
	await expect(dialog).toBeVisible();
	const path = dialog.getByLabel('Controller local path');
	await expect(path).toBeFocused();

	// Checked as you go: a relative path, a folder.
	await path.fill('virtio-win.iso');
	await dialog.getByRole('button', { name: 'Add and check it' }).click();
	await expect(
		dialog.getByText('Use the full path, starting with /, like /srv/iso/Win11.iso.')
	).toBeVisible();
	await expect(path).toHaveAttribute('aria-invalid', 'true');
	await path.fill('/srv/iso/');
	await expect(dialog.getByText('That’s a folder. Enter the file’s path.')).toBeVisible();

	// A path that isn't there: labd says so, in the dialog.
	const missing = testInfo.outputPath('not-there.iso');
	await path.fill(missing);
	await dialog.getByRole('button', { name: 'Add and check it' }).click();
	const err = dialog.getByRole('alert');
	await expect(err).toContainText('Couldn’t add that file');
	await expect(err).toContainText("can't be opened on the host");
	await expect(err).toContainText('the file must be on the Testlab host itself');

	// A real (small, fake) file: checked and added.
	const file = testInfo.outputPath('virtio-win.iso');
	writeFileSync(file, 'not really an ISO, just bytes to hash');
	await path.fill(file);
	await dialog.getByRole('button', { name: 'Add and check it' }).click();
	await expect(dialog).toBeHidden();
	await expect(toasts(page).getByText(`${VIRTIO} is in the library`)).toBeVisible({
		timeout: 10_000
	});
	await expect(step(page, 'Windows 11', VIRTIO)).toContainText('Ready');
	await expect(step(page, 'Windows 11', VIRTIO)).toContainText(file);
	await expect(card(page, 'Windows 11').getByText('2 of 3 steps done.')).toBeVisible();
	await page.getByRole('tab', { name: /^Library files/ }).click();
	const files = page.getByRole('table', { name: 'Files in the library' });
	await expect(
		files.getByRole('row').filter({ hasText: 'registered on controller' })
	).toBeVisible();
	await page.getByRole('tab', { name: /^OS setup/ }).click();

	// The base image is now the next thing to do. Its dialog says what a build takes;
	// fake mode can't really build one, so stop there.
	const build = step(page, 'Windows 11', 'Base image').getByRole('button', {
		name: 'Build base image…'
	});
	await expect(build).toBeVisible();
	await build.click();
	const confirm = page.getByRole('dialog', { name: 'Build the Windows 11 base image?' });
	await expect(confirm).toContainText('about 15 min, longer on a busy host');
	await expect(confirm).toContainText('Uses 8 GB of compute node RAM while it runs.');
	await confirm.getByRole('button', { name: 'Not now' }).click();
	await expect(confirm).toBeHidden();
	await expect(step(page, 'Windows 11', 'Base image')).toContainText('Not added yet');
});

test('delete an installer: asks first, then the step is open again', async ({ page }) => {
	await loginAs(page, 'admin');
	await page.goto('/images?tab=files');
	const files = page.getByRole('table', { name: 'Files in the library' });
	await files.getByRole('button', { name: 'Delete Windows 11' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Delete Windows 11?' });
	await expect(dialog).toBeVisible();
	await dialog.getByRole('button', { name: 'Keep it' }).click();
	await expect(dialog).toBeHidden();
	await expect(files.getByRole('row')).toHaveCount(3);

	await files.getByRole('button', { name: 'Delete Windows 11' }).click();
	await dialog.getByRole('button', { name: /^Delete/ }).click();
	await expect(dialog).toBeHidden();
	await expect(toasts(page).getByText('Windows 11 was removed from the library')).toBeVisible();
	await expect(files.getByRole('row')).toHaveCount(2);
	await page.getByRole('tab', { name: /^OS setup/ }).click();
	await expect(step(page, 'Windows 11', 'Installer ISO')).toContainText('Not added yet');
	await expect(
		step(page, 'Windows 11', 'Installer ISO').getByRole('button', { name: 'Upload ISO…' })
	).toBeVisible();
	await expect(
		step(page, 'Windows 11', 'Installer ISO').getByRole('button', {
			name: 'Use controller file…'
		})
	).toBeVisible();
	await expect(card(page, 'Windows 11').getByText('0 of 3 steps done.')).toBeVisible();
});

test('a member sees the same states, read-only', async ({ page }) => {
	await loginAs(page, 'member');
	await page.goto('/images');
	const main = page.getByRole('main');
	await expect(
		main
			.getByRole('note')
			.filter({ hasText: 'Only admins and operators can add, build, or delete catalog images.' })
	).toBeVisible();
	await expect(
		card(page, 'Ubuntu Server 24.04').getByRole('link', { name: 'New Ubuntu Server 24.04 machine' })
	).toBeVisible();
	// A ready OS doesn't show members its checklist; one that isn't says who can help.
	await expect(steps(page, 'Ubuntu Server 24.04')).toHaveCount(0);
	await expect(card(page, 'Windows 11').getByText('Not set up yet. Ask an admin.')).toBeVisible();
	await expect(
		main.getByRole('button', {
			name: /Build base image|Download|Add the file|Use controller file|Use a file on the host|Use host file|Upload ISO|Delete /
		})
	).toHaveCount(0);
	// No host paths or delete buttons for members in Library files.
	await page.getByRole('tab', { name: /^Library files/ }).click();
	await expect(page.getByRole('table', { name: 'Files in the library' })).toBeVisible();
	await expect(main).not.toContainText('/images/iso/');
	await expect(main.getByRole('button', { name: /^Delete / })).toHaveCount(0);
});

for (const width of WIDTHS) {
	test(`nothing overflows at ${width}px, as admin and member, with a failed download`, async ({
		page
	}) => {
		await page.setViewportSize({ width, height: 900 });
		await loginAs(page, 'admin');
		await page.goto('/images');
		await step(page, 'Windows 11', VIRTIO)
			.getByRole('button', { name: 'Download', exact: true })
			.click();
		await expect(step(page, 'Windows 11', VIRTIO)).toContainText('Didn’t work', {
			timeout: 10_000
		});
		await expectNoOverflow(page, page.getByRole('main'));
		await loginAs(page, 'member');
		await page.reload();
		await expect(card(page, 'Windows 11')).toBeVisible();
		await expectNoOverflow(page, page.getByRole('main'));
	});
}

test('a cancelled build says Cancelled and offers Build again', async ({ page, request }) => {
	await resetFixture(request, 'machine-states');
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
	await page.getByRole('tab', { name: /^Library files/ }).click();
	await expect(
		page
			.getByRole('table', { name: 'Files in the library' })
			.getByRole('row')
			.filter({ hasText: 'Ubuntu Desktop' })
	).toContainText('Cancelled');
	await expectNoOverflow(page);
});

test('an image in use names the machines that use it', async ({ page, request }) => {
	await resetFixture(request, 'machine-states');
	// As an admin: Max already runs 3 machines, his limit.
	await loginAs(page, 'admin');
	const imgs = (await (await page.request.get('/api/images')).json()) as {
		id: string;
		name: string;
	}[];
	const win11FirstBoot = imgs.find((i) => i.name === 'Win11 first boot')!.id;
	const r = await page.request.post('/api/machines', {
		data: {
			name: 'ada-from-base',
			os: 'windows',
			os_variant: 'win11-24h2',
			size: 'medium',
			base_image_id: win11FirstBoot,
			take_clean_snapshot: false
		}
	});
	expect(r.ok(), await r.text()).toBe(true);
	await waitForJobs(page.request, 'admin');
	await page.goto('/images?tab=custom');
	const made = page.getByRole('region', { name: 'Made from machines' });
	await made.getByRole('button', { name: 'Delete Win11 first boot' }).click();
	const dialog = page.getByRole('alertdialog', { name: 'Win11 first boot can’t be deleted yet' });
	await expect(dialog).toContainText('A machine is linked to it (ada-from-base). Delete it first.');
});
