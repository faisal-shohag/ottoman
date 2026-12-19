# Reads desktop app state through UI Automation, independently of Ottoman, for tests/e2e.rs.
#   uia.ps1 calc     -> Calculator display text, e.g. "Display is 40"
#   uia.ps1 notepad  -> text of the Notepad document
#   uia.ps1 windows  -> "process|title" of every top-level window
#   uia.ps1 paint    -> Paint's canvas size, Undo state and text box content (if a text box is open)
#   uia.ps1 cleanup  -> answers a Notepad save prompt with "Don't save", then closes Notepad normally
param([string]$what)
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$A = [System.Windows.Automation.AutomationElement]
$T = [System.Windows.Automation.TreeScope]
[Console]::OutputEncoding = [Text.Encoding]::UTF8
function Prop($p, $v) { New-Object System.Windows.Automation.PropertyCondition($p, $v) }
$windows = $A::RootElement.FindAll($T::Children, [System.Windows.Automation.Condition]::TrueCondition)

switch ($what) {
  'calc' {
    $win = $windows | Where-Object { $_.Current.Name -eq 'Calculator' } | Select-Object -First 1
    if ($win) { $win.FindFirst($T::Descendants, (Prop $A::AutomationIdProperty 'CalculatorResults')).Current.Name }
  }
  'notepad' {
    $win = $windows | Where-Object { (Get-Process -Id $_.Current.ProcessId -ErrorAction SilentlyContinue).ProcessName -eq 'Notepad' } | Select-Object -First 1
    if ($win) {
      $doc = $win.FindFirst($T::Descendants, (Prop $A::ControlTypeProperty ([System.Windows.Automation.ControlType]::Document)))
      if ($doc) { $doc.GetCurrentPattern([System.Windows.Automation.TextPattern]::Pattern).DocumentRange.GetText(-1) }
    }
  }
  'windows' {
    foreach ($w in $windows) { "{0}|{1}" -f (Get-Process -Id $w.Current.ProcessId -ErrorAction SilentlyContinue).ProcessName, $w.Current.Name }
  }
  'paint' {
    $win = $windows | Where-Object { (Get-Process -Id $_.Current.ProcessId -ErrorAction SilentlyContinue).ProcessName -eq 'mspaint' } | Select-Object -First 1
    if ($win) {
      $size = $win.FindFirst($T::Descendants, (Prop $A::AutomationIdProperty 'CanvasSizeTextBlock'))
      if ($size) { "size={0}" -f $size.Current.Name }
      $canvas = $win.FindFirst($T::Descendants, (Prop $A::AutomationIdProperty 'image'))
      if ($canvas) {
        $r = $canvas.Current.BoundingRectangle
        "canvas={0},{1},{2},{3}" -f [int]$r.X, [int]$r.Y, [int]$r.Width, [int]$r.Height
        "tool={0}" -f $canvas.Current.Name
      }
      $undo = $win.FindAll($T::Descendants, (Prop $A::ControlTypeProperty ([System.Windows.Automation.ControlType]::Button))) | Where-Object { $_.Current.Name -eq 'Undo' } | Select-Object -First 1
      if ($undo) { "undo={0}" -f $undo.Current.IsEnabled }
      $edit = $win.FindFirst($T::Descendants, (Prop $A::AutomationIdProperty 'RichEditBox'))
      if (-not $edit) { $edit = $win.FindAll($T::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.ClassName -eq 'RichEditBox' } | Select-Object -First 1 }
      if ($edit) {
        $tp = $null
        if ($edit.TryGetCurrentPattern([System.Windows.Automation.TextPattern]::Pattern, [ref]$tp)) { "text={0}" -f $tp.DocumentRange.GetText(-1).Trim() }
        else {
          $vp = $null
          if ($edit.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$vp)) { "text={0}" -f $vp.Current.Value.Trim() }
        }
      }
    }
  }
  'cleanup' {
    $win = $windows | Where-Object { (Get-Process -Id $_.Current.ProcessId -ErrorAction SilentlyContinue).ProcessName -eq 'Notepad' } | Select-Object -First 1
    if ($win) {
      $Invoke = [System.Windows.Automation.InvokePattern]::Pattern
      function DontSave {
        $b = $win.FindAll($T::Descendants, (Prop $A::ControlTypeProperty ([System.Windows.Automation.ControlType]::Button))) | Where-Object { $_.Current.Name -match "^Don.t save$" } | Select-Object -First 1
        if ($b) { $b.GetCurrentPattern($Invoke).Invoke(); Start-Sleep -Milliseconds 500 }
      }
      DontSave
      # Close only the test's tab (discarding its edits) so it is not restored with the user's tabs next time.
      $tab = $win.FindAll($T::Descendants, (Prop $A::ControlTypeProperty ([System.Windows.Automation.ControlType]::TabItem))) | Where-Object { $_.Current.Name -like 'ottoman-e2e.txt*' } | Select-Object -First 1
      if ($tab) {
        $tab.GetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern).Select(); Start-Sleep -Milliseconds 300
        $close = $tab.FindFirst($T::Descendants, (Prop $A::NameProperty 'Close Tab'))
        if ($close) { $close.GetCurrentPattern($Invoke).Invoke(); Start-Sleep -Milliseconds 500; DontSave }
      }
      $win.GetCurrentPattern([System.Windows.Automation.WindowPattern]::Pattern).Close()
    }
  }
}
