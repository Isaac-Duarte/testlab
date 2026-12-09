//! Linux guest specifics: where things go in the guest, the shell scripts that read the
//! agent's state, collect its logs and remove it, and what the install script's exit codes
//! mean. Everything runs through the guest agent (`guest-exec` of `/bin/sh -c <script>`),
//! as root, without a terminal.
//!
//! What ControlUp's Linux installer does (`sip-install-v2.sh`, read 2026-12-08; see
//! docs/controlup-agent-install.md): no package. It downloads `avaceesipagent-linux.tar`,
//! copies the agent to `/usr/local/avacee/` (`sipagent`, `libedgesdk.so`, an AppDX module),
//! stores the tenant and registration code with `sipagent ... store_settings_only=1`, writes
//! the systemd unit `avaceesip.service` ("ControlUp Edge DX Service"), enables and starts it,
//! and logs to `/var/log/avacee/`. There is no Agent Manager on Linux and no uninstaller.
//!
//! Detection is generic on top of that, so a different installer (a .deb uploaded with a
//! custom `dpkg -i` command, a renamed service) is still found: packages (dpkg or rpm) and
//! systemd services whose name or description matches [`MATCH`] (case-insensitive), plus
//! the script's agent binary.

use super::windows::{Product, Service, StagedFile, Status};

/// Folder in the guest for the installer and its output.
pub const GUEST_DIR: &str = "/var/tmp/testlab-agent";
/// `{log}` in a Linux command: for installers that write a log file of their own.
pub const INSTALL_LOG: &str = "/var/tmp/testlab-agent/install.log";
/// Everything the install command prints (stdout and stderr), written by the run wrapper.
pub const INSTALL_OUTPUT: &str = "/var/tmp/testlab-agent/install-output.log";
pub const UNINSTALL_LOG: &str = "/var/tmp/testlab-agent/uninstall.log";
/// Where "Collect logs" stages copies before pulling them.
pub const STAGE_DIR: &str = "/var/tmp/testlab-logs";
/// Collect logs writes the services' journal here (inside [`GUEST_DIR`], so it's staged like
/// the other files), then removes it.
pub const JOURNAL_DIR: &str = "/var/tmp/testlab-agent/journal";
pub const SH: &str = "/bin/sh";
/// Packages and services that belong to the agent: name or description matches this
/// extended regular expression, case-insensitive.
pub const MATCH: &str = "controlup|avacee";
/// What `sip-install-v2.sh` installs.
pub const SCRIPT_AGENT: &str = "/usr/local/avacee/sipagent";
pub const SCRIPT_DIR: &str = "/usr/local/avacee";
pub const SCRIPT_UNIT: &str = "avaceesip.service";
pub const SCRIPT_LOG_DIR: &str = "/var/log/avacee";
/// The product name for an agent installed by the script (no package to name it).
pub const SCRIPT_PRODUCT: &str = "ControlUp Edge DX agent";

/// ControlUp's documented install (`sudo ./sip-install-v2.sh -t <tenant> -d <code>`). The
/// script is `#!/bin/sh` and its messages use `echo "\e[..."`, so it runs with /bin/sh.
pub const DEFAULT_COMMAND: &str = r#"/bin/sh "{installer}" -t "{tenant}" -d "{code}""#;

/// The install script's options (getopts `:t:d:p:x:g:`); every one takes a value.
pub const SCRIPT_OPTIONS: &[&str] = &["-t", "-d", "-p", "-x", "-g"];

const PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Markers on the first line of each script (the fake guest in tests answers by them).
pub const PREPARE_MARKER: &str = "# testlab: agent prepare";
pub const RUN_MARKER: &str = "# testlab: agent install";
pub const STATUS_MARKER: &str = "# testlab: agent status";
pub const UNINSTALL_MARKER: &str = "# testlab: agent uninstall";
pub const STAGE_MARKER: &str = "# testlab: agent logs";
pub const CLEANUP_MARKER: &str = "# testlab: agent logs cleanup";

/// `/bin/sh -c <script> sh <args...>`: the args become `$1...` (never part of the script
/// text, so they need no quoting).
pub fn sh_args(script: &str, args: &[String]) -> Vec<String> {
    let mut v = vec!["-c".to_owned(), script.to_owned(), "sh".to_owned()];
    v.extend(args.iter().cloned());
    v
}

/// The script of a `/bin/sh -c` call and its positional arguments (tests, fake guest).
pub fn script_of<'a>(program: &str, args: &'a [String]) -> Option<(&'a str, &'a [String])> {
    if program != SH || args.len() < 3 || args[0] != "-c" {
        return None;
    }
    Some((args[1].as_str(), &args[3..]))
}

// ---------- the install command ----------

/// Is this command ControlUp's install script (rather than, say, `dpkg -i {installer}`)?
/// It is when it runs `{installer}` itself, or through a shell (sh, bash, dash; `sudo` in
/// front is fine).
pub fn runs_script(words: &[String]) -> Option<usize> {
    let pos = words.iter().position(|w| w == "{installer}")?;
    let before: Vec<&str> = words[..pos]
        .iter()
        .map(|w| w.rsplit('/').next().unwrap_or(w))
        .filter(|w| *w != "sudo" && *w != "env")
        .collect();
    let shell = matches!(before.as_slice(), [] | ["sh" | "bash" | "dash"]);
    shell.then_some(pos)
}

/// Check a Linux install command (its words, placeholders in place). It runs without a
/// shell, so shell syntax is refused; when it runs ControlUp's install script, the script's
/// options must be ones it knows, each with a value, and the tenant and code must be given.
pub fn check_command(words: &[String]) -> Result<(), String> {
    for w in words {
        if matches!(
            w.as_str(),
            "|" | "||" | "&&" | ";" | "&" | ">" | ">>" | "<" | "2>&1" | "2>"
        ) || w.contains("$(")
            || w.contains('`')
            || w.ends_with(';')
        {
            return Err(format!(
                "it runs without a shell, so \"{w}\" doesn't work; use one command"
            ));
        }
    }
    let Some(pos) = runs_script(words) else {
        return Ok(());
    };
    let opts = &words[pos + 1..];
    let mut seen = Vec::new();
    let mut i = 0;
    while i < opts.len() {
        let o = opts[i].as_str();
        if !o.starts_with('-') {
            return Err(format!(
                "\"{o}\" isn't an option of the install script (it takes -t, -d, -p, -x and -g)"
            ));
        }
        if !SCRIPT_OPTIONS.contains(&o) {
            return Err(format!(
                "the install script has no {o} option (it takes -t, -d, -p, -x and -g)"
            ));
        }
        match opts.get(i + 1) {
            Some(v) if !v.starts_with('-') && !v.is_empty() => {}
            _ => return Err(format!("{o} needs a value after it")),
        }
        seen.push(o);
        i += 2;
    }
    if !seen.contains(&"-t") {
        return Err("it doesn't pass the tenant (-t \"{tenant}\")".to_owned());
    }
    if !seen.contains(&"-d") {
        return Err("it doesn't pass the registration code (-d \"{code}\")".to_owned());
    }
    if seen.contains(&"-x") && !seen.contains(&"-p") {
        return Err("-x (proxy test IP) needs -p (the proxy) too".to_owned());
    }
    Ok(())
}

/// Options from the profile, added to the install script's command unless it already sets
/// them: `-g` group, `-p` proxy, `-x` proxy test IP (only with a proxy). Each value is one
/// argument (a group may have spaces). `words`: the command's words; callers add these only
/// to a command that [`runs_script`].
pub fn script_extras(
    words: &[String],
    group: Option<&str>,
    proxy: Option<&str>,
    proxy_test_ip: Option<&str>,
) -> Vec<String> {
    let has = |o: &str| words.iter().any(|w| w == o);
    let mut out = Vec::new();
    if let Some(g) = group.filter(|_| !has("-g")) {
        out.extend(["-g".to_owned(), g.to_owned()]);
    }
    let proxy_set = has("-p") || proxy.is_some();
    if let Some(p) = proxy.filter(|_| !has("-p")) {
        out.extend(["-p".to_owned(), p.to_owned()]);
    }
    if let Some(x) = proxy_test_ip.filter(|_| !has("-x") && proxy_set) {
        out.extend(["-x".to_owned(), x.to_owned()]);
    }
    out
}

/// Make the guest folder; clear old output so a failed run can't show a stale log.
pub fn prepare_script() -> String {
    format!(
        "{PREPARE_MARKER}\n\
         set -e\n\
         mkdir -p '{GUEST_DIR}'\n\
         chmod 700 '{GUEST_DIR}'\n\
         rm -f '{INSTALL_LOG}' '{INSTALL_OUTPUT}' '{UNINSTALL_LOG}'\n\
         echo ok\n"
    )
}

/// Runs `"$@"` (the rendered command: program and arguments) in [`GUEST_DIR`] with no
/// input, its output into [`INSTALL_OUTPUT`]; prints the end of that output and exits with
/// the command's exit code. The installer file is made executable first (`$TESTLAB_INSTALLER`
/// is its path, the first positional argument). Holds no secrets itself: they're arguments.
pub fn run_script() -> String {
    format!(
        "{RUN_MARKER}\n\
         export {PATH} DEBIAN_FRONTEND=noninteractive\n\
         chmod 0755 \"$1\" 2>/dev/null\n\
         shift\n\
         cd '{GUEST_DIR}' || exit 125\n\
         \"$@\" </dev/null >'{INSTALL_OUTPUT}' 2>&1\n\
         rc=$?\n\
         tail -c 8000 '{INSTALL_OUTPUT}'\n\
         exit $rc\n"
    )
}

/// The rendered command from a [`run_script`] call's positional arguments (tests, fake
/// guest): `(installer, program, args)`.
pub fn run_script_command(args: &[String]) -> Option<(&str, &str, &[String])> {
    let (installer, rest) = args.split_first()?;
    let (program, args) = rest.split_first()?;
    Some((installer, program, args))
}

/// Prints the agent's state as tab-separated lines (see [`LinuxStatus::parse`]).
pub fn status_script() -> String {
    const S: &str = r#"__MARKER__
export __PATH__
P='__MATCH__'
T="$(printf '\t')"
if [ -r /etc/os-release ]; then ( . /etc/os-release; printf 'os\t%s\n' "$PRETTY_NAME" ); fi
if command -v dpkg-query >/dev/null 2>&1; then
  dpkg-query -W -f='${db:Status-Abbrev}\t${Package}\t${Version}\t${binary:Summary}\n' 2>/dev/null | grep -iE "$P" |
  while IFS="$T" read -r st name ver sum; do
    case "$st" in i*) printf 'pkg\tdeb\t%s\t%s\t%s\n' "$name" "$ver" "$sum" ;; esac
  done
elif command -v rpm >/dev/null 2>&1; then
  rpm -qa --qf '%{NAME}\t%{VERSION}-%{RELEASE}\t%{SUMMARY}\n' 2>/dev/null | grep -iE "$P" |
  while IFS="$T" read -r name ver sum; do printf 'pkg\trpm\t%s\t%s\t%s\n' "$name" "$ver" "$sum"; done
fi
if command -v systemctl >/dev/null 2>&1; then
  { systemctl list-units --all --type=service --no-legend --plain 2>/dev/null | grep -iE "$P" | awk '{print $1}'
    systemctl list-unit-files --type=service --no-legend 2>/dev/null | awk '{print $1}' | grep -iE "$P"
  } | sort -u | while read -r u; do
    case "$u" in ''|*@.service) continue ;; esac
    printf 'unit'
    systemctl show "$u" -p Id -p Description -p LoadState -p ActiveState -p SubState -p UnitFileState 2>/dev/null |
      while IFS= read -r l; do printf '\t%s' "$l"; done
    printf '\n'
  done
fi
if [ -e '__AGENT__' ]; then printf 'file\t%s\n' '__AGENT__'; fi
if [ -e '__AGENT__' ] || [ -e '/etc/systemd/system/__UNIT__' ]; then
  v=''
  if [ -r '__SLOG__/siplog.log' ]; then
    v=$({ head -c 262144 '__SLOG__/siplog.log'; echo; tail -c 1048576 '__SLOG__/siplog.log'; } 2>/dev/null |
      sed -n \
        -e 's/.*Worker StartAsync Version: *\([0-9][0-9.]*\).*/\1/p' \
        -e 's/.*Agent version: *\([0-9][0-9.]*\), *Agent build: *\([0-9][0-9]*\).*/\1.\2/p' |
      tail -n 1)
  fi
  if [ -z "$v" ] && command -v journalctl >/dev/null 2>&1; then
    v=$(journalctl -u '__UNIT__' --no-pager -n 200 2>/dev/null |
      sed -n 's/.*\[ControlUp Edge DX Agent \([0-9][0-9.]*\)\].*/\1/p' |
      tail -n 1)
  fi
  if [ -n "$v" ]; then printf 'version\t%s\n' "$v"; fi
fi
printf 'end\n'
"#;
    S.replace("__MARKER__", STATUS_MARKER)
        .replace("__PATH__", PATH)
        .replace("__MATCH__", MATCH)
        .replace("__AGENT__", SCRIPT_AGENT)
        .replace("__SLOG__", SCRIPT_LOG_DIR)
        .replace("__UNIT__", SCRIPT_UNIT)
}

/// Removes the agent: the packages given as arguments with the package manager (purge),
/// then what `sip-install-v2.sh` installs if it's there (the same files the script itself
/// removes before installing, plus its unit). Output goes to [`UNINSTALL_LOG`]; prints the
/// end of it and exits non-zero if the package manager failed.
pub fn uninstall_script() -> String {
    const S: &str = r#"__MARKER__
export __PATH__ DEBIAN_FRONTEND=noninteractive
mkdir -p '__DIR__'
log='__LOG__'
rc=0
{
  if [ $# -gt 0 ]; then
    echo "Removing packages: $*"
    if command -v apt-get >/dev/null 2>&1; then apt-get -o DPkg::Lock::Timeout=300 purge -y "$@" || rc=$?
    elif command -v dpkg >/dev/null 2>&1; then dpkg --purge "$@" || rc=$?
    elif command -v dnf >/dev/null 2>&1; then dnf remove -y "$@" || rc=$?
    elif command -v zypper >/dev/null 2>&1; then zypper --non-interactive remove "$@" || rc=$?
    elif command -v rpm >/dev/null 2>&1; then rpm -e "$@" || rc=$?
    else echo "No package manager found"; rc=1
    fi
  fi
  if [ -e '/etc/systemd/system/__UNIT__' ] || [ -e '__SDIR__' ]; then
    echo "Removing the agent installed by sip-install-v2.sh (__SDIR__, __UNIT__)"
    systemctl disable --now '__UNIT__' 2>&1
    pkill -x sipagent 2>/dev/null; sleep 1; pkill -9 -x sipagent 2>/dev/null
    rm -f '/etc/systemd/system/__UNIT__'
    for l in /usr/lib/libedgesdk.so /lib/libedgesdk.so; do
      if [ -L "$l" ]; then case "$(readlink "$l")" in '__SDIR__'/*) rm -f "$l" ;; esac; fi
    done
    rm -rf '__SDIR__' '__SLOG__'
    systemctl daemon-reload 2>&1
    systemctl reset-failed '__UNIT__' 2>/dev/null
  fi
  echo "Finished with exit code $rc"
} >>"$log" 2>&1
tail -c 4000 "$log"
exit $rc
"#;
    S.replace("__MARKER__", UNINSTALL_MARKER)
        .replace("__PATH__", PATH)
        .replace("__DIR__", GUEST_DIR)
        .replace("__LOG__", UNINSTALL_LOG)
        .replace("__UNIT__", SCRIPT_UNIT)
        .replace("__SDIR__", SCRIPT_DIR)
        .replace("__SLOG__", SCRIPT_LOG_DIR)
}

/// Collect logs, step 1: the services' journal into [`JOURNAL_DIR`], then the newest
/// `max_files` log files of the agent and the installer copied into [`STAGE_DIR`] (only the
/// last `tail_bytes` of big ones; nothing more once `max_total` is copied). Prints one
/// tab-separated `staged` line per file (see [`parse_staged`]).
pub fn stage_logs_script(tail_bytes: u64, max_files: usize, max_total: u64) -> String {
    const S: &str = r#"__MARKER__
export __PATH__
P='__MATCH__'
T="$(printf '\t')"
stage='__STAGE__'
jd='__JOURNAL__'
rm -rf "$stage" "$jd"
mkdir -p "$stage" "$jd"
chmod 700 "$stage" "$jd"
if command -v journalctl >/dev/null 2>&1 && command -v systemctl >/dev/null 2>&1; then
  { systemctl list-units --all --type=service --no-legend --plain 2>/dev/null | grep -iE "$P" | awk '{print $1}'
    systemctl list-unit-files --type=service --no-legend 2>/dev/null | awk '{print $1}' | grep -iE "$P"
  } | sort -u | while read -r u; do
    case "$u" in ''|*@.service|*/*) continue ;; esac
    journalctl -u "$u" --no-pager -o short-iso -n 50000 >"$jd/$u.txt" 2>&1
  done
fi
find '__DIR__' /var/log /usr/local /opt -xdev -type f \
  \( -path '__DIR__/*' -o -ipath '*controlup*' -o -ipath '*avacee*' \) \
  \( -path '__SLOG__/*' -o -name '*.log' -o -name '*.txt' -o -name '*.json' -o -name '*.xml' -o -name '*.config' -o -name '*.log.*' \) \
  -printf '%T@\t%s\t%p\n' 2>/dev/null | sort -rn | head -n __MAXFILES__ | {
  n=0; total=0
  while IFS="$T" read -r mt size path; do
    n=$((n + 1))
    dst=$(printf '%s/%04d.bin' "$stage" "$n")
    if [ "$total" -ge __MAXTOTAL__ ]; then
      printf 'staged\t%s\t%s\t%s\t0\t0\t%s\n' "$path" "$dst" "$size" 'skipped: the collection is already at its size limit'
      continue
    fi
    if [ "$size" -gt __TAIL__ ]; then tr=1; tail -c __TAIL__ "$path" >"$dst" 2>/dev/null; else tr=0; cat "$path" >"$dst" 2>/dev/null; fi
    if [ $? -ne 0 ]; then
      printf 'staged\t%s\t%s\t%s\t0\t0\t%s\n' "$path" "$dst" "$size" "couldn't read it"
      continue
    fi
    c=$(wc -c <"$dst")
    total=$((total + c))
    printf 'staged\t%s\t%s\t%s\t%s\t%s\t\n' "$path" "$dst" "$size" "$c" "$tr"
  done
}
printf 'end\n'
"#;
    S.replace("__MARKER__", STAGE_MARKER)
        .replace("__PATH__", PATH)
        .replace("__MATCH__", MATCH)
        .replace("__STAGE__", STAGE_DIR)
        .replace("__JOURNAL__", JOURNAL_DIR)
        .replace("__DIR__", GUEST_DIR)
        .replace("__SLOG__", SCRIPT_LOG_DIR)
        .replace("__MAXFILES__", &max_files.to_string())
        .replace("__MAXTOTAL__", &max_total.to_string())
        .replace("__TAIL__", &tail_bytes.to_string())
}

pub fn cleanup_stage_script() -> String {
    format!("{CLEANUP_MARKER}\nrm -rf '{STAGE_DIR}' '{JOURNAL_DIR}'\necho ok\n")
}

/// The `staged` lines of [`stage_logs_script`]; `None` if the script didn't finish.
pub fn parse_staged(stdout: &str) -> Option<Vec<StagedFile>> {
    if !stdout.lines().any(|l| l.trim_end() == "end") {
        return None;
    }
    Some(
        stdout
            .lines()
            .filter_map(|l| {
                let f: Vec<&str> = l.trim_end_matches('\r').split('\t').collect();
                if f.len() < 7 || f[0] != "staged" {
                    return None;
                }
                Some(StagedFile {
                    source: f[1].to_owned(),
                    staged: f[2].to_owned(),
                    size: f[3].parse().unwrap_or(0),
                    copied: f[4].parse().unwrap_or(0),
                    truncated: f[5] == "1",
                    error: (!f[6].is_empty()).then(|| f[6].to_owned()),
                })
            })
            .collect(),
    )
}

// ---------- status ----------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Package {
    /// `deb` or `rpm`.
    pub kind: String,
    pub name: String,
    pub version: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Unit {
    pub id: String,
    pub description: String,
    pub load: String,
    pub active: String,
    pub sub: String,
    pub file_state: String,
}

/// What [`status_script`] found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinuxStatus {
    pub os: Option<String>,
    pub packages: Vec<Package>,
    pub units: Vec<Unit>,
    /// The install script's agent binary is there.
    pub script_agent: bool,
    /// Version reported by the script-installed agent (from `/var/log/avacee/siplog.log` or
    /// `avaceesip.service`'s journal), used when no deb/rpm package provides one.
    pub script_version: Option<String>,
}

/// Package names we'll pass to the package manager (as arguments, never in a script).
pub fn is_package_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && n.starts_with(|c: char| c.is_ascii_alphanumeric())
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || "+.-_".contains(c))
}

/// Sanity check for a version parsed from agent logs (e.g. `2.17.6.6940`).
fn is_version_string(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.starts_with(|c: char| c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_+".contains(c))
}

impl LinuxStatus {
    pub fn parse(stdout: &str) -> Option<Self> {
        if !stdout.lines().any(|l| l.trim_end() == "end") {
            return None;
        }
        let mut s = Self::default();
        for line in stdout.lines() {
            let f: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
            match f.first().copied() {
                Some("os") if f.len() >= 2 => s.os = Some(f[1].to_owned()),
                Some("pkg") if f.len() >= 4 => {
                    if !is_package_name(f[2]) {
                        continue;
                    }
                    s.packages.push(Package {
                        kind: f[1].to_owned(),
                        name: f[2].to_owned(),
                        version: f[3].to_owned(),
                        summary: f.get(4).copied().unwrap_or_default().to_owned(),
                    });
                }
                Some("unit") => {
                    let mut u = Unit::default();
                    for kv in &f[1..] {
                        let Some((k, v)) = kv.split_once('=') else {
                            continue;
                        };
                        let v = v.to_owned();
                        match k {
                            "Id" => u.id = v,
                            "Description" => u.description = v,
                            "LoadState" => u.load = v,
                            "ActiveState" => u.active = v,
                            "SubState" => u.sub = v,
                            "UnitFileState" => u.file_state = v,
                            _ => {}
                        }
                    }
                    // A unit that's only referenced (not-found) isn't installed.
                    if !u.id.is_empty() && u.load != "not-found" {
                        s.units.push(u);
                    }
                }
                Some("file") if f.len() >= 2 && f[1] == SCRIPT_AGENT => s.script_agent = true,
                Some("version") if f.len() >= 2 => {
                    let v = f[1].trim();
                    if is_version_string(v) {
                        s.script_version = Some(v.to_owned());
                    }
                }
                _ => {}
            }
        }
        Some(s)
    }

    /// The agent installed by `sip-install-v2.sh` (no package): its files or its unit.
    pub fn script_install(&self) -> bool {
        self.script_agent || self.units.iter().any(|u| u.id == SCRIPT_UNIT)
    }

    pub fn installed(&self) -> bool {
        !self.packages.is_empty() || self.script_install() || !self.units.is_empty()
    }

    /// Packages to remove: the agent manager first if there is one (as on Windows).
    pub fn packages_to_remove(&self) -> Vec<String> {
        let mut v: Vec<&Package> = self.packages.iter().collect();
        v.sort_by_key(|p| !p.name.to_ascii_lowercase().contains("manager"));
        let mut names: Vec<String> = v.into_iter().map(|p| p.name.clone()).collect();
        names.dedup();
        names
    }

    /// The same shape as a Windows status, so the jobs and the API treat both alike.
    pub fn to_status(&self) -> Status {
        let first = self
            .packages
            .iter()
            .find(|p| p.name.to_ascii_lowercase().contains("manager"))
            .or(self.packages.first());
        let (product, version) = match first {
            Some(p) => (
                Some(p.name.clone()),
                if p.version.is_empty() {
                    self.script_version.clone()
                } else {
                    Some(p.version.clone())
                },
            ),
            None if self.installed() => {
                let name = self
                    .units
                    .iter()
                    .find(|u| u.id == SCRIPT_UNIT)
                    .or(self.units.first())
                    .map(|u| u.description.clone())
                    .filter(|d| !d.is_empty() && !self.script_install())
                    .unwrap_or_else(|| SCRIPT_PRODUCT.to_owned());
                (Some(name), self.script_version.clone())
            }
            None => (None, None),
        };
        Status {
            product,
            version: version.filter(|v| !v.is_empty()),
            product_code: first.map(|p| p.name.clone()),
            products: self
                .packages
                .iter()
                .map(|p| Product {
                    name: Some(p.name.clone()),
                    version: Some(p.version.clone()),
                    code: Some(p.name.clone()),
                })
                .collect(),
            services: self
                .units
                .iter()
                .map(|u| Service {
                    name: u.id.clone(),
                    display: u.description.clone(),
                    status: service_status(u),
                })
                .collect(),
        }
    }
}

/// systemd's `ActiveState` in the words Windows uses ("Running" is what counts as running).
fn service_status(u: &Unit) -> String {
    match u.active.as_str() {
        "active" if u.sub == "exited" => "Exited".to_owned(),
        "active" => "Running".to_owned(),
        "activating" | "reloading" => "Starting".to_owned(),
        "deactivating" => "Stopping".to_owned(),
        "failed" => "Failed".to_owned(),
        "inactive" if u.load == "masked" => "Masked".to_owned(),
        "inactive" => "Stopped".to_owned(),
        "" => "Unknown".to_owned(),
        other => other.to_owned(),
    }
}

/// The install script's exit codes in plain words. `Ok` = installed.
pub fn script_exit(code: i32) -> Result<(), (String, &'static str)> {
    let fail = |what: &str, hint: &'static str| Err((format!("{what} (exit code {code})"), hint));
    match code {
        0 => Ok(()),
        1 => fail(
            "The install script stopped with an error",
            "Use Collect logs and read install-output.log: the script says why (a missing option, or the agent didn't start).",
        ),
        2 | 3 => fail(
            "The install script couldn't download the agent from ControlUp",
            "The machine needs internet access to downloads.sip.controlup.com. Check its network, then try again.",
        ),
        124 | 137 | 143 => fail(
            "The installer was stopped before it finished",
            "Try again; use Collect logs and read install-output.log if it happens again.",
        ),
        125 => fail(
            "Couldn't open the installer's folder in the machine",
            "Check the machine has finished starting, then try again.",
        ),
        126 => fail(
            "The installer couldn't be run",
            "Run it through a shell in the command (/bin/sh \"{installer}\" ...), or check the file is the right installer.",
        ),
        127 => fail(
            "A program in the install command isn't in the machine",
            "Check the first word of the Linux install command on the Agent profiles page.",
        ),
        _ => fail(
            "The installer failed",
            "Use Collect logs and read install-output.log for the reason.",
        ),
    }
}

/// An install command's exit code: the install script's meanings when it's the script,
/// otherwise only what the shell itself says (126, 127).
pub fn install_exit(code: i32, script: bool) -> Result<(), (String, &'static str)> {
    if script || matches!(code, 0 | 124..=127 | 137 | 143) {
        return script_exit(code);
    }
    Err((
        format!("The install command failed (exit code {code})"),
        "Use Collect logs and read install-output.log for the reason.",
    ))
}

/// Drop terminal colour codes (`\e[1;33m`) from installer output before it's logged.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for d in chars.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        crate::agent::tokenize(s).unwrap()
    }

    #[test]
    fn commands() {
        let ok = [
            DEFAULT_COMMAND,
            r#"sudo /bin/sh "{installer}" -t "{tenant}" -d "{code}" -g "Lab Group""#,
            "{installer} -t {tenant} -d {code} -p proxy.example:8080 -x 192.0.2.1",
            "bash {installer} -d {code} -t {tenant}",
            "dpkg -i {installer}",
            "apt-get install -y {installer}",
        ];
        for c in ok {
            assert_eq!(check_command(&words(c)), Ok(()), "{c}");
        }
        let bad = [
            ("/bin/sh {installer} -t {tenant}", "registration code"),
            ("/bin/sh {installer} -d {code}", "tenant"),
            ("/bin/sh {installer} -t {tenant} -d", "-d needs a value"),
            (
                "/bin/sh {installer} -t {tenant} -d {code} -s",
                "no -s option",
            ),
            (
                "/bin/sh {installer} -t {tenant} -d {code} -x 1.2.3.4",
                "needs -p",
            ),
            (
                "/bin/sh {installer} -t {tenant} -d {code} extra",
                "isn't an option",
            ),
            (
                "/bin/sh {installer} -t {tenant} -d {code} > {log}",
                "without a shell",
            ),
            (
                "dpkg -i {installer} && systemctl start x",
                "without a shell",
            ),
            ("dpkg -i {installer}; reboot", "without a shell"),
        ];
        for (c, why) in bad {
            let e = check_command(&words(c)).unwrap_err();
            assert!(e.contains(why), "{c}: {e}");
        }
    }

    #[test]
    fn extras() {
        let a: Vec<String> = words("{installer} -t T -d C");
        assert_eq!(
            script_extras(
                &a,
                Some("Lab Group"),
                Some("p.example:3128"),
                Some("192.0.2.9")
            ),
            ["-g", "Lab Group", "-p", "p.example:3128", "-x", "192.0.2.9"]
        );
        let a: Vec<String> = words("{installer} -t T -d C -g Mine");
        assert_eq!(
            script_extras(&a, Some("Lab Group"), None, Some("1.2.3.4")),
            Vec::<String>::new()
        );
    }

    #[test]
    fn status_of_a_script_install() {
        let out = "os\tUbuntu 24.04.1 LTS\n\
            unit\tId=avaceesip.service\tDescription=ControlUp Edge DX Service\tLoadState=loaded\tActiveState=active\tSubState=running\tUnitFileState=enabled\n\
            file\t/usr/local/avacee/sipagent\n\
            end\n";
        let s = LinuxStatus::parse(out).unwrap();
        assert!(s.installed() && s.script_install());
        assert!(s.packages_to_remove().is_empty());
        let st = s.to_status();
        assert_eq!(st.product.as_deref(), Some(SCRIPT_PRODUCT));
        assert!(st.installed() && st.running());
        assert_eq!(
            st.service_line().unwrap(),
            "ControlUp Edge DX Service (avaceesip.service): Running"
        );
        // Stopped, failed.
        let s = LinuxStatus::parse(&out.replace(
            "ActiveState=active\tSubState=running",
            "ActiveState=failed\tSubState=failed",
        ))
        .unwrap();
        assert!(!s.to_status().running());
        assert!(s.to_status().service_line().unwrap().ends_with("Failed"));
        // Not installed; a script that didn't finish.
        let none = LinuxStatus::parse("os\tUbuntu\nend\n").unwrap();
        assert!(!none.installed() && !none.to_status().installed());
        assert!(LinuxStatus::parse("os\tUbuntu\n").is_none());
    }

    #[test]
    fn status_of_script_install_reports_version_and_prefers_package_version() {
        // Real-world script install: no deb/rpm package, version emitted from siplog.log.
        let out = "os\tUbuntu 24.04.5 LTS\n\
            unit\tId=avaceesip.service\tDescription=ControlUp Edge DX Service\tLoadState=loaded\tActiveState=active\tSubState=running\tUnitFileState=enabled\n\
            file\t/usr/local/avacee/sipagent\n\
            version\t2.17.6.6940\n\
            end\n";
        let s = LinuxStatus::parse(out).unwrap();
        assert_eq!(s.script_version.as_deref(), Some("2.17.6.6940"));
        let st = s.to_status();
        assert_eq!(st.product.as_deref(), Some(SCRIPT_PRODUCT));
        assert_eq!(st.version.as_deref(), Some("2.17.6.6940"));

        // When a deb/rpm package is also present, the package version takes precedence.
        let pkg_out = "pkg\tdeb\tcontrolup-agent\t3.1.0-1\tControlUp agent\n\
            unit\tId=avaceesip.service\tDescription=ControlUp Edge DX Service\tLoadState=loaded\tActiveState=active\tSubState=running\n\
            file\t/usr/local/avacee/sipagent\n\
            version\t2.17.6.6940\n\
            end\n";
        let s = LinuxStatus::parse(pkg_out).unwrap();
        let st = s.to_status();
        assert_eq!(st.product.as_deref(), Some("controlup-agent"));
        assert_eq!(st.version.as_deref(), Some("3.1.0-1"));

        // Invalid/garbage version lines are ignored, and version alone never implies installed.
        let bad = LinuxStatus::parse(
            "file\t/usr/local/avacee/sipagent\nversion\tnot-a-version;rm\nend\n",
        )
        .unwrap();
        assert_eq!(bad.script_version, None);
        assert_eq!(bad.to_status().version, None);

        let stray = LinuxStatus::parse("os\tUbuntu\nversion\t2.17.6.6940\nend\n").unwrap();
        assert!(!stray.installed());
        assert_eq!(stray.to_status().version, None);

        // Status script uses bounded reads on siplog.log with journalctl fallback.
        let script = status_script();
        assert!(script.contains("/var/log/avacee/siplog.log"), "{script}");
        assert!(script.contains("head -c 262144"), "{script}");
        assert!(script.contains("tail -c 1048576"), "{script}");
        assert!(script.contains("Worker StartAsync Version:"), "{script}");
        assert!(
            script.contains("journalctl -u 'avaceesip.service'"),
            "{script}"
        );
    }

    #[test]
    fn status_of_a_package_install() {
        let out = "pkg\tdeb\tcontrolup-agent\t1.2.3\tControlUp agent\n\
            pkg\tdeb\tcontrolup-agent-manager\t2.0\tManager\n\
            pkg\tdeb\tbad;name\t1\tx\n\
            unit\tId=cuagent.service\tDescription=ControlUp Agent\tLoadState=loaded\tActiveState=inactive\tSubState=dead\n\
            unit\tId=ghost.service\tLoadState=not-found\tActiveState=inactive\n\
            end\n";
        let s = LinuxStatus::parse(out).unwrap();
        assert_eq!(
            s.packages.len(),
            2,
            "names that aren't package names are dropped"
        );
        assert_eq!(s.units.len(), 1, "not-found units aren't installed");
        assert_eq!(
            s.packages_to_remove(),
            ["controlup-agent-manager", "controlup-agent"]
        );
        let st = s.to_status();
        assert_eq!(st.product.as_deref(), Some("controlup-agent-manager"));
        assert_eq!(st.version.as_deref(), Some("2.0"));
        assert!(st.installed() && !st.running());
        assert_eq!(st.services[0].status, "Stopped");
    }

    #[test]
    fn staged_lines() {
        let out = "staged\t/var/log/avacee/sip.log\t/var/tmp/testlab-logs/0001.bin\t30000000\t20971520\t1\t\n\
            staged\t/var/log/x.log\t/var/tmp/testlab-logs/0002.bin\t5\t0\t0\tcouldn't read it\n\
            end\n";
        let v = parse_staged(out).unwrap();
        assert_eq!(v.len(), 2);
        assert!(v[0].truncated && v[0].error.is_none() && v[0].copied == 20_971_520);
        assert_eq!(v[1].error.as_deref(), Some("couldn't read it"));
        assert!(parse_staged("staged\ta\tb\t1\t1\t0\t\n").is_none());
        assert_eq!(
            crate::agent::windows::zip_name("/var/log/avacee/sip.log"),
            "var/log/avacee/sip.log"
        );
    }

    #[test]
    fn scripts_and_exit_codes() {
        for s in [
            prepare_script(),
            run_script(),
            status_script(),
            uninstall_script(),
            stage_logs_script(1, 2, 3),
            cleanup_stage_script(),
        ] {
            assert!(s.starts_with("# testlab: agent"), "{s}");
            assert!(!s.contains("__"), "unfilled: {s}");
        }
        assert!(status_script().contains("${db:Status-Abbrev}"));
        assert_eq!(script_exit(0), Ok(()));
        assert!(script_exit(2).unwrap_err().1.contains("internet"));
        assert!(
            script_exit(127)
                .unwrap_err()
                .0
                .contains("isn't in the machine")
        );
        assert_eq!(
            strip_ansi("\u{1b}[1;33mControlUp\u{1b}[0m ok"),
            "ControlUp ok"
        );
        let a = sh_args("echo", &["x".into()]);
        let (s, rest) = script_of(SH, &a).unwrap();
        assert_eq!((s, rest), ("echo", &["x".to_owned()][..]));
    }
}
