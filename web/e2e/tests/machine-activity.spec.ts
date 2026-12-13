// Machine Activity tab: server-side pagination for both machine jobs and admin machine audit log,
// bounded scrollable tables with sticky headers, page-size resets, and responsive layout.
import { expect, expectNoOverflow, loginAs, test, WIDTHS } from '../support';

interface MockJob {
	id: string;
	kind: string;
	state: string;
	machine_id: string;
	user_id: string;
	message: string;
	progress: number | null;
	eta_seconds: number | null;
	step_index: number | null;
	step_count: number | null;
	step_label: string | null;
	steps: string[];
	error: null;
	created_at: string;
	updated_at: string;
}

interface MockAuditEntry {
	id: number;
	at: string;
	user_id: string | null;
	user_login: string;
	action: string;
	target_kind: string;
	target_id: string;
	detail: Record<string, unknown>;
}

function makeJobs(machineId: string, count: number): MockJob[] {
	const base = Date.parse('2026-12-09T12:00:00Z');
	return Array.from({ length: count }, (_, i) => {
		const n = count - i;
		const ts = new Date(base - i * 60_000).toISOString();
		return {
			id: `job-${String(n).padStart(3, '0')}`,
			kind: i % 2 === 0 ? 'start_machine' : 'snapshot',
			state: 'succeeded',
			machine_id: machineId,
			user_id: 'u-admin',
			message: `Activity entry #${String(n)}`,
			progress: 1,
			eta_seconds: null,
			step_index: null,
			step_count: null,
			step_label: null,
			steps: [],
			error: null,
			created_at: ts,
			updated_at: ts
		};
	});
}

function makeAudit(machineId: string, count: number): MockAuditEntry[] {
	const base = Date.parse('2026-12-09T12:00:00Z');
	return Array.from({ length: count }, (_, i) => {
		const n = count - i;
		return {
			id: n,
			at: new Date(base - i * 60_000).toISOString(),
			user_id: null,
			user_login: 'admin@example.com',
			action: 'machine.start',
			target_kind: 'machine',
			target_id: machineId,
			detail: { name: `ada-server (#${String(n)})` }
		};
	});
}

test('machine activity and machine audit log paginate via server limit/offset with sticky headers', async ({
	page,
	seeded
}) => {
	const machineId = seeded.machines['ada-server'];
	if (!machineId) throw new Error('missing ada-server in default fixture');
	const allJobs = makeJobs(machineId, 60);
	const allAudit = makeAudit(machineId, 35);
	const jobQueries: Array<{ limit: number; offset: number }> = [];
	const auditQueries: Array<{ limit: number; offset: number }> = [];

	await page.route(`**/api/machines/${machineId}/jobs**`, (route) => {
		const url = new URL(route.request().url());
		const limit = Number(url.searchParams.get('limit') ?? '25');
		const offset = Number(url.searchParams.get('offset') ?? '0');
		jobQueries.push({ limit, offset });
		const items = allJobs.slice(offset, offset + limit);
		return route.fulfill({
			status: 200,
			contentType: 'application/json',
			body: JSON.stringify({
				items,
				total: allJobs.length,
				limit,
				offset,
				has_more: offset + items.length < allJobs.length
			})
		});
	});

	await page.route(`**/api/machines/${machineId}/audit**`, (route) => {
		const url = new URL(route.request().url());
		const limit = Number(url.searchParams.get('limit') ?? '25');
		const offset = Number(url.searchParams.get('offset') ?? '0');
		auditQueries.push({ limit, offset });
		const items = allAudit.slice(offset, offset + limit);
		return route.fulfill({
			status: 200,
			contentType: 'application/json',
			body: JSON.stringify({
				items,
				total: allAudit.length,
				limit,
				offset,
				has_more: offset + items.length < allAudit.length
			})
		});
	});

	await loginAs(page, 'admin');
	await page.goto(`/machines/${machineId}?tab=activity`);

	const activitySection = page.getByRole('region', { name: 'Activity', exact: true });
	const activityScroller = page.getByRole('region', {
		name: 'Activity, scrolls horizontally and vertically'
	});
	const activityTable = page.getByRole('table', { name: 'Activity' });
	const activityPager = page.getByRole('navigation', { name: 'Activity pagination' });

	// Initial page: 25 rows of 60 (+1 header row).
	await expect(activityTable.getByRole('row')).toHaveCount(26);
	await expect(activitySection.getByText('Showing 1–25 of 60')).toBeVisible();
	await expect(activityPager.getByText('Page 1 of 3')).toBeVisible();
	await expect(activityPager.getByRole('button', { name: 'Previous' })).toBeDisabled();
	await expect(activityPager.getByRole('button', { name: 'Next' })).toBeEnabled();
	await expect(activityTable.getByText('Activity entry #60')).toBeVisible();

	// Bounded vertical scroll container with sticky header.
	const metrics = await activityScroller.evaluate((el) => {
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

	// Next page requests offset=25, updates range/page, and resets scrollTop to 0.
	await activityPager.getByRole('button', { name: 'Next' }).click();
	await expect(activitySection.getByText('Showing 26–50 of 60')).toBeVisible();
	await expect(activityPager.getByText('Page 2 of 3')).toBeVisible();
	await expect(activityTable.getByText('Activity entry #35')).toBeVisible();
	await expect(activityPager.getByRole('button', { name: 'Previous' })).toBeEnabled();
	expect(await activityScroller.evaluate((el) => el.scrollTop)).toBe(0);

	// Last page has remaining 10 rows and disables Next.
	await activityPager.getByRole('button', { name: 'Next' }).click();
	await expect(activityTable.getByRole('row')).toHaveCount(11);
	await expect(activitySection.getByText('Showing 51–60 of 60')).toBeVisible();
	await expect(activityPager.getByText('Page 3 of 3')).toBeVisible();
	await expect(activityPager.getByRole('button', { name: 'Next' })).toBeDisabled();

	// Changing page size resets back to page 1 (offset=0) with limit=50.
	await activityPager.getByLabel('Rows').selectOption('50');
	await expect(activityTable.getByRole('row')).toHaveCount(51);
	await expect(activitySection.getByText('Showing 1–50 of 60')).toBeVisible();
	await expect(activityPager.getByText('Page 1 of 2')).toBeVisible();

	expect(jobQueries).toEqual([
		{ limit: 25, offset: 0 },
		{ limit: 25, offset: 25 },
		{ limit: 25, offset: 50 },
		{ limit: 50, offset: 0 }
	]);

	// Admin machine audit log paginates independently.
	await page
		.getByRole('group', { name: 'Activity view' })
		.getByRole('button', { name: /^Audit log/ })
		.click();
	const auditSection = page.getByRole('region', { name: 'Audit log for this machine' });
	const auditTable = page.getByRole('table', { name: 'Audit log for ada-server' });
	const auditPager = page.getByRole('navigation', { name: 'Machine audit log pagination' });

	await expect(auditTable.getByRole('row')).toHaveCount(26);
	await expect(auditSection.getByText('Showing 1–25 of 35')).toBeVisible();
	await expect(auditPager.getByText('Page 1 of 2')).toBeVisible();

	await auditPager.getByRole('button', { name: 'Next' }).click();
	await expect(auditTable.getByRole('row')).toHaveCount(11);
	await expect(auditSection.getByText('Showing 26–35 of 35')).toBeVisible();
	await expect(auditPager.getByText('Page 2 of 2')).toBeVisible();
	await expect(auditPager.getByRole('button', { name: 'Next' })).toBeDisabled();

	await auditPager.getByLabel('Rows').selectOption('50');
	await expect(auditTable.getByRole('row')).toHaveCount(36);
	await expect(auditSection.getByText('Showing 1–35 of 35')).toBeVisible();
	await expect(auditPager.getByText('Page 1 of 1')).toBeVisible();

	expect(auditQueries).toEqual([
		{ limit: 25, offset: 0 },
		{ limit: 25, offset: 25 },
		{ limit: 50, offset: 0 }
	]);

	// Layout does not overflow at desktop or phone widths.
	for (const width of WIDTHS) {
		await page.setViewportSize({ width, height: 900 });
		await expectNoOverflow(page);
	}
});

test('machine activity renders live paginated responses from labd', async ({ page, seeded }) => {
	const machineId = seeded.machines['ada-server'];
	if (!machineId) throw new Error('missing ada-server in default fixture');
	await loginAs(page, 'admin');
	await page.goto(`/machines/${machineId}?tab=activity`);

	// Real endpoints respond cleanly without mocking.
	await expect(page.getByRole('heading', { name: 'Activity' })).toBeVisible();
	await expect(page.locator('[aria-busy="true"]')).toHaveCount(0);
	await expect(page.getByText('Couldn’t load the activity')).toHaveCount(0);

	await page
		.getByRole('group', { name: 'Activity view' })
		.getByRole('button', { name: /^Audit log/ })
		.click();
	await expect(page.getByRole('region', { name: 'Audit log for this machine' })).toBeVisible();
	await expect(page.locator('[aria-busy="true"]')).toHaveCount(0);
	await expect(page.getByText('Couldn’t load the audit log')).toHaveCount(0);
});
