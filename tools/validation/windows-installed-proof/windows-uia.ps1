# Windows PowerShell 5.1, STA, same interactive principal as the installed app.
param(
    [Parameter(Mandatory)][int]$ProcessId,
    [Parameter(Mandatory)][string]$Desktop,
    [Parameter(Mandatory)][string]$Instruction
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
if (-not [Environment]::UserInteractive -or (Get-Process -Id $PID).SessionId -eq 0) {
    throw 'Windows UI Automation requires an interactive input desktop.'
}
Add-Type -AssemblyName UIAutomationClient,UIAutomationTypes,System.Windows.Forms
$A = [Windows.Automation.AutomationElement]
$T = [Windows.Automation.TreeScope]
$rootCondition = [Windows.Automation.PropertyCondition]::new($A::ProcessIdProperty, $ProcessId)
$data = Get-Content -LiteralPath $Instruction -Raw -Encoding utf8 | ConvertFrom-Json
$timeout = if ($data.timeoutSeconds) { [int]$data.timeoutSeconds } else { 15 }
if ($timeout -lt 1 -or $timeout -gt 3600) { throw 'Expected a bounded UI timeout.' }

function AppWindows {
    $app = Get-Process -Id $ProcessId
    if ($app.Path -ine $Desktop -or $app.SessionId -ne (Get-Process -Id $PID).SessionId) {
        throw 'The selected process no longer owns the verified installed desktop.'
    }
    @($A::RootElement.FindAll($T::Children, $rootCondition))
}

function Elements($selector, $window) {
    $name = [Windows.Automation.PropertyCondition]::new($A::NameProperty, [string]$selector.name)
    $items = @()
    if ($window.Current.Name -ceq $selector.name) { $items += $window }
    $items += @($window.FindAll($T::Descendants, $name))
    $items | Where-Object {
        (!$selector.type -or $_.Current.ControlType.ProgrammaticName -ceq "ControlType.$($selector.type)") -and
        (!$selector.automationId -or $_.Current.AutomationId -ceq $selector.automationId) -and
        ($selector.includeOffscreen -or !$_.Current.IsOffscreen)
    }
}

$modelRows = @('Qwen4-35B-A3B Q4', 'Qwen4-35B-A3B Q8', 'Qwen4-35B-A3B BF16', 'Qwen3.8-27B BF16')
$modelChoices = @('Qwen/Qwen4-35B-A3B Q4 (candle)', 'Qwen/Qwen4-35B-A3B Q8 (candle)',
                  'Qwen/Qwen4-35B-A3B BF16 (candle)', 'Qwen/Qwen3.8-27B BF16 (candle)')
$middleDot = [char]0x00b7
$modelStatuses = @('Not installed', 'Ready', 'Files missing', 'Files invalid', 'Disabled',
    "Disabled $middleDot Files missing", "Disabled $middleDot Files invalid")
$modelRowControls = @('Import folder', 'Repair by import', 'Check files', 'Enable', 'Disable') +
    $modelStatuses + @($modelStatuses | ForEach-Object { "$_ $middleDot Recommended for current memory" })

function ModelRowElements($selector, $window) {
    $index = [Array]::IndexOf($modelRows, [string]$selector.modelRow)
    $following = ($modelRows + 'Provider models')[$index + 1]
    $anchor = @(Elements @{name=$selector.modelRow; type='Text'} $window)
    $next = @(Elements @{name=$following; type='Text'; includeOffscreen=$true} $window)
    if ($anchor.Count -ne 1 -or $next.Count -ne 1) { return }
    $heading = $anchor[0].Current.BoundingRectangle
    $boundary = $next[0].Current.BoundingRectangle
    if ($heading.IsEmpty -or $boundary.IsEmpty -or $boundary.Top -le $heading.Bottom) { return }
    Elements $selector $window | Where-Object {
        $bounds = $_.Current.BoundingRectangle
        !$_.Current.IsOffscreen -and !$bounds.IsEmpty -and
            $bounds.Top -ge $heading.Bottom -and $bounds.Bottom -le $boundary.Top
    }
}

function FindTarget($selector) {
    if (!$selector.name -or (!$selector.type -and !$selector.automationId)) {
        throw 'Every selector needs an exact accessible name and a type or automation ID.'
    }
    $hasModelRow = $null -ne $selector.PSObject.Properties['modelRow']
    if ($hasModelRow -and ($selector.modelRow -isnot [string] -or $selector.modelRow -cnotin $modelRows -or
        $selector.name -cnotin $modelRowControls -or $selector.ancestor -or $selector.modal)) {
        throw 'A model row selector requires a named local model and a model row control.'
    }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while ($timer.Elapsed.TotalSeconds -lt $timeout) {
        $found = @()
        $windows = @(AppWindows)
        if ($selector.modal) {
            $windows = @($windows | Where-Object { $_.Current.ClassName -eq '#32770' })
        }
        foreach ($w in $windows) {
            if ($hasModelRow) {
                $found += @(ModelRowElements $selector $w)
            } elseif ($selector.ancestor) {
                foreach ($parent in @(Elements $selector.ancestor $w)) { $found += @(Elements $selector $parent) }
            } else { $found += @(Elements $selector $w) }
        }
        if ($found.Count -eq 1) { return $found[0] }
        if ($found.Count -gt 1) { throw "UI selector is ambiguous: $($selector.name)" }
        Start-Sleep -Milliseconds 100
    }
    throw "UI selector was not visible before timeout: $($selector.name)"
}

function ModelFolderDialogs {
    AppWindows | Where-Object {
        $_.Current.ClassName -ceq '#32770' -and $_.Current.Name -ceq 'Choose a directory' -and
        !$_.Current.IsOffscreen
    }
}

function AssertNativePickerWindows($dialogHwnd, $editHwnd, $submitHwnd, [string]$title) {
    foreach ($hwnd in @($dialogHwnd, $editHwnd, $submitHwnd)) {
        $ownerId = [uint32]0
        $null = [DevWorksNativePicker]::GetWindowThreadProcessId($hwnd, [ref]$ownerId)
        if ($ownerId -ne $ProcessId) { throw 'The native picker controls left the verified process.' }
    }
    if (![DevWorksNativePicker]::MatchesDialog($dialogHwnd, [uint32]$ProcessId, $title) -or
        ![DevWorksNativePicker]::IsChild($dialogHwnd, $editHwnd) -or
        ![DevWorksNativePicker]::IsChild($dialogHwnd, $submitHwnd)) {
        throw 'The native picker controls left the verified dialog.'
    }
}

function InitializeNativePicker {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public static class DevWorksNativePicker {
    private delegate bool WindowCallback(IntPtr window, IntPtr data);
    [DllImport("user32.dll")]
    private static extern bool EnumWindows(WindowCallback callback, IntPtr data);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowText(IntPtr window, StringBuilder text, int capacity);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr window, StringBuilder text, int capacity);
    [DllImport("user32.dll")]
    private static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll", EntryPoint = "SendMessageTimeoutW", CharSet = CharSet.Unicode)]
    public static extern IntPtr SetText(IntPtr window, uint message, UIntPtr wParam, string text,
                                       uint flags, uint timeout, out UIntPtr result);
    [DllImport("user32.dll", EntryPoint = "PostMessageW")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool PostMessage(IntPtr window, uint message, UIntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool IsChild(IntPtr parent, IntPtr child);
    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    public static extern bool IsWindow(IntPtr window);

    public static bool MatchesDialog(IntPtr window, uint process, string title) {
        uint owner;
        var text = new StringBuilder(80);
        var kind = new StringBuilder(80);
        return GetWindowThreadProcessId(window, out owner) != 0 && owner == process && IsWindowVisible(window) &&
            GetWindowText(window, text, text.Capacity) != 0 && text.ToString() == title &&
            GetClassName(window, kind, kind.Capacity) != 0 && kind.ToString() == "#32770";
    }

    public static IntPtr[] VisibleDialogs(uint process, string title) {
        var matches = new List<IntPtr>();
        EnumWindows((window, unused) => {
            if (MatchesDialog(window, process, title)) matches.Add(window);
            return true;
        }, IntPtr.Zero);
        return matches.ToArray();
    }
}
'@
}

function NativeAttachmentHandles {
    $null = AppWindows
    [DevWorksNativePicker]::VisibleDialogs([uint32]$ProcessId, 'Attach images or files')
}

function SelectNativePickerPath($path, [switch]$attachment) {
    $kind = if ($attachment) { 'Leaf' } else { 'Container' }
    if ($path -isnot [string] -or $path -notmatch '^[a-zA-Z]:[\\/]' -or
        !(Test-Path -LiteralPath $path -PathType $kind) -or
        ($attachment -and [IO.Path]::GetFileName($path) -cne 'authorized-red-square.png')) {
        throw 'Expected the provisioned absolute local path for this native picker.'
    }
    InitializeNativePicker
    $title = if ($attachment) { 'Attach images or files' } else { 'Choose a directory' }
    $editId = if ($attachment) { '1148' } else { '1152' }
    $buttonName = if ($attachment) { 'Open' } else { 'Select Folder' }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        $dialogs = @(if ($attachment) {
            # The parented file picker can be absent from the desktop UIA root's children.
            NativeAttachmentHandles | ForEach-Object { $A::FromHandle($_) }
        } else { ModelFolderDialogs })
        if ($dialogs.Count -gt 1) { throw 'The native picker is ambiguous.' }
        if ($dialogs.Count -eq 1) { break }
        Start-Sleep -Milliseconds 100
    } while ($timer.Elapsed.TotalSeconds -lt $timeout)
    if (!$dialogs.Count) { throw 'The exact native picker was not visible.' }
    $dialog = $dialogs[0]

    # The shell exposes these HWNDs as Pane elements without Value or Invoke patterns.
    $children = @($dialog.FindAll($T::Descendants, [Windows.Automation.Condition]::TrueCondition) |
        Where-Object { !$_.Current.IsOffscreen -and $_.Current.IsEnabled })
    $edit = @($children | Where-Object { $_.Current.ClassName -ceq 'Edit' -and $_.Current.AutomationId -ceq $editId })
    $submit = @($children | Where-Object {
        $_.Current.ClassName -ceq 'Button' -and $_.Current.AutomationId -ceq '1' -and
        $_.Current.Name -ceq $buttonName
    })
    if ($edit.Count -ne 1 -or $submit.Count -ne 1) { throw 'The native picker controls are absent or ambiguous.' }
    $dialogHwnd = [IntPtr]$dialog.Current.NativeWindowHandle
    $editHwnd = [IntPtr]$edit[0].Current.NativeWindowHandle
    $submitHwnd = [IntPtr]$submit[0].Current.NativeWindowHandle
    AssertNativePickerWindows $dialogHwnd $editHwnd $submitHwnd $title
    $wmSetText = 0x000c
    $abortIfHung = 2
    $changed = [UIntPtr]::Zero
    if ([DevWorksNativePicker]::SetText($editHwnd, $wmSetText, [UIntPtr]::Zero, $path,
                                      $abortIfHung, 3000, [ref]$changed) -eq [IntPtr]::Zero -or
        $changed -eq [UIntPtr]::Zero) {
        throw 'The verified picker field rejected its path.'
    }

    $buttonClick = 0x00f5
    AssertNativePickerWindows $dialogHwnd $editHwnd $submitHwnd $title
    if (![DevWorksNativePicker]::PostMessage($submitHwnd, $buttonClick, [UIntPtr]::Zero, [IntPtr]::Zero)) {
        throw 'The verified picker rejected selection.'
    }
    $timer.Restart()
    while ([DevWorksNativePicker]::IsWindow($dialogHwnd)) {
        if ($timer.Elapsed.TotalSeconds -ge $timeout) { throw 'The verified picker did not close.' }
        Start-Sleep -Milliseconds 100
    }
}

function WaitDisclosure($pattern, $state, [int]$milliseconds) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($pattern.Current.ExpandCollapseState -eq $state) { return $true }
        Start-Sleep -Milliseconds 50
    } while ($clock.ElapsedMilliseconds -lt $milliseconds)
    return $false
}

function WaitCheckbox($pattern, [string]$state, [int]$milliseconds) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($pattern.Current.ToggleState.ToString() -eq $state) { return $true }
        Start-Sleep -Milliseconds 50
    } while ($clock.ElapsedMilliseconds -lt $milliseconds)
    return $false
}

function InitializeVerifiedWindowInput {
    if (!('DevWorksVerifiedWindowInput' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class DevWorksVerifiedWindowInput {
    [StructLayout(LayoutKind.Sequential)]
    private struct Point { public int X; public int Y; }
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { public int Left; public int Top; public int Right; public int Bottom; }

    [DllImport("user32.dll")]
    private static extern uint GetWindowThreadProcessId(IntPtr window, out uint processId);
    [DllImport("user32.dll")]
    private static extern uint MapVirtualKeyW(uint code, uint mapType);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern bool PostMessage(IntPtr window, uint message, UIntPtr key, IntPtr state);
    [DllImport("user32.dll")]
    private static extern IntPtr WindowFromPoint(Point point);
    [DllImport("user32.dll")]
    private static extern IntPtr GetAncestor(IntPtr window, uint flags);
    [DllImport("user32.dll")]
    private static extern bool ScreenToClient(IntPtr window, ref Point point);
    [DllImport("user32.dll")]
    private static extern bool ClientToScreen(IntPtr window, ref Point point);
    [DllImport("user32.dll")]
    private static extern bool GetClientRect(IntPtr window, out Rect rect);
    [DllImport("user32.dll")]
    private static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("user32.dll")]
    private static extern uint GetDpiForWindow(IntPtr window);
    [DllImport("user32.dll")]
    private static extern IntPtr GetWindowDpiAwarenessContext(IntPtr window);
    [DllImport("user32.dll")]
    private static extern int GetAwarenessFromDpiAwarenessContext(IntPtr context);

    private static bool PostVerifiedMessage(IntPtr window, uint processId, uint message, uint wParam, uint state) {
        uint owner;
        return GetWindowThreadProcessId(window, out owner) != 0 && owner == processId &&
            PostMessage(window, message, new UIntPtr(wParam), new IntPtr(unchecked((int)state)));
    }

    public static bool PostSpace(IntPtr window, uint processId) {
        const uint space = 0x20;
        uint scan = MapVirtualKeyW(space, 0);
        uint state = 1 | (scan << 16);
        return scan != 0 && PostVerifiedMessage(window, processId, 0x0100, space, state) &&
            PostVerifiedMessage(window, processId, 0x0101, space, state | 0xc0000000);
    }

    public static uint PostClick(IntPtr mainWindow, uint processId, int x, int y) {
        if (mainWindow == IntPtr.Zero) return 0;
        // UI Automation exposes physical screen pixels. Use per-monitor v2 for the hit test and conversion.
        IntPtr prior = SetThreadDpiAwarenessContext(new IntPtr(-4));
        if (prior == IntPtr.Zero) return 0;
        try {
            var point = new Point { X = x, Y = y };
            IntPtr target = WindowFromPoint(point);
            uint owner;
            Rect bounds;
            if (target == IntPtr.Zero || GetAncestor(target, 2) != mainWindow ||
                GetAwarenessFromDpiAwarenessContext(GetWindowDpiAwarenessContext(target)) != 2 ||
                GetWindowThreadProcessId(target, out owner) == 0 || owner != processId ||
                !ScreenToClient(target, ref point) || !GetClientRect(target, out bounds) ||
                point.X < 0 || point.X >= bounds.Right || point.X > short.MaxValue ||
                point.Y < 0 || point.Y >= bounds.Bottom || point.Y > short.MaxValue) {
                return 0;
            }
            Point screen = point;
            if (!ClientToScreen(target, ref screen) || screen.X != x || screen.Y != y) return 0;
            uint dpi = GetDpiForWindow(target);
            uint coordinates = (uint)(point.X | (point.Y << 16));
            return dpi != 0 && PostVerifiedMessage(target, processId, 0x0200, 0, coordinates) &&
                PostVerifiedMessage(target, processId, 0x0201, 1, coordinates) &&
                PostVerifiedMessage(target, processId, 0x0202, 0, coordinates) ? dpi : 0;
        } finally {
            SetThreadDpiAwarenessContext(prior);
        }
    }
}
'@
    }
}

function SendVerifiedSpace($element) {
    InitializeVerifiedWindowInput
    $app = Get-Process -Id $ProcessId
    $window = $app.MainWindowHandle
    $focused = $A::FocusedElement
    if ($app.Path -ine $Desktop -or $app.SessionId -ne (Get-Process -Id $PID).SessionId -or
        $window -eq [IntPtr]::Zero -or !$focused -or !$focused.Equals($element) -or
        ![DevWorksVerifiedWindowInput]::PostSpace($window, [uint32]$ProcessId)) {
        throw 'The verified desktop window did not accept the selection key.'
    }
}

function Get-VerifiedFixturePoint($choice) {
    if ($choice.Current.Name -cne 'scripted-stream-0' -or $choice.Current.ProcessId -ne $ProcessId -or
        $choice.Current.IsOffscreen -or !$choice.Current.IsEnabled) {
        return
    }
    $point = [System.Windows.Point]::new(0.0, 0.0)
    if (!$choice.TryGetClickablePoint([ref]$point)) {
        $bounds = $choice.Current.BoundingRectangle
        if ($bounds.IsEmpty -or $bounds.Width -le 0 -or $bounds.Height -le 0) { return }
        $point = [System.Windows.Point]::new($bounds.Left + $bounds.Width / 2, $bounds.Top + $bounds.Height / 2)
    }
    $point = [System.Windows.Point]::new([Math]::Round($point.X), [Math]::Round($point.Y))
    $hit = $A::FromPoint($point)
    $walker = [Windows.Automation.TreeWalker]::RawViewWalker
    for ($depth = 0; $hit -and $depth -lt 6 -and $hit.Current.ProcessId -eq $ProcessId; $depth++) {
        if ($hit.Equals($choice)) { return $point }
        $hit = $walker.GetParent($hit)
    }
}

function SendVerifiedFixtureChoice($choice) {
    InitializeVerifiedWindowInput
    $app = Get-Process -Id $ProcessId
    $point = Get-VerifiedFixturePoint $choice
    if (!$point -or $app.Path -ine $Desktop -or $app.SessionId -ne (Get-Process -Id $PID).SessionId) {
        throw 'The exact fixture model did not own its native clickable point.'
    }
    $dpi = [DevWorksVerifiedWindowInput]::PostClick($app.MainWindowHandle, [uint32]$ProcessId,
            [int]$point.X, [int]$point.Y)
    if (!$dpi) { throw 'The fixture model point did not resolve to the verified native app.' }
    $dpi
}

function FocusVerifiedControl($element, [switch]$allowOffscreen) {
    if ($element.Current.ProcessId -ne $ProcessId -or (!$allowOffscreen -and $element.Current.IsOffscreen) -or
        !$element.Current.IsEnabled) {
        throw 'Expected an enabled control within the allowed scope of the verified desktop.'
    }
    $element.SetFocus()
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        $focused = $A::FocusedElement
        if ($focused -and $focused.Equals($element) -and ($allowOffscreen -or !$element.Current.IsOffscreen) -and
            $element.Current.IsEnabled -and $element.Current.ProcessId -eq $ProcessId) { return }
        Start-Sleep -Milliseconds 50
    } while ($clock.ElapsedMilliseconds -lt 1000)
    throw 'The exact enabled control did not acquire keyboard focus.'
}

function SetVerifiedDisclosure($element, [bool]$expanded) {
    $pattern = $null
    if ($element.Current.ProcessId -ne $ProcessId -or $element.Current.IsOffscreen -or
        !$element.Current.IsEnabled -or
        !$element.TryGetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$pattern)) {
        throw 'Expected an exact visible enabled disclosure.'
    }
    $open = [Windows.Automation.ExpandCollapseState]::Expanded
    $closed = [Windows.Automation.ExpandCollapseState]::Collapsed
    $desired = if ($expanded) { $open } else { $closed }
    $state = $pattern.Current.ExpandCollapseState
    if ($state -notin $open, $closed) { throw 'The exact disclosure has no stable state.' }
    $activation = 'already'
    if ($state -ne $desired) {
        if ($expanded) { $pattern.Expand() } else { $pattern.Collapse() }
        $activation = 'native'
        if (!(WaitDisclosure $pattern $desired 800)) {
            # A pinned older app can report native expansion without consuming it.
            # Space is the ordinary keyboard activation for the exact focused button.
            FocusVerifiedControl $element
            $state = $pattern.Current.ExpandCollapseState
            if ($state -notin $open, $closed) { throw 'The exact disclosure lost its stable state.' }
            if ($state -ne $desired) {
                SendVerifiedSpace $element
                $activation = 'keyboard'
            }
            if (!(WaitDisclosure $pattern $desired 2000)) {
                throw 'The requested disclosure state was not observed.'
            }
        }
    }
    $activation
}

function Assert-VisibleConversationMarker($combo, [string]$markerSha) {
    if ($markerSha -cnotmatch '^[a-f0-9]{64}$') { throw 'Expected the marked local conversation.' }
    $walker = [Windows.Automation.TreeWalker]::RawViewWalker
    $window = $combo
    while ($window -and $window.Current.ControlType -ne [Windows.Automation.ControlType]::Window) {
        $window = $walker.GetParent($window)
    }
    if (!$window -or $window.Current.ProcessId -ne $ProcessId) {
        throw 'The current model picker lacks its installed conversation window.'
    }
    $text = [Windows.Automation.PropertyCondition]::new($A::ControlTypeProperty, [Windows.Automation.ControlType]::Text)
    $digest = [Security.Cryptography.SHA256]::Create()
    try {
        $found = @($window.FindAll($T::Descendants, $text) | Where-Object {
            $label = $_.Current.Name
            $label -and $_.Current.ProcessId -eq $ProcessId -and !$_.Current.IsOffscreen -and
                [BitConverter]::ToString($digest.ComputeHash(
                    [Text.Encoding]::UTF8.GetBytes($label))).Replace('-', '').ToLowerInvariant() -ceq $markerSha
        })
    } finally { $digest.Dispose() }
    if ($found.Count -ne 1) { throw 'The current conversation lacks its unique visible local owner marker.' }
}

function SelectVerifiedComboChoice($combo, $pattern, $selector, [string]$value,
                                   [string]$conversationMarker, [switch]$clickFixture) {
    if ($conversationMarker) { Assert-VisibleConversationMarker $combo $conversationMarker }
    if ($pattern.Current.Value -ceq $value) {
        if ($clickFixture) { throw 'The fixture model changed before the verified pointer action.' }
        return
    }
    $openChoices = @(foreach ($window in @(AppWindows)) { Elements $selector $window })
    if ($clickFixture) { $openChoices = @($openChoices | Where-Object { Get-VerifiedFixturePoint $_ }) }
    if (!$openChoices.Count) {
        $comboDisclosure = $null
        if ($clickFixture -and
            $combo.TryGetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$comboDisclosure) -and
            $comboDisclosure.Current.ExpandCollapseState -in @(
                [Windows.Automation.ExpandCollapseState]::Collapsed,
                [Windows.Automation.ExpandCollapseState]::Expanded)) {
            $null = SetVerifiedDisclosure $combo $true
        } else {
            FocusVerifiedControl $combo
            SendVerifiedSpace $combo
        }
    }
    if ($clickFixture) {
        $timer = [Diagnostics.Stopwatch]::StartNew()
        do {
            $visible = @(foreach ($window in @(AppWindows)) {
                Elements $selector $window | Where-Object { Get-VerifiedFixturePoint $_ }
            })
            if ($visible.Count -gt 1) { throw 'More than one visible fixture point belongs to the exact app.' }
            if ($visible.Count -eq 1) { break }
            Start-Sleep -Milliseconds 100
        } while ($timer.Elapsed.TotalSeconds -lt $timeout)
        if ($visible.Count -ne 1) { throw 'The exact fixture row did not expose a verified physical point.' }
        if ($conversationMarker) { Assert-VisibleConversationMarker $combo $conversationMarker }
        $choice = $visible[0]
        $pointerDpi = SendVerifiedFixtureChoice $choice
    } else {
        # Popup controls can expose ExpandCollapse for a leaf. Use the ordinary focused key action.
        $choice = FindTarget $selector
        FocusVerifiedControl $choice
        SendVerifiedSpace $choice
    }
    $confirmMilliseconds = if ($clickFixture) { 15000 } else { 2000 }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while ($pattern.Current.Value -cne $value) {
        if ($clock.ElapsedMilliseconds -ge $confirmMilliseconds) { throw 'The exact combo did not confirm its requested value.' }
        Start-Sleep -Milliseconds 50
    }
    if ($clickFixture) { $pointerDpi }
}

$mode = [string]$data.action
if ($mode -ceq 'positionWorkStop') {
    if (!$data.workTitle -or !$data.readyFile -or !$data.commitFile) {
        throw 'A positioned Work Stop needs its exact title and handoff markers.'
    }
    $title = FindTarget @{name=$data.workTitle; type='Text'}
    $stop = FindTarget @{name='Stop'; type='Button'}
    $walker = [Windows.Automation.TreeWalker]::RawViewWalker
    $parents = @()
    for ($ancestor = $walker.GetParent($title); $ancestor -and $parents.Count -lt 16; $ancestor = $walker.GetParent($ancestor)) {
        if ($ancestor.Current.ProcessId -ne $ProcessId -or $ancestor.Current.ControlType -eq [Windows.Automation.ControlType]::Window) { break }
        $parents += $ancestor
    }
    $sharedDetail = $null
    for ($ancestor = $walker.GetParent($stop); $ancestor; $ancestor = $walker.GetParent($ancestor)) {
        if ($ancestor.Current.ProcessId -ne $ProcessId -or $ancestor.Current.ControlType -eq [Windows.Automation.ControlType]::Window) { break }
        if (@($parents | Where-Object { $_.Equals($ancestor) }).Count) { $sharedDetail = $ancestor; break }
    }
    $invoker = $null
    if (!$sharedDetail -or !$stop.Current.IsEnabled -or
        !$stop.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$invoker)) {
        throw 'The exact Work title and enabled Stop did not resolve to one visible detail.'
    }
    New-Item -ItemType File -Path $data.readyFile -ErrorAction Stop | Out-Null
    $wait = [Diagnostics.Stopwatch]::StartNew()
    while (!(Test-Path -LiteralPath $data.commitFile -PathType Leaf) -and $wait.ElapsedMilliseconds -lt 3000) {
        Start-Sleep -Milliseconds 40
    }
    if (!(Test-Path -LiteralPath $data.commitFile -PathType Leaf) -or $wait.ElapsedMilliseconds -ge 3000 -or
        $title.Current.ProcessId -ne $ProcessId -or $stop.Current.ProcessId -ne $ProcessId -or
        $title.Current.Name -cne $data.workTitle -or $stop.Current.Name -cne 'Stop' -or
        $title.Current.IsOffscreen -or $stop.Current.IsOffscreen -or !$stop.Current.IsEnabled) {
        throw 'The positioned Work Stop was not confirmed while its controls were still visible.'
    }
    $invoker.Invoke()
    ConvertTo-Json -InputObject @{action=$mode; processId=$ProcessId} -Compress
    exit 0
}
if ($mode -cin @('checkFolderClosed', 'checkAttachmentClosed', 'selectFolder', 'selectAttachment')) {
    if ($mode -ceq 'checkFolderClosed') {
        if (@(ModelFolderDialogs).Count) { throw 'Close the existing model folder dialog before opening another.' }
    } elseif ($mode -ceq 'checkAttachmentClosed') {
        InitializeNativePicker
        if (@(NativeAttachmentHandles).Count) { throw 'Close the existing attachment dialog before opening another.' }
    } else {
        SelectNativePickerPath $data.value -attachment:($mode -ceq 'selectAttachment')
    }
    ConvertTo-Json -InputObject @{action=$mode; processId=$ProcessId;
        timeMs=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()} -Compress
    exit 0
}
function GetFormattedAnswerLabels($body, $walker) {
    $parent = $walker.GetParent($body)
    if (!$parent -or $parent.Current.ProcessId -ne $ProcessId -or
        $parent.Current.ControlType -ne [Windows.Automation.ControlType]::Pane) { return }
    $labels = @()
    $hasVisibleText = $false
    # Formatted previews can begin with a whitespace-only Text node. The composer is
    # the first control after the last transcript row in this exact pane.
    for ($index = 0; $index -lt 256 -and $body; $index++) {
        $current = $body.Current
        if ($current.ProcessId -ne $ProcessId) { return }
        if ($current.ControlType -eq [Windows.Automation.ControlType]::Edit -and
            $current.Name -ceq 'Message the workspace coordinator' -and !$current.IsOffscreen) {
            if ($hasVisibleText) { return $labels }
            return
        }
        if ($current.ControlType -ne [Windows.Automation.ControlType]::Text -or
            $current.Name -cin @('Streaming response', 'Reasoning')) { return }
        if (![string]::IsNullOrWhiteSpace($current.Name)) {
            $labels += $body
            if (!$current.IsOffscreen) { $hasVisibleText = $true }
        }
        $body = $walker.GetNextSibling($body)
    }
}

function GetPreviewTextHash($anchor, $nextAnchor, $walker, $digest) {
    try {
        # The preview renders its text immediately after its caption. Never scan across
        # another control or into the rest of the transcript for possible preview text.
        $body = $walker.GetNextSibling($anchor)
        if (!$body -or $body.Current.ProcessId -ne $ProcessId -or $body.Current.IsOffscreen) { return $null }
        if ($nextAnchor) {
            $following = $walker.GetNextSibling($body)
            if (!$following -or !$following.Equals($nextAnchor)) { return $null }
        }
        $textType = [Windows.Automation.ControlType]::Text
        $formatted = $body.Current.ControlType -eq $textType -and [string]::IsNullOrWhiteSpace($body.Current.Name) -and
            $anchor.Current.Name -ceq 'Streaming response'
        if ($body.Current.ControlType -eq $textType) {
            $labels = if ($formatted) {
                @(GetFormattedAnswerLabels $body $walker)
            } else {
                @($body)
            }
        } elseif ($body.Current.ControlType -in @([Windows.Automation.ControlType]::Group, [Windows.Automation.ControlType]::Pane)) {
            $condition = [Windows.Automation.PropertyCondition]::new($A::ControlTypeProperty, $textType)
            $labels = @($body.FindAll($T::Descendants, $condition))
        } else {
            return $null
        }
        $text = @($labels | Where-Object {
            $_.Current.ProcessId -eq $ProcessId -and ($formatted -or !$_.Current.IsOffscreen) -and
            ![string]::IsNullOrWhiteSpace($_.Current.Name) -and
            $_.Current.Name -cnotin @('Streaming response', 'Reasoning')
        } | ForEach-Object { $_.Current.Name })
        if ($text.Count -eq 0) { return $null }
        $bytes = [Text.Encoding]::UTF8.GetBytes($text -join "`n")
        return [BitConverter]::ToString($digest.ComputeHash($bytes)).Replace('-', '').ToLowerInvariant()
    } catch [Windows.Automation.ElementNotAvailableException] {
        # A live redraw can retire an element before UIA reads its text.
        return $null
    }
}

if ($mode -eq 'watch') {
    $duration = [int]$data.durationSeconds
    if ($duration -lt 1 -or $duration -gt 1800 -or !$data.stopFile) { throw 'Expected a bounded observer interval.' }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $digest = [Security.Cryptography.SHA256]::Create()
    $walker = [Windows.Automation.TreeWalker]::RawViewWalker
    try {
        while ($clock.Elapsed.TotalSeconds -lt $duration -and !(Test-Path -LiteralPath $data.stopFile)) {
            $sample = [ordered]@{timeMs=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds(); processId=$ProcessId;
                streaming=@(); reasoning=@(); visibleLabels=0; labelSetHash=$null;
                streamingTextSha256=$null; reasoningTextSha256=$null; sampleEndedMs=$null}
            $streaming = @()
            $reasoning = @()
            $labels = @()
            foreach ($window in @(AppWindows)) {
                foreach ($el in @($window.FindAll($T::Descendants, [Windows.Automation.Condition]::TrueCondition))) {
                    $c = $el.Current
                    if ($c.IsOffscreen -or !$c.Name) { continue }
                    $labels += $c.Name
                    if ($c.Name -ceq 'Streaming response' -and $c.ControlType -eq [Windows.Automation.ControlType]::Text) {
                        $streaming += $el
                        $sample.streaming += $el.GetRuntimeId() -join '.'
                    }
                    if ($c.Name -ceq 'Reasoning' -and $c.ControlType -eq [Windows.Automation.ControlType]::Button) {
                        $reasoning += $el
                        $sample.reasoning += $el.GetRuntimeId() -join '.'
                    }
                }
            }
            if ($streaming.Count -eq 1) {
                $sample.streamingTextSha256 = GetPreviewTextHash $streaming[0] $null $walker $digest
            }
            if ($reasoning.Count -eq 1 -and $streaming.Count -le 1) {
                $answerBoundary = if ($streaming.Count -eq 1) { $streaming[0] } else { $null }
                $sample.reasoningTextSha256 = GetPreviewTextHash $reasoning[0] $answerBoundary $walker $digest
            }
            $sample.visibleLabels = $labels.Count
            $sample.labelSetHash = [BitConverter]::ToString(
                $digest.ComputeHash([Text.Encoding]::UTF8.GetBytes($labels -join "
"))).Replace('-', '').ToLowerInvariant()
            $sample.sampleEndedMs = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
            ConvertTo-Json -InputObject $sample -Depth 4 -Compress
            Start-Sleep -Milliseconds 100
        }
    } finally { $digest.Dispose() }
    exit 0
}
if ($mode -eq 'inventory') {
    $known = @('Settings', 'Models settings', 'Chat', 'Model or tier', 'Effort', 'Message the workspace coordinator',
        'JSON reply', 'Thinking off', 'Send message', 'Attach images or files',
        'Local models', 'Qwen4-35B-A3B Q4', 'Qwen4-35B-A3B Q8', 'Qwen4-35B-A3B BF16', 'Qwen3.8-27B BF16',
        'Import folder', 'Check files', 'Show run controls', 'Stop', 'Approve exact proposal')
    $result = [ordered]@{}
    foreach ($name in $known) {
        $matches = @(
            foreach ($window in @(AppWindows)) {
                Elements @{name=$name; includeOffscreen=$true} $window
            }
        )
        $result[$name] = @{present=$matches.Count; visible=@($matches | Where-Object { !$_.Current.IsOffscreen }).Count;
            enabled=@($matches | Where-Object { $_.Current.IsEnabled }).Count}
    }
    ConvertTo-Json -InputObject @{action='inventory'; processId=$ProcessId; controls=$result} -Depth 5 -Compress
    exit 0
}
$element = if ($mode -cnotin @('selectModel', 'selectEffort', 'reviewedApprove')) { FindTarget $data.selector }
$receipt = @{action=$mode; processId=$ProcessId}
if ($data.selector.modelRow) {
    $receipt.modelRow = $data.selector.modelRow
    $receipt.targetTop = $element.Current.BoundingRectangle.Top
}
$pattern = $null
switch ($mode) {
    'wait' { break }
    'reviewedApprove' {
        $expected = @($data.reviewedSha256s)
        if ($data.selector.name -cne 'Approve exact proposal' -or $data.selector.type -cne 'Button' -or
            $data.heading -cnotmatch '^Proposal disclosure-[a-f0-9]{64} @ [1-9][0-9]*$' -or
            $expected.Count -notin 1,2 -or @($expected | Where-Object {$_ -cnotmatch '^[a-f0-9]{64}$'}).Count -or
            $data.traceSha256 -cnotmatch '^[a-f0-9]{64}$' -or
            [IO.Path]::GetFileName($data.traceFile) -cne 'mixed-responder.jsonl') {
            throw 'Expected the exact reviewed loopback proposal and fixture trace.'
        }
        $heading = FindTarget @{name=$data.heading; type='Text'}
        $fold = FindTarget @{name='Reviewed binding and evidence'; type='Button'}
        $receipt.activation = SetVerifiedDisclosure $fold $true
        $walker = [Windows.Automation.TreeWalker]::RawViewWalker
        $element = FindTarget @{name='Approve exact proposal'; type='Button'; includeOffscreen=$true}
        $container = $walker.GetParent($element)
        while ($container -and $container.Current.ControlType -ne [Windows.Automation.ControlType]::Window) {
            $headings = @(Elements @{name=$data.heading; type='Text'; includeOffscreen=$true} $container)
            if ($headings.Count -eq 1 -and $headings[0].Equals($heading)) { break }
            $container = $walker.GetParent($container)
        }
        if (!$container -or $container.Current.ControlType -eq [Windows.Automation.ControlType]::Window) {
            throw 'The reviewed heading and approval button do not share an accessible detail.'
        }
        $textFilter = [Windows.Automation.PropertyCondition]::new(
            $A::ControlTypeProperty, [Windows.Automation.ControlType]::Text)
        $digest = [Security.Cryptography.SHA256]::Create()
        try {
            $matches = @($container.FindAll($T::Descendants, $textFilter) | Where-Object {
                $text = $_.Current.Name
                $text -and !$_.Current.IsOffscreen -and $_.Current.ProcessId -eq $ProcessId -and
                    $expected -ccontains [BitConverter]::ToString($digest.ComputeHash(
                        [Text.Encoding]::UTF8.GetBytes($text))).Replace('-', '').ToLowerInvariant()
            })
            if ($matches.Count -ne 1) { throw 'The exact reviewed binding is not visible in the selected detail.' }
            if ($element.Current.IsOffscreen) {
                $scroll = $null
                if ($element.TryGetCurrentPattern([Windows.Automation.ScrollItemPattern]::Pattern, [ref]$scroll)) {
                    $scroll.ScrollIntoView()
                } else {
                    FocusVerifiedControl $element -allowOffscreen
                }
                $visible = FindTarget $data.selector
                if (!$visible.Equals($element)) { throw 'The visible approval changed after review.' }
            }
            $shownAgain = @(Elements @{name=$data.heading; type='Text'; includeOffscreen=$true} $container)
            $sameBinding = [BitConverter]::ToString($digest.ComputeHash(
                [Text.Encoding]::UTF8.GetBytes($matches[0].Current.Name))).Replace('-', '').ToLowerInvariant()
            if ($shownAgain.Count -ne 1 -or !$shownAgain[0].Equals($heading) -or
                $expected -cnotcontains $sameBinding -or $element.Current.IsOffscreen -or !$element.Current.IsEnabled -or
                !$element.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
                throw 'The reviewed detail or its approval action changed before invocation.'
            }
            $file = [IO.File]::Open($data.traceFile, 'Open', 'Read', 'ReadWrite')
            try { $traceSha = [BitConverter]::ToString($digest.ComputeHash($file)).Replace('-', '').ToLowerInvariant() }
            finally { $file.Dispose() }
            if ($traceSha -cne $data.traceSha256) { throw 'The protected fixture recorded traffic before approval.' }
            $pattern.Invoke()
            $receipt.traceSha256 = $traceSha
            $receipt.reviewedSha256 = $sameBinding
        } finally { $digest.Dispose() }
        break
    }
    'invoke' {
        if (!$element.Current.IsEnabled) { throw 'The exact UI control is disabled.' }
        if ($element.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
            $pattern.Invoke()
        } elseif ($element.TryGetCurrentPattern([Windows.Automation.SelectionItemPattern]::Pattern, [ref]$pattern)) {
            $pattern.Select()
        } elseif ($element.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) {
            # DevWorks Settings navigation exposes its selected state through Toggle.
            $pattern.Toggle()
        } elseif ($element.TryGetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$pattern)) {
            $pattern.Expand()
        } else { throw 'The control has no Invoke, SelectionItem, Toggle or ExpandCollapse pattern.' }
        break
    }
    'selectModel' {
        $name = $data.selector.name
        $valid = if ($data.syntheticLoopback -is [bool] -and $data.syntheticLoopback -eq $true) {
            $name -ceq 'scripted-stream-0'
        } else {
            $name -cin $modelChoices
        }
        if (!$valid -or $data.selector.type -cne 'Button') {
            throw 'Expected an exact official CUDA or synthetic loopback model choice.'
        }
        $combo = FindTarget @{name='Model or tier'; type='ComboBox'}
        if (!$combo.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pattern)) {
            throw 'The exact model picker did not expose its selected value.'
        }
        if ($data.syntheticLoopback -eq $true -and $pattern.Current.Value -ceq $name) {
            throw 'The synthetic selection must activate a new value in the verified picker.'
        }
        $pinnedFixture = $data.syntheticLoopback -eq $true -and $data.confirmPinnedSwitch -eq $true
        $calibration = $data.syntheticLoopback -eq $true -and $data.calibrateFixturePointer -eq $true
        if ($pinnedFixture -ne [bool]$data.conversationMarkerSha256 -or ($pinnedFixture -and $calibration)) {
            throw 'Expected an exact marked pinned fixture or an isolated pointer calibration.'
        }
        $clickFixture = $pinnedFixture -or $calibration
        $pointerDpi = SelectVerifiedComboChoice $combo $pattern $data.selector $name -conversationMarker $data.conversationMarkerSha256 -clickFixture:$clickFixture
        $receipt.selectedModel = $name
        $receipt.selectionInput = if ($clickFixture) { 'pointer' } else { 'keyboard' }
        if ($clickFixture) { $receipt.pointerDpi = $pointerDpi }
        break
    }
    'selectEffort' {
        $name = $data.selector.name
        $efforts = @('Provider default', 'Low', 'Medium', 'High', 'Extra high')
        if ($data.modelLabel -cnotin $modelChoices -or $name -cnotin $efforts -or $data.selector.type -cne 'Button') {
            throw 'Expected an exact official CUDA model and effort choice.'
        }
        $modelCombo = FindTarget @{name='Model or tier'; type='ComboBox'}
        $modelPattern = $null
        if (!$modelCombo.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$modelPattern) -or
            $modelPattern.Current.Value -cne $data.modelLabel) {
            throw 'The exact effort picker requires its verified model to be selected.'
        }
        $combo = FindTarget @{name='Effort'; type='ComboBox'}
        if (!$combo.Current.IsEnabled -or !$combo.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pattern)) {
            throw 'The exact effort picker did not expose an enabled selected value.'
        }
        SelectVerifiedComboChoice $combo $pattern $data.selector "Effort: $name"
        if ($modelPattern.Current.Value -cne $data.modelLabel) {
            throw 'The selected model changed while choosing the exact effort.'
        }
        $receipt.selectedModel = $data.modelLabel
        $receipt.selectedEffort = $name
        break
    }
    'disclosure' {
        $names = @('Details of DW-472 loopback control', 'Details of DW-472 blocked control', 'Built-in tools', 'Reasoning')
        if ($data.selector.name -cnotin $names -or $data.selector.type -cne 'Button' -or
            $data.value -isnot [bool] -or ($data.selector.name -ceq 'Reasoning' -and !$data.value)) {
            throw 'Expected an allowed disclosure and a Boolean state.'
        }
        $receipt.activation = SetVerifiedDisclosure $element $data.value
        $receipt.expanded = $data.value
        break
    }
    'set' {
        if (!$element.Current.IsEnabled -or $element.Current.IsPassword) { throw 'The exact UI input must be enabled and credential-free.' }
        if ($element.TryGetCurrentPattern([Windows.Automation.ValuePattern]::Pattern, [ref]$pattern) -and !$pattern.Current.IsReadOnly) {
            $pattern.SetValue([string]$data.value)
        } else {
            $element.SetFocus()
            if (!(($A::FocusedElement).Equals($element))) { throw 'The exact input control did not receive focus.' }
            $clipboard = [System.Windows.Forms.Clipboard]::GetDataObject()
            try {
                [System.Windows.Forms.Clipboard]::SetText([string]$data.value)
                [System.Windows.Forms.SendKeys]::SendWait('^a')
                [System.Windows.Forms.SendKeys]::SendWait('^v')
                Start-Sleep -Milliseconds 150
            } finally {
                if ($null -ne $clipboard) { [System.Windows.Forms.Clipboard]::SetDataObject($clipboard, $true) }
                else { [System.Windows.Forms.Clipboard]::Clear() }
            }
        }
        break
    }
    'check' {
        $toolCheckbox = $data.selector.name -cin @('ui.current_screen', 'router.route') -and
            $data.selector.type -ceq 'CheckBox'
        $allowOffscreen = $toolCheckbox -and $data.selector.includeOffscreen -is [bool] -and $data.selector.includeOffscreen
        if ($element.Current.ProcessId -ne $ProcessId -or (!$allowOffscreen -and $element.Current.IsOffscreen) -or
            !$element.Current.IsEnabled -or !$element.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) {
            throw 'The control must expose an enabled Toggle pattern.'
        }
        $chatCheckbox = $data.selector.name -cin @('JSON reply', 'Thinking off')
        if (($chatCheckbox -or $toolCheckbox) -and ($data.selector.type -cne 'CheckBox' -or $data.value -isnot [bool])) {
            throw 'Expected an exact checkbox and an explicit Boolean state.'
        }
        $state = if ($data.value -eq $true) { 'On' } else { 'Off' }
        if ($pattern.Current.ToggleState.ToString() -ne $state) {
            if ($chatCheckbox) {
                # Chat reports the Toggle pattern but needs the ordinary focused key action.
                FocusVerifiedControl $element
                if ($pattern.Current.ToggleState.ToString() -ne $state) { SendVerifiedSpace $element }
            } else {
                $pattern.Toggle()
                if ($toolCheckbox -and !(WaitCheckbox $pattern $state 500)) {
                    FocusVerifiedControl $element -allowOffscreen:$allowOffscreen
                    if ($pattern.Current.ToggleState.ToString() -ne $state) { SendVerifiedSpace $element }
                }
            }
        }
        if (!(WaitCheckbox $pattern $state 2000)) { throw 'The requested checkbox state was not observed.' }
        $receipt.checked = ($state -eq 'On')
        break
    }
    'close' {
        if (!$element.TryGetCurrentPattern([Windows.Automation.WindowPattern]::Pattern, [ref]$pattern)) {
            throw 'The verified window has no ordinary close pattern.'
        }
        $pattern.Close()
        break
    }
    default { throw 'Unsupported synthetic qualification UI action.' }
}
$receipt.timeMs = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
ConvertTo-Json -InputObject $receipt -Compress
