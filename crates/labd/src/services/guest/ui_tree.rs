//! Desktop UI accessibility-tree inspection service for Windows (UI Automation) and Linux (wmctrl/xdotool/AT-SPI).

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use lab_core::{ExecShell, LabError, LabResult, OsFamily, UiTreeRequest, UiTreeResponse};
use uuid::Uuid;

use super::{load_running_guest, session};
use crate::auth::CurrentUser;
use crate::services::machines::{audit, node_for_machine};
use crate::state::AppState;

/// Marker prefix printed by UI tree scripts before the compact JSON payload.
pub(crate) const UITREE_JSON_PREFIX: &str = "TESTLAB_UITREE_JSON:";

/// Default / clamped bounds for `POST /api/machines/{id}/ui-tree`.
const DEFAULT_UI_TREE_MAX_DEPTH: u32 = 3;
const MIN_UI_TREE_MAX_DEPTH: u32 = 1;
const MAX_UI_TREE_MAX_DEPTH: u32 = 6;
const DEFAULT_UI_TREE_MAX_ELEMENTS: u32 = 150;
const MIN_UI_TREE_MAX_ELEMENTS: u32 = 1;
const MAX_UI_TREE_MAX_ELEMENTS: u32 = 500;
const MAX_UI_WINDOW_FILTER_LEN: usize = 256;

/// Maximum absolute coordinate or dimension magnitude (in pixels) accepted for a UI window or
/// element. AT-SPI returns `INT_MIN` (`-2147483648`, sometimes offset by relative child coords)
/// for offscreen/unmapped widgets; any real desktop coordinate is well within ±1,000,000 px.
const MAX_VALID_UI_COORD: i32 = 1_000_000;

fn has_valid_bounds(x: i32, y: i32, width: i32, height: i32) -> bool {
    (1..=MAX_VALID_UI_COORD).contains(&width)
        && (1..=MAX_VALID_UI_COORD).contains(&height)
        && (-MAX_VALID_UI_COORD..=MAX_VALID_UI_COORD).contains(&x)
        && (-MAX_VALID_UI_COORD..=MAX_VALID_UI_COORD).contains(&y)
}

/// Inspect visible desktop windows and interactive UI elements inside the active guest desktop.
pub(crate) async fn ui_tree(
    st: &AppState,
    user: &CurrentUser,
    id: Uuid,
    req: &UiTreeRequest,
) -> LabResult<UiTreeResponse> {
    let window_filter = req
        .window
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(w) = window_filter
        && w.len() > MAX_UI_WINDOW_FILTER_LEN
    {
        return Err(LabError::invalid(
            format!("window filter exceeds {MAX_UI_WINDOW_FILTER_LEN} bytes"),
            None,
        )
        .on_field("window"));
    }
    let max_depth = req
        .max_depth
        .unwrap_or(DEFAULT_UI_TREE_MAX_DEPTH)
        .clamp(MIN_UI_TREE_MAX_DEPTH, MAX_UI_TREE_MAX_DEPTH);
    let max_elements = req
        .max_elements
        .unwrap_or(DEFAULT_UI_TREE_MAX_ELEMENTS)
        .clamp(MIN_UI_TREE_MAX_ELEMENTS, MAX_UI_TREE_MAX_ELEMENTS);

    let m = load_running_guest(st, user, id).await?;
    let provider = node_for_machine(st, &m).await?.provider();

    let (shell, script) = match m.os {
        OsFamily::Windows => (
            ExecShell::PowerShell,
            build_windows_ui_tree_script(window_filter, max_depth, max_elements),
        ),
        OsFamily::Linux => (
            ExecShell::Sh,
            build_linux_ui_tree_script(window_filter, max_depth, max_elements),
        ),
        OsFamily::MacOs => {
            return Err(LabError::unsupported("UI tree inspection on macOS"));
        }
    };

    let out = match session::run_interactive_script(
        st,
        &m,
        provider.as_ref(),
        shell,
        &script,
        Duration::from_secs(30),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Err(crate::guest::explain_no_agent(st, &m, e).await),
    };

    let mut resp = parse_ui_tree_output(&out.stdout, &out.stderr, out.exit_code)?;
    if resp.elements.len() > max_elements as usize {
        resp.elements.truncate(max_elements as usize);
        resp.truncated = true;
    }

    audit(
        st,
        user,
        "machine.ui_tree",
        &m,
        serde_json::json!({
            "window_count": resp.windows.len(),
            "element_count": resp.elements.len(),
            "truncated": resp.truncated,
        }),
    )
    .await?;

    Ok(resp)
}

fn parse_ui_tree_output(stdout: &str, stderr: &str, exit_code: i32) -> LabResult<UiTreeResponse> {
    let Some(json_str) = stdout
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(UITREE_JSON_PREFIX))
    else {
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("UI tree inspection failed inside guest (exit {exit_code})")
        } else {
            format!("UI tree inspection failed inside guest: {detail}")
        };
        return Err(LabError::backend(
            msg,
            Some("Ensure the guest desktop is unlocked (call guest_unlock first) and try again."),
        ));
    };
    let mut resp = serde_json::from_str::<UiTreeResponse>(json_str).map_err(|e| {
        LabError::backend(format!("Unreadable UI tree response from guest: {e}"), None)
    })?;
    resp.windows
        .retain(|w| has_valid_bounds(w.x, w.y, w.width, w.height));
    resp.elements
        .retain(|e| has_valid_bounds(e.x, e.y, e.width, e.height));
    Ok(resp)
}

pub(super) fn build_windows_ui_tree_script(
    window_filter: Option<&str>,
    max_depth: u32,
    max_elements: u32,
) -> String {
    let filter_b64 = B64.encode(window_filter.unwrap_or("").as_bytes());
    format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class TestlabWin32 {{
    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();
}}
"@ -ErrorAction SilentlyContinue

$filter = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{filter_b64}')).Trim()
$maxDepth = {max_depth}
$maxElements = {max_elements}
$fgHwnd = [int64][TestlabWin32]::GetForegroundWindow()

$interactiveTypes = @(
    'Button','Edit','CheckBox','RadioButton','ComboBox','MenuItem','TabItem',
    'ListItem','TreeItem','Hyperlink','SplitButton','Slider','Document','DataItem','Text'
)

$root = [System.Windows.Automation.AutomationElement]::RootElement
$trueCond = [System.Windows.Automation.Condition]::TrueCondition
$topNodes = $root.FindAll([System.Windows.Automation.TreeScope]::Children, $trueCond)

$windows = New-Object System.Collections.ArrayList
$scanTargets = New-Object System.Collections.ArrayList

for ($i = 0; $i -lt $topNodes.Count; $i++) {{
    $w = $topNodes.Item($i)
    try {{
        if ($w.Current.IsOffscreen) {{ continue }}
        $rect = $w.Current.BoundingRectangle
        if ($rect.IsEmpty -or [double]::IsInfinity($rect.Width) -or [double]::IsNaN($rect.Width) -or $rect.Width -le 0 -or $rect.Height -le 0) {{ continue }}
        $title = [string]$w.Current.Name
        if ([string]::IsNullOrWhiteSpace($title)) {{ continue }}
        if ($filter -ne '' -and $title.IndexOf($filter, [StringComparison]::OrdinalIgnoreCase) -lt 0) {{ continue }}
        $cls = [string]$w.Current.ClassName
        $procName = $null
        try {{
            $pidVal = $w.Current.ProcessId
            if ($pidVal -gt 0) {{ $procName = (Get-Process -Id $pidVal -ErrorAction SilentlyContinue).ProcessName }}
        }} catch {{}}
        $x = [int][Math]::Round($rect.X)
        $y = [int][Math]::Round($rect.Y)
        $rw = [int][Math]::Round($rect.Width)
        $rh = [int][Math]::Round($rect.Height)
        $isActive = ([int64]$w.Current.NativeWindowHandle -eq $fgHwnd) -and ($fgHwnd -ne 0)
        [void]$windows.Add([ordered]@{{
            title = $title
            class_name = if ([string]::IsNullOrEmpty($cls)) {{ $null }} else {{ $cls }}
            process_name = if ([string]::IsNullOrEmpty($procName)) {{ $null }} else {{ $procName }}
            x = $x
            y = $y
            width = $rw
            height = $rh
            center_x = [int]($x + [Math]::Floor($rw / 2))
            center_y = [int]($y + [Math]::Floor($rh / 2))
            active = $isActive
        }})
        [void]$scanTargets.Add(@{{ el = $w; active = $isActive }})
    }} catch {{}}
}}

$orderedTargets = @($scanTargets | Sort-Object -Property @{{ Expression = {{ $_.active }}; Descending = $true }})
$elements = New-Object System.Collections.ArrayList
$truncated = $false
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker

foreach ($target in $orderedTargets) {{
    if ($elements.Count -ge $maxElements) {{ $truncated = $true; break }}
    $queue = New-Object System.Collections.Queue
    $queue.Enqueue(@{{ el = $target.el; depth = 0 }})
    while ($queue.Count -gt 0) {{
        $item = $queue.Dequeue()
        $node = $item.el
        $depth = $item.depth
        if ($depth -gt 0) {{
            try {{
                if (-not $node.Current.IsOffscreen) {{
                    $rect = $node.Current.BoundingRectangle
                    if (-not $rect.IsEmpty -and -not [double]::IsInfinity($rect.Width) -and -not [double]::IsNaN($rect.Width) -and $rect.Width -gt 0 -and $rect.Height -gt 0) {{
                        $ct = ([string]$node.Current.ControlType.ProgrammaticName) -replace '^ControlType\.', ''
                        $name = [string]$node.Current.Name
                        $aid = [string]$node.Current.AutomationId
                        if (($interactiveTypes -contains $ct) -and (-not [string]::IsNullOrWhiteSpace($name) -or -not [string]::IsNullOrWhiteSpace($aid))) {{
                            if ($elements.Count -ge $maxElements) {{
                                $truncated = $true
                                break
                            }}
                            $x = [int][Math]::Round($rect.X)
                            $y = [int][Math]::Round($rect.Y)
                            $rw = [int][Math]::Round($rect.Width)
                            $rh = [int][Math]::Round($rect.Height)
                            [void]$elements.Add([ordered]@{{
                                name = $name
                                control_type = $ct
                                automation_id = if ([string]::IsNullOrEmpty($aid)) {{ $null }} else {{ $aid }}
                                x = $x
                                y = $y
                                width = $rw
                                height = $rh
                                center_x = [int]($x + [Math]::Floor($rw / 2))
                                center_y = [int]($y + [Math]::Floor($rh / 2))
                                enabled = [bool]$node.Current.IsEnabled
                            }})
                        }}
                    }}
                }}
            }} catch {{}}
        }}
        if ($depth -lt $maxDepth) {{
            try {{
                $child = $walker.GetFirstChild($node)
                while ($null -ne $child) {{
                    $queue.Enqueue(@{{ el = $child; depth = $depth + 1 }})
                    $child = $walker.GetNextSibling($child)
                }}
            }} catch {{}}
        }}
    }}
}}

$result = [ordered]@{{
    windows = @($windows)
    elements = @($elements)
    truncated = $truncated
}}
Write-Output ('{UITREE_JSON_PREFIX}' + ($result | ConvertTo-Json -Depth 5 -Compress))
"#
    )
}

fn build_linux_ui_tree_script(
    window_filter: Option<&str>,
    max_depth: u32,
    max_elements: u32,
) -> String {
    let filter_b64 = B64.encode(window_filter.unwrap_or("").as_bytes());
    format!(
        r#"if ! command -v python3 >/dev/null 2>&1; then
  printf '{UITREE_JSON_PREFIX}{{"windows":[],"elements":[],"truncated":false}}\n'
  exit 0
fi
FILTER_B64='{filter_b64}' MAX_DEPTH='{max_depth}' MAX_ELEMENTS='{max_elements}' python3 - <<'PY'
import base64, json, os, re, shutil, subprocess
from collections import deque

flt = base64.b64decode(os.environ.get("FILTER_B64", "")).decode("utf-8", "replace").strip().lower()
max_depth = int(os.environ.get("MAX_DEPTH", "3"))
max_elements = int(os.environ.get("MAX_ELEMENTS", "150"))

def run(cmd):
    try:
        r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=5)
        return r.stdout if r.returncode == 0 else ""
    except Exception:
        return ""

active_wid = None
if shutil.which("xprop"):
    out = run(["xprop", "-root", "_NET_ACTIVE_WINDOW"])
    m = re.search(r"0x[0-9a-fA-F]+", out)
    if m:
        try:
            active_wid = int(m.group(0), 16)
        except ValueError:
            pass

windows = []
if shutil.which("wmctrl"):
    for line in run(["wmctrl", "-lGp"]).splitlines():
        parts = line.split(None, 8)
        if len(parts) < 9:
            continue
        wid_s, _desk, pid_s, xs, ys, ws, hs, _host, title = parts
        try:
            wid = int(wid_s, 16)
            x, y, w, h = int(xs), int(ys), int(ws), int(hs)
        except ValueError:
            continue
        if w <= 0 or h <= 0:
            continue
        if flt and flt not in title.lower():
            continue
        proc = None
        try:
            with open(f"/proc/{{int(pid_s)}}/comm", "r") as f:
                proc = f.read().strip() or None
        except Exception:
            pass
        windows.append({{
            "title": title,
            "class_name": None,
            "process_name": proc,
            "x": x, "y": y, "width": w, "height": h,
            "center_x": x + w // 2, "center_y": y + h // 2,
            "active": (active_wid is not None and wid == active_wid),
        }})
elif shutil.which("xdotool"):
    for wid_s in run(["xdotool", "search", "--onlyvisible", "--name", ""]).splitlines():
        wid_s = wid_s.strip()
        if not wid_s:
            continue
        title = run(["xdotool", "getwindowname", wid_s]).strip()
        if not title or (flt and flt not in title.lower()):
            continue
        geom = run(["xdotool", "getwindowgeometry", "--shell", wid_s])
        vals = dict(line.split("=", 1) for line in geom.splitlines() if "=" in line)
        try:
            x, y, w, h = int(vals["X"]), int(vals["Y"]), int(vals["WIDTH"]), int(vals["HEIGHT"])
        except Exception:
            continue
        if w <= 0 or h <= 0:
            continue
        try:
            wid = int(wid_s)
        except ValueError:
            wid = -1
        windows.append({{
            "title": title,
            "class_name": None,
            "process_name": None,
            "x": x, "y": y, "width": w, "height": h,
            "center_x": x + w // 2, "center_y": y + h // 2,
            "active": (active_wid is not None and wid == active_wid),
        }})

elements = []
truncated = False
MAX_COORD = {MAX_VALID_UI_COORD}
try:
    import pyatspi
    desktop = pyatspi.Registry.getDesktop(0)
    interesting = {{
        "push button", "toggle button", "check box", "radio button", "combo box",
        "menu item", "page tab", "list item", "tree item", "link", "text",
        "entry", "password text", "slider", "spin button", "table cell", "label",
    }}
    q = deque()
    for app in desktop:
        if app is None:
            continue
        for win in app:
            if win is None:
                continue
            wname = (win.name or "").strip()
            if flt and flt not in wname.lower():
                continue
            q.append((win, 0))
    while q:
        node, depth = q.popleft()
        if depth > 0:
            try:
                role = (node.getRoleName() or "").lower()
                name = (node.name or "").strip()
                if role in interesting and name:
                    comp = node.queryComponent()
                    ext = comp.getExtents(pyatspi.DESKTOP_COORDS)
                    ex, ey, ew, eh = int(ext.x), int(ext.y), int(ext.width), int(ext.height)
                    if (
                        0 < ew <= MAX_COORD
                        and 0 < eh <= MAX_COORD
                        and -MAX_COORD <= ex <= MAX_COORD
                        and -MAX_COORD <= ey <= MAX_COORD
                    ):
                        if len(elements) >= max_elements:
                            truncated = True
                            break
                        st = node.getState()
                        elements.append({{
                            "name": name,
                            "control_type": role,
                            "automation_id": None,
                            "x": ex, "y": ey,
                            "width": ew, "height": eh,
                            "center_x": ex + ew // 2,
                            "center_y": ey + eh // 2,
                            "enabled": bool(st.contains(pyatspi.STATE_ENABLED)),
                        }})
            except Exception:
                pass
        if depth < max_depth:
            try:
                for child in node:
                    if child is not None:
                        q.append((child, depth + 1))
            except Exception:
                pass
except Exception:
    pass

print("{UITREE_JSON_PREFIX}" + json.dumps({{
    "windows": windows,
    "elements": elements,
    "truncated": truncated,
}}, separators=(",", ":")))
PY
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ui_tree_filters_int_min_and_invalid_bounds() {
        let payload = serde_json::json!({
            "windows": [
                {
                    "title": "Terminal",
                    "class_name": null,
                    "process_name": "gnome-terminal",
                    "x": 100, "y": 80, "width": 800, "height": 600,
                    "center_x": 500, "center_y": 380,
                    "active": true
                },
                {
                    "title": "Offscreen",
                    "class_name": null,
                    "process_name": null,
                    "x": i32::MIN, "y": i32::MIN, "width": 200, "height": 100,
                    "center_x": i32::MIN + 100, "center_y": i32::MIN + 50,
                    "active": false
                },
                {
                    "title": "LeftMonitor",
                    "class_name": null,
                    "process_name": null,
                    "x": -1200, "y": 40, "width": 800, "height": 600,
                    "center_x": -800, "center_y": 340,
                    "active": false
                }
            ],
            "elements": [
                {
                    "name": "OK",
                    "control_type": "push button",
                    "automation_id": null,
                    "x": 200, "y": 300, "width": 80, "height": 32,
                    "center_x": 240, "center_y": 316,
                    "enabled": true
                },
                {
                    "name": "OffscreenBoth",
                    "control_type": "label",
                    "automation_id": null,
                    "x": i32::MIN, "y": i32::MIN, "width": 50, "height": 20,
                    "center_x": i32::MIN + 25, "center_y": i32::MIN + 10,
                    "enabled": true
                },
                {
                    "name": "OffscreenXOnly",
                    "control_type": "push button",
                    "automation_id": null,
                    "x": i32::MIN, "y": 100, "width": 50, "height": 20,
                    "center_x": i32::MIN + 25, "center_y": 110,
                    "enabled": true
                },
                {
                    "name": "OffscreenChildOffset",
                    "control_type": "menu item",
                    "automation_id": null,
                    "x": i32::MIN + 48, "y": i32::MIN + 12, "width": 60, "height": 24,
                    "center_x": i32::MIN + 78, "center_y": i32::MIN + 24,
                    "enabled": true
                },
                {
                    "name": "OverflowMax",
                    "control_type": "label",
                    "automation_id": null,
                    "x": i32::MAX, "y": 10, "width": 40, "height": 20,
                    "center_x": i32::MAX, "center_y": 20,
                    "enabled": true
                },
                {
                    "name": "ZeroWidth",
                    "control_type": "label",
                    "automation_id": null,
                    "x": 10, "y": 10, "width": 0, "height": 20,
                    "center_x": 10, "center_y": 20,
                    "enabled": true
                },
                {
                    "name": "NegativeMonitorButton",
                    "control_type": "push button",
                    "automation_id": null,
                    "x": -500, "y": 20, "width": 100, "height": 30,
                    "center_x": -450, "center_y": 35,
                    "enabled": true
                }
            ],
            "truncated": false
        });
        let stdout = format!("{UITREE_JSON_PREFIX}{payload}\n");
        let resp = parse_ui_tree_output(&stdout, "", 0).expect("valid parse");

        let win_titles: Vec<&str> = resp.windows.iter().map(|w| w.title.as_str()).collect();
        assert_eq!(win_titles, vec!["Terminal", "LeftMonitor"]);

        let el_names: Vec<&str> = resp.elements.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(el_names, vec!["OK", "NegativeMonitorButton"]);
    }

    #[test]
    fn linux_ui_tree_script_filters_int_min_before_quota() {
        let script = build_linux_ui_tree_script(None, 3, 150);
        assert!(script.contains(&format!("MAX_COORD = {MAX_VALID_UI_COORD}")));
        assert!(script.contains("-MAX_COORD <= ex <= MAX_COORD"));
        assert!(script.contains("-MAX_COORD <= ey <= MAX_COORD"));
    }
}
