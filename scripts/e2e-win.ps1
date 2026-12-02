# Win32 UI automation and screenshot helper for scripts/e2e-visual.mjs.
param(
  [Parameter(Mandatory = $true, Position = 0)]
  [string]$Action,
  [Parameter(Position = 1)]
  [string]$Arg1 = "",
  [Parameter(Position = 2)]
  [string]$Arg2 = "",
  [Parameter(Position = 3)]
  [string]$Arg3 = "",
  [Parameter(Position = 4)]
  [string]$Arg4 = ""
)

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
using System.Text;
using System.Collections.Generic;

public static class E2EWin32 {
  public delegate bool EnumWindowsProc(IntPtr hwnd, IntPtr lParam);

  [StructLayout(LayoutKind.Sequential)]
  public struct RECT { public int Left, Top, Right, Bottom; }

  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr hWnd);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr hWnd, IntPtr hWndInsertAfter, int X, int Y, int cx, int cy, uint uFlags);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr hwnd, IntPtr hdcBlt, uint nFlags);
  [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr hWndParent, EnumWindowsProc lpEnumFunc, IntPtr lParam);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int X, int Y);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);

  public static IntPtr FindChildHwndByClass(IntPtr parent, string className) {
    IntPtr found = IntPtr.Zero;
    EnumChildWindows(parent, (child, _) => {
      var sb = new StringBuilder(256);
      GetClassName(child, sb, sb.Capacity);
      if (sb.ToString() == className) { found = child; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }

  public static RECT? FindChildRectByClass(IntPtr parent, string className) {
    var child = FindChildHwndByClass(parent, className);
    if (child == IntPtr.Zero) return null;
    RECT r;
    if (GetWindowRect(child, out r)) return r;
    return null;
  }

  public static List<Tuple<long, uint, string, RECT>> ListVisible() {
    var list = new List<Tuple<long, uint, string, RECT>>();
    EnumWindows((hwnd, _) => {
      if (!IsWindowVisible(hwnd)) return true;
      var sb = new StringBuilder(512);
      GetWindowText(hwnd, sb, sb.Capacity);
      var title = sb.ToString();
      if (string.IsNullOrWhiteSpace(title)) return true;
      RECT r;
      if (GetWindowRect(hwnd, out r) && (r.Right - r.Left) > 0 && (r.Bottom - r.Top) > 0) {
        uint pid;
        GetWindowThreadProcessId(hwnd, out pid);
        list.Add(Tuple.Create(hwnd.ToInt64(), pid, title, r));
      }
      return true;
    }, IntPtr.Zero);
    return list;
  }
}
"@

[void][E2EWin32]::SetProcessDPIAware()

function Find-Window([string]$selector) {
  $all = [E2EWin32]::ListVisible()
  if ($selector -match '^pid:(\d+):(.*)$') {
    $wantPid = [uint32]$Matches[1]
    $sub = $Matches[2]
    foreach ($w in $all) {
      if ($w.Item2 -eq $wantPid -and (-not $sub -or $w.Item3 -like "*$sub*")) { return $w }
    }
    return $null
  }
  foreach ($w in $all) {
    if ($w.Item3 -like "*$selector*") { return $w }
  }
  return $null
}

function Invoke-E2EAction([string]$act, [string]$a1, [string]$a2, [string]$a3, [string]$a4) {
  switch ($act) {
    "screen-size" {
      $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
      return "$($b.Width),$($b.Height)"
    }
    "move-cursor" {
      [void][E2EWin32]::SetCursorPos([int]$a1, [int]$a2)
      return "ok"
    }
    "hover-bottom" {
      $w = Find-Window $a1
      if (-not $w) { throw "Window not found: $a1" }
      $r = $w.Item4
      $cx = [int](($r.Left + $r.Right) / 2)
      $cy = [int]($r.Bottom - 10)
      $ok = [E2EWin32]::SetCursorPos($cx, $cy)
      if (-not $ok) {
        $child = [E2EWin32]::FindChildHwndByClass([IntPtr]$w.Item1, "CrimsonPlayerSurface")
        if ($child -ne [IntPtr]::Zero) {
          $lx = [int](($r.Right - $r.Left) / 2)
          $ly = [int](($r.Bottom - $r.Top) - 10)
          $lp = [IntPtr]((($ly -band 0xffff) -shl 16) -bor ($lx -band 0xffff))
          [void][E2EWin32]::PostMessage($child, 0x0200, [IntPtr]::Zero, $lp)
        }
      }
      return "ok"
    }
    "position-window" {
      $w = Find-Window $a1
      if (-not $w) { throw "Window not found: $a1" }
      $hwnd = [IntPtr]$w.Item1
      [void][E2EWin32]::SetWindowPos($hwnd, [IntPtr]::Zero, [int]$a2, [int]$a3, 0, 0, 0x0001 -bor 0x0040)
      [void][E2EWin32]::BringWindowToTop($hwnd)
      [void][E2EWin32]::SetForegroundWindow($hwnd)
      return "ok"
    }
    "focus-window" {
      $w = Find-Window $a1
      if (-not $w) { throw "Window not found: $a1" }
      $hwnd = [IntPtr]$w.Item1
      [void][E2EWin32]::BringWindowToTop($hwnd)
      [void][E2EWin32]::SetForegroundWindow($hwnd)
      return "ok"
    }
    "list-windows" {
      $lines = @()
      foreach ($w in [E2EWin32]::ListVisible()) {
        $lines += "$($w.Item1)|pid=$($w.Item2)|$($w.Item3)|$($w.Item4.Left),$($w.Item4.Top),$($w.Item4.Right - $w.Item4.Left),$($w.Item4.Bottom - $w.Item4.Top)"
      }
      return ($lines -join "`n")
    }
    "child-rect" {
      $w = Find-Window $a1
      if (-not $w) { throw "Window not found: $a1" }
      $r = [E2EWin32]::FindChildRectByClass([IntPtr]$w.Item1, $a2)
      if (-not $r) { throw "Child class '$a2' not found in '$a1'" }
      $pr = $w.Item4
      return "$($r.Left),$($r.Top),$($r.Right - $r.Left),$($r.Bottom - $r.Top)|$($pr.Right - $pr.Left),$($pr.Bottom - $pr.Top)"
    }
    "screenshot" {
      $outPath = $a1
      $dir = Split-Path -Parent $outPath
      if ($dir) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
      if ($a2) {
        $w = Find-Window $a2
        if (-not $w) { throw "Window not found for screenshot: $a2" }
        $r = $w.Item4
        $x = $r.Left; $y = $r.Top; $width = $r.Right - $r.Left; $height = $r.Bottom - $r.Top
        $bmp = New-Object System.Drawing.Bitmap($width, $height)
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        try {
          $g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size($width, $height)))
        } catch {
          $hdc = $g.GetHdc()
          [void][E2EWin32]::PrintWindow([IntPtr]$w.Item1, $hdc, 2)
          $g.ReleaseHdc($hdc)
        }
      } else {
        $b = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
        $x = $b.Left; $y = $b.Top; $width = $b.Width; $height = $b.Height
        $bmp = New-Object System.Drawing.Bitmap($width, $height)
        $g = [System.Drawing.Graphics]::FromImage($bmp)
        try {
          $g.CopyFromScreen($x, $y, 0, 0, (New-Object System.Drawing.Size($width, $height)))
        } catch {
          $g.Clear([System.Drawing.Color]::FromArgb(14, 13, 18))
          $wins = [E2EWin32]::ListVisible()
          [Array]::Reverse($wins)
          foreach ($w in $wins) {
            $wr = $w.Item4
            $ww = $wr.Right - $wr.Left; $wh = $wr.Bottom - $wr.Top
            if ($ww -le 0 -or $wh -le 0) { continue }
            $wb = New-Object System.Drawing.Bitmap($ww, $wh)
            $wg = [System.Drawing.Graphics]::FromImage($wb)
            $hdc = $wg.GetHdc()
            [void][E2EWin32]::PrintWindow([IntPtr]$w.Item1, $hdc, 2)
            $wg.ReleaseHdc($hdc)
            $wg.Dispose()
            $g.DrawImage($wb, $wr.Left - $x, $wr.Top - $y)
            $wb.Dispose()
          }
        }
      }
      $bmp.Save($outPath, [System.Drawing.Imaging.ImageFormat]::Png)
      $g.Dispose()
      $bmp.Dispose()
      return "$width,$height"
    }
    "analyze-band" {
      $bmp = New-Object System.Drawing.Bitmap($a1)
      $y0 = [Math]::Max(0, [int]([double]$a2 * $bmp.Height))
      $y1 = [Math]::Min($bmp.Height - 1, [int]([double]$a3 * $bmp.Height))
      $stepX = [Math]::Max(1, [int]($bmp.Width / 48))
      $stepY = [Math]::Max(1, [int](($y1 - $y0 + 1) / 16))
      $sumR = 0.0; $sumG = 0.0; $sumB = 0.0; $sumLum = 0.0; $sumLum2 = 0.0; $n = 0; $nonDark = 0
      for ($y = $y0; $y -le $y1; $y += $stepY) {
        for ($x = 0; $x -lt $bmp.Width; $x += $stepX) {
          $c = $bmp.GetPixel($x, $y)
          $lum = 0.299 * $c.R + 0.587 * $c.G + 0.114 * $c.B
          $sumR += $c.R; $sumG += $c.G; $sumB += $c.B
          $sumLum += $lum; $sumLum2 += $lum * $lum
          if ($lum -gt 35) { $nonDark++ }
          $n++
        }
      }
      $bmp.Dispose()
      $meanLum = $sumLum / [Math]::Max(1, $n)
      $varLum = ($sumLum2 / [Math]::Max(1, $n)) - ($meanLum * $meanLum)
      $pctNonDark = ($nonDark * 100.0) / [Math]::Max(1, $n)
      return ("{0:F1},{1:F1},{2:F1},{3:F1},{4:F1}" -f ($sumR / $n), ($sumG / $n), ($sumB / $n), [Math]::Max(0, $varLum), $pctNonDark)
    }
    default {
      throw "Unknown action: $act"
    }
  }
}

if ($Action -eq "server") {
  [Console]::Out.WriteLine("READY")
  [Console]::Out.Flush()
  while ($null -ne ($line = [Console]::In.ReadLine())) {
    if (-not $line) { continue }
    $req = $line | ConvertFrom-Json
    $a = $req.args
    try {
      $res = Invoke-E2EAction $req.action ($a[0]) ($a[1]) ($a[2]) ($a[3])
      [Console]::Out.WriteLine((@{ ok = $true; result = $res } | ConvertTo-Json -Compress))
    } catch {
      [Console]::Out.WriteLine((@{ ok = $false; error = $_.Exception.Message } | ConvertTo-Json -Compress))
    }
    [Console]::Out.Flush()
  }
} else {
  Write-Output (Invoke-E2EAction $Action $Arg1 $Arg2 $Arg3 $Arg4)
}
