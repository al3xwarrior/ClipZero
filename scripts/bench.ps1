# Benchmarks the recording pipeline: runs `clipzero-record` (full session:
# capture, hardware encode, system audio, replay buffer), samples GPU engine
# utilisation of the process, then validates the output with ffprobe.
#
#   .\scripts\bench.ps1 -Seconds 30 -Fps 60 [-Height 1080] [-Load]
#
# -Load opens an animated 60 fps ffplay window so the capture sees constant
# change (an idle desktop produces few new frames). For real numbers, run it
# while a game is in the foreground instead.
param(
    [int]$Seconds = 30,
    [int]$Fps = 60,
    [int]$Height = 0,
    [int]$BitrateMbps = 20,
    [switch]$Load
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$exe = Join-Path $root 'target\release\clipzero-record.exe'
$outDir = Join-Path $root 'target\bench'
New-Item -ItemType Directory -Force $outDir | Out-Null
$out = Join-Path $outDir "bench_${Seconds}s_${Fps}fps.mp4"
$log = Join-Path $outDir 'bench.log'

$loader = $null
if ($Load) {
    $loader = Start-Process ffplay -PassThru -WindowStyle Normal -ArgumentList '-hide_banner -loglevel error -f lavfi -i testsrc2=size=1920x1080:rate=60 -x 1600 -y 900 -window_title ClipZeroLoad'
    Start-Sleep -Seconds 2
}

$recArgs = @('--seconds', $Seconds, '--fps', $Fps, '--bitrate-mbps', $BitrateMbps, '--out', $out)
if ($Height -gt 0) { $recArgs += @('--height', $Height) }
$proc = Start-Process $exe -ArgumentList $recArgs -PassThru -NoNewWindow -RedirectStandardOutput $log
$null = $proc.Handle  # Windows PowerShell only reports ExitCode if the handle was opened

# GPU engine counters are per process; give it a moment to create its device.
Start-Sleep -Seconds 2
$engines = @{}
while (-not $proc.HasExited) {
    try {
        $s = Get-Counter "\GPU Engine(pid_$($proc.Id)_*)\Utilization Percentage" -ErrorAction Stop
        foreach ($c in $s.CounterSamples) {
            $type = ($c.InstanceName -split 'engtype_')[1]
            if (-not $engines[$type]) { $engines[$type] = @() }
            $engines[$type] += $c.CookedValue
        }
    } catch { Start-Sleep -Milliseconds 500 }
}
if ($loader) { Stop-Process -Id $loader.Id -ErrorAction SilentlyContinue }

Get-Content $log
if ($proc.ExitCode -ne 0) { throw "clipzero exited with $($proc.ExitCode)" }

"`nGPU engine utilisation of the ClipZero process (avg / max %):"
foreach ($k in $engines.Keys | Sort-Object) {
    $v = $engines[$k] | Measure-Object -Average -Maximum
    if ($v.Maximum -gt 0) { '  {0,-14} {1,6:N2} / {2,6:N2}' -f $k, $v.Average, $v.Maximum }
}

"`nffprobe:"
& ffprobe -v error -select_streams v:0 -count_frames -show_entries stream=codec_name,width,height,r_frame_rate,nb_read_frames,duration -of compact=p=0 $out
$errors = & ffmpeg -v error -i $out -f null - 2>&1
if ($errors) { "decode errors:"; $errors } else { "decode: clean" }
