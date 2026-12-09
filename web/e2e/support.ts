// Shared helpers for the browser tests. Import `test` and `expect` from here, not from
// '@playwright/test': this `test` resets labd to the default fixture before every test and
// blocks every request that isn't to labd.
import {
	test as base,
	expect,
	type APIRequestContext,
	type BrowserContext,
	type Locator,
	type Page
} from '@playwright/test';

/** Logins in fixtures/default.json. `loginAs` also takes any other login. */
export const USERS = {
	admin: 'admin@example.com',
	member: 'member@example.com',
	/** Another member: owns `olga-private` (not shared) and `olga-shared`. */
	olga: 'olga@example.com'
} as const;
export type Who = keyof typeof USERS;

/** Cookie labd-e2e reads the identity from (the header `X-Testlab-Test-User` works too). */
export const IDENTITY_COOKIE = 'testlab_test_user';

/** What `/__test/reset` seeded: ids by login and by name. */
export interface Seeded {
	fixture: string;
	users: Record<string, string>;
	machines: Record<string, string>;
	agent_profiles: Record<string, string>;
}

function baseURLOf(ctx: { baseURL?: string }): string {
	if (!ctx.baseURL) throw new Error('baseURL is not set (see e2e/playwright.config.ts)');
	return ctx.baseURL;
}

/**
 * Throw labd's state away and seed a fresh one from `fixtures/<name>.json`. Every test
 * already starts from `default`; call this for another fixture or a different job delay.
 */
export async function resetFixture(
	request: APIRequestContext,
	name = 'default',
	opts: { jobDelayMs?: number } = {}
): Promise<Seeded> {
	const r = await request.post('/__test/reset', {
		data: { fixture: name, job_delay_ms: opts.jobDelayMs }
	});
	if (!r.ok()) throw new Error(`reset to ${name} failed: ${r.status()} ${await r.text()}`);
	return (await r.json()) as Seeded;
}

/**
 * Plug in, unplug or fill the simulated archive drive. Only for fixtures with
 * `"archive_drive"` (like `archive-drive`); `full` leaves 1 GB free.
 */
export async function setArchiveDrive(
	request: APIRequestContext,
	state: 'connected' | 'unplugged' | 'full'
): Promise<void> {
	const r = await request.post('/__test/archive-drive', { data: { state } });
	if (!r.ok()) throw new Error(`archive drive → ${state} failed: ${r.status()} ${await r.text()}`);
}

/**
 * Run labd's expiry and idle-stop pass now (it otherwise runs once a minute), e.g. to stop a
 * fixture machine with `idle_for_minutes` past the limit.
 */
export async function runLifecyclePass(request: APIRequestContext): Promise<void> {
	const r = await request.post('/__test/lifecycle-pass');
	if (!r.ok()) throw new Error(`lifecycle pass failed: ${r.status()} ${await r.text()}`);
}

/** Every request from this page (fetch, EventSource, navigation) is from this user. */
export async function loginAs(page: Page, who: Who | (string & {})): Promise<void> {
	const login = who in USERS ? USERS[who as Who] : who;
	await page
		.context()
		.addCookies([{ name: IDENTITY_COOKIE, value: login, url: baseURLOf(test.info().project.use) }]);
}

/**
 * Fixtures mark the first-login tour as seen for their users (`"tour_seen": false` in a
 * fixture shows it to all of them). This shows it to one person on their next page load.
 */
export async function showTour(
	request: APIRequestContext,
	who: Who | (string & {})
): Promise<void> {
	const login = who in USERS ? USERS[who as Who] : who;
	const r = await request.put('/api/me/tour', {
		headers: { 'x-testlab-test-user': login },
		data: { seen: false }
	});
	if (!r.ok()) throw new Error(`showTour(${login}) failed: ${r.status()} ${await r.text()}`);
}

/** Back to "nobody": the "Couldn't identify you" screen. */
export async function logout(page: Page): Promise<void> {
	await page.context().clearCookies({ name: IDENTITY_COOKIE });
}

/** Wait until labd has no queued or running jobs (as seen by `who`, default admin). */
export async function waitForJobs(
	request: APIRequestContext,
	who: Who = 'admin',
	timeout = 15_000
): Promise<void> {
	await expect
		.poll(
			async () => {
				const r = await request.get('/api/jobs', {
					headers: { 'x-testlab-test-user': USERS[who] }
				});
				const jobs = (await r.json()) as { state: string }[];
				return jobs.filter((j) => j.state === 'queued' || j.state === 'running').length;
			},
			{ timeout, message: 'jobs still running' }
		)
		.toBe(0);
}

/** Only labd: anything else (fonts, CDNs, telemetry) is aborted, so tests never hit the internet. */
async function blockOutside(context: BrowserContext, baseURL: string): Promise<void> {
	const origin = new URL(baseURL).origin;
	await context.route(
		(url) =>
			url.origin !== origin &&
			(url.protocol === 'http:' ||
				url.protocol === 'https:' ||
				url.protocol === 'ws:' ||
				url.protocol === 'wss:'),
		(route) => route.abort('blockedbyclient')
	);
}

export const test = base.extend<{
	seeded: Seeded;
	pageAs: (who: Who | (string & {})) => Promise<Page>;
}>({
	/**
	 * Another person's browser: `const olga = await pageAs('olga')` opens a page in a new
	 * context (own cookies, same settings as `page`), signed in as them. Closed after the test.
	 */
	pageAs: async (
		{
			browser,
			baseURL,
			viewport,
			locale,
			timezoneId,
			colorScheme,
			reducedMotion,
			serviceWorkers,
			deviceScaleFactor
		},
		use
	) => {
		const opened: BrowserContext[] = [];
		await use(async (who) => {
			const ctx = await browser.newContext({
				baseURL,
				viewport,
				locale,
				timezoneId,
				colorScheme,
				reducedMotion,
				serviceWorkers,
				deviceScaleFactor
			});
			opened.push(ctx);
			await blockOutside(ctx, baseURLOf({ baseURL }));
			const p = await ctx.newPage();
			await loginAs(p, who);
			return p;
		});
		for (const c of opened) await c.close();
	},
	context: async ({ context, baseURL }, use) => {
		await blockOutside(context, baseURLOf({ baseURL }));
		await use(context);
	},
	// Auto: every test starts from a fresh `default` fixture.
	seeded: [
		async ({ request }, use) => {
			await use(await resetFixture(request));
		},
		{ auto: true }
	]
});

export { expect };

// ---------------------------------------------------------------------------------------
// Layout: nothing overflows

export interface OverflowOptions {
	/** CSS selectors of elements (and their contents) to leave out. */
	ignore?: string[];
	/** Also fail if the page scrolls sideways (default true). */
	page?: boolean;
}

/**
 * What overflows under `root` (default: the whole page), as readable lines; [] when nothing
 * does. For every visible element that shows text (its own text, or a form field), checks:
 *
 * - its text fits its own box (scrollWidth ≤ clientWidth), unless it scrolls sideways
 *   or truncates on purpose (`text-overflow: ellipsis`);
 * - its box stays inside every ancestor up to `root` (stopping at the first ancestor that
 *   scrolls sideways: a wide table may scroll inside its card), so text can't bleed out
 *   of a card, row, button or badge, or be cut off by one;
 * - the page itself doesn't scroll sideways (`opts.page`).
 *
 * Tests use `expectNoOverflow`; this returns the list for custom assertions.
 */
export async function findOverflow(
	page: Page,
	root?: Locator,
	opts: OverflowOptions = {}
): Promise<string[]> {
	const handle = await (root ?? page.locator('body')).elementHandle();
	if (!handle) throw new Error('findOverflow: root not found');
	return handle.evaluate(
		(top, { ignore, checkPage }) => {
			const bad: string[] = [];
			const SLACK = 1; // sub-pixel rounding
			const describe = (el: Element) => {
				const cls =
					typeof el.className === 'string' && el.className.trim()
						? '.' + el.className.trim().split(/\s+/).slice(0, 3).join('.')
						: '';
				const text = (
					el.textContent?.trim() ||
					el.getAttribute('aria-label') ||
					(el as HTMLInputElement).value ||
					''
				)
					.replace(/\s+/g, ' ')
					.slice(0, 50);
				return `<${el.tagName.toLowerCase()}${cls}> "${text}"`;
			};
			const isField = (el: Element) =>
				el instanceof HTMLInputElement ||
				el instanceof HTMLTextAreaElement ||
				el instanceof HTMLSelectElement;
			const skip = (el: Element) => {
				if (ignore.some((s) => el.closest(s))) return true;
				if (el.closest('[aria-hidden="true"], .sr-only, [hidden]')) return true;
				const r = el.getBoundingClientRect();
				if (r.width <= 1 || r.height <= 1) return true;
				return getComputedStyle(el).visibility === 'hidden';
			};
			const scrollsX = (el: Element) => ['auto', 'scroll'].includes(getComputedStyle(el).overflowX);
			const showsText = (el: Element) =>
				isField(el) ||
				[...el.childNodes].some(
					(n) => n.nodeType === Node.TEXT_NODE && n.textContent!.trim() !== ''
				);

			for (const el of [top, ...top.querySelectorAll('*')]) {
				if (!showsText(el) || skip(el)) continue;
				const cs = getComputedStyle(el);
				// 1. Its own text fits (form fields scroll inside themselves; inline boxes have no width).
				if (
					!isField(el) &&
					cs.display !== 'inline' &&
					!scrollsX(el) &&
					cs.textOverflow !== 'ellipsis' &&
					el.scrollWidth > el.clientWidth + SLACK
				) {
					bad.push(
						`${describe(el)}: text is ${el.scrollWidth}px wide in a ${el.clientWidth}px box`
					);
					continue;
				}
				// 2. Its box stays inside its ancestors.
				const r = el.getBoundingClientRect();
				for (let a = el.parentElement; a && a !== top.parentElement; a = a.parentElement) {
					if (scrollsX(a)) break;
					const acs = getComputedStyle(a);
					// No box of its own (display: contents, like SvelteKit's root), or inline.
					if (acs.display === 'contents' || acs.display === 'inline') continue;
					const ar = a.getBoundingClientRect();
					if (r.right > ar.right + SLACK || r.left < ar.left - SLACK) {
						bad.push(
							`${describe(el)}: sticks out of ${describe(a)} (${Math.round(r.left)}–${Math.round(r.right)} vs ${Math.round(ar.left)}–${Math.round(ar.right)})`
						);
						break;
					}
				}
			}
			if (checkPage) {
				const d = document.documentElement;
				if (d.scrollWidth > d.clientWidth + SLACK)
					bad.push(
						`the page scrolls sideways: ${d.scrollWidth}px wide in a ${d.clientWidth}px window`
					);
			}
			return [...new Set(bad)];
		},
		{ ignore: opts.ignore ?? [], checkPage: opts.page ?? true }
	);
}

/** Fail with the list of what overflows (see `findOverflow`). */
export async function expectNoOverflow(
	page: Page,
	root?: Locator,
	opts?: OverflowOptions
): Promise<void> {
	const where = `${new URL(page.url()).pathname} at ${page.viewportSize()?.width ?? '?'}px`;
	expect(await findOverflow(page, root, opts), `overflow on ${where}`).toEqual([]);
}

/** The widths layout checks run at: desktop and a small phone. */
export const WIDTHS = [1280, 390] as const;
