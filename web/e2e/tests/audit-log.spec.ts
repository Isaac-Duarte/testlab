// Team audit log: bounded scrollable container with sticky header, client-side pagination,
// filter/page-size resets, and full-set CSV export.
import { readFileSync } from 'node:fs';
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';

interface MockAuditEntry {
	id: number;
	at: string;
	user_id: string | null;
	user_login: string;
	action: string;
	target_kind: string;
	target_id: string | null;
	detail: Record<string, unknown>;
}

function makeEntries(count: number, adminCount: number): MockAuditEntry[] {
	const base = Date.parse('2026-12-09T12:00:00Z');
	return Array.from({ length: count }, (_, i) => {
		const isAdmin = i < adminCount;
		const n = count - i;
		const at = new Date(base - i * 60_000).toISOString();
		if (isAdmin) {
			return {
				id: n,
				at,
				user_id: null,
				user_login: 'admin@example.com',
				action: 'setting.update',
				target_kind: 'setting',
				target_id: 'team_contact',
				detail: { key: `setting-${String(n)}` }
			};
		}
		return {
			id: n,
			at,
			user_id: null,
			user_login: 'member@example.com',
			action: 'machine.start',
			target_kind: 'machine',
			target_id: `m-${String(n)}`,
			detail: { name: `vm-${String(n).padStart(3, '0')}` }
		};
	});
}

test('audit log paginates, keeps header sticky while scrolling, resets on filter/page-size change, and exports all matching rows', async ({
	page
}) => {
	const entries = makeEntries(60, 12);
	await page.route('**/api/audit**', (route) =>
		route.fulfill({
			status: 200,
			contentType: 'application/json',
			body: JSON.stringify(entries)
		})
	);

	await loginAs(page, 'admin');
	await page.goto('/admin/system?tab=audit');

	const section = page.getByRole('region', { name: 'Audit log' });
	const scroller = page.getByRole('region', {
		name: 'Audit log, scrolls horizontally and vertically'
	});
	const table = page.getByRole('table', { name: 'Audit log' });
	const pager = page.getByRole('navigation', { name: 'Audit log pagination' });

	// Initial page: 25 rows of 60 (plus 1 header row).
	await expect(table.getByRole('row')).toHaveCount(26);
	await expect(section.getByText('Showing 1–25 of 60')).toBeVisible();
	await expect(pager.getByText('Page 1 of 3')).toBeVisible();
	await expect(pager.getByRole('button', { name: 'Previous' })).toBeDisabled();
	await expect(pager.getByRole('button', { name: 'Next' })).toBeEnabled();

	// Bounded vertical scroll container with sticky header.
	const metrics = await scroller.evaluate((el) => {
		el.scrollTop = 180;
		const head = el.querySelector('.trow.head');
		return {
			scrollTop: el.scrollTop,
			clientHeight: el.clientHeight,
			scrollHeight: el.scrollHeight,
			containerTop: el.getBoundingClientRect().top,
			headTop: head ? head.getBoundingClientRect().top : -1
		};
	});
	expect(metrics.clientHeight).toBeLessThanOrEqual(520);
	expect(metrics.scrollHeight).toBeGreaterThan(metrics.clientHeight);
	expect(metrics.scrollTop).toBeGreaterThan(0);
	expect(Math.abs(metrics.headTop - metrics.containerTop)).toBeLessThanOrEqual(1);

	// Next page updates range, enables Previous, and resets scrollTop to 0.
	await pager.getByRole('button', { name: 'Next' }).click();
	await expect(section.getByText('Showing 26–50 of 60')).toBeVisible();
	await expect(pager.getByText('Page 2 of 3')).toBeVisible();
	await expect(pager.getByRole('button', { name: 'Previous' })).toBeEnabled();
	await expect(pager.getByRole('button', { name: 'Next' })).toBeEnabled();
	expect(await scroller.evaluate((el) => el.scrollTop)).toBe(0);

	// Last page has remaining 10 rows and disables Next.
	await pager.getByRole('button', { name: 'Next' }).click();
	await expect(table.getByRole('row')).toHaveCount(11);
	await expect(section.getByText('Showing 51–60 of 60')).toBeVisible();
	await expect(pager.getByText('Page 3 of 3')).toBeVisible();
	await expect(pager.getByRole('button', { name: 'Next' })).toBeDisabled();

	// Export CSV still exports ALL 60 matching rows (1 header + 60 rows), not just page 3.
	const [download] = await Promise.all([
		page.waitForEvent('download'),
		section.getByRole('button', { name: 'Export CSV' }).click()
	]);
	const csvPath = await download.path();
	expect(csvPath).toBeTruthy();
	const csvLines = readFileSync(csvPath, 'utf8').trim().split('\n');
	expect(csvLines).toHaveLength(61);

	// Changing page size resets to page 1.
	await pager.getByLabel('Rows').selectOption('50');
	await expect(table.getByRole('row')).toHaveCount(51);
	await expect(section.getByText('Showing 1–50 of 60')).toBeVisible();
	await expect(pager.getByText('Page 1 of 2')).toBeVisible();

	// Switching filter while on page 2 resets back to page 1.
	await pager.getByRole('button', { name: 'Next' }).click();
	await expect(pager.getByText('Page 2 of 2')).toBeVisible();
	await section
		.getByRole('group', { name: 'Filter audit log' })
		.getByRole('button', { name: 'Admin' })
		.click();
	await expect(table.getByRole('row')).toHaveCount(13);
	await expect(section.getByText('Showing 1–12 of 12')).toBeVisible();
	await expect(pager.getByText('Page 1 of 1')).toBeVisible();
	await expect(pager.getByRole('button', { name: 'Previous' })).toBeDisabled();
	await expect(pager.getByRole('button', { name: 'Next' })).toBeDisabled();

	// Check layout doesn't overflow at desktop and phone widths.
	for (const width of WIDTHS) {
		await page.setViewportSize({ width, height: 900 });
		await expectNoOverflow(page);
	}
});
