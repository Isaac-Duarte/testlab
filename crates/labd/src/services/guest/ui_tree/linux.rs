//! Linux X11 + Wayland accessibility-tree (AT-SPI2 / wmctrl / xdotool / compositor fallback)
//! and window-focus script builders.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

use super::{FOCUS_JSON_PREFIX, MAX_VALID_UI_COORD, UITREE_JSON_PREFIX};

/// Build the Linux Python3 accessibility probe supporting X11 (`wmctrl`/`xdotool`) and Wayland
/// (`hyprctl`/`swaymsg` + AT-SPI2 desktop window enumeration), rich AT-SPI2 element states, and
/// hierarchical tree pruning.
pub(crate) fn build_ui_tree_script(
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

flt = base64.b64decode(os.environ.get("FILTER_B64", "")).decode("utf-8", "replace").strip().lower()
max_depth = int(os.environ.get("MAX_DEPTH", "3"))
max_elements = int(os.environ.get("MAX_ELEMENTS", "150"))
MAX_COORD = {MAX_VALID_UI_COORD}

def valid_rect(x, y, w, h):
    return (
        0 < w <= MAX_COORD
        and 0 < h <= MAX_COORD
        and -MAX_COORD <= x <= MAX_COORD
        and -MAX_COORD <= y <= MAX_COORD
    )

def run(cmd):
    try:
        r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=5)
        return r.stdout if r.returncode == 0 else ""
    except Exception:
        return ""

active_wid = None
if shutil.which("xprop") and os.environ.get("DISPLAY"):
    out = run(["xprop", "-root", "_NET_ACTIVE_WINDOW"])
    m = re.search(r"0x[0-9a-fA-F]+", out)
    if m:
        try:
            active_wid = int(m.group(0), 16)
        except ValueError:
            pass

windows = []
if shutil.which("wmctrl") and os.environ.get("DISPLAY"):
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
        if not valid_rect(x, y, w, h):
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
elif shutil.which("xdotool") and os.environ.get("DISPLAY"):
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
        if not valid_rect(x, y, w, h):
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

# Wayland compositor fallbacks (Hyprland / Sway) when X11 window tools returned nothing.
if not windows and os.environ.get("WAYLAND_DISPLAY"):
    if shutil.which("hyprctl"):
        raw = run(["hyprctl", "clients", "-j"])
        try:
            for c in json.loads(raw or "[]"):
                title = (c.get("title") or "").strip()
                if not title or (flt and flt not in title.lower()):
                    continue
                at = c.get("at") or [0, 0]
                sz = c.get("size") or [0, 0]
                x, y, w, h = int(at[0]), int(at[1]), int(sz[0]), int(sz[1])
                if not valid_rect(x, y, w, h):
                    continue
                windows.append({{
                    "title": title,
                    "class_name": c.get("class") or None,
                    "process_name": c.get("initialClass") or c.get("class") or None,
                    "x": x, "y": y, "width": w, "height": h,
                    "center_x": x + w // 2, "center_y": y + h // 2,
                    "active": bool(c.get("focusHistoryID", 1) == 0),
                }})
        except Exception:
            pass
    elif shutil.which("swaymsg"):
        raw = run(["swaymsg", "-t", "get_tree"])
        try:
            def walk_sway(n):
                if n.get("type") in ("con", "floating_con") and n.get("name") and n.get("pid"):
                    title = n["name"].strip()
                    rect = n.get("rect") or {{}}
                    x, y, w, h = int(rect.get("x", 0)), int(rect.get("y", 0)), int(rect.get("width", 0)), int(rect.get("height", 0))
                    if title and (not flt or flt in title.lower()) and valid_rect(x, y, w, h):
                        windows.append({{
                            "title": title,
                            "class_name": n.get("app_id") or None,
                            "process_name": n.get("app_id") or None,
                            "x": x, "y": y, "width": w, "height": h,
                            "center_x": x + w // 2, "center_y": y + h // 2,
                            "active": bool(n.get("focused", False)),
                        }})
                for ch in (n.get("nodes") or []) + (n.get("floating_nodes") or []):
                    walk_sway(ch)
            walk_sway(json.loads(raw or "{{}}"))
        except Exception:
            pass

elements = []
count = [0]
truncated = [False]
try:
    import pyatspi
    desktop = pyatspi.Registry.getDesktop(0)
    interesting = {{
        "push button", "toggle button", "check box", "radio button", "combo box",
        "menu item", "page tab", "list item", "tree item", "link", "text",
        "entry", "password text", "slider", "spin button", "table cell", "label",
    }}
    checkable_roles = {{"check box", "radio button", "toggle button"}}
    selectable_roles = {{"list item", "page tab", "tree item", "menu item", "table cell"}}

    atspi_windows = []
    scan_wins = []
    for app in desktop:
        if app is None:
            continue
        app_name = (app.name or "").strip() or None
        for win in app:
            if win is None:
                continue
            wname = (win.name or "").strip()
            if flt and flt not in wname.lower():
                continue
            try:
                wst = win.getState()
                is_active = bool(wst.contains(pyatspi.STATE_ACTIVE))
            except Exception:
                is_active = False
            if not windows and wname:
                try:
                    ext = win.queryComponent().getExtents(pyatspi.DESKTOP_COORDS)
                    wx, wy, ww, wh = int(ext.x), int(ext.y), int(ext.width), int(ext.height)
                    if valid_rect(wx, wy, ww, wh):
                        atspi_windows.append({{
                            "title": wname,
                            "class_name": None,
                            "process_name": app_name,
                            "x": wx, "y": wy, "width": ww, "height": wh,
                            "center_x": wx + ww // 2, "center_y": wy + wh // 2,
                            "active": is_active,
                        }})
                except Exception:
                    pass
            scan_wins.append((is_active, win))

    if not windows and atspi_windows:
        windows = atspi_windows

    # Prioritize active window first so element budgets focus on foreground UI.
    scan_wins.sort(key=lambda pair: pair[0], reverse=True)

    def extract_el(node):
        try:
            role = (node.getRoleName() or "").lower()
            name = (node.name or "").strip()
            if role not in interesting or not name:
                return None
            comp = node.queryComponent()
            ext = comp.getExtents(pyatspi.DESKTOP_COORDS)
            ex, ey, ew, eh = int(ext.x), int(ext.y), int(ext.width), int(ext.height)
            if not (
                0 < ew <= MAX_COORD
                and 0 < eh <= MAX_COORD
                and -MAX_COORD <= ex <= MAX_COORD
                and -MAX_COORD <= ey <= MAX_COORD
            ):
                return None
            st = node.getState()
            val = None
            if role != "password text":
                if role in ("entry", "text"):
                    try:
                        txt = node.queryText()
                        raw_t = txt.getText(0, min(txt.characterCount, 200))
                        if raw_t:
                            val = raw_t
                    except Exception:
                        pass
                elif role in ("slider", "spin button"):
                    try:
                        val = str(node.queryValue().currentValue)
                    except Exception:
                        pass
            checked = bool(st.contains(pyatspi.STATE_CHECKED)) if role in checkable_roles else None
            selected = bool(st.contains(pyatspi.STATE_SELECTED)) if role in selectable_roles else None
            expanded = None
            if st.contains(pyatspi.STATE_EXPANDABLE):
                expanded = bool(st.contains(pyatspi.STATE_EXPANDED))
            return {{
                "name": name,
                "control_type": role,
                "automation_id": None,
                "value": val,
                "x": ex, "y": ey,
                "width": ew, "height": eh,
                "center_x": ex + ew // 2,
                "center_y": ey + eh // 2,
                "enabled": bool(st.contains(pyatspi.STATE_ENABLED)),
                "focused": bool(st.contains(pyatspi.STATE_FOCUSED)),
                "checked": checked,
                "selected": selected,
                "expanded": expanded,
                "children": [],
            }}
        except Exception:
            return None

    MAX_RAW_DEPTH = 32

    def walk(node, emitted_depth, raw_depth, sink):
        if count[0] >= max_elements:
            truncated[0] = True
            return
        next_sink = sink
        next_emitted_depth = emitted_depth
        if raw_depth > 0:
            rec = extract_el(node)
            if rec is not None:
                if count[0] >= max_elements:
                    truncated[0] = True
                    return
                sink.append(rec)
                count[0] += 1
                next_sink = rec["children"]
                next_emitted_depth = emitted_depth + 1
        # Only emitted interactive/meaningful elements count against `max_depth` so deeply
        # nested GNOME/GTK wrapper containers (`panel`, `filler`, `box`, `frame`, `scroll pane`)
        # never exhaust the depth budget before reaching controls; `MAX_RAW_DEPTH` prevents cycles.
        if next_emitted_depth < max_depth and raw_depth < MAX_RAW_DEPTH:
            try:
                for child in node:
                    if child is None:
                        continue
                    if count[0] >= max_elements:
                        truncated[0] = True
                        break
                    walk(child, next_emitted_depth, raw_depth + 1, next_sink)
            except Exception:
                pass

    for _active, win in scan_wins:
        if count[0] >= max_elements:
            truncated[0] = True
            break
        walk(win, 0, 0, elements)
except Exception:
    pass

print("{UITREE_JSON_PREFIX}" + json.dumps({{
    "windows": windows,
    "elements": elements,
    "truncated": truncated[0],
}}, separators=(",", ":")))
PY
"#
    )
}

/// Build a Linux script that focuses and raises a matching window across X11 (`wmctrl`/`xdotool`)
/// and Wayland (`hyprctl`/`swaymsg`/AT-SPI2).
pub(crate) fn build_focus_window_script(title: Option<&str>, process_name: Option<&str>) -> String {
    let title_b64 = B64.encode(title.unwrap_or("").as_bytes());
    let proc_b64 = B64.encode(process_name.unwrap_or("").as_bytes());
    format!(
        r#"TITLE_B64='{title_b64}' PROC_B64='{proc_b64}' python3 - <<'PY'
import base64, json, os, shutil, subprocess

title_flt = base64.b64decode(os.environ.get("TITLE_B64", "")).decode("utf-8", "replace").strip().lower()
proc_flt = base64.b64decode(os.environ.get("PROC_B64", "")).decode("utf-8", "replace").strip().lower()

def run(cmd):
    try:
        r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=5)
        return r.returncode, r.stdout
    except Exception:
        return 1, ""

def matches(title, proc):
    if title_flt and title_flt not in (title or "").lower():
        return False
    if proc_flt and proc_flt not in (proc or "").lower():
        return False
    return True

# 1. X11 wmctrl
if shutil.which("wmctrl") and os.environ.get("DISPLAY"):
    rc, out = run(["wmctrl", "-lp"])
    if rc == 0:
        for line in out.splitlines():
            parts = line.split(None, 4)
            if len(parts) < 5:
                continue
            wid, _desk, pid_s, _host, title = parts
            proc = None
            try:
                with open(f"/proc/{{int(pid_s)}}/comm", "r") as f:
                    proc = f.read().strip() or None
            except Exception:
                pass
            if matches(title, proc):
                rc2, _ = run(["wmctrl", "-i", "-a", wid])
                if rc2 == 0:
                    print("{FOCUS_JSON_PREFIX}" + json.dumps({{"focused": True, "title": title, "process_name": proc}}))
                    raise SystemExit(0)

# 2. X11 xdotool
if shutil.which("xdotool") and os.environ.get("DISPLAY"):
    rc, out = run(["xdotool", "search", "--onlyvisible", "--name", ""])
    if rc == 0:
        for wid in out.splitlines():
            wid = wid.strip()
            if not wid:
                continue
            _, title = run(["xdotool", "getwindowname", wid])
            title = title.strip()
            _, pid_s = run(["xdotool", "getwindowpid", wid])
            proc = None
            try:
                with open(f"/proc/{{int(pid_s.strip())}}/comm", "r") as f:
                    proc = f.read().strip() or None
            except Exception:
                pass
            if matches(title, proc):
                rc2, _ = run(["xdotool", "windowactivate", "--sync", wid])
                if rc2 == 0:
                    print("{FOCUS_JSON_PREFIX}" + json.dumps({{"focused": True, "title": title, "process_name": proc}}))
                    raise SystemExit(0)

# 3. Wayland Hyprland / Sway
if os.environ.get("WAYLAND_DISPLAY"):
    if shutil.which("hyprctl"):
        rc, raw = run(["hyprctl", "clients", "-j"])
        if rc == 0:
            try:
                for c in json.loads(raw or "[]"):
                    title = (c.get("title") or "").strip()
                    proc = c.get("initialClass") or c.get("class") or None
                    addr = c.get("address")
                    if addr and matches(title, proc):
                        rc2, _ = run(["hyprctl", "dispatch", "focuswindow", f"address:{{addr}}"])
                        if rc2 == 0:
                            print("{FOCUS_JSON_PREFIX}" + json.dumps({{"focused": True, "title": title, "process_name": proc}}))
                            raise SystemExit(0)
            except Exception:
                pass
    if shutil.which("swaymsg"):
        rc, raw = run(["swaymsg", "-t", "get_tree"])
        if rc == 0:
            try:
                found = [None]
                def walk_sway(n):
                    if found[0]:
                        return
                    if n.get("type") in ("con", "floating_con") and n.get("name") and n.get("id"):
                        t = n["name"].strip()
                        p = n.get("app_id") or None
                        if matches(t, p):
                            found[0] = (n["id"], t, p)
                            return
                    for ch in (n.get("nodes") or []) + (n.get("floating_nodes") or []):
                        walk_sway(ch)
                walk_sway(json.loads(raw or "{{}}"))
                if found[0]:
                    cid, t, p = found[0]
                    rc2, _ = run(["swaymsg", f"[con_id={{cid}}] focus"])
                    if rc2 == 0:
                        print("{FOCUS_JSON_PREFIX}" + json.dumps({{"focused": True, "title": t, "process_name": p}}))
                        raise SystemExit(0)
            except Exception:
                pass

# 4. AT-SPI2 focus fallback (works on GNOME/Wayland)
try:
    import pyatspi
    desktop = pyatspi.Registry.getDesktop(0)
    for app in desktop:
        if app is None:
            continue
        app_name = (app.name or "").strip() or None
        for win in app:
            if win is None:
                continue
            wname = (win.name or "").strip()
            if matches(wname, app_name):
                try:
                    win.queryComponent().grabFocus()
                    print("{FOCUS_JSON_PREFIX}" + json.dumps({{"focused": True, "title": wname, "process_name": app_name}}))
                    raise SystemExit(0)
                except Exception:
                    pass
except Exception:
    pass

print("{FOCUS_JSON_PREFIX}" + json.dumps({{"focused": False, "title": None, "process_name": None}}))
PY
"#
    )
}
