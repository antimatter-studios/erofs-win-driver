# send-ctrl-c.ps1 -ProcessId N -- press Ctrl-C in process N's console.
#
# Run as its own process: it leaves its console and joins N's, because
# GenerateConsoleCtrlEvent reaches only the caller's own console.
param([Parameter(Mandatory=$true)] [int]$ProcessId)

$ErrorActionPreference = 'Stop'
Add-Type -Namespace Win32 -Name Console -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool AttachConsole(uint pid);
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool FreeConsole();
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool SetConsoleCtrlHandler(IntPtr handler, bool add);
[DllImport("kernel32.dll", SetLastError=true)] public static extern bool GenerateConsoleCtrlEvent(uint ctrlEvent, uint group);
'@
[Win32.Console]::FreeConsole() | Out-Null
if (-not [Win32.Console]::AttachConsole([uint32]$ProcessId)) { exit 11 }
# This process ignores the Ctrl-C it is about to send.
if (-not [Win32.Console]::SetConsoleCtrlHandler([IntPtr]::Zero, $true)) { exit 12 }
if (-not [Win32.Console]::GenerateConsoleCtrlEvent(0, 0)) { exit 13 }
Start-Sleep -Milliseconds 500
exit 0
