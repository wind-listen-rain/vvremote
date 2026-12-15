# Used by the vvremote installer and uninstaller (packaging/windows/installer.nsi).
# ASCII only on purpose: Windows PowerShell 5.1 reads files without a BOM in the ANSI code page.
#
# Finds processes whose EXECUTABLE PATH is inside the install folder ($env:VV_INSTDIR) and stops them.
# It never looks at process names alone, so a Sunshine or Moonlight that the user installed
# somewhere else is never touched.
#
#   -Mode detect : list our processes; exit 10 if any are running, 0 if none.
#   -Mode stop   : 1) ask every one of them that has a main window to close (same as clicking X;
#                     vvremote then stops its own Sunshine/Moonlight, Moonlight ends the stream);
#                  2) wait up to 8 seconds;
#                  3) force-stop whatever is still running under the folder (Sunshine has no window,
#                     vvremote itself also ends it by force today);
#                  exit 0 when nothing is left, 11 if something is still running after 10 more seconds.
# Any other exit code (for example PowerShell refusing to run the script) means "could not check".
#
# Must run in 64-bit PowerShell: a 32-bit process cannot read the path of a 64-bit process.
# The installer starts it as %WINDIR%\sysnative\WindowsPowerShell\v1.0\powershell.exe.
# $env:VV_SELF_PID is the installer's own process id; it is never stopped.

param(
    [ValidateSet('detect', 'stop')]
    [string]$Mode = 'stop'
)

$ErrorActionPreference = 'SilentlyContinue'

$dir = $env:VV_INSTDIR
if ([string]::IsNullOrWhiteSpace($dir)) { exit 3 }
try { $dir = [System.IO.Path]::GetFullPath($dir) } catch { exit 3 }
$dir = $dir.TrimEnd('\') + '\'
$selfPid = 0
[void][int]::TryParse("$env:VV_SELF_PID", [ref]$selfPid)

function Test-Ours([string]$path, [int]$id) {
    if (-not $path) { return $false }
    if ($id -eq $selfPid -or $id -eq $PID) { return $false }
    return $path.StartsWith($dir, [System.StringComparison]::OrdinalIgnoreCase)
}

function Get-Ours {
    $found = @{}
    foreach ($p in Get-Process) {
        $path = $null
        try { $path = $p.Path } catch { }
        if (Test-Ours $path $p.Id) { $found[$p.Id] = $p }
    }
    # Second source (WMI) for processes whose path Get-Process could not read.
    try {
        foreach ($w in Get-CimInstance -ClassName Win32_Process -ErrorAction Stop) {
            $id = [int]$w.ProcessId
            if (-not $found.ContainsKey($id) -and (Test-Ours $w.ExecutablePath $id)) {
                $p = Get-Process -Id $id
                if ($p) { $found[$id] = $p }
            }
        }
    } catch { }
    return @($found.Values)
}

$procs = @(Get-Ours)
foreach ($p in $procs) {
    Write-Output ("running: {0} (pid {1})" -f $p.ProcessName, $p.Id)
}

if ($Mode -eq 'detect') {
    if ($procs.Count -gt 0) { exit 10 } else { exit 0 }
}
if ($procs.Count -eq 0) { exit 0 }

# 1) Polite close.
$asked = @()
foreach ($p in $procs) {
    if ($p.MainWindowHandle -ne [IntPtr]::Zero) {
        if ($p.CloseMainWindow()) {
            Write-Output ("asked to close: {0} (pid {1})" -f $p.ProcessName, $p.Id)
            $asked += $p
        }
    }
}

# 2) Wait for them (vvremote may show "are you sure" while a session is active; then it is forced below).
if ($asked.Count -gt 0) {
    $deadline = [DateTime]::UtcNow.AddSeconds(8)
    while ([DateTime]::UtcNow -lt $deadline) {
        $alive = @($asked | Where-Object { $_.Refresh(); -not $_.HasExited })
        if ($alive.Count -eq 0) { break }
        Start-Sleep -Milliseconds 400
    }
}

# 3) Force-stop the rest, then wait until nothing under the folder is running.
foreach ($p in @(Get-Ours)) {
    Write-Output ("force-stopping: {0} (pid {1})" -f $p.ProcessName, $p.Id)
    Stop-Process -Id $p.Id -Force
}
$deadline = [DateTime]::UtcNow.AddSeconds(10)
while ($true) {
    $left = @(Get-Ours)
    if ($left.Count -eq 0) { exit 0 }
    if ([DateTime]::UtcNow -ge $deadline) { break }
    Start-Sleep -Milliseconds 500
}
foreach ($p in $left) {
    Write-Output ("still running: {0} (pid {1})" -f $p.ProcessName, $p.Id)
}
exit 11
