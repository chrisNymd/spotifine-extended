# Windows playback benchmark (PowerShell 7). Test one player at a time.
# Play the same track unmuted in each maximized app with the album page and
# Now Playing open. Run the matching command once with the cover visible,
# then once with Canvas playing. Refocus the player during the warm-up.
#   ./dev/measure-ram.ps1 -App Spotify
#   ./dev/measure-ram.ps1 -App Spotifine
# Add -Verbose for the process count and private bytes in RAM at each sample.
[CmdletBinding()]
param(
  [Parameter(Mandatory)][ValidateSet('Spotify', 'Spotifine')][string]$App,
  [ValidateRange(0, 600)][int]$WarmupSeconds = 10,
  [ValidateRange(1, 3600)][int]$Samples = 30
)

$ErrorActionPreference = 'Stop'
$roots = @(Get-Process -Name $App | Where-Object { $_.MainWindowHandle -ne 0 })
if ($roots.Count -ne 1) { throw "Expected one open $App window." }
$root = $roots[0]
$version = $root.ProductVersion
Start-Sleep -Seconds $WarmupSeconds
$clock = [Diagnostics.Stopwatch]::StartNew()
$values = for ($i = 0; $i -lt $Samples; $i++) {
  $delay = ($i + 1) * 1000 - $clock.ElapsedMilliseconds
  if ($delay -le 0) { throw 'Missed a sample. Repeat the run.' }
  Start-Sleep -Milliseconds $delay

  # Rebuild the tree each time, including helpers created during playback.
  # Private working set counts resident pages without double-counting shared RAM.
  $all = Get-CimInstance Win32_PerfRawData_PerfProc_Process -Property IDProcess,CreatingProcessID,WorkingSetPrivate -Verbose:$false
  $tree = @{}
  $tree[$root.Id] = $all.Where({ $_.IDProcess -eq $root.Id }, 'First')[0]
  if ($root.HasExited -or !$tree[$root.Id]) { throw "$App exited or its counters are unavailable." }
  do {
    $previous = $tree.Count
    foreach ($p in $all) {
      if ($tree.ContainsKey([int]$p.CreatingProcessID)) { $tree[[int]$p.IDProcess] = $p }
    }
  } while ($tree.Count -gt $previous)
  $measurement = $tree.Values | Measure-Object WorkingSetPrivate -Sum
  if ($measurement.Count -ne $tree.Count) { throw 'Incomplete memory counters. Repeat the run.' }
  $bytes = $measurement.Sum
  Write-Verbose "$($i + 1) - $($tree.Count) processes, $bytes bytes"
  $bytes / 1MB
}

$sorted = @($values | Sort-Object)
$middle = [int][Math]::Floor($Samples / 2)
[pscustomobject]@{
  App = $App
  Version = $version
  Samples = $Samples
  MedianMiB = ($sorted[$middle] + $sorted[$Samples - 1 - $middle]) / 2
  MinMiB = $sorted[0]
  MaxMiB = $sorted[-1]
}
