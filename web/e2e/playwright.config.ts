// Browser tests against labd in E2E fake mode (see README.md next to this file).
// Run from web/: `npm run e2e` (headless), `npm run e2e -- --headed`, `npm run e2e -- --ui`.
import { defineConfig, devices } from '@playwright/test';
import { existsSync } from 'node:fs';
import { createServer } from 'node:net';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const web = resolve(here, '..');
const repo = resolve(web, '..');

if (!existsSync(resolve(web, 'build/index.html'))) {
	throw new Error(
		'web/build is missing: run `npm run build` in web/ first (labd-e2e serves the built SPA).'
	);
}

/** A free port on 127.0.0.1, chosen once by the main process; workers inherit it via the env. */
async function freePort(): Promise<number> {
	return new Promise((ok, fail) => {
		const s = createServer();
		s.unref();
		s.on('error', fail);
		s.listen(0, '127.0.0.1', () => {
			const addr = s.address();
			s.close(() =>
				typeof addr === 'object' && addr ? ok(addr.port) : fail(new Error('no port'))
			);
		});
	});
}
process.env.TESTLAB_E2E_PORT ??= String(await freePort());
const port = Number(process.env.TESTLAB_E2E_PORT);
export const baseURL = `http://127.0.0.1:${port}`;

export default defineConfig({
	testDir: './tests',
	outputDir: './test-results',
	// One labd with one state: tests reset it, so they run one at a time.
	workers: 1,
	fullyParallel: false,
	forbidOnly: !!process.env.CI,
	retries: 0,
	timeout: 30_000,
	expect: {
		timeout: 7_000,
		toHaveScreenshot: {
			// e2e/screenshots/<spec>/<name>-<platform>.png: goldens are committed, per platform
			// (fonts render differently elsewhere); generate them on the lab host.
			pathTemplate: '{testDir}/../screenshots/{testFileName}/{arg}-{platform}{ext}',
			// No tolerance: the run is deterministic (same host, fonts, viewport, scale, varying
			// text normalised) and 5 runs in a row gave identical pixels.
			maxDiffPixels: 0,
			animations: 'disabled',
			caret: 'hide',
			scale: 'css'
		}
	},
	reporter: [['list']],
	use: {
		baseURL,
		...devices['Desktop Chrome'],
		viewport: { width: 1280, height: 800 },
		deviceScaleFactor: 1,
		locale: 'en-US',
		timezoneId: 'UTC',
		colorScheme: 'dark',
		reducedMotion: 'reduce',
		serviceWorkers: 'block',
		trace: 'retain-on-failure',
		screenshot: 'only-on-failure'
	},
	projects: [{ name: 'chromium', use: { browserName: 'chromium' } }],
	webServer: {
		// Builds the fake-mode binary (a no-op when it's up to date), then serves the SPA and
		// API on a loopback port with a temp data dir.
		command: [
			'cargo build --quiet -p labd --features e2e --bin labd-e2e',
			// Honours CARGO_TARGET_DIR (e.g. a target dir on another disk), like cargo itself.
			`exec "$\{CARGO_TARGET_DIR:-target}/debug/labd-e2e" --port ${port} --fixtures web/e2e/fixtures --fixture default`
		].join(' && '),
		cwd: repo,
		url: `${baseURL}/api/health`,
		timeout: 300_000,
		reuseExistingServer: false,
		stdout: 'ignore',
		stderr: 'pipe',
		gracefulShutdown: { signal: 'SIGTERM', timeout: 5_000 }
	}
});
