# Design

- **Design system** (source of truth): https://claude.ai/artifact/K48GMw6whpGqFe2VMjZvii (pages: Foundations, Components, Voice & copy, CSS tokens)
- `tokens.css`: the canonical v1.1 monochrome neutral token block (light `:root`, dark `.dark`), synced with `web/src/app.css`.
- Fonts (Fontsource, self-hosted): `@fontsource-variable/inter`, `@fontsource-variable/instrument-sans` (import `wdth.css`), `@fontsource-variable/jetbrains-mono`.
- Dark is the default (`<html class="dark">`, initialized before first paint by `web/static/theme-init.js` and toggled via `ThemeStore` in `web/src/lib/data/theme.svelte.ts`).
- Rules: status is never shown by colour alone (shape + word); one primary button per view; red *text* uses `--status-error-text`, and `--destructive` is for fills only; capacity bars show grey = in use, striped primary = this request.

- **Screens prototype**: https://claude.ai/artifact/SGombcBRdPhmT4RTFmhLd8 (12 artboards; press Play on Machines for the main flow). Source: `design/prototype/` (`assets/testlab.css` = shared component CSS incl. the extensions: held-back meter, segmented control, tabs, notes, command block, quiet red button, app shell).
