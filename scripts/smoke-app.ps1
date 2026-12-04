# End-to-end smoke test of the background app, with ffplay standing in for a game.
#
#   .\scripts\smoke-app.ps1
#
# Temporarily replaces %APPDATA%\ClipZero\settings.json (restored afterwards),
# registers ffplay.exe as a custom game, plays a flash/beep test video, resizes
# its window mid-recording, presses F8, opens the main window through a second
# launch and checks (via UI Automation) that it shows the recording and the saved
# clip, closes the "game" and exits the app. Needs FFmpeg (ffplay/ffprobe) on PATH.
param([int]$Seconds = 14)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$exe = Join-Path $root 'target\release\clipzero.exe'
$work = Join-Path $root 'target\smoke'
$clips = Join-Path $work 'clips'
$cfgDir = Join-Path $env:APPDATA 'ClipZero'
$cfg = Join-Path $cfgDir 'settings.json'
$log = Join-Path $cfgDir 'clipzero.log'
# A running game would be detected and recorded instead of the stand-in.
$known = (Get-Content (Join-Path $root 'src\games.json') -Raw | ConvertFrom-Json) | ForEach-Object { [IO.Path]::GetFileNameWithoutExtension($_.exe) }
$running = Get-Process | Where-Object { $known -contains $_.ProcessName } | Select-Object -ExpandProperty ProcessName -Unique
if ($running) { throw "a game is running ($($running -join ', ')); close it first, or ClipZero would record it" }
New-Item -ItemType Directory -Force $work, $cfgDir | Out-Null
Remove-Item -Recurse -Force $clips -ErrorAction SilentlyContinue

Add-Type -Name U -Namespace W -MemberDefinition @'
[DllImport("user32.dll")] public static extern System.IntPtr FindWindow(string c, string t);
[DllImport("user32.dll")] public static extern bool PostMessage(System.IntPtr h, uint m, System.IntPtr w, System.IntPtr l);
[DllImport("user32.dll")] public static extern bool MoveWindow(System.IntPtr h, int x, int y, int w, int hgt, bool r);
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(System.IntPtr h);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, System.UIntPtr extra);
'@

$src = Join-Path $work 'sync_src.mp4'
if (-not (Test-Path $src)) {
    & ffmpeg -v error -y -f lavfi -i "color=c=black:s=1280x720:r=60,drawbox=c=white:t=fill:enable='lt(mod(t,1),0.1)'" `
        -f lavfi -i "sine=f=1000:r=48000,volume=volume=0:enable='gte(mod(t,1),0.1)'" -t 60 -c:v libx264 -pix_fmt yuv420p -c:a aac $src
}

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
# Names of all accessible elements in the app's windows.
function UiNames($procId) {
    $pc = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ProcessIdProperty, $procId)
    foreach ($t in [Windows.Automation.AutomationElement]::RootElement.FindAll([Windows.Automation.TreeScope]::Children, $pc)) {
        foreach ($e in $t.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition)) { $e.Current.Name }
    }
}

$backup = if (Test-Path $cfg) { Get-Content $cfg -Raw } else { $null }
$logStart = if (Test-Path $log) { (Get-Item $log).Length } else { 0 }
@{
    replay_seconds = 10
    clips_dir      = $clips
    hotkey         = 'F8'
    custom_games   = @(@{ name = 'Smoke Test'; exe = 'ffplay.exe' })
} | ConvertTo-Json | Set-Content $cfg -Encoding utf8

$app = $null; $game = $null
try {
    # As started by autostart: no window.
    $app = Start-Process $exe -PassThru -ArgumentList '--background'
    Start-Sleep 2
    $game = Start-Process ffplay -PassThru -ArgumentList "-hide_banner -loglevel error -x 1280 -y 720 -left 100 -top 100 `"$src`""
    Start-Sleep 2
    [W.U]::SetForegroundWindow($game.MainWindowHandle) | Out-Null
    Start-Sleep 4
    'resizing game window to 960x540'
    [W.U]::MoveWindow($game.MainWindowHandle, 150, 150, 960, 540, $true) | Out-Null
    Start-Sleep ($Seconds - 6)
    'pressing F8'
    [W.U]::keybd_event(0x77, 0, 0, [UIntPtr]::Zero); [W.U]::keybd_event(0x77, 0, 2, [UIntPtr]::Zero)
    Start-Sleep 2
    & ffmpeg -v error -y -f gdigrab -i desktop -frames:v 1 (Join-Path $work 'notification.png')
    Start-Sleep 1
    'launching a second instance: it exits and the running app opens its window'
    $second = Start-Process $exe -PassThru
    if (-not $second.WaitForExit(5000)) { throw 'second instance did not exit' }
    Start-Sleep 3
    $names = UiNames $app.Id
    if (-not ($names -like 'Recording*Smoke Test')) { throw 'window does not show the recording' }
    if (-not ($names -like 'Smoke Test, 0:1*')) { throw 'window does not list the saved clip' }
    'window shows the recording and the saved clip'
    'closing game'
    Stop-Process -Id $game.Id; $game = $null
    Start-Sleep 2
    if (-not ((UiNames $app.Id) -contains 'Not recording')) { throw 'window still shows recording after the game exited' }
    'window shows "Not recording"'
    'exiting app'
    $hwnd = [W.U]::FindWindow('ClipZero.Background', 'ClipZero')  # PowerShell turns $null into "" here
    [W.U]::PostMessage($hwnd, 0x111, [IntPtr]16, [IntPtr]::Zero) | Out-Null  # WM_COMMAND, ID_EXIT
    if (-not $app.WaitForExit(10000)) { throw 'app did not exit' }
    $app = $null
} finally {
    if ($game) { Stop-Process -Id $game.Id -ErrorAction SilentlyContinue }
    if ($app) { Stop-Process -Id $app.Id -ErrorAction SilentlyContinue }
    if ($null -ne $backup) { Set-Content $cfg $backup -Encoding utf8 -NoNewline } else { Remove-Item $cfg }
}

"`n--- log ---"
$fs = [IO.File]::Open($log, 'Open', 'Read', 'ReadWrite'); $fs.Seek($logStart, 'Begin') | Out-Null
(New-Object IO.StreamReader $fs).ReadToEnd(); $fs.Close()

"--- clips ---"
$files = Get-ChildItem $clips -Recurse -Filter *.mp4
if (-not $files) { throw 'no clip was saved' }
foreach ($f in $files) {
    $f.FullName
    & ffprobe -v error -show_entries stream=codec_type,codec_name,width,height,duration -of compact=p=0 $f.FullName
    $errors = & ffmpeg -v error -i $f.FullName -map 0 -f null - 2>&1
    if ($errors) { "decode errors:"; $errors } else { "decode: clean" }
}
