<#
.SYNOPSIS
Runs the recorder's end-to-end tests (tests/recorder_e2e.rs) in the test VM
made by New-TestVM.ps1, without opening a VM window.

.DESCRIPTION
Builds the tests and the test game, starts the VM if needed, copies them and
ffmpeg in over PowerShell Direct and runs them on the VM's signed-in desktop
(a scheduled task in the test account's session: PowerShell Direct itself has
no desktop). The log and the saved replays are copied back to -Out. Needs
membership of Hyper-V Administrators (or an elevated shell).

.EXAMPLE
.\Invoke-TestVM.ps1 -Dir D:\VMs\ReplayRackTest
.\Invoke-TestVM.ps1 -Dir D:\VMs\ReplayRackTest -Filter fullscreen
#>
param(
    [Parameter(Mandatory)] [string] $Dir,
    [string] $Name = 'ReplayRackTest',
    # Runs only tests whose name contains this.
    [string] $Filter = '',
    [string] $Out = (Join-Path $Dir 'results'),
    # Leaves the VM running afterwards.
    [switch] $KeepRunning
)
$ErrorActionPreference = 'Stop'
$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..')

# Build on the host; the VM needs only the executables and ffmpeg.
Push-Location $repo
try {
    # Windows PowerShell treats cargo's progress on stderr as an error.
    $ErrorActionPreference = 'Continue'
    cargo build --example test_game
    if ($LASTEXITCODE) { throw 'build failed' }
    $test = cargo test --test recorder_e2e --no-run --message-format=json |
        ConvertFrom-Json | Where-Object {
            $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'recorder_e2e' -and $_.executable
        } | Select-Object -Last 1 -ExpandProperty executable
    if (-not $test) { throw 'build failed' }
} finally { Pop-Location; $ErrorActionPreference = 'Stop' }
$game = Join-Path $repo 'target\debug\examples\test_game.exe'
$ffmpeg = (Get-Command ffmpeg).Source

$cred = Import-Clixml (Join-Path $Dir 'credential.xml')
if ((Get-VM $Name).State -ne 'Running') { Start-VM $Name }
# Wait for the guest to accept PowerShell Direct (first start: a few minutes).
$deadline = (Get-Date).AddMinutes(10)
while ($true) {
    try { $s = New-PSSession -VMName $Name -Credential $cred -ErrorAction Stop; break }
    catch { if ((Get-Date) -gt $deadline) { throw "VM not reachable: $_" }; Start-Sleep 5 }
}
try {
    Invoke-Command -Session $s {
        # The desktop must stay on: no sleep, screen off or lock screen.
        powercfg /change monitor-timeout-ac 0; powercfg /change standby-timeout-ac 0
        $p = 'HKCU:\Control Panel\Desktop'; Set-ItemProperty $p ScreenSaveActive 0
        Remove-Item C:\rr -Recurse -Force -ErrorAction SilentlyContinue
        New-Item -ItemType Directory -Force C:\rr\bin, C:\rr\deps, C:\rr\examples, C:\rr\out | Out-Null
    }
    Copy-Item $ffmpeg -Destination C:\rr\bin\ -ToSession $s
    Copy-Item $test -Destination C:\rr\deps\recorder_e2e.exe -ToSession $s
    Copy-Item $game -Destination C:\rr\examples\ -ToSession $s
    # Rust builds need the Visual C++ runtime, which a fresh Windows lacks.
    foreach ($to in 'C:\rr\deps\', 'C:\rr\examples\') {
        Copy-Item "$env:SystemRoot\System32\vcruntime140.dll" -Destination $to -ToSession $s
    }

    $code = Invoke-Command -Session $s -ArgumentList $Filter {
        param($filter)
        @(
            'set REPLAYRACK_E2E=1', 'set REPLAYRACK_E2E_OUT=C:\rr\out', 'set PATH=C:\rr\bin;%PATH%',
            "C:\rr\deps\recorder_e2e.exe --ignored --test-threads=1 --nocapture $filter > C:\rr\out\log.txt 2>&1",
            'echo %errorlevel% > C:\rr\out\exit.txt'
        ) | Set-Content C:\rr\run.cmd -Encoding ascii
        $action = New-ScheduledTaskAction -Execute cmd.exe -Argument '/c C:\rr\run.cmd'
        $principal = New-ScheduledTaskPrincipal -UserId tester -LogonType Interactive
        Register-ScheduledTask ReplayRackE2E -Action $action -Principal $principal -Force | Out-Null
        Start-ScheduledTask ReplayRackE2E
        $deadline = (Get-Date).AddMinutes(20)
        while (-not (Test-Path C:\rr\out\exit.txt) -and (Get-Date) -lt $deadline) { Start-Sleep 2 }
        Unregister-ScheduledTask ReplayRackE2E -Confirm:$false
        if (Test-Path C:\rr\out\exit.txt) { [int](Get-Content C:\rr\out\exit.txt) } else { -1 }
    }
    if (Test-Path $Out) { Remove-Item $Out -Recurse -Force }
    Copy-Item C:\rr\out -Destination $Out -Recurse -FromSession $s
} finally {
    Remove-PSSession $s
    if (-not $KeepRunning) { Stop-VM $Name -Force }
}
Get-Content (Join-Path $Out 'log.txt')
if ($code -ne 0) { throw "tests failed (exit $code); replays and log in $Out" }
"passed; replays in $Out"
