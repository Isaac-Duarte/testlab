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
PROC_ROOT = os.environ.get("TESTLAB_PROC_ROOT") or "/proc"

def resolve_proc_name(pid):
    if pid is None or pid <= 0:
        return None
    base = f"{{PROC_ROOT}}/{{pid}}"
    try:
        with open(f"{{base}}/cmdline", "rb") as f:
            raw = f.read()
        if raw:
            arg0 = raw.split(b"\x00", 1)[0].decode("utf-8", "replace").strip()
            name = os.path.basename(arg0.rstrip("/")).lstrip("-")
            if name:
                return name
    except Exception:
        pass
    try:
        target = os.readlink(f"{{base}}/exe")
        if target.endswith(" (deleted)"):
            target = target[:-10]
        name = os.path.basename(target.rstrip("/"))
        if name:
            return name
    except Exception:
        pass
    try:
        with open(f"{{base}}/comm", "r") as f:
            return f.read().strip() or None
    except Exception:
        return None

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

def x11_window_rect(wid_s):
    # `wmctrl -lGp` passes XGetGeometry's (x, y) into XTranslateCoordinates, doubling (x, y)
    # for unreparented CSD windows on GNOME/Mutter X11; prefer `xwininfo` / `xdotool` which
    # translate (0, 0) to root coordinates accurately.
    if shutil.which("xwininfo"):
        info = run(["xwininfo", "-id", str(wid_s)])
        mx = re.search(r"(?m)^\s*Absolute upper-left X:\s*(-?\d+)", info)
        my = re.search(r"(?m)^\s*Absolute upper-left Y:\s*(-?\d+)", info)
        mw = re.search(r"(?m)^\s*Width:\s*(\d+)", info)
        mh = re.search(r"(?m)^\s*Height:\s*(\d+)", info)
        if mx and my and mw and mh:
            try:
                return int(mx.group(1)), int(my.group(1)), int(mw.group(1)), int(mh.group(1))
            except ValueError:
                pass
    if shutil.which("xdotool"):
        geom = run(["xdotool", "getwindowgeometry", "--shell", str(wid_s)])
        vals = dict(line.split("=", 1) for line in geom.splitlines() if "=" in line)
        try:
            return int(vals["X"]), int(vals["Y"]), int(vals["WIDTH"]), int(vals["HEIGHT"])
        except Exception:
            pass
    return None

windows = []
win_meta = []
if shutil.which("wmctrl") and os.environ.get("DISPLAY"):
    for line in run(["wmctrl", "-lGp"]).splitlines():
        parts = line.split(None, 8)
        if len(parts) < 9:
            continue
        wid_s, _desk, pid_s, xs, ys, ws, hs, _host, title = parts
        if flt and flt not in title.lower():
            continue
        try:
            wid = int(wid_s, 16)
            x, y, w, h = int(xs), int(ys), int(ws), int(hs)
        except ValueError:
            continue
        exact = x11_window_rect(wid_s)
        if exact is not None and valid_rect(*exact):
            x, y, w, h = exact
        if not valid_rect(x, y, w, h):
            continue
        pid = None
        proc = None
        try:
            pid = int(pid_s)
            proc = resolve_proc_name(pid)
        except Exception:
            pass
        is_act = (active_wid is not None and wid == active_wid)
        windows.append({{
            "title": title,
            "class_name": None,
            "process_name": proc,
            "x": x, "y": y, "width": w, "height": h,
            "center_x": x + w // 2, "center_y": y + h // 2,
            "active": is_act,
        }})
        win_meta.append({{
            "title": title, "process_name": proc, "pid": pid, "wid": wid_s,
            "x": x, "y": y, "width": w, "height": h, "active": is_act,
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
        pid = None
        proc = None
        try:
            pid = int(run(["xdotool", "getwindowpid", wid_s]).strip())
            proc = resolve_proc_name(pid)
        except Exception:
            pass
        is_act = (active_wid is not None and wid == active_wid)
        windows.append({{
            "title": title,
            "class_name": None,
            "process_name": proc,
            "x": x, "y": y, "width": w, "height": h,
            "center_x": x + w // 2, "center_y": y + h // 2,
            "active": is_act,
        }})
        win_meta.append({{
            "title": title, "process_name": proc, "pid": pid, "wid": wid_s,
            "x": x, "y": y, "width": w, "height": h, "active": is_act,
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
                proc = c.get("initialClass") or c.get("class") or None
                is_act = bool(c.get("focusHistoryID", 1) == 0)
                windows.append({{
                    "title": title,
                    "class_name": c.get("class") or None,
                    "process_name": proc,
                    "x": x, "y": y, "width": w, "height": h,
                    "center_x": x + w // 2, "center_y": y + h // 2,
                    "active": is_act,
                }})
                win_meta.append({{
                    "title": title, "process_name": proc, "pid": c.get("pid"), "wid": None,
                    "x": x, "y": y, "width": w, "height": h, "active": is_act,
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
                        proc = n.get("app_id") or None
                        is_act = bool(n.get("focused", False))
                        windows.append({{
                            "title": title,
                            "class_name": proc,
                            "process_name": proc,
                            "x": x, "y": y, "width": w, "height": h,
                            "center_x": x + w // 2, "center_y": y + h // 2,
                            "active": is_act,
                        }})
                        win_meta.append({{
                            "title": title, "process_name": proc, "pid": n.get("pid"), "wid": None,
                            "x": x, "y": y, "width": w, "height": h, "active": is_act,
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

    parent_coord_type = getattr(pyatspi, "PARENT_COORDS", None)
    if parent_coord_type is None:
        try:
            import gi
            gi.require_version("Atspi", "2.0")
            from gi.repository import Atspi
            parent_coord_type = getattr(Atspi.CoordType, "PARENT", 2)
        except Exception:
            parent_coord_type = 2

    def safe_extents(node, coord_type):
        try:
            ext = node.queryComponent().getExtents(coord_type)
            return int(ext.x), int(ext.y), int(ext.width), int(ext.height)
        except Exception:
            return None

    def get_pid(obj):
        try:
            p = obj.get_process_id()
            return int(p) if p and int(p) > 0 else None
        except Exception:
            return None

    def match_wm_window(wname, app_name, pid, is_active):
        if not win_meta:
            return None
        wl = (wname or "").lower()
        al = (app_name or "").lower()
        best = None
        best_score = -1
        for wm in win_meta:
            score = 0
            if pid is not None and wm.get("pid") == pid:
                score += 8
            wt = (wm.get("title") or "").lower()
            if wl and wt:
                if wl == wt:
                    score += 6
                elif wl in wt or wt in wl:
                    score += 3
            wp = (wm.get("process_name") or "").lower()
            if al and wp and (al == wp or al in wp or wp in al):
                score += 2
            if score == 0:
                continue
            if bool(wm.get("active")) == bool(is_active):
                score += 1
            if score > best_score:
                best_score = score
                best = wm
        return best

    def gtk_frame_extents(wid_s):
        if not wid_s or not shutil.which("xprop") or not os.environ.get("DISPLAY"):
            return None
        out = run(["xprop", "-id", str(wid_s), "_GTK_FRAME_EXTENTS"])
        if "=" not in out:
            return None
        nums = re.findall(r"-?\d+", out.split("=", 1)[1])
        if len(nums) >= 4:
            try:
                return tuple(int(v) for v in nums[:4])
            except ValueError:
                return None
        return None

    atspi_windows = []
    scan_wins = []
    for app in desktop:
        if app is None:
            continue
        app_name = (app.name or "").strip() or None
        app_pid = get_pid(app)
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
            win_desk = safe_extents(win, pyatspi.DESKTOP_COORDS)
            if not windows and wname and win_desk is not None and valid_rect(*win_desk):
                wx, wy, ww, wh = win_desk
                atspi_windows.append({{
                    "title": wname,
                    "class_name": None,
                    "process_name": app_name,
                    "x": wx, "y": wy, "width": ww, "height": wh,
                    "center_x": wx + ww // 2, "center_y": wy + wh // 2,
                    "active": is_active,
                }})
            wm = match_wm_window(wname, app_name, app_pid, is_active)
            win_desk_missing = (
                win_desk is None
                or not valid_rect(*win_desk)
                or (win_desk[0] == 0 and win_desk[1] == 0)
            )
            win_origin = (0, 0)
            force_win_coords = False
            if wm is not None:
                wx, wy, ww, wh = wm["x"], wm["y"], wm["width"], wm["height"]
                if win_desk_missing:
                    win_win = safe_extents(win, pyatspi.WINDOW_COORDS)
                    if win_win is not None and win_win[2] > 0 and ww > win_win[2]:
                        fe = gtk_frame_extents(wm.get("wid"))
                        if fe is not None and abs((ww - win_win[2]) - (fe[0] + fe[1])) <= 4:
                            wx += fe[0]
                            wy += fe[2]
                win_origin = (wx, wy)
                force_win_coords = (wx != 0 or wy != 0) and win_desk_missing
            elif win_desk is not None and valid_rect(*win_desk):
                win_origin = (win_desk[0], win_desk[1])
            scan_wins.append((is_active, win, win_origin, force_win_coords, win_desk_missing))

    if not windows and atspi_windows:
        windows = atspi_windows

    # Prioritize active window first so element budgets focus on foreground UI.
    scan_wins.sort(key=lambda item: item[0], reverse=True)

    def resolve_bounds(node, win_origin, force_win_coords, anc_x, anc_y, pext):
        wx, wy = win_origin
        desk = safe_extents(node, pyatspi.DESKTOP_COORDS)
        if not force_win_coords and desk is not None and valid_rect(*desk) and (desk[0] != 0 or desk[1] != 0):
            return desk

        wext = safe_extents(node, pyatspi.WINDOW_COORDS)
        if wext is not None and valid_rect(*wext) and (wext[0] != 0 or wext[1] != 0):
            return wx + wext[0], wy + wext[1], wext[2], wext[3]

        if pext is None:
            pext = safe_extents(node, parent_coord_type)
        size = None
        for cand in (wext, desk, pext):
            if cand is not None and 0 < cand[2] <= MAX_COORD and 0 < cand[3] <= MAX_COORD:
                size = (cand[2], cand[3])
                break
        if size is None:
            return None
        if anc_x != 0 or anc_y != 0:
            ex, ey = wx + anc_x, wy + anc_y
        elif pext is not None and (pext[0] != 0 or pext[1] != 0):
            ex, ey = wx + pext[0], wy + pext[1]
        elif force_win_coords or (wx != 0 or wy != 0):
            ex, ey = wx, wy
        elif desk is not None:
            ex, ey = desk[0], desk[1]
        else:
            ex, ey = 0, 0
        if not valid_rect(ex, ey, size[0], size[1]):
            return None
        return ex, ey, size[0], size[1]

    def extract_el(node, win_origin, force_win_coords, anc_x, anc_y, pext):
        try:
            role = (node.getRoleName() or "").lower()
            name = (node.name or "").strip()
            if role not in interesting or not name:
                return None
            bounds = resolve_bounds(node, win_origin, force_win_coords, anc_x, anc_y, pext)
            if bounds is None:
                return None
            ex, ey, ew, eh = bounds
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
            # GTK4 exposes sensitivity via STATE_SENSITIVE and omits STATE_ENABLED on GTK 4.14.
            is_enabled = bool(
                st.contains(pyatspi.STATE_ENABLED) or st.contains(pyatspi.STATE_SENSITIVE)
            )
            return {{
                "name": name,
                "control_type": role,
                "automation_id": None,
                "value": val,
                "x": ex, "y": ey,
                "width": ew, "height": eh,
                "center_x": ex + ew // 2,
                "center_y": ey + eh // 2,
                "enabled": is_enabled,
                "focused": bool(st.contains(pyatspi.STATE_FOCUSED)),
                "checked": checked,
                "selected": selected,
                "expanded": expanded,
                "children": [],
            }}
        except Exception:
            return None

    MAX_RAW_DEPTH = 32

    def walk(node, emitted_depth, raw_depth, sink, win_origin, force_win_coords, track_parent, anc_x, anc_y):
        if count[0] >= max_elements:
            truncated[0] = True
            return
        next_sink = sink
        next_emitted_depth = emitted_depth
        next_anc_x, next_anc_y = anc_x, anc_y
        pext = None
        if raw_depth > 0:
            if track_parent:
                pext = safe_extents(node, parent_coord_type)
                if pext is not None and valid_rect(*pext):
                    next_anc_x += pext[0]
                    next_anc_y += pext[1]
            rec = extract_el(node, win_origin, force_win_coords, next_anc_x, next_anc_y, pext)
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
                    walk(
                        child,
                        next_emitted_depth,
                        raw_depth + 1,
                        next_sink,
                        win_origin,
                        force_win_coords,
                        track_parent,
                        next_anc_x,
                        next_anc_y,
                    )
            except Exception:
                pass

    for _active, win, win_origin, force_win_coords, track_parent in scan_wins:
        if count[0] >= max_elements:
            truncated[0] = True
            break
        walk(win, 0, 0, elements, win_origin, force_win_coords, track_parent, 0, 0)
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
PROC_ROOT = os.environ.get("TESTLAB_PROC_ROOT") or "/proc"

def run(cmd):
    try:
        r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, timeout=5)
        return r.returncode, r.stdout
    except Exception:
        return 1, ""

def resolve_proc_info(pid):
    if pid is None or pid <= 0:
        return None, []
    base = f"{{PROC_ROOT}}/{{pid}}"
    cands = []
    try:
        with open(f"{{base}}/cmdline", "rb") as f:
            raw = f.read()
        if raw:
            arg0 = raw.split(b"\x00", 1)[0].decode("utf-8", "replace").strip()
            name = os.path.basename(arg0.rstrip("/")).lstrip("-")
            if name and name not in cands:
                cands.append(name)
    except Exception:
        pass
    try:
        target = os.readlink(f"{{base}}/exe")
        if target.endswith(" (deleted)"):
            target = target[:-10]
        name = os.path.basename(target.rstrip("/"))
        if name and name not in cands:
            cands.append(name)
    except Exception:
        pass
    try:
        with open(f"{{base}}/comm", "r") as f:
            comm = f.read().strip()
        if comm and comm not in cands:
            cands.append(comm)
    except Exception:
        pass
    return (cands[0] if cands else None), cands

def matches(title, proc_cands):
    if title_flt and title_flt not in (title or "").lower():
        return False
    if proc_flt:
        if isinstance(proc_cands, str):
            cands = [proc_cands]
        elif proc_cands:
            cands = list(proc_cands)
        else:
            cands = []
        if not any(proc_flt in (p or "").lower() for p in cands):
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
            cands = []
            try:
                proc, cands = resolve_proc_info(int(pid_s))
            except Exception:
                pass
            if matches(title, cands):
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
            cands = []
            try:
                proc, cands = resolve_proc_info(int(pid_s.strip()))
            except Exception:
                pass
            if matches(title, cands):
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
                    cands = [p for p in (proc, c.get("class")) if p]
                    pid_proc, pid_cands = resolve_proc_info(c.get("pid"))
                    for p in pid_cands:
                        if p not in cands:
                            cands.append(p)
                    if not proc:
                        proc = pid_proc
                    addr = c.get("address")
                    if addr and matches(title, cands):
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
                        cands = [p] if p else []
                        pid_proc, pid_cands = resolve_proc_info(n.get("pid"))
                        for cand in pid_cands:
                            if cand not in cands:
                                cands.append(cand)
                        if not p:
                            p = pid_proc
                        if matches(t, cands):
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
        cands = [app_name] if app_name else []
        try:
            pid = int(app.get_process_id())
        except Exception:
            pid = None
        pid_proc, pid_cands = resolve_proc_info(pid)
        for cand in pid_cands:
            if cand not in cands:
                cands.append(cand)
        if not app_name:
            app_name = pid_proc
        for win in app:
            if win is None:
                continue
            wname = (win.name or "").strip()
            if matches(wname, cands):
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
