# Shared Windows Installer helpers for the MSI tests (dot-sourced). Read-only queries through the Windows Installer
# automation interface (WindowsInstaller.Installer); nothing here installs or changes anything.

function Invoke-MsiCom($Object, [string]$Member, [string]$Kind, [object[]]$Arguments) {
    $flags = [System.Reflection.BindingFlags]::$Kind
    # The unary comma keeps a returned collection whole (the StringList of RelatedProducts): PowerShell would unroll
    # it on output, and an empty one would arrive as $null.
    return , ($Object.GetType().InvokeMember($Member, $flags, $null, $Object, $Arguments))
}

function Get-MsiProperties([string]$Path, [string[]]$Names) {
    # Property table values of an .msi opened read-only (mode 0).
    $installer = New-Object -ComObject WindowsInstaller.Installer
    $db = $null; $view = $null
    $result = @{}
    try {
        $db = Invoke-MsiCom $installer 'OpenDatabase' 'InvokeMethod' @($Path, 0)
        $view = Invoke-MsiCom $db 'OpenView' 'InvokeMethod' @('SELECT `Property`, `Value` FROM `Property`')
        [void](Invoke-MsiCom $view 'Execute' 'InvokeMethod' $null)
        while ($true) {
            $record = Invoke-MsiCom $view 'Fetch' 'InvokeMethod' $null
            if ($null -eq $record) { break }
            $name = Invoke-MsiCom $record 'StringData' 'GetProperty' @(1)
            if ($Names -contains $name) { $result[$name] = Invoke-MsiCom $record 'StringData' 'GetProperty' @(2) }
            [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($record)
        }
        [void](Invoke-MsiCom $view 'Close' 'InvokeMethod' $null)
    } finally {
        foreach ($o in @($view, $db, $installer)) {
            if ($null -ne $o) { [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($o) }
        }
        [GC]::Collect()
        [GC]::WaitForPendingFinalizers()
    }
    return $result
}

function Get-RelatedProducts([string]$UpgradeCode) {
    # Product codes of installed products that share this UpgradeCode (any version of IronMemo Recorder's MSI).
    $installer = New-Object -ComObject WindowsInstaller.Installer
    try {
        $list = Invoke-MsiCom $installer 'RelatedProducts' 'GetProperty' @($UpgradeCode)
        $codes = @()
        $count = Invoke-MsiCom $list 'Count' 'GetProperty' $null
        for ($i = 0; $i -lt $count; $i++) { $codes += [string](Invoke-MsiCom $list 'Item' 'GetProperty' @($i)) }
        # One string per product on the output; callers collect them with @(...). (A comma here would hand @(...) one
        # nested array: Count 1 and -contains false whatever is installed.)
        return $codes
    } finally {
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($installer)
    }
}

function Get-InstalledProductInfo([string]$ProductCode, [string]$Attribute) {
    # One attribute of an installed product (for example InstallLocation, VersionString); $null when unknown.
    $installer = New-Object -ComObject WindowsInstaller.Installer
    try {
        return [string](Invoke-MsiCom $installer 'ProductInfo' 'GetProperty' @($ProductCode, $Attribute))
    } catch {
        return $null
    } finally {
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($installer)
    }
}

function Find-NewestMsi([string]$RepoRoot) {
    $candidates = @(Get-ChildItem -LiteralPath (Join-Path $RepoRoot 'target\release\bundle\msi') -Filter '*.msi' -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTimeUtc -Descending)
    if ($candidates.Count -eq 0) { throw "no MSI under $RepoRoot\target\release\bundle\msi (run tauri build first)" }
    return $candidates[0].FullName
}
