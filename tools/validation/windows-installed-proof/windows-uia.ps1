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

function FindTarget($selector) {
    if (!$selector.name -or (!$selector.type -and !$selector.automationId)) {
        throw 'Every selector needs an exact accessible name and a type or automation ID.'
    }
    $timer = [Diagnostics.Stopwatch]::StartNew()
    while ($timer.Elapsed.TotalSeconds -lt $timeout) {
        $found = @()
        $windows = @(AppWindows)
        if ($selector.modal) {
            $windows = @($windows | Where-Object { $_.Current.ClassName -eq '#32770' })
        }
        foreach ($w in $windows) {
            if ($selector.ancestor) {
                foreach ($parent in @(Elements $selector.ancestor $w)) { $found += @(Elements $selector $parent) }
            } else { $found += @(Elements $selector $w) }
        }
        if ($found.Count -eq 1) { return $found[0] }
        if ($found.Count -gt 1) { throw "UI selector is ambiguous: $($selector.name)" }
        Start-Sleep -Milliseconds 100
    }
    throw "UI selector was not visible before timeout: $($selector.name)"
}

$mode = [string]$data.action
if ($mode -eq 'watch') {
    $duration = [int]$data.durationSeconds
    if ($duration -lt 1 -or $duration -gt 1800 -or !$data.stopFile) { throw 'Expected a bounded observer interval.' }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $digest = [Security.Cryptography.SHA256]::Create()
    try {
        while ($clock.Elapsed.TotalSeconds -lt $duration -and !(Test-Path -LiteralPath $data.stopFile)) {
            $sample = [ordered]@{timeMs=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds(); processId=$ProcessId;
                streaming=@(); reasoning=@(); visibleLabels=0; labelSetHash=$null}
            $labels = @()
            foreach ($window in @(AppWindows)) {
                foreach ($el in @($window.FindAll($T::Descendants, [Windows.Automation.Condition]::TrueCondition))) {
                    $c = $el.Current
                    if ($c.IsOffscreen -or !$c.Name) { continue }
                    $labels += $c.Name
                    if ($c.Name -ceq 'Streaming response') { $sample.streaming += $el.GetRuntimeId() -join '.' }
                    if ($c.Name -ceq 'Reasoning') { $sample.reasoning += $el.GetRuntimeId() -join '.' }
                }
            }
            $sample.visibleLabels = $labels.Count
            $sample.labelSetHash = [BitConverter]::ToString(
                $digest.ComputeHash([Text.Encoding]::UTF8.GetBytes($labels -join "
"))).Replace('-', '').ToLowerInvariant()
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
$element = FindTarget $data.selector
$pattern = $null
switch ($mode) {
    'wait' { break }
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
        if (!$element.Current.IsEnabled -or !$element.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) {
            throw 'The control must expose an enabled Toggle pattern.'
        }
        $state = if ($data.value -eq $true) { 'On' } else { 'Off' }
        if ($pattern.Current.ToggleState.ToString() -ne $state) { $pattern.Toggle() }
        if ($pattern.Current.ToggleState.ToString() -ne $state) { throw 'The requested checkbox state was not observed.' }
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
ConvertTo-Json -InputObject @{action=$mode; processId=$ProcessId; timeMs=[DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()} -Compress
