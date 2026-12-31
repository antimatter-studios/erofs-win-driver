# erofs-failed-dismount.ps1 -- a harness op: the exit code of `erofs mount`
# when the --scratch-* policy fails at dismount (#62).
#
# Each case mounts its own copy of the image, stages one file, breaks what
# the policy needs while the volume is mounted, and unmounts with Ctrl-C. The
# paths are good at mount time, so only the dismount can report the failure.
# Two cases break nothing and must exit 0: without them, a driver whose exit
# code is never 0 would pass.
param(
    [Parameter(Mandatory=$true)] [string]$Binary,
    [Parameter(Mandatory=$true)] [string]$Image,
    [Parameter(Mandatory=$true)] [string]$Drive,
    [Parameter(Mandatory=$true)] [string]$WorkDir,
    [int]$ReadyTimeoutSeconds = 30,
    [int]$DismountTimeoutSeconds = 30
)

$ErrorActionPreference = 'Stop'
$root = "${Drive}:\"
if (Test-Path -LiteralPath $WorkDir) { Remove-Item -Recurse -Force -LiteralPath $WorkDir }

# As in erofs-sidecar-dismount.ps1: undo an inherited "ignore Ctrl-C".
Add-Type -Namespace Win32 -Name CtrlC -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
'@
[Win32.CtrlC]::SetConsoleCtrlHandler([IntPtr]::Zero, $false) | Out-Null

$cases = @(
    @{ Name = 'sidecar-written';       Option = '--scratch-sidecar'; Break = 'nothing'; Fails = $false },
    @{ Name = 'rebuild-written';       Option = '--scratch-rebuild'; Break = 'nothing'; Fails = $false },
    @{ Name = 'sidecar-not-writable';  Option = '--scratch-sidecar'; Break = 'output';  Fails = $true },
    @{ Name = 'rebuild-not-writable';  Option = '--scratch-rebuild'; Break = 'output';  Fails = $true },
    @{ Name = 'image-not-reopenable';  Option = '--scratch-rebuild'; Break = 'image';   Fails = $true }
)

function Invoke-Case($case) {
    $dir = Join-Path $WorkDir $case.Name
    $outDir = Join-Path $dir 'out'
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    $store = Join-Path $dir 'store'
    New-Item -ItemType Directory -Force -Path $store | Out-Null
    $copy = Join-Path $store 'volume.img'
    Copy-Item -LiteralPath $Image -Destination $copy
    $via = $null
    $mount = $copy
    if ($case.Break -eq 'image') {
        # winfsp-fs-skeleton v0.3 opens a mounted image without
        # FILE_SHARE_DELETE, so the open file cannot be renamed or deleted.
        # Mount it through a junction and remove the junction instead: the
        # path the driver reopens no longer resolves while the file stays open.
        $via = Join-Path $dir 'via'
        New-Item -ItemType Junction -Path $via -Target $store | Out-Null
        $mount = Join-Path $via 'volume.img'
    }
    $output = Join-Path $outDir 'output'
    $stdout = Join-Path $dir 'stdout.txt'
    $stderr = Join-Path $dir 'stderr.txt'
    if ([IO.Directory]::Exists($root)) { throw "$root is already in use" }

    # cmd.exe redirects; it also gets the Ctrl-C, so its exit code is its own
    # and the driver's is read from the driver's process.
    $line = "/d /s /c `"`"$Binary`" mount `"$mount`" --drive ${Drive}: $($case.Option) `"$output`" >`"$stdout`" 2>`"$stderr`"`""
    $cmd = Start-Process -FilePath 'cmd.exe' -ArgumentList $line -WindowStyle Hidden -PassThru
    $null = $cmd.Handle
    try {
        $deadline = (Get-Date).AddSeconds($ReadyTimeoutSeconds)
        while (-not ([IO.File]::Exists("${root}test.txt"))) {
            if ($cmd.HasExited) { throw "the mount exited before it was ready: $(Get-Content -Raw -LiteralPath $stderr)" }
            if ((Get-Date) -gt $deadline) { throw "$root did not appear within ${ReadyTimeoutSeconds}s" }
            Start-Sleep -Milliseconds 250
        }
        $name = [IO.Path]::GetFileName($Binary)
        $child = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($cmd.Id)" | Where-Object { $_.Name -eq $name })
        if ($child.Count -ne 1) { throw "found $($child.Count) $name processes under cmd.exe, want 1" }
        $driver = Get-Process -Id $child[0].ProcessId
        $null = $driver.Handle   # keeps ExitCode readable once it has exited

        [IO.File]::WriteAllText("${root}added.txt", "staged`n")
        switch ($case.Break) {
            'output' { Remove-Item -Force -Recurse -LiteralPath $outDir }
            'image'  {
                & cmd.exe /d /c rmdir "$via"
                if ($LASTEXITCODE -ne 0) { throw "the junction at $via could not be removed" }
            }
        }

        $sender = Join-Path $PSScriptRoot 'send-ctrl-c.ps1'
        $sent = Start-Process -FilePath 'powershell.exe' -PassThru -Wait -WindowStyle Hidden -ArgumentList `
            "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$sender`" -ProcessId $($cmd.Id)"
        if ($sent.ExitCode -ne 0) { throw "Ctrl-C was not delivered (send-ctrl-c.ps1 exit $($sent.ExitCode))" }
        if (-not $driver.WaitForExit($DismountTimeoutSeconds * 1000)) {
            throw "the mount did not exit within ${DismountTimeoutSeconds}s of Ctrl-C"
        }
        $code = $driver.ExitCode
        if ($null -eq $code) { throw "the driver's exit code could not be read" }
        $null = $cmd.WaitForExit(5000)
        $said = [string](Get-Content -Raw -LiteralPath $stderr)
        if ($case.Fails) {
            # 1 is the driver's own error; a crash or a kill is another code.
            if ($code -ne 1) { throw "the staged file was lost and the mount exited $code, want 1; stderr: $said" }
            if (-not $said.Contains($case.Option)) { throw "stderr does not name $($case.Option): $said" }
        } else {
            if ($code -ne 0) { throw "the mount exited $code, want 0; stderr: $said" }
            if (-not (Test-Path -LiteralPath $output)) { throw "the dismount wrote nothing at $output" }
        }
        Write-Output "ok $($case.Name): exit $code"
    } finally {
        if (-not $cmd.HasExited) { & taskkill.exe /T /F /PID $cmd.Id 2>&1 | Out-Null }
        if ($null -ne $via -and (Test-Path -LiteralPath $via)) { & cmd.exe /d /c rmdir "$via" 2>&1 | Out-Null }
    }
}

$failed = 0
foreach ($case in $cases) {
    try { Invoke-Case $case }
    catch {
        $failed++
        [Console]::Error.WriteLine("erofs-failed-dismount: $($case.Name): $_")
    }
}
if ($failed) { exit 1 }
exit 0
