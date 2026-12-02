# Displays a high-contrast colorful test pattern window for E2E screen/window capture tests.
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

[System.Windows.Forms.Application]::EnableVisualStyles()

$form = New-Object System.Windows.Forms.Form
$form.Text = "Crimson E2E Target"
$form.Width = 960
$form.Height = 540
$form.StartPosition = [System.Windows.Forms.FormStartPosition]::Manual
$form.Location = New-Object System.Drawing.Point(40, 40)
$form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::FixedSingle
$form.BackColor = [System.Drawing.Color]::FromArgb(18, 16, 22)

$form.Add_Paint({
  param($sender, $e)
  $g = $e.Graphics
  $w = $form.ClientSize.Width
  $h = $form.ClientSize.Height
  $colors = @(
    [System.Drawing.Color]::FromArgb(229, 57, 53),
    [System.Drawing.Color]::FromArgb(30, 136, 229),
    [System.Drawing.Color]::FromArgb(67, 160, 71),
    [System.Drawing.Color]::FromArgb(251, 192, 45),
    [System.Drawing.Color]::FromArgb(142, 36, 170),
    [System.Drawing.Color]::FromArgb(0, 172, 193)
  )
  $barW = [int][Math]::Ceiling($w / $colors.Length)
  for ($i = 0; $i -lt $colors.Length; $i++) {
    $brush = New-Object System.Drawing.SolidBrush($colors[$i])
    $g.FillRectangle($brush, $i * $barW, 0, $barW, $h)
    $brush.Dispose()
  }
  $bannerBg = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(210, 16, 14, 20))
  $g.FillRectangle($bannerBg, [int]($w * 0.15), [int]($h * 0.34), [int]($w * 0.70), [int]($h * 0.32))
  $bannerBg.Dispose()

  $font = New-Object System.Drawing.Font("Segoe UI", 28, [System.Drawing.FontStyle]::Bold)
  $sf = New-Object System.Drawing.StringFormat
  $sf.Alignment = [System.Drawing.StringAlignment]::Center
  $sf.LineAlignment = [System.Drawing.StringAlignment]::Center
  $white = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::White)
  $rect = New-Object System.Drawing.RectangleF(0, 0, $w, $h)
  $g.DrawString("CRIMSON E2E VIDEO OK", $font, $white, $rect, $sf)
  $white.Dispose()
  $sf.Dispose()
  $font.Dispose()
})

$form.Add_Shown({
  [Console]::Out.WriteLine("HWND=$($form.Handle.ToInt64())")
  [Console]::Out.Flush()
})

[System.Windows.Forms.Application]::Run($form)
