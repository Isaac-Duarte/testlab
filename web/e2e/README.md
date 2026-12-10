# Browser tests (web/e2e)

Playwright tests that open the real SPA, served by a real labd in **E2E fake mode**:
the real API, jobs, database and permission checks, with fake machines (no libvirt),
fake image files and identities taken from a test cookie instead of Cloudflare Access.

They catch what the unit tests (vitest on `src/lib/domain`) can't: layout, wiring
between components, `$effect`s, dialogs, what each role sees.

## Run them

From `web/`:

```sh
npm run build                     # the tests serve web/build; rebuild after UI changes
npm run e2e                       # all tests, headless Chromium
npm run e2e -- wizard             # files matching "wizard"
npm run e2e -- -g "reset to clean"   # tests whose title matches
npm run e2e -- --headed           # watch it
npm run e2e -- --ui               # Playwright UI mode: time travel, pick tests, watch mode
npm run e2e -- --debug            # step through with the inspector
npx playwright show-trace e2e/test-results/<test>/trace.zip   # after a failure
```

`./ci.sh` runs them after the web build (about 75 s for the suite, plus building
`labd-e2e`). Skip them for a quick local run with `./ci.sh --no-e2e` or `CI_SKIP_E2E=1`.

First time only, install the browser (no sudo needed; this host already has its system
libraries):

```sh
npx playwright install chromium
```

### What happens when you run them

`e2e/playwright.config.ts` picks a free port, then its `webServer` runs (from the repo root)

```sh
cargo build -p labd --features e2e --bin labd-e2e
"${CARGO_TARGET_DIR:-target}/debug/labd-e2e" --port <port> --fixtures web/e2e/fixtures --fixture default
```

`labd-e2e` listens on **127.0.0.1 only**, keeps its state in a new temp folder (removed
on exit), and serves `web/build` from disk (debug build), so a UI change needs
`npm run build` but no Rust rebuild.

There is one labd and one state, so tests run one at a time (`workers: 1`), and every
test starts from a fresh copy of the `default` fixture (the auto fixture in `support.ts`).

Determinism: Chromium only, 1280×800 at scale 1, `en-US`, timezone `UTC`, dark theme
(the app default), `prefers-reduced-motion: reduce`, no service workers. Every request
that isn't to labd is aborted, so nothing reaches the internet. The SPA's fonts are
bundled (`@fontsource-variable/*`, in `web/build/_app`), not loaded from a CDN.
`labd-e2e` itself points `HTTP(S)_PROXY` at a dead port, so an admin pressing Download
on the Images page fails fast instead of downloading.

## Writing a flow

```ts
// e2e/tests/my-flow.spec.ts
import { expect, loginAs, test } from '../support';

test('a member can stop their machine', async ({ page, seeded }) => {
	await loginAs(page, 'member');
	await page.goto(`/machines/${seeded.machines['max-server']}`);
	await page.getByRole('button', { name: 'Stop', exact: true }).click();
	await expect(page.getByRole('main').getByText('Status: Stopped', { exact: true })).toBeVisible({
		timeout: 10_000
	});
});
```

- Import `test` and `expect` from `../support`, not from `@playwright/test`: that's what
  resets the fixture and blocks outside requests.
- Assert on what a person sees or hears: `getByRole` with the accessible name,
  `getByLabel`, `getByText`. No CSS classes or test ids. Layout checks (like
  `layout.spec.ts`) are the exception: they measure elements, so they may select them by class.
- `seeded` holds the ids the reset created: `seeded.machines['ada-server']`,
  `seeded.users['member@example.com']`, `seeded.agent_profiles['Lab tenant']`.
- Some text appears more than once (progress bars in the jobs panel, toasts and the page).
  Scope with `page.getByRole('main')`, the `Notifications` region (toasts) or a dialog
  (`page.getByRole('alertdialog', { name: … })`).
- Copy uses typographic quotes and apostrophes (`’ “ ”`, see docs/voice.md). Copy them
  from the source; API messages from labd use plain `'`.

### Waiting for jobs

Machine operations are jobs. In fake mode every VM operation (create, start, stop,
snapshot, revert, delete) takes `job_delay_ms` (700 ms in `default`), so a test can see
"running" and then "done". A create with a clean snapshot takes about 2 s.

- Prefer waiting for what the person sees: the toast (`"max-server is stopped"`), the
  status badge, the finished view. Give those a longer timeout (`{ timeout: 10_000 }`).
- `waitForJobs(request)` polls `/api/jobs` until nothing is queued or running (for
  setup steps or before checking something that isn't on screen).
- Need it slower or instant? `await resetFixture(request, 'default', { jobDelayMs: 3000 })`
  at the start of the test (0 = instant).

## Fixtures

JSON files in `e2e/fixtures/`, loaded by name. `POST /__test/reset`
`{"fixture": "<name>", "job_delay_ms": <optional>}` throws the whole state away (new
database, new fake provider) and seeds it again; it answers with the ids it created.
From a test: `await resetFixture(request, 'empty')`.

Seeding goes through the real API where there is one (machines are created, snapshotted,
shared and stopped by their owners), so seeded data looks like real data and fills the
audit log.

```jsonc
{
	"job_delay_ms": 700, // optional, default 700
	"users": [
		// in order; roles are explicit
		{ "login": "admin@example.com", "name": "Ada Admin", "role": "admin" },
		{
			"login": "member@example.com",
			"name": "Max Member",
			"role": "member",
			"quota": { "max_vcpus": 16, "max_memory_mib": 32768, "max_disk_gib": 400, "max_running": 3 }
		}
	],
	"images": [
		// ready files in the image library
		{ "catalog_id": "ubuntu-24.04-server" }, // golden (default): can be created
		{ "catalog_id": "win11-24h2", "kind": "iso" } // installer only: Windows needs setup
	],
	"agent_profiles": [
		// POST /api/agent-profiles bodies, as the first admin
		{ "name": "Lab tenant", "tenant": "lab.example.com", "code": "E2E-CODE-0001" }
	],
	"machines": [
		{
			"owner": "member@example.com",
			"name": "max-server",
			"os_variant": "ubuntu-24.04-server", // needs a golden image above
			"size": "small", // small (default), medium, large
			"state": "running", // running (default) or stopped
			"clean_snapshot": true, // the automatic "clean" snapshot
			"snapshots": ["before-update"], // more, in order
			"shared": false,
			"notes": "Markdown notes",
			"expires_in_days": 1, // deletes itself
			"keep_running": false, // never hibernated or stopped for being idle
			"idle_for_minutes": 215
		} // fake mode only: idle that long already
	],
	"lifecycle": { "expiry_enabled": true, "idle_stop_hours": 4 }, // PATCH /api/host/lifecycle
	"tour_seen": true, // default: the users above have seen the first-login tour
	"audit": [
		// extra audit entries
		{
			"actor": "admin@example.com",
			"action": "team.settings",
			"target_kind": "team",
			"detail": { "audit_retention_days": { "before": 365, "after": 180 } }
		}
	]
}
```

Only catalog entries labd can create are usable as `os_variant`: today that's
`ubuntu-24.04-server`, and `win11-24h2` or `ubuntu-24.04-desktop` if you give it a golden
image (the rest are "not automated yet" in `crates/labd/catalog.yaml`). Unknown fields are
rejected.

### `default`

| Login              | Name       | Role   | Owns                                                                  |
| ------------------ | ---------- | ------ | --------------------------------------------------------------------- |
| admin@example.com  | Ada Admin  | admin  | `ada-server` (medium, running, snapshots `clean` and `before-update`) |
| member@example.com | Max Member | member | `max-server` (running, `clean`), `max-stopped` (stopped)              |
| olga@example.com   | Olga Other | member | `olga-private` (not shared), `olga-shared` (shared, with notes)       |

Images: Ubuntu Server ready; Windows 11 has its installer but no base image (so it shows
its remaining setup steps on Images and stays hidden on the New machine wizard). One agent
profile, "Lab tenant" (Windows automatic, Linux off).

### `empty`

An admin and a member; no images, profiles or machines (first-run screens).

### `lifecycle`

Expiry and idle hibernation / auto-stop, used by `tests/lifecycle.spec.ts`. Same three people as
`default`. Max owns `max-expiring` (deletes itself tomorrow), `max-idle` (idle for 3 h 35 min:
"Hibernates in 25 min if idle" with the default 4 h) and `max-long-test` (Keep running on, idle
longer); Olga owns `olga-shared` (shared, deletes itself in 7 days). `idle_for_minutes` moves
the machine's last activity and labd's start back, so nothing waits for hours; labd's
background pass runs every minute but has nothing to hibernate that soon.

### `long-values`

Realistic long values in every user-entered field: display names and e-mail-style logins
(a member, an admin and a member who owns nothing), 47-character machine names (one with
dashes, one a single unbreakable word), a 64-character snapshot name, notes with a long URL
and path, and an agent profile with a 64-character name, long tenant, code, device group
and proxy. Logins and names are in `LONG` in `e2e/screens.ts`. Used by
`tests/long-values.spec.ts` and the `long-*` screenshots.

### `archive-drive`

Like a small `default` (Max: `max-server` running with `clean`, `max-stopped`; Olga:
`olga-shared`) with the archive on a **simulated removable drive**
(`"archive_drive": "connected"`). Change it during a test with
`setArchiveDrive(request, 'unplugged' | 'full' | 'connected')`: unplugged gives labd's
"isn't connected" refusal and warnings, full leaves 1 GB free (archiving is refused with
the space it needs). The field works in any fixture.

### `linux-agent`

The ControlUp agent on Linux, used by `tests/linux-agent.spec.ts`. An admin and Max
(member); the Ubuntu Server base image; Max owns `max-ubuntu` (running). Two agent profiles
with fake tenants and codes, Linux automatic: "Linux tenant" (uploaded installer; the test
uploads a stand-in script first) and "Linux download" (its download address uses RFC 2606
`.invalid`, so the install fails the same way every time). labd-e2e answers the Linux
agent's commands in the guest with a fake (`FakeLinuxAgent` in `crates/labd/src/fake.rs`).

### `machine-states`

Windows machines with a first-boot agent (`max-win`) and without (`max-win-plain`), custom base
images with and without a first-boot agent (`Win11 first boot`, `Win11 registered`), a cancelled
Ubuntu Desktop build, and an idle machine (`max-idle`, 5 h idle against a 4 h limit). Used by
`tests/base-images.spec.ts`, `tests/images.spec.ts`, `tests/wizard.spec.ts`, and
`tests/lifecycle.spec.ts`.

Add a fixture by adding a file; use it with `resetFixture(request, '<file name>')`.
Changing `default` changes every test's starting point, so prefer a new file for
anything special.

### The first-login tour

Every fixture marks its users as having seen the first-login tour (`"tour_seen": true` is the
default), so it never covers the screens other tests look at. To show it to someone,
`await showTour(request, 'member')` before their first page load (it calls
`PUT /api/me/tour {"seen": false}` as them), or set `"tour_seen": false` in a fixture.
`tests/tour.spec.ts` covers the tour itself.

## The docs site

`tests/docs.spec.ts` opens `/docs/` (the Starlight build in `docs-site/dist`, which labd-e2e
reads from disk like `web/build`): pages load with no outside request, search works offline,
the theme follows the app's, Help and the Learn more links open the right page, and axe passes
on five docs pages in both themes at both widths. Build the docs first:
`(cd docs-site && npm ci && npm run build)`; `./ci.sh` does it before the browser tests.

## Identity

There is no Cloudflare Access in fake mode. `labd-e2e` takes the login from:

1. the header `X-Testlab-Test-User: member@example.com`, else
2. the cookie `testlab_test_user=member@example.com`, else
3. nobody: the API answers 401 and the SPA shows "Couldn’t identify you".

The role and display name come from the fixture (an unknown login becomes a member;
the very first one an admin if the fixture has no users).
`loginAs(page, 'admin' | 'member' | 'olga' | '<any login>')` sets the cookie, so every
request from the page carries it (fetch, the live-updates EventSource, navigations).
`logout(page)` removes it. For `request` (API) calls, send the header.

Using fake mode for a demo: `cargo run -p labd --features e2e --bin labd-e2e --
--fixtures web/e2e/fixtures --port 7700`, open http://127.0.0.1:7700 and run
`document.cookie = 'testlab_test_user=admin@example.com'` in the browser console, then
reload.

## Why this can't reach production

- Fake mode is the module `labd::e2e` (`crates/labd/src/e2e.rs`), compiled only with the
  cargo feature `e2e`. The feature is not a default, and nothing in the workspace enables
  it (only the commands above, explicitly).
- It's only reachable from a separate binary, `labd-e2e` (`required-features = ["e2e"]`).
  The `labd` binary never references it: even a build with the feature on serves no
  `/__test` route and never reads the test header. `deploy/install.sh` builds
  `cargo build --release -p labd -p labctl`, which has neither.
- `labd-e2e` binds 127.0.0.1 whatever you pass, uses a temp folder, an in-memory
  encryption key and no cloudflared, libvirt or production config.
- `./ci.sh` checks it on every run:
  - the `labd` binary of the default build contains none of the fake-mode markers
    (`TESTLAB-E2E-FAKE-MODE`, `x-testlab-test-user`, `testlab_test_user`, `/__test/reset`),
    and the `labd-e2e` binary does (so the check can't silently pass);
  - `tests::no_backdoor` (in `cargo test`): the production app, as `main` builds it,
    answers the test header and cookie with an error and creates no user, and
    `POST /__test/reset` resets nothing.

## Screenshots and accessibility

The key screens are listed once, in `e2e/screens.ts` (`SCREENS`: fixture, user, how to open
it and what to wait for). Two specs use that list:

- `tests/screenshots.spec.ts`: a full-page golden of every screen at desktop (1280×800)
  and phone (390×844) width, dark theme: Machines (Team view: running, stopped, shared,
  someone else's unshared), Machines empty, New machine (system and size steps), machine
  page, Images, Agent profiles (member list, admin form), Team, Help, signed out, plus the
  `long-*` screens from the `long-values` fixture.
- `tests/a11y.spec.ts`: axe (`@axe-core/playwright`, WCAG 2.0/2.1 A and AA tags) on the same
  screens, desktop and phone, dark and light theme. One test per theme and width; it lists
  every violation as `screen: rule (impact) help: selector`.

Goldens are in `e2e/screenshots/screenshots.spec.ts/<screen>-<desktop|phone>-linux.png`
(`pathTemplate` in `playwright.config.ts`), compared with **zero tolerance**
(`maxDiffPixels: 0`): the run is deterministic on this host, so any changed pixel is a real
change. They're per platform: generate them on the lab host, not on a laptop.

What would vary is neutralised, not masked, so the layout around it stays real:
`normaliseVaryingText` (in `screens.ts`) rewrites, in the page and in everything rendered
later, times ("Today 12:00", "just now"; labd stamps with the real clock), fake IPs, the
random part of host names (`tl-…-0000`, same length), labd-e2e's temp-folder paths and the
real free space under it ("20 GB free of 40 GB"). The Team storage meters (real disk usage)
are masked. Animations are off and the caret is hidden.

### Updating goldens

```sh
npm run build
npm run e2e -- screenshots --update-snapshots            # all of them
npm run e2e -- screenshots -g "team" --update-snapshots  # some
```

Then open the changed PNGs (`git status web/e2e/screenshots`) and look at each one before
committing it. Updating is legitimate when the change is intended: a UI or copy change, a
fixture change, a new screen, a Playwright or Chromium upgrade, fonts. It isn't when you
don't know why the pixels moved: then the diff (`e2e/test-results/<test>/…-diff.png`, or
`npx playwright show-report`) is the bug report. A golden that differs on every run means
something nondeterministic got onto the screen: neutralise it in `normaliseVaryingText`
or mask it in the screen's `mask`, don't add tolerance.

### axe exceptions

There are none. If a rule is a false positive or a deliberate design choice, disable it
for that element only, in the markup, with a comment saying why (axe's
`.exclude(selector)` in `a11y.spec.ts` for that screen is the fallback, also with the
reason). Fixed so far: the sideways-scrolling audit and activity tables are focusable
regions (`scrollable-region-focusable`), so keyboard users can scroll them on phones.

### Long values

`tests/long-values.spec.ts` checks with measurements, not pictures: nothing overflows
(`findOverflow`, below) on any `long-values` screen at either width, and one test per fix (breadcrumb ellipsis for a
long unbroken machine name, read-only notes wrapping long URLs, one-line sidebar name with
the full name and login on hover, Team storage text not squeezed on phones, phone top bar
height on short pages). `tests/long-pages.spec.ts` goes further with the same fixture:
every tab of the machine page (with a long snapshot description), each wizard step, the
agent profile editor with the code shown, Team with a quota being edited, Images, Help and
the console toolbar, all through `expectNoOverflow` at 1280 and 390 px.

## Helpers for layout and second users (support.ts)

- `expectNoOverflow(page, root?, { ignore? })`: fails with a list of what overflows under
  `root` (default the whole page): text wider than its own box (unless it scrolls sideways
  or ends in an ellipsis on purpose), any text-bearing element sticking out of an ancestor
  (a card, row, button or badge; checking stops at an ancestor that scrolls sideways, like
  a wide table in its card), and the page scrolling sideways. `findOverflow` returns the
  list instead. Run it at `WIDTHS` (1280 and 390 px) after `page.setViewportSize`:

  ```ts
  for (const width of WIDTHS)
  	test(`fits at ${width}px`, async ({ page }) => {
  		await page.setViewportSize({ width, height: 900 });
  		await loginAs(page, 'admin');
  		await page.goto('/team');
  		await expectNoOverflow(page);
  	});
  ```

- `pageAs('olga')`: a second browser (own context and cookies, same settings), signed in
  as someone else, for live updates between people (`live-updates.spec.ts`).
- `setArchiveDrive(request, state)`: see the `archive-drive` fixture.

Fake mode never reaches the host's guacd (its address is a dead port), so the console page
can be tested up to "Connecting…", reconnects and the final "isn't reachable" message, but
never shows a screen. `page.clock` skips the reconnect back-off (`console.spec.ts`).
