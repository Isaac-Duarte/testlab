// Shared helpers for the browser tests. Import `test` and `expect` from here, not from
// '@playwright/test': this `test` resets labd to the default fixture before every test and
// blocks every request that isn't to labd.
import { test as base, expect, type APIRequestContext, type BrowserContext, type Page } from '@playwright/test';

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
export async function resetFixture(request: APIRequestContext, name = 'default', opts: { jobDelayMs?: number } = {}): Promise<Seeded> {
	const r = await request.post('/__test/reset', { data: { fixture: name, job_delay_ms: opts.jobDelayMs } });
	if (!r.ok()) throw new Error(`reset to ${name} failed: ${r.status()} ${await r.text()}`);
	return (await r.json()) as Seeded;
}

/** Every request from this page (fetch, EventSource, navigation) is from this user. */
export async function loginAs(page: Page, who: Who | string): Promise<void> {
	const login = who in USERS ? USERS[who as Who] : who;
	await page.context().addCookies([{ name: IDENTITY_COOKIE, value: login, url: baseURLOf(test.info().project.use) }]);
}

/** Back to "nobody": the "Couldn't identify you" screen. */
export async function logout(page: Page): Promise<void> {
	await page.context().clearCookies({ name: IDENTITY_COOKIE });
}

/** Wait until labd has no queued or running jobs (as seen by `who`, default admin). */
export async function waitForJobs(request: APIRequestContext, who: Who = 'admin', timeout = 15_000): Promise<void> {
	await expect
		.poll(
			async () => {
				const r = await request.get('/api/jobs', { headers: { 'x-testlab-test-user': USERS[who] } });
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
		(url) => url.origin !== origin && (url.protocol === 'http:' || url.protocol === 'https:' || url.protocol === 'ws:' || url.protocol === 'wss:'),
		(route) => route.abort('blockedbyclient')
	);
}

export const test = base.extend<{ seeded: Seeded }>({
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
