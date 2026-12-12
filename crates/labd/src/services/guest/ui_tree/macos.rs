//! macOS Accessibility (`AXUIElement`) JXA probe and window-focus script builders.
//!
//! Uses `osascript -l JavaScript` with Objective-C `AppKit`/`ApplicationServices` bridges (zero
//! Xcode requirement), enables `AXManualAccessibility` / `AXEnhancedUserInterface` for Chromium
//! and Electron applications, and emits [`MACOS_TCC_DENIED_MARKER`] when Accessibility (TCC)
//! permission is absent so the controller can return a clear `422 Unsupported` hint.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

use super::{FOCUS_JSON_PREFIX, UITREE_JSON_PREFIX};

/// Marker printed by the macOS AX probe when TCC Accessibility permission is not granted.
pub(crate) const MACOS_TCC_DENIED_MARKER: &str = "TESTLAB_UITREE_TCC_DENIED";

/// Build the macOS JXA accessibility-tree probe.
pub(crate) fn build_ui_tree_script(
    window_filter: Option<&str>,
    max_depth: u32,
    max_elements: u32,
) -> String {
    let filter_b64 = B64.encode(window_filter.unwrap_or("").as_bytes());
    format!(
        r"FILTER_B64='{filter_b64}' MAX_DEPTH='{max_depth}' MAX_ELEMENTS='{max_elements}' /usr/bin/osascript -l JavaScript <<'JXA'
ObjC.import('Foundation');
ObjC.import('AppKit');
ObjC.import('ApplicationServices');

var env = $.NSProcessInfo.processInfo.environment;
function envStr(k, defVal) {{
    var v = env.objectForKey(k);
    return v && !v.isNil() ? ObjC.unwrap(v) : defVal;
}}
function writeStdout(s) {{
    var data = $(String(s) + '\n').dataUsingEncoding($.NSUTF8StringEncoding);
    $.NSFileHandle.fileHandleWithStandardOutput.writeData(data);
}}

var fltData = $.NSData.alloc.initWithBase64EncodedStringOptions(envStr('FILTER_B64', ''), 0);
var flt = fltData && !fltData.isNil()
    ? ObjC.unwrap($.NSString.alloc.initWithDataEncoding(fltData, $.NSUTF8StringEncoding)).trim().toLowerCase()
    : '';
var maxDepth = parseInt(envStr('MAX_DEPTH', '3'), 10) || 3;
var maxElements = parseInt(envStr('MAX_ELEMENTS', '150'), 10) || 150;

if (!$.AXIsProcessTrusted()) {{
    writeStdout('{MACOS_TCC_DENIED_MARKER}');
    $.exit(0);
}}

var se = Application('System Events');
var workspace = $.NSWorkspace.sharedWorkspace;
var frontApp = workspace.frontmostApplication;
var frontPid = frontApp && !frontApp.isNil() ? frontApp.processIdentifier : -1;

// Enable Chromium/Electron accessibility trees via AXManualAccessibility & AXEnhancedUserInterface.
try {{
    var running = workspace.runningApplications;
    for (var i = 0; i < running.count; i++) {{
        var app = running.objectAtIndex(i);
        if (app.activationPolicy !== $.NSApplicationActivationPolicyRegular) continue;
        var axApp = $.AXUIElementCreateApplication(app.processIdentifier);
        try {{ $.AXUIElementSetAttributeValue(axApp, $('AXManualAccessibility'), $.kCFBooleanTrue); }} catch (e) {{}}
        try {{ $.AXUIElementSetAttributeValue(axApp, $('AXEnhancedUserInterface'), $.kCFBooleanTrue); }} catch (e) {{}}
    }}
}} catch (e) {{}}

var scaleFactor = 1.0;
try {{
    var screens = $.NSScreen.screens;
    if (screens && !screens.isNil() && screens.count > 0) {{
        var s0 = Number(screens.objectAtIndex(0).backingScaleFactor);
        if (s0 > 0 && isFinite(s0)) scaleFactor = s0;
    }} else {{
        var ms = $.NSScreen.mainScreen;
        if (ms && !ms.isNil()) {{
            var sm = Number(ms.backingScaleFactor);
            if (sm > 0 && isFinite(sm)) scaleFactor = sm;
        }}
    }}
}} catch (e) {{}}

var interactiveRoles = {{
    'AXButton': true, 'AXTextField': true, 'AXSecureTextField': true, 'AXTextArea': true,
    'AXCheckBox': true, 'AXRadioButton': true, 'AXPopUpButton': true, 'AXComboBox': true,
    'AXMenuItem': true, 'AXTab': true, 'AXLink': true, 'AXSlider': true, 'AXStaticText': true,
    'AXRow': true, 'AXCell': true, 'AXOutlineRow': true, 'AXDisclosureTriangle': true,
    'AXIncrementor': true, 'AXMenuButton': true, 'AXSegmentedControl': true
}};

var windows = [];
var scanTargets = [];

try {{
    var procs = se.applicationProcesses.whose({{ backgroundOnly: false }})();
    for (var pi = 0; pi < procs.length; pi++) {{
        var p = procs[pi];
        var pname = '';
        var ppid = -1;
        try {{ pname = p.name(); }} catch (e) {{}}
        try {{ ppid = p.unixId(); }} catch (e) {{}}
        var isFront = (ppid === frontPid);
        var wins = [];
        try {{ wins = p.windows(); }} catch (e) {{ continue; }}
        for (var wi = 0; wi < wins.length; wi++) {{
            var w = wins[wi];
            try {{
                var wtitle = '';
                try {{ wtitle = String(w.title() || w.name() || '').trim(); }} catch (e) {{}}
                if (!wtitle) continue;
                if (flt && wtitle.toLowerCase().indexOf(flt) === -1) continue;
                var pos = w.position();
                var sz = w.size();
                var wx = Math.round(pos[0] * scaleFactor), wy = Math.round(pos[1] * scaleFactor);
                var ww = Math.round(sz[0] * scaleFactor), wh = Math.round(sz[1] * scaleFactor);
                if (ww <= 0 || wh <= 0) continue;
                var active = isFront && wi === 0;
                windows.push({{
                    title: wtitle,
                    class_name: null,
                    process_name: pname || null,
                    x: wx, y: wy, width: ww, height: wh,
                    center_x: wx + Math.floor(ww / 2),
                    center_y: wy + Math.floor(wh / 2),
                    active: active
                }});
                scanTargets.push({{ win: w, active: active }});
            }} catch (e) {{}}
        }}
    }}
}} catch (e) {{}}

scanTargets.sort(function(a, b) {{ return (b.active ? 1 : 0) - (a.active ? 1 : 0); }});

var elements = [];
var count = 0;
var truncated = false;

function extractNode(node) {{
    try {{
        var role = String(node.role() || '');
        if (!interactiveRoles[role]) return null;
        var name = '';
        try {{ name = String(node.title() || node.description() || node.name() || '').trim(); }} catch (e) {{}}
        var aid = null;
        try {{
            var idAttr = node.attributes.byName('AXIdentifier').value();
            if (idAttr) aid = String(idAttr);
        }} catch (e) {{}}
        if (!name && !aid) return null;
        var pos = node.position();
        var sz = node.size();
        var x = Math.round(pos[0] * scaleFactor), y = Math.round(pos[1] * scaleFactor);
        var w = Math.round(sz[0] * scaleFactor), h = Math.round(sz[1] * scaleFactor);
        if (w <= 0 || h <= 0) return null;
        var enabled = true;
        try {{ enabled = Boolean(node.enabled()); }} catch (e) {{}}
        var focused = false;
        try {{ focused = Boolean(node.focused()); }} catch (e) {{}}
        var val = null;
        var checked = null;
        var selected = null;
        var expanded = null;
        if (role !== 'AXSecureTextField') {{
            try {{
                var rawVal = node.value();
                if (role === 'AXCheckBox' || role === 'AXRadioButton') {{
                    if (rawVal === 1 || rawVal === true) checked = true;
                    else if (rawVal === 0 || rawVal === false) checked = false;
                }} else if (rawVal !== null && rawVal !== undefined) {{
                    var s = String(rawVal);
                    if (s.length > 0) val = s.length > 200 ? s.substring(0, 200) : s;
                }}
            }} catch (e) {{}}
        }}
        try {{
            var sel = node.selected();
            if (typeof sel === 'boolean') selected = sel;
        }} catch (e) {{}}
        try {{
            var disc = node.attributes.byName('AXDisclosing').value();
            if (typeof disc === 'boolean') expanded = disc;
        }} catch (e) {{}}
        return {{
            name: name,
            control_type: role,
            automation_id: aid,
            value: val,
            x: x, y: y, width: w, height: h,
            center_x: x + Math.floor(w / 2),
            center_y: y + Math.floor(h / 2),
            enabled: enabled,
            focused: focused,
            checked: checked,
            selected: selected,
            expanded: expanded,
            children: []
        }};
    }} catch (e) {{
        return null;
    }}
}}

function walk(node, depth, sink) {{
    if (count >= maxElements) {{ truncated = true; return; }}
    var nextSink = sink;
    if (depth > 0) {{
        var rec = extractNode(node);
        if (rec !== null) {{
            if (count >= maxElements) {{ truncated = true; return; }}
            sink.push(rec);
            count++;
            nextSink = rec.children;
        }}
    }}
    if (depth < maxDepth) {{
        var kids = [];
        try {{ kids = node.uiElements(); }} catch (e) {{ return; }}
        for (var i = 0; i < kids.length; i++) {{
            if (count >= maxElements) {{ truncated = true; break; }}
            walk(kids[i], depth + 1, nextSink);
        }}
    }}
}}

for (var ti = 0; ti < scanTargets.length; ti++) {{
    if (count >= maxElements) {{ truncated = true; break; }}
    walk(scanTargets[ti].win, 0, elements);
}}

writeStdout('{UITREE_JSON_PREFIX}' + JSON.stringify({{
    backing_scale_factor: scaleFactor,
    windows: windows,
    elements: elements,
    truncated: truncated
}}));
JXA
"
    )
}

/// Build a macOS JXA script that activates the matching application and raises its matching window.
pub(crate) fn build_focus_window_script(title: Option<&str>, process_name: Option<&str>) -> String {
    let title_b64 = B64.encode(title.unwrap_or("").as_bytes());
    let proc_b64 = B64.encode(process_name.unwrap_or("").as_bytes());
    format!(
        r"TITLE_B64='{title_b64}' PROC_B64='{proc_b64}' /usr/bin/osascript -l JavaScript <<'JXA'
ObjC.import('Foundation');
ObjC.import('AppKit');
ObjC.import('ApplicationServices');

var env = $.NSProcessInfo.processInfo.environment;
function decodeB64Env(k) {{
    var v = env.objectForKey(k);
    if (!v || v.isNil()) return '';
    var d = $.NSData.alloc.initWithBase64EncodedStringOptions(ObjC.unwrap(v), 0);
    if (!d || d.isNil()) return '';
    return ObjC.unwrap($.NSString.alloc.initWithDataEncoding(d, $.NSUTF8StringEncoding)).trim().toLowerCase();
}}
function writeStdout(s) {{
    var data = $(String(s) + '\n').dataUsingEncoding($.NSUTF8StringEncoding);
    $.NSFileHandle.fileHandleWithStandardOutput.writeData(data);
}}

if (!$.AXIsProcessTrusted()) {{
    writeStdout('{MACOS_TCC_DENIED_MARKER}');
    $.exit(0);
}}

var titleFlt = decodeB64Env('TITLE_B64');
var procFlt = decodeB64Env('PROC_B64');

var se = Application('System Events');
var procs = [];
try {{ procs = se.applicationProcesses.whose({{ backgroundOnly: false }})(); }} catch (e) {{}}

for (var pi = 0; pi < procs.length; pi++) {{
    var p = procs[pi];
    var pname = '';
    try {{ pname = String(p.name() || ''); }} catch (e) {{}}
    if (procFlt && pname.toLowerCase().indexOf(procFlt) === -1) continue;
    var wins = [];
    try {{ wins = p.windows(); }} catch (e) {{ continue; }}
    for (var wi = 0; wi < wins.length; wi++) {{
        var w = wins[wi];
        var wtitle = '';
        try {{ wtitle = String(w.title() || w.name() || '').trim(); }} catch (e) {{}}
        if (titleFlt && wtitle.toLowerCase().indexOf(titleFlt) === -1) continue;
        try {{
            p.frontmost = true;
            try {{ w.actions.byName('AXRaise').perform(); }} catch (e) {{}}
            writeStdout('{FOCUS_JSON_PREFIX}' + JSON.stringify({{
                focused: true,
                title: wtitle || null,
                process_name: pname || null
            }}));
            $.exit(0);
        }} catch (e) {{}}
    }}
}}

writeStdout('{FOCUS_JSON_PREFIX}' + JSON.stringify({{ focused: false, title: null, process_name: null }}));
JXA
"
    )
}
