# Generates assets/replayrack.png (256 px), assets/replayrack-64.png (window icon) and assets/replayrack.ico (16/32/48/256).
# Usage: powershell -File scripts/gen-icon.ps1
Add-Type -AssemblyName System.Drawing
$root = Split-Path -Parent $PSScriptRoot
$assets = Join-Path $root 'assets'
New-Item -ItemType Directory -Force $assets | Out-Null

function New-Glyph([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap $size, $size, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.Clear([System.Drawing.Color]::Transparent)
    $s = $size / 256.0
    function Rect($x, $y, $w, $h) { New-Object System.Drawing.RectangleF ([single]($x * $s)), ([single]($y * $s)), ([single]($w * $s)), ([single]($h * $s)) }
    function Round($r, $rad) {
        $p = New-Object System.Drawing.Drawing2D.GraphicsPath
        $d = [single]($rad * $s * 2)
        $p.AddArc($r.X, $r.Y, $d, $d, 180, 90)
        $p.AddArc($r.Right - $d, $r.Y, $d, $d, 270, 90)
        $p.AddArc($r.Right - $d, $r.Bottom - $d, $d, $d, 0, 90)
        $p.AddArc($r.X, $r.Bottom - $d, $d, $d, 90, 90)
        $p.CloseFigure()
        $p
    }
    $bg = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 24, 32, 48))
    $g.FillPath($bg, (Round (Rect 8 8 240 240) 48))
    # Rack board.
    $wood = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 255, 112, 67))
    $g.FillPath($wood, (Round (Rect 36 188 184 20) 6))
    # Three clips (film frames) of different heights standing on the shelf.
    $cols = @([System.Drawing.Color]::FromArgb(255, 240, 244, 250), [System.Drawing.Color]::FromArgb(255, 255, 183, 77), [System.Drawing.Color]::FromArgb(255, 240, 244, 250))
    $xs = 44, 104, 164; $hs = 110, 140, 90
    for ($i = 0; $i -lt 3; $i++) {
        $h = $hs[$i]
        $b = New-Object System.Drawing.SolidBrush $cols[$i]
        $g.FillPath($b, (Round (Rect $xs[$i] (184 - $h) 48 $h) 8))
        # Play triangle.
        $tri = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 24, 32, 48))
        $cx = $xs[$i] + 24; $cy = 184 - $h / 2
        $pts = @(
            (New-Object System.Drawing.PointF ([single](($cx - 9) * $s)), ([single](($cy - 14) * $s))),
            (New-Object System.Drawing.PointF ([single](($cx + 13) * $s)), ([single]($cy * $s))),
            (New-Object System.Drawing.PointF ([single](($cx - 9) * $s)), ([single](($cy + 14) * $s)))
        )
        $g.FillPolygon($tri, [System.Drawing.PointF[]]$pts)
    }
    $g.Dispose()
    $bmp
}

function Png-Bytes($bmp) {
    $ms = New-Object System.IO.MemoryStream
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    , $ms.ToArray()
}

$sizes = 16, 32, 48, 256
$images = @()
foreach ($sz in $sizes) { $images += , (Png-Bytes (New-Glyph $sz)) }
[System.IO.File]::WriteAllBytes((Join-Path $assets 'replayrack.png'), $images[3])
[System.IO.File]::WriteAllBytes((Join-Path $assets 'replayrack-64.png'), (Png-Bytes (New-Glyph 64)))

$out = New-Object System.IO.MemoryStream
$w = New-Object System.IO.BinaryWriter $out
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $dim = if ($sizes[$i] -ge 256) { 0 } else { $sizes[$i] }
    $w.Write([byte]$dim); $w.Write([byte]$dim); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([uint16]1); $w.Write([uint16]32)
    $w.Write([uint32]$images[$i].Length); $w.Write([uint32]$offset)
    $offset += $images[$i].Length
}
foreach ($img in $images) { $w.Write($img) }
$w.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $assets 'replayrack.ico'), $out.ToArray())
