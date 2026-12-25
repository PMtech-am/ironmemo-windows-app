# Shared by packaging/tests/check-icons.ps1 and packaging/tests/silent-install-test.ps1 (dot-sourced).
# Get-BrandBluePixels: the shell icon Explorer shows for a file (32x32, System.Drawing ExtractAssociatedIcon) and how
# many of its 1024 pixels are opaque IronMemo blue (the #0066cc family: blue > 150, red < 60). Measured 2026-12-25: the
# app icon has 579 such pixels, the stock NSIS installer icon 12. Read-only.
$BrandIconMinBluePixels = 300

function Get-BrandBluePixels {
    param([Parameter(Mandatory = $true)] [string] $Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "no such file: $Path" }
    Add-Type -AssemblyName System.Drawing
    $icon = [System.Drawing.Icon]::ExtractAssociatedIcon($Path)
    if ($null -eq $icon) { throw "no shell icon for $Path" }
    $bmp = $icon.ToBitmap()
    try {
        $n = 0
        for ($y = 0; $y -lt $bmp.Height; $y++) {
            for ($x = 0; $x -lt $bmp.Width; $x++) {
                $p = $bmp.GetPixel($x, $y)
                if ($p.A -gt 200 -and $p.B -gt 150 -and $p.R -lt 60) { $n++ }
            }
        }
        return $n
    } finally {
        $bmp.Dispose()
        $icon.Dispose()
    }
}
