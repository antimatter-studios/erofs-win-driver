# erofs-sidecar-dismount.ps1 -- a harness op: mount an image with
# --scratch-sidecar, create, modify and delete through the drive letter,
# unmount with Ctrl-C, and require the sidecar to exist afterwards.
#
# Not Invoke-WithMount: that ends every mount with `taskkill /F`, and a
# killed driver never reaches its dismount policy. Ctrl-C is the unmount the
# README documents, so the mount gets a console of its own to receive it in.
#
# verify-sidecar.py checks what the sidecar says.
param(
    [Parameter(Mandatory=$true)] [string]$Binary,
    [Parameter(Mandatory=$true)] [string]$Image,
    [Parameter(Mandatory=$true)] [string]$Drive,
    [Parameter(Mandatory=$true)] [string]$Sidecar,
    [int]$ReadyTimeoutSeconds = 30,
    [int]$DismountTimeoutSeconds = 30
)

$ErrorActionPreference = 'Stop'
$root = "${Drive}:\"
$stdout = "$Sidecar.stdout.txt"
$stderr = "$Sidecar.stderr.txt"
# A sidecar left by an earlier run must not pass for this one's.
Remove-Item -Force -ErrorAction SilentlyContinue -LiteralPath $Sidecar, $stdout, $stderr
if (Test-Path -LiteralPath $Sidecar) { throw "could not remove the old $Sidecar" }
if ([IO.Directory]::Exists($root)) { throw "$root is already in use" }

# A process started with Ctrl-C ignored hands that on to its children, and
# sshd may start this one so. Undone here, the mount starts able to hear it.
Add-Type -Namespace Win32 -Name CtrlC -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
'@
[Win32.CtrlC]::SetConsoleCtrlHandler([IntPtr]::Zero, $false) | Out-Null

# cmd.exe does the redirection: Start-Process cannot both redirect and give
# the child a new console.
$line = "/d /s /c `"`"$Binary`" mount `"$Image`" --drive ${Drive}: --scratch-sidecar `"$Sidecar`" >`"$stdout`" 2>`"$stderr`"`""
$proc = Start-Process -FilePath 'cmd.exe' -ArgumentList $line -WindowStyle Hidden -PassThru
$null = $proc.Handle   # keeps ExitCode readable once it has exited

function Show-MountOutput {
    foreach ($f in $stdout, $stderr) {
        $text = Get-Content -Raw -LiteralPath $f -ErrorAction SilentlyContinue
        if ($text) { [Console]::Error.WriteLine("$(Split-Path -Leaf $f): $text") }
    }
}

$rc = 1
try {
    $deadline = (Get-Date).AddSeconds($ReadyTimeoutSeconds)
    while (-not ([IO.File]::Exists("${root}test.txt"))) {
        if ($proc.HasExited) { throw "the mount exited before it was ready (code $($proc.ExitCode))" }
        if ((Get-Date) -gt $deadline) { throw "$root did not appear within ${ReadyTimeoutSeconds}s" }
        Start-Sleep -Milliseconds 250
    }

    $utf8 = New-Object System.Text.UTF8Encoding $false
    [IO.File]::WriteAllBytes("${root}created.txt", $utf8.GetBytes("created through the mount`n"))
    [IO.Directory]::CreateDirectory("${root}newdir") | Out-Null
    [IO.File]::WriteAllBytes("${root}newdir\inner.bin", [byte[]](0, 255, 10, 13))
    # Appended, so the sidecar must hold the image's bytes and the new ones.
    $append = New-Object IO.FileStream "${root}test.txt", ([IO.FileMode]::Append), ([IO.FileAccess]::Write)
    try {
        $bytes = $utf8.GetBytes("appended`n")
        $append.Write($bytes, 0, $bytes.Length)
    } finally { $append.Dispose() }
    [IO.File]::Delete("${root}subdir\nested.txt")

    if (Test-Path -LiteralPath $Sidecar) { throw "$Sidecar exists before the dismount" }

    $sender = Join-Path $PSScriptRoot 'send-ctrl-c.ps1'
    $sent = Start-Process -FilePath 'powershell.exe' -PassThru -Wait -WindowStyle Hidden -ArgumentList `
        "-NoProfile -NonInteractive -ExecutionPolicy Bypass -File `"$sender`" -ProcessId $($proc.Id)"
    if ($sent.ExitCode -ne 0) { throw "Ctrl-C was not delivered (send-ctrl-c.ps1 exit $($sent.ExitCode))" }
    if (-not $proc.WaitForExit($DismountTimeoutSeconds * 1000)) {
        throw "the mount did not exit within ${DismountTimeoutSeconds}s of Ctrl-C"
    }
    if ([IO.Directory]::Exists($root)) { throw "$root is still there after the dismount" }
    if (-not (Test-Path -LiteralPath $Sidecar)) { throw "the dismount wrote no sidecar at $Sidecar" }
    Write-Output "ok $Sidecar ($((Get-Item -LiteralPath $Sidecar).Length) bytes)"
    $rc = 0
} catch {
    [Console]::Error.WriteLine("erofs-sidecar-dismount: $_")
    Show-MountOutput
} finally {
    if (-not $proc.HasExited) { & taskkill.exe /T /F /PID $proc.Id 2>&1 | Out-Null }
}
exit $rc
