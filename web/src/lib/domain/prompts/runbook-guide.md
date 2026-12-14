## Strict rules

- **No unknown keys:** every TOML table enforces `deny_unknown_fields`.
- **Zero secrets in TOML:** declare `kind = "secret"` under `[[params]]` with no `default`; admins seal secrets on the runbook.
- **Explicit shell per OS:** every `[os.<family>]` hook must set `shell` and a non-empty `script` (prefer `'''...'''`).

## Top-level fields & parameters

- Top-level: `schema_version = 1`, `slug` (`^[a-z0-9][a-z0-9-]{0,47}$`), `name`, `version` (default `"1.0.0"`), `category`, `description`, `safety_snapshot` (bool), `confirm` (bool), `collect_bundle` (bool).
- `[[params]]` (exported as `LAB_PARAM_<UPPERCASE_KEY>`): `key`, `label`, `kind` (`"string"` | `"secret"` | `"bool"` | `"int"` | `"enum"`), `required`, `scrub`, `member_visible`, `allow_type_secret`, `default` (forbidden for `"secret"`), `values` (`"enum"` only), `pattern`, `os_only`, `requires_param`, `help_md`.

## OS scripts (`[os.windows]`, `[os.linux]`, `[os.mac_os]`) & runtime env

- Define at least one OS table with `shell` (`"powershell"`/`"pwsh"` on Windows; `"sh"`/`"bash"`/`"pwsh"` on Linux/macOS), `script`, and optional `timeout_secs` (1–7200, default 600).
- Env (`$env:VAR` / `"$VAR"`): `LAB_PARAM_<KEY>`, `LAB_PARAMS_JSON`, `LAB_LOG_DIR`, `LAB_RESULT_FILE`, `LAB_BUNDLE_DIR` (when `collect_bundle = true`, scrubbed UTF-8/UTF-16LE).
