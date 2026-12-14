## Strict rules

- **No unknown keys:** every TOML table enforces `deny_unknown_fields`.
- **Zero secrets in TOML:** declare `kind = "secret"` under `[[params]]` with no `default`; admins seal secrets in a Pack Profile.
- **Scripts:** wrap multiline scripts in `'''...'''`, read inputs from `$LAB_PARAM_*` / `$env:LAB_PARAM_*`, never echo secrets, and fail cleanly on non-zero exit codes.

## Top-level fields & `[health]`

- `schema_version = 1` (required), `slug` (`^[a-z0-9][a-z0-9-]{0,47}$`), `name` (1–128 chars), `version` (default `"1.0.0"`), `category` (default `"general"`), `description` (optional).
- `[health]`: `on_revert` (default `true`), `on_boot` (default `false`).

## Parameters (`[[params]]`) & install options (`[[install_options]]`)

- `[[params]]` (exported as `LAB_PARAM_<UPPERCASE_KEY>`): `key` (`^[a-z][a-z0-9_]{0,47}$`), `label`, `kind` (`"string"` | `"secret"` | `"bool"` | `"int"` | `"enum"`), `required`, `scrub` (always `true` for `"secret"`), `member_visible` (`false` for `"secret"`), `allow_type_secret` (`"secret"` only), `default` (forbidden for `"secret"`), `values` (`"enum"` only), `pattern` (Rust regex <= 1,024 B), `os_only` (`["windows"|"linux"|"mac_os"]`), `requires_param` (acyclic key), `help_md`.
- `[[install_options]]` (exported as `LAB_OPT_<UPPERCASE_KEY>`): `key`, `label`, `kind` (`"bool"` | `"enum"` only), `default`, `values` (`"enum"` only), `os_only` (alias `os`), `defer_start` (`"bool"` only), `help_md`.

## Per-OS sections (`[os.windows]`, `[os.linux]`, `[os.mac_os]`)

- `mode`: `"automatic"` (requires `install`), `"guided"` (requires `guided.steps`), or `"off"`.
- `shell`: `windows` (`"powershell"` | `"pwsh"`), `linux` / `mac_os` (`"sh"` | `"bash"` | `"pwsh"`).
- `[os.<family>.artifact]` (required if `install.needs_artifact = true`): `default_source` (`"none"` | `"download"` | `"upload"`), `default_url` (`https://`), `fallback_filename`, `cache_ttl_hours` (24), `magic_check` (`"auto"` | `"msi"` | `"pkg_xar"` | `"elf_or_script"` | `"zip"` | `"tar_gz"` | `"any_non_html"` | `"none"`), `max_bytes` (default `536870912`, max 2 GiB), `sha256_pin`, `guest_cleanup` (true).
- Lifecycle hooks (`install`, `health_check`, `uninstall`, `pre_image_generalize`): `script` (required), `shell` (optional override), `timeout_secs` (1–7200), `post_check_wait_secs` (`install` only, default 90), `needs_artifact` (bool).
- Health check: exit `0`=healthy, `1`=unhealthy, `2`=degraded, `3`=not installed; or write `$LAB_RESULT_FILE` JSON (<= 64 KiB, <= 32 `checks`):

```json
{
	"state": "installed",
	"healthy": true,
	"version": "1.2.3",
	"summary": "Service is running.",
	"deferred_cleared": true,
	"checks": [{ "name": "Service: example-agent", "status": "ok", "detail": "Running" }]
}
```

- Logs (`[os.<family>.logs]`, always includes `$LAB_LOG_DIR`, UTF-8/UTF-16LE scrubbed): `[[logs.paths]]` (`root`, `extensions`, `include_rotated`, `max_depth`, `path_regex`); `[logs.native.windows_event_log]` (`providers`, `log_name_globs`, `msi_match_regex`, `output_file`, `max_events_per_source`); `[logs.native.journald]` (`unit_patterns`, `max_lines_per_unit`); `[logs.native.macos_unified_log]` (`predicate`, `output_file`, `last`, `max_bytes`); `[logs.script]` writing to `$LAB_BUNDLE_DIR/custom/`.
- Guided (`[os.<family>.guided]`): `steps = ["Step 1", ...]` (1–50 Markdown strings).

## Day-2 actions (`[[actions]]`) & runtime env

- `[[actions]]`: `slug`, `label`, `description`, `confirm`, `requires_installed`, `recheck_health`, `[[actions.params]]` (no `"secret"`), `[actions.os.<family>]` (explicit `shell` required).
- Env (`$env:VAR` in PowerShell, `"$VAR"` in `sh`/`bash`): `LAB_PARAM_<KEY>`, `LAB_OPT_<KEY>`, `LAB_ARTIFACT`, `LAB_LOG_DIR`, `LAB_RESULT_FILE`, `LAB_BUNDLE_DIR`, `LAB_PARAMS_JSON`.
