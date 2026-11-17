<#
.SYNOPSIS
  Time-to-on-disk benchmark: rivet-cli vs curl (and aria2c if installed) on the
  same file, same machine.

.DESCRIPTION
  Local mode (default) starts rivet-testserver on 127.0.0.1 and serves
  generated data. This measures client overhead plus the disk path, not your
  internet line. Loopback TCP on Windows behaves very differently from a real
  link, so treat these numbers as a client-overhead check, not a speed claim.

  Remote mode (-Url) downloads a real file. Then the server or your line is
  usually the bottleneck, and no client can beat that.

.EXAMPLE
  pwsh bench\bench.ps1                         # local, 1 GiB, 3 runs
  pwsh bench\bench.ps1 -Size 2G -Runs 5
  pwsh bench\bench.ps1 -Url https://example.com/big.iso -Runs 2
#>
param(
    [string]$Url = "",
    [string]$Size = "1G",
    [int]$Runs = 3,
    [int]$Port = 8787,
    [string]$Out = "$PSScriptRoot\out"
)
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
$cli = Join-Path $root "dist\lite\rivet-cli.exe"
$srvExe = Join-Path $root "target\release\rivet-testserver.exe"
if (-not (Test-Path $cli)) { throw "Build first: cargo xtask dist" }

$srv = $null
if (-not $Url) {
    if (-not (Test-Path $srvExe)) { & cargo build -q --release -p rivet-testserver }
    $srv = Start-Process -PassThru -WindowStyle Hidden $srvExe -ArgumentList "--port", $Port, "--size", $Size
    Start-Sleep -Milliseconds 400
    $Url = "http://127.0.0.1:$Port/file.bin"
}

$tools = [ordered]@{
    "curl"                   = { param($d) & curl.exe -s -f -o "$d\file.bin" $Url }
    "rivet-cli"              = { param($d) & $cli $Url --dest $d -s }
    "rivet-cli --recv-buffer 4096" = { param($d) & $cli $Url --dest $d -s --recv-buffer 4096 }
}
if (Get-Command aria2c -ErrorAction SilentlyContinue) {
    $tools["aria2c -x1"] = { param($d) & aria2c -q -x1 -d $d -o file.bin $Url }
}

$results = @()
try {
    foreach ($name in $tools.Keys) {
        $times = @()
        for ($i = 1; $i -le $Runs; $i++) {
            $d = Join-Path $Out "run"
            Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
            New-Item -ItemType Directory -Force $d | Out-Null
            $t = Measure-Command { & $tools[$name] $d }
            if ($LASTEXITCODE -ne 0) { throw "$name failed with exit code $LASTEXITCODE" }
            $bytes = (Get-Item "$d\file.bin").Length
            $times += $t.TotalSeconds
        }
        $sorted = $times | Sort-Object
        $median = $sorted[[math]::Floor($sorted.Count / 2)]
        $results += [pscustomobject]@{
            Tool       = $name
            "Median s" = [math]::Round($median, 2)
            "MiB/s"    = [math]::Round($bytes / 1MB / $median, 0)
            Runs       = ($times | ForEach-Object { "{0:N2}" -f $_ }) -join " "
        }
    }
}
finally {
    if ($srv) { Stop-Process -Id $srv.Id -ErrorAction SilentlyContinue }
    Remove-Item -Recurse -Force (Join-Path $Out "run") -ErrorAction SilentlyContinue
}
"Source: $Url  ($([math]::Round($bytes / 1MB)) MiB, $Runs runs each, time-to-on-disk)"
$results | Format-Table -AutoSize
