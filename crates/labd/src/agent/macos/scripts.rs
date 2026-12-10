//! Shell scripts executed inside a macOS guest via `/bin/sh -c` and passwordless `sudo`.

use super::{
    CLEANUP_CONFIG_MARKER, CLEANUP_MARKER, CONFIG_JSON_PATH, GUEST_DIR, INSTALL_LOG,
    INSTALL_OUTPUT, MATCH, PATH, PREPARE_MARKER, RUN_MARKER, SECURE_CONFIG_MARKER, STAGE_DIR,
    STAGE_MARKER, STATUS_MARKER, UNINSTALL_LOG, UNINSTALL_MARKER,
};
use crate::agent::windows::StagedFile;

/// Make the guest folder and clear stale logs and any leftover registration JSON.
pub fn prepare_script() -> String {
    format!(
        "{PREPARE_MARKER}\n\
         set -e\n\
         mkdir -p '{GUEST_DIR}'\n\
         chmod 700 '{GUEST_DIR}'\n\
         rm -f '{INSTALL_LOG}' '{INSTALL_OUTPUT}' '{UNINSTALL_LOG}'\n\
         sudo rm -f '{CONFIG_JSON_PATH}' 2>/dev/null || rm -f '{CONFIG_JSON_PATH}' 2>/dev/null || true\n\
         echo ok\n"
    )
}

/// Lock down `/tmp/ControlUpEdgeDX.json` to mode `0600` after it has been pushed into the guest.
/// Uses `sudo chmod` first because `push_file` on Tart copies into `/tmp` as `root:wheel`.
pub fn secure_config_script() -> String {
    format!(
        "{SECURE_CONFIG_MARKER}\n\
         set -e\n\
         sudo chmod 0600 '{CONFIG_JSON_PATH}' 2>/dev/null || chmod 0600 '{CONFIG_JSON_PATH}'\n\
         echo ok\n"
    )
}

/// Best-effort cleanup of `/tmp/ControlUpEdgeDX.json` if setup fails before [`run_script`] starts.
pub fn cleanup_config_script() -> String {
    format!(
        "{CLEANUP_CONFIG_MARKER}\n\
         sudo rm -f '{CONFIG_JSON_PATH}' 2>/dev/null || rm -f '{CONFIG_JSON_PATH}' 2>/dev/null || true\n\
         echo ok\n"
    )
}

/// Runs `"$@"` (the rendered install command: program and arguments) in [`GUEST_DIR`] with
/// no stdin, capturing stdout and stderr to [`INSTALL_OUTPUT`], printing its tail, and
/// guaranteeing via `trap ... EXIT` that both [`CONFIG_JSON_PATH`] and the `.pkg` (`$1`) are
/// deleted even if the installer fails or is interrupted.
pub fn run_script() -> String {
    format!(
        "{RUN_MARKER}\n\
         export {PATH}\n\
         pkg=\"$1\"\n\
         shift\n\
         cleanup() {{\n\
           sudo rm -f '{CONFIG_JSON_PATH}' \"$pkg\" 2>/dev/null || rm -f '{CONFIG_JSON_PATH}' \"$pkg\" 2>/dev/null || true\n\
         }}\n\
         trap cleanup EXIT\n\
         cd '{GUEST_DIR}' || exit 125\n\
         \"$@\" </dev/null >'{INSTALL_OUTPUT}' 2>&1\n\
         rc=$?\n\
         tail -c 8000 '{INSTALL_OUTPUT}'\n\
         exit $rc\n"
    )
}

/// The rendered command from a [`run_script`] call's positional arguments (tests, fake guest):
/// `(installer, program, args)`.
pub fn run_script_command(args: &[String]) -> Option<(&str, &str, &[String])> {
    let (installer, rest) = args.split_first()?;
    let (program, args) = rest.split_first()?;
    Some((installer, program, args))
}

/// Prints the agent's macOS state as tab-separated lines (see [`super::MacOsStatus::parse`]):
/// `os`, `pkg` (`pkgutil --pkgs` + `pkgutil --pkg-info`), `daemon` (`sudo launchctl list` +
/// `/Library/LaunchDaemons/*`), and `path` (known install folders).
pub fn status_script() -> String {
    const S: &str = r#"__MARKER__
export __PATH__
P='__MATCH__'
if command -v sw_vers >/dev/null 2>&1; then
  printf 'os\t%s %s\n' "$(sw_vers -productName 2>/dev/null)" "$(sw_vers -productVersion 2>/dev/null)"
fi
if command -v pkgutil >/dev/null 2>&1; then
  pkgutil --pkgs 2>/dev/null | grep -iEv '^com\.apple\.' | grep -iE "$P" | sort -u | while IFS= read -r id; do
    [ -n "$id" ] || continue
    ver=$(pkgutil --pkg-info "$id" 2>/dev/null | sed -n 's/^version: *//p' | head -n 1)
    printf 'pkg\t%s\t%s\n' "$id" "$ver"
  done
fi
LC_LIST=$(sudo launchctl list 2>/dev/null || launchctl list 2>/dev/null || true)
SEEN=""
for plist in /Library/LaunchDaemons/*.plist; do
  [ -e "$plist" ] || continue
  base=$(basename "$plist")
  echo "$base" | grep -iEv '^com\.apple\.' | grep -iE "$P" >/dev/null 2>&1 || continue
  lbl=$(/usr/libexec/PlistBuddy -c 'Print :Label' "$plist" 2>/dev/null || printf '%s' "${base%.plist}")
  [ -n "$lbl" ] || lbl="${base%.plist}"
  SEEN="$SEEN
$lbl"
  st="Stopped"
  line=$(printf '%s\n' "$LC_LIST" | awk -v l="$lbl" '$3 == l { print $1; exit }')
  if [ -n "$line" ] && [ "$line" != "-" ]; then
    st="Running"
  fi
  printf 'daemon\t%s\t%s\t%s\n' "$lbl" "$st" "$plist"
done
printf '%s\n' "$LC_LIST" | awk 'NR > 1 && $3 != "" { print $1 "\t" $3 }' | while IFS="$(printf '\t')" read -r pid lbl; do
  echo "$lbl" | grep -iEv '^com\.apple\.' | grep -iE "$P" >/dev/null 2>&1 || continue
  printf '%s\n' "$SEEN" | grep -Fx -- "$lbl" >/dev/null 2>&1 && continue
  if [ "$pid" != "-" ] && [ -n "$pid" ]; then
    st="Running"
  else
    st="Stopped"
  fi
  printf 'daemon\t%s\t%s\t\n' "$lbl" "$st"
done
for p in "/Library/Application Support/ControlUp" "/usr/local/avacee"; do
  if [ -e "$p" ]; then printf 'path\t%s\n' "$p"; fi
done
for app in /Applications/ControlUp*.app; do
  if [ -e "$app" ]; then printf 'path\t%s\n' "$app"; fi
done
printf 'end\n'
"#;
    S.replace("__MARKER__", STATUS_MARKER)
        .replace("__PATH__", PATH)
        .replace("__MATCH__", MATCH)
}

/// Removes the ControlUp agent on macOS: unloads matching `/Library/LaunchDaemons/*.plist`
/// entries via `launchctl bootout`, removes the plists and ControlUp/Avacee directories, and
/// runs `pkgutil --forget` on every package ID passed in `$@`.
pub fn uninstall_script() -> String {
    const S: &str = r#"__MARKER__
export __PATH__
P='__MATCH__'
mkdir -p '__DIR__'
log='__LOG__'
rc=0
{
  for plist in /Library/LaunchDaemons/*.plist; do
    [ -e "$plist" ] || continue
    base=$(basename "$plist")
    echo "$base" | grep -iEv '^com\.apple\.' | grep -iE "$P" >/dev/null 2>&1 || continue
    echo "Unloading $plist"
    sudo launchctl bootout system "$plist" 2>&1 || sudo launchctl unload -w "$plist" 2>&1 || true
    sudo rm -f "$plist" 2>&1 || rc=$?
  done
  sudo pkill -fi 'controlup|sipagent|cuagent' 2>/dev/null || true
  sleep 1
  sudo pkill -9 -fi 'controlup|sipagent|cuagent' 2>/dev/null || true
  for d in "/Library/Application Support/ControlUp" "/Library/Logs/ControlUp" "/usr/local/avacee"; do
    if [ -e "$d" ]; then
      echo "Removing $d"
      sudo rm -rf "$d" 2>&1 || rc=$?
    fi
  done
  for app in /Applications/ControlUp*.app; do
    if [ -e "$app" ]; then
      echo "Removing $app"
      sudo rm -rf "$app" 2>&1 || rc=$?
    fi
  done
  sudo rm -f '__CFG__' 2>/dev/null || true
  for pkg in "$@"; do
    [ -n "$pkg" ] || continue
    echo "Forgetting package $pkg"
    sudo pkgutil --forget "$pkg" 2>&1 || rc=$?
  done
  echo "Finished with exit code $rc"
} >>"$log" 2>&1
tail -c 4000 "$log"
exit $rc
"#;
    S.replace("__MARKER__", UNINSTALL_MARKER)
        .replace("__PATH__", PATH)
        .replace("__MATCH__", MATCH)
        .replace("__DIR__", GUEST_DIR)
        .replace("__LOG__", UNINSTALL_LOG)
        .replace("__CFG__", CONFIG_JSON_PATH)
}

/// Collect logs, step 1 (macOS BSD-safe: uses `stat -f '%m\t%z\t%N'`, never GNU
/// `find -printf`). Stages the newest `max_files` log files from [`GUEST_DIR`],
/// `/Library/Logs/ControlUp*`, `/Library/Application Support/ControlUp*`, and
/// `/var/log/*controlup*` / `/var/log/*avacee*` into [`STAGE_DIR`], keeping at most the last
/// `tail_bytes` of large files and stopping at `max_total`.
pub fn stage_logs_script(tail_bytes: u64, max_files: usize, max_total: u64) -> String {
    const S: &str = r#"__MARKER__
export __PATH__
T="$(printf '\t')"
stage='__STAGE__'
rm -rf "$stage"
mkdir -p "$stage"
chmod 700 "$stage"
list_files() {
  if [ -d '__DIR__' ]; then
    find '__DIR__' -type f 2>/dev/null
  fi
  for root in /Library/Logs/ControlUp* "/Library/Application Support"/ControlUp*; do
    [ -e "$root" ] || continue
    sudo find "$root" -type f \
      \( -name '*.log' -o -name '*.txt' -o -name '*.json' -o -name '*.xml' -o -name '*.config' -o -name '*.log.*' \) \
      2>/dev/null
  done
  for root in /Library/Logs /var/log; do
    [ -d "$root" ] || continue
    sudo find "$root" -maxdepth 3 -type f \
      \( -iname '*controlup*' -o -iname '*avacee*' \) \
      \( -name '*.log' -o -name '*.txt' -o -name '*.json' -o -name '*.xml' -o -name '*.config' -o -name '*.log.*' \) \
      2>/dev/null
  done
}
list_files | sort -u | while IFS= read -r path; do
  [ -n "$path" ] || continue
  sudo stat -f '%m\t%z\t%N' "$path" 2>/dev/null || stat -f '%m\t%z\t%N' "$path" 2>/dev/null || true
done | sort -rn | head -n __MAXFILES__ | {
  n=0; total=0
  while IFS="$T" read -r mt size path; do
    [ -n "$path" ] || continue
    n=$((n + 1))
    dst=$(printf '%s/%04d.bin' "$stage" "$n")
    if [ "$total" -ge __MAXTOTAL__ ]; then
      printf 'staged\t%s\t%s\t%s\t0\t0\t%s\n' "$path" "$dst" "$size" 'skipped: the collection is already at its size limit'
      continue
    fi
    if [ "$size" -gt __TAIL__ ]; then
      tr=1
      (sudo tail -c __TAIL__ "$path" >"$dst" 2>/dev/null || tail -c __TAIL__ "$path" >"$dst" 2>/dev/null)
    else
      tr=0
      (sudo cat "$path" >"$dst" 2>/dev/null || cat "$path" >"$dst" 2>/dev/null)
    fi
    if [ $? -ne 0 ]; then
      printf 'staged\t%s\t%s\t%s\t0\t0\t%s\n' "$path" "$dst" "$size" "couldn't read it"
      continue
    fi
    c=$(wc -c <"$dst" | tr -d '[:space:]')
    total=$((total + c))
    printf 'staged\t%s\t%s\t%s\t%s\t%s\t\n' "$path" "$dst" "$size" "$c" "$tr"
  done
}
printf 'end\n'
"#;
    S.replace("__MARKER__", STAGE_MARKER)
        .replace("__PATH__", PATH)
        .replace("__STAGE__", STAGE_DIR)
        .replace("__DIR__", GUEST_DIR)
        .replace("__MAXFILES__", &max_files.to_string())
        .replace("__MAXTOTAL__", &max_total.to_string())
        .replace("__TAIL__", &tail_bytes.to_string())
}

pub fn cleanup_stage_script() -> String {
    format!("{CLEANUP_MARKER}\nrm -rf '{STAGE_DIR}'\necho ok\n")
}

/// The `staged` lines of [`stage_logs_script`]; `None` if the script didn't finish.
pub fn parse_staged(stdout: &str) -> Option<Vec<StagedFile>> {
    crate::agent::linux::parse_staged(stdout)
}
