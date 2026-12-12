# Design

In-repo source of truth for Testlab’s visual system, design tokens, and UI standards.

## Tokens, styles & typography

- **Canonical tokens (`design/tokens.css`):** pure monochrome neutral palette (`:root` light, `.dark` dark) and always-dark console chrome (`--console-*`). Synced byte-for-byte with the top block of `web/src/app.css` (enforced by `ci.sh`) and mirrored in `docs-site/src/styles/testlab.css` for the embedded Starlight docs.
- **Component CSS (`web/src/lib/ui/styles/`):** `tokens.css`, `shell.css`, `controls.css`, `surfaces.css`, and `overlays.css` (imported in cascade order via `web/src/lib/ui/testlab.css`). Only classes defined under `web/src/lib/ui/styles/` should be used in markup.
- **Self-hosted fonts (zero external CDNs):** `@fontsource-variable/inter`, `@fontsource-variable/instrument-sans` (import `wdth.css`), and `@fontsource-variable/jetbrains-mono`.
- **Default theme:** dark (`<html class="dark">`, initialized pre-paint by `web/static/theme-init.js` using localStorage key `testlab-theme` and toggled via `ThemeStore` in `web/src/lib/data/theme.svelte.ts`).

## UI & copy rules

- **Voice & copy:** [`docs/voice.md`](../docs/voice.md) is the canonical guide (terse admin-console tone, verb-first sentence-case labels, typographic quotes/apostrophes, no internal infra names in everyday UI).
- **Status & emphasis:** never convey status by color alone (render via `<StatusBadge>` shape + label); keep strictly one primary button (`btn-pri`) per view; use `--status-error-text` for red text (`--destructive` is for fills only); capacity bars show gray = in use, striped primary = requested.
- **Accessibility & responsiveness:** `min-width: 0` (`.grow` / `.min-0`) on wrapping flex children; `.scroll` tables with `tabindex="0"` and accessible names; sidebar collapses to a top bar at `<=760px`.

## Route map (shipped SPA)

| Section | Route | Sidebar label | Notes |
| --- | --- | --- | --- |
| Main | `/` | Machines | Home, fleet cards, filters, `/machines/new`, `/machines/[id]` |
| Main | `/images` | Images | OS catalog, ISO uploads, custom base images |
| Main | `/tokens` | API tokens | Scoped Bearer tokens for `labctl` and `/mcp` |
| Main | `/settings/security` | Security | Password, TOTP 2FA, active sessions |
| Main | `/help` | Help | Embedded quick help & links to `/docs/` |
| Admin | `/admin/nodes` | Nodes | Multi-node fleet, join tokens, draining, cache warming |
| Admin | `/admin/software` | Software | Software Packs, Pack Profiles, and Runbooks (ADR-0008; supersedes `/agents` and `/agent-profiles`) |
| Admin | `/admin/team` | Team and invites | Invites, people & quotas, host capacity, automatic cleanup, team defaults, audit log (supersedes `/team`) |

Legacy pre-refactor paths (`/agents`, `/agent-profiles`, `/team`, `/team-and-capacity`, `/capacity`, `/admin`, `/users`) redirect via `web/src/lib/domain/routes.ts`.

## Archival v1 prototype

`design/prototype/` holds the original 12-artboard v1 exploration prototype (`assets/testlab.css` was the initial seed for `web/src/lib/ui/styles/`). It predates the multi-node fleet (`/admin/nodes`), generic Software Packs & Runbooks (`/admin/software`, ADR-0008), and Team and invites (`/admin/team`), and is kept for historical reference only — treat `design/tokens.css`, `web/src/lib/ui/styles/`, `docs/voice.md`, and `web/e2e/screens.ts` as authoritative.
