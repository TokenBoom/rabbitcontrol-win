# Renders the screen content used by the encoder's on-device measurement `hardware_light_load`.
# A synthetic picture with noise for "text" says nothing about text sharpness, so this draws a
# real desktop with the system fonts (GDI+): a white notes window in Microsoft YaHei, a dark code
# editor in Consolas with syntax colours, a taskbar -- plus a "glyph atlas" with the characters
# the test pretends to type into the editor's blank lines (same grid, same colour, so pasting a
# cell is pixel-identical to typing that character there).
#
# Output (24-bit BMP, bottom-up): desktop.bmp (1920x1080), atlas.bmp (N*CW x CH), meta.txt
#   meta.txt = "CW CH LH X0 Y0 COLS BLANK_FROM BLANK_LINES N" (all pixels)
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File gen_desktop.ps1 -OutDir <dir> -SampleDir <this dir>
# ASCII-only script (no BOM needed); the sample texts are read from UTF-8 files in -SampleDir.
param(
    [Parameter(Mandatory = $true)][string]$OutDir,
    [Parameter(Mandatory = $true)][string]$SampleDir
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

function Rgb([int]$r, [int]$g, [int]$b) { return [System.Drawing.Color]::FromArgb($r, $g, $b) }
function Brush($color) { return New-Object System.Drawing.SolidBrush $color }

$docText = Get-Content -LiteralPath (Join-Path $SampleDir 'sample_doc.txt') -Encoding UTF8
$codeText = Get-Content -LiteralPath (Join-Path $SampleDir 'sample_code.txt') -Encoding UTF8

$W = 1920; $H = 1080
$bmp = New-Object System.Drawing.Bitmap $W, $H, ([System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAlias
$g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::NearestNeighbor
$typographic = [System.Drawing.StringFormat]::GenericTypographic

# --- desktop background and taskbar ---
$g.Clear((Rgb 200 200 200))
$g.FillRectangle((Brush (Rgb 232 232 232)), 0, $H - 48, $W, 48)
$g.FillRectangle((Brush (Rgb 40 120 200)), 12, $H - 40, 32, 32)

# --- window A: white document with a title bar and proportional text ---
$g.FillRectangle((Brush (Rgb 246 246 246)), 120, 80, 980, 780)
$g.FillRectangle((Brush (Rgb 46 46 46)), 120, 80, 980, 44)
$fontTitle = New-Object System.Drawing.Font('Segoe UI', 10)
$fontDoc = New-Object System.Drawing.Font('Microsoft YaHei UI', 11)
$g.DrawString('notes - RabbitControl', $fontTitle, (Brush (Rgb 240 240 240)), 140, 90, $typographic)
$y = 150
$lineNo = 0
foreach ($line in $docText) {
    if ($lineNo -ge 30) { break }
    $g.DrawString($line, $fontDoc, (Brush (Rgb 30 30 30)), 150, $y, $typographic)
    $y += 23
    $lineNo++
}

# --- window B: dark code editor; every character sits on a fixed monospace grid ---
$CellW = 9; $CellH = 19; $LineH = 21; $X0 = 1190; $Y0 = 240; $Cols = 58; $BlankFrom = 5; $BlankLines = 4
$g.FillRectangle((Brush (Rgb 30 30 30)), 1160, 200, 640, 800)
$g.FillRectangle((Brush (Rgb 60 60 60)), 1160, 200, 640, 36)
$g.DrawString('main.rs - rabbitcontrol', $fontTitle, (Brush (Rgb 220 220 220)), 1176, 207, $typographic)
$fontCode = New-Object System.Drawing.Font('Consolas', 10.5)
$keyword = Rgb 86 156 214; $stype = Rgb 78 201 176; $plain = Rgb 212 212 212
$str = Rgb 206 145 120; $comment = Rgb 106 153 85; $number = Rgb 181 206 168
$keywords = @('pub', 'fn', 'let', 'if', 'else', 'return', 'match', 'struct', 'impl', 'for', 'in', 'use', 'mod', 'const', 'mut', 'self', 'crate', 'async', 'await', 'Some', 'None', 'Ok', 'Err', 'ref', 'move', 'where', 'trait', 'enum')
$types = @('i32', 'u32', 'u64', 'usize', 'bool', 'String', 'Vec', 'Result', 'Option', 'Error', 'Self', 'Duration')
$tokenRe = [regex]'(//.*$|"[^"]*"|[A-Za-z_][A-Za-z0-9_]*|[0-9]+|\s+|.)'
$script:atlasChars = New-Object System.Collections.Generic.List[string]
$rowIdx = 0
foreach ($line in $codeText) {
    if ($rowIdx -ge 35) { break }
    $docRow = $rowIdx
    if ($rowIdx -ge $BlankFrom) { $docRow = $rowIdx + $BlankLines }
    $col = 0
    foreach ($m in $tokenRe.Matches($line)) {
        $tok = $m.Value
        $color = $plain
        if ($tok.StartsWith('//')) { $color = $comment }
        elseif ($tok.StartsWith('"')) { $color = $str }
        elseif ($keywords -contains $tok) { $color = $keyword }
        elseif ($types -contains $tok) { $color = $stype }
        elseif ($tok -match '^[0-9]+$') { $color = $number }
        foreach ($glyph in $tok.ToCharArray()) {
            if ($col -ge $Cols) { break }
            if ($glyph -ne ' ') {
                $g.DrawString([string]$glyph, $fontCode, (Brush $color), ($X0 + $col * $CellW + 1), ($Y0 + $docRow * $LineH), $typographic)
            }
            $col++
        }
    }
    $rowIdx++
}

# --- glyph atlas: the characters that get "typed" on the blank lines, same grid, same color ---
$typed = ($codeText | Select-Object -Last 1)
$N = $typed.Length
$atlas = New-Object System.Drawing.Bitmap ($N * $CellW), $CellH, ([System.Drawing.Imaging.PixelFormat]::Format24bppRgb)
$ga = [System.Drawing.Graphics]::FromImage($atlas)
$ga.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAlias
$ga.Clear((Rgb 30 30 30))
for ($i = 0; $i -lt $N; $i++) {
    $ga.DrawString([string]$typed[$i], $fontCode, (Brush $plain), ($i * $CellW + 1), 0, $typographic)
}

$g.Dispose(); $ga.Dispose()
$bmp.Save((Join-Path $OutDir 'desktop.bmp'), [System.Drawing.Imaging.ImageFormat]::Bmp)
$atlas.Save((Join-Path $OutDir 'atlas.bmp'), [System.Drawing.Imaging.ImageFormat]::Bmp)
"$CellW $CellH $LineH $X0 $Y0 $Cols $BlankFrom $BlankLines $N" | Set-Content -LiteralPath (Join-Path $OutDir 'meta.txt') -Encoding ASCII
"desktop=$($bmp.Width)x$($bmp.Height) atlas=$($atlas.Width)x$($atlas.Height) glyphs=$N" 
