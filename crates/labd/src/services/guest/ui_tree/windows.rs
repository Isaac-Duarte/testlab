//! Windows UI Automation accessibility-tree probe and Win32 window-focus script builders.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;

use super::{FOCUS_JSON_PREFIX, UITREE_JSON_PREFIX};

/// Build the PowerShell UI Automation probe collecting visible windows, rich control states
/// (`value`, `focused`, `checked`, `selected`, `expanded`), and pruned parent-child hierarchy.
pub(crate) fn build_ui_tree_script(
    window_filter: Option<&str>,
    max_depth: u32,
    max_elements: u32,
) -> String {
    let filter_b64 = B64.encode(window_filter.unwrap_or("").as_bytes());
    let json_depth = max_depth.saturating_mul(2).saturating_add(4).max(16);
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
$state = @{{ count = 0; truncated = $false }}
$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker

function Get-ElementRecord($node) {{
    try {{
        if ($node.Current.IsOffscreen) {{ return $null }}
        $rect = $node.Current.BoundingRectangle
        if ($rect.IsEmpty -or [double]::IsInfinity($rect.Width) -or [double]::IsNaN($rect.Width) -or $rect.Width -le 0 -or $rect.Height -le 0) {{ return $null }}
        $ct = ([string]$node.Current.ControlType.ProgrammaticName) -replace '^ControlType\.', ''
        $name = [string]$node.Current.Name
        $aid = [string]$node.Current.AutomationId
        if (-not (($interactiveTypes -contains $ct) -and (-not [string]::IsNullOrWhiteSpace($name) -or -not [string]::IsNullOrWhiteSpace($aid)))) {{
            return $null
        }}
        $val = $null
        if (-not $node.Current.IsPassword) {{
            $vp = $null
            if ($node.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$vp)) {{
                $rawVal = [string]$vp.Current.Value
                if (-not [string]::IsNullOrEmpty($rawVal)) {{
                    $val = if ($rawVal.Length -gt 200) {{ $rawVal.Substring(0, 200) }} else {{ $rawVal }}
                }}
            }}
        }}
        $checked = $null
        $tp = $null
        if ($node.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$tp)) {{
            $ts = $tp.Current.ToggleState
            if ($ts -eq [System.Windows.Automation.ToggleState]::On) {{ $checked = $true }}
            elseif ($ts -eq [System.Windows.Automation.ToggleState]::Off) {{ $checked = $false }}
        }}
        $selected = $null
        $sp = $null
        if ($node.TryGetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern, [ref]$sp)) {{
            $selected = [bool]$sp.Current.IsSelected
        }}
        $expanded = $null
        $ep = $null
        if ($node.TryGetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$ep)) {{
            $es = $ep.Current.ExpandCollapseState
            if ($es -eq [System.Windows.Automation.ExpandCollapseState]::Expanded -or $es -eq [System.Windows.Automation.ExpandCollapseState]::PartiallyExpanded) {{
                $expanded = $true
            }} elseif ($es -eq [System.Windows.Automation.ExpandCollapseState]::Collapsed) {{
                $expanded = $false
            }}
        }}
        $x = [int][Math]::Round($rect.X)
        $y = [int][Math]::Round($rect.Y)
        $rw = [int][Math]::Round($rect.Width)
        $rh = [int][Math]::Round($rect.Height)
        return [ordered]@{{
            name = $name
            control_type = $ct
            automation_id = if ([string]::IsNullOrEmpty($aid)) {{ $null }} else {{ $aid }}
            value = $val
            x = $x
            y = $y
            width = $rw
            height = $rh
            center_x = [int]($x + [Math]::Floor($rw / 2))
            center_y = [int]($y + [Math]::Floor($rh / 2))
            enabled = [bool]$node.Current.IsEnabled
            focused = [bool]$node.Current.HasKeyboardFocus
            checked = $checked
            selected = $selected
            expanded = $expanded
            children = New-Object System.Collections.ArrayList
        }}
    }} catch {{
        return $null
    }}
}}

function Visit-Node($node, $depth, $sink) {{
    if ($state.count -ge $maxElements) {{ $state.truncated = $true; return }}
    $nextSink = $sink
    if ($depth -gt 0) {{
        $rec = Get-ElementRecord $node
        if ($null -ne $rec) {{
            if ($state.count -ge $maxElements) {{ $state.truncated = $true; return }}
            [void]$sink.Add($rec)
            $state.count++
            $nextSink = $rec.children
        }}
    }}
    if ($depth -lt $maxDepth) {{
        try {{
            $child = $walker.GetFirstChild($node)
            while ($null -ne $child) {{
                if ($state.count -ge $maxElements) {{ $state.truncated = $true; break }}
                Visit-Node $child ($depth + 1) $nextSink
                $child = $walker.GetNextSibling($child)
            }}
        }} catch {{}}
    }}
}}

foreach ($target in $orderedTargets) {{
    if ($state.count -ge $maxElements) {{ $state.truncated = $true; break }}
    Visit-Node $target.el 0 $elements
}}

$result = [ordered]@{{
    windows = @($windows)
    elements = @($elements)
    truncated = [bool]$state.truncated
}}
Write-Output ('{UITREE_JSON_PREFIX}' + ($result | ConvertTo-Json -Depth {json_depth} -Compress))
"#
    )
}

/// Build a PowerShell script that raises and focuses the first visible Windows window matching
/// `title` and/or `process_name`.
pub(crate) fn build_focus_window_script(title: Option<&str>, process_name: Option<&str>) -> String {
    let title_b64 = B64.encode(title.unwrap_or("").as_bytes());
    let proc_b64 = B64.encode(process_name.unwrap_or("").as_bytes());
    format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class TestlabFocusWin32 {{
    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")]
    public static extern bool IsIconic(IntPtr hWnd);
    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
    [DllImport("kernel32.dll")]
    public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")]
    public static extern bool AttachThreadInput(uint idAttach, uint idAttachTo, bool fAttach);
}}
"@ -ErrorAction SilentlyContinue

$titleFlt = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{title_b64}')).Trim()
$procFlt = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{proc_b64}')).Trim()

$root = [System.Windows.Automation.AutomationElement]::RootElement
$topNodes = $root.FindAll([System.Windows.Automation.TreeScope]::Children, [System.Windows.Automation.Condition]::TrueCondition)

$matched = $null
for ($i = 0; $i -lt $topNodes.Count; $i++) {{
    $w = $topNodes.Item($i)
    try {{
        $hwnd = [IntPtr][int64]$w.Current.NativeWindowHandle
        if ($hwnd -eq [IntPtr]::Zero) {{ continue }}
        $wtitle = [string]$w.Current.Name
        if ([string]::IsNullOrWhiteSpace($wtitle)) {{ continue }}
        $pname = ''
        try {{
            $pidVal = $w.Current.ProcessId
            if ($pidVal -gt 0) {{ $pname = (Get-Process -Id $pidVal -ErrorAction SilentlyContinue).ProcessName }}
        }} catch {{}}
        if ($titleFlt -ne '' -and $wtitle.IndexOf($titleFlt, [StringComparison]::OrdinalIgnoreCase) -lt 0) {{ continue }}
        if ($procFlt -ne '' -and $pname.IndexOf($procFlt, [StringComparison]::OrdinalIgnoreCase) -lt 0) {{ continue }}
        $matched = @{{ hwnd = $hwnd; title = $wtitle; process_name = if ([string]::IsNullOrEmpty($pname)) {{ $null }} else {{ $pname }} }}
        break
    }} catch {{}}
}}

if ($null -eq $matched) {{
    Write-Output ('{FOCUS_JSON_PREFIX}' + (@{{ focused = $false; title = $null; process_name = $null }} | ConvertTo-Json -Compress))
    exit 0
}}

$hwnd = $matched.hwnd
if ([TestlabFocusWin32]::IsIconic($hwnd)) {{
    [void][TestlabFocusWin32]::ShowWindow($hwnd, 9)
}} else {{
    [void][TestlabFocusWin32]::ShowWindow($hwnd, 5)
}}
$fg = [TestlabFocusWin32]::GetForegroundWindow()
$dummy = [uint32]0
$fgTid = if ($fg -ne [IntPtr]::Zero) {{ [TestlabFocusWin32]::GetWindowThreadProcessId($fg, [ref]$dummy) }} else {{ [uint32]0 }}
$curTid = [TestlabFocusWin32]::GetCurrentThreadId()
if ($fgTid -ne 0 -and $fgTid -ne $curTid) {{
    [void][TestlabFocusWin32]::AttachThreadInput($curTid, $fgTid, $true)
}}
[void][TestlabFocusWin32]::SetForegroundWindow($hwnd)
if ($fgTid -ne 0 -and $fgTid -ne $curTid) {{
    [void][TestlabFocusWin32]::AttachThreadInput($curTid, $fgTid, $false)
}}

$out = [ordered]@{{
    focused = $true
    title = $matched.title
    process_name = $matched.process_name
}}
Write-Output ('{FOCUS_JSON_PREFIX}' + ($out | ConvertTo-Json -Compress))
"#
    )
}
