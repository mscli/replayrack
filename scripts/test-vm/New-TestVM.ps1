<#
.SYNOPSIS
Builds a Hyper-V VM for the recorder's end-to-end tests, with a share of the
host's NVIDIA GPU (GPU partitioning). Run elevated.

.DESCRIPTION
Windows is applied straight from the ISO to the VM's disk (no setup screens),
with a local administrator that signs in automatically: the tests need a
desktop. The VM has no network. The host's NVIDIA driver files are copied in,
as GPU partitioning requires; run with -DriversOnly (no elevation needed) after
a driver update. Use an ISO of the host's Windows version (see winver).

.EXAMPLE
.\New-TestVM.ps1 -Iso D:\VMs\win11-eval.iso -Dir D:\VMs\ReplayRackTest
#>
param(
    [Parameter(Mandatory)] [string] $Dir,
    [string] $Iso,
    [string] $Name = 'ReplayRackTest',
    [int] $DiskGB = 64,
    [int] $MemoryGB = 8,
    [int] $Cpus = 8,
    # Share of the GPU's video memory, encoders and compute.
    [int] $GpuPercent = 25,
    [switch] $DriversOnly
)
$ErrorActionPreference = 'Stop'
$vhd = Join-Path $Dir "$Name.vhdx"
$credFile = Join-Path $Dir 'credential.xml'

# Copies the NVIDIA driver's files into the Windows installation at `$Root`:
# its driver store folder to HostDriverStore, other files to the same place.
# With `$Session` (PowerShell Direct), `$Root` is a path inside the VM.
function Copy-GpuDriver([string] $Root, $Session) {
    $gpu = Get-CimInstance Win32_VideoController | Where-Object Name -like 'NVIDIA*' | Select-Object -First 1
    if (-not $gpu) { throw 'No NVIDIA GPU found' }
    $files = Get-CimInstance Win32_PnPSignedDriverCIMDataFile |
        Where-Object { $_.Antecedent.DeviceID -eq $gpu.PNPDeviceID } | ForEach-Object { $_.Dependent.Name }
    $store = "$env:SystemRoot\System32\DriverStore\FileRepository\"
    # The driver store folder of the driver in use: the file list above can still
    # name an older driver's folder after an update.
    $inf = (Get-PnpDeviceProperty -InstanceId $gpu.PNPDeviceID -KeyName DEVPKEY_Device_DriverInfPath).Data
    $folders = @(Split-Path (Split-Path (Get-WindowsDriver -Online -Driver $inf)[0].OriginalFileName) -Leaf)
    $others = @($files | Where-Object {
        -not $_.StartsWith($store, 'OrdinalIgnoreCase') -and $_.StartsWith("$env:SystemRoot\", 'OrdinalIgnoreCase') })
    # Plain strings: with a session, $Root names a drive inside the VM.
    $root = $Root.TrimEnd('\')
    $dests = @($others | ForEach-Object { "$root\$($_.Substring(3))" })
    $dirs = @($dests | ForEach-Object { [IO.Path]::GetDirectoryName($_) } | Sort-Object -Unique)
    $hostStore = "$root\Windows\System32\HostDriverStore\FileRepository"
    $prepare = {
        param($hostStore, $folders, $dirs)
        New-Item -ItemType Directory -Force $hostStore | Out-Null
        foreach ($f in $folders) { Remove-Item (Join-Path $hostStore $f) -Recurse -Force -ErrorAction SilentlyContinue }
        foreach ($d in $dirs) { New-Item -ItemType Directory -Force $d | Out-Null }
    }
    $copy = @{}
    if ($Session) {
        Invoke-Command -Session $Session $prepare -ArgumentList $hostStore, $folders, $dirs
        $copy.ToSession = $Session
    } else {
        & $prepare $hostStore $folders $dirs
    }
    for ($i = 0; $i -lt $dests.Count; $i++) { Copy-Item $others[$i] $dests[$i] -Force @copy }
    foreach ($f in $folders) { Copy-Item (Join-Path $store $f) "$hostStore\$f" -Recurse -Force @copy }
    "Copied driver $($gpu.DriverVersion): $($folders.Count) driver store folder(s), $($dests.Count) other file(s)"
}


if ($DriversOnly) {
    # Over PowerShell Direct, which needs no elevation (Hyper-V Administrators).
    $cred = Import-Clixml $credFile
    if ((Get-VM $Name).State -ne 'Running') { Start-VM $Name }
    $deadline = (Get-Date).AddMinutes(10)
    while ($true) {
        try { $s = New-PSSession -VMName $Name -Credential $cred -ErrorAction Stop; break }
        catch { if ((Get-Date) -gt $deadline) { throw "VM not reachable: $_" }; Start-Sleep 5 }
    }
    try {
        Copy-GpuDriver 'C:\' $s
        # A clean restart: resetting the VM loses copied files not yet on disk.
        Invoke-Command -Session $s { Restart-Computer -Force }
    } finally { Remove-PSSession $s }
    return
}

if (Get-VM $Name -ErrorAction SilentlyContinue) { throw "VM $Name exists already" }
if (-not $Iso) { throw '-Iso is required' }
New-Item -ItemType Directory -Force $Dir | Out-Null
# The disk of an earlier attempt that did not finish.
if (Test-Path $vhd) { Remove-Item $vhd }

# The test account. Its password stays on this machine, protected for this user.
$password = -join ((48..57) + (65..90) + (97..122) | Get-Random -Count 24 | ForEach-Object { [char]$_ })
$cred = New-Object PSCredential 'tester', (ConvertTo-SecureString $password -AsPlainText -Force)
$cred | Export-Clixml $credFile

# Disk: EFI, MSR and Windows partitions.
New-VHD $vhd -SizeBytes ($DiskGB * 1GB) -Dynamic | Out-Null
$disk = Mount-VHD $vhd -Passthru | Get-Disk
try {
    Initialize-Disk $disk.Number -PartitionStyle GPT
    $efi = New-Partition $disk.Number -Size 260MB -GptType '{c12a7328-f81f-11d2-ba4b-00a0c93ec93b}' -AssignDriveLetter
    Format-Volume -Partition $efi -FileSystem FAT32 -NewFileSystemLabel System | Out-Null
    New-Partition $disk.Number -Size 16MB -GptType '{e3c9e316-0b5c-4db8-817d-f92df00215ae}' | Out-Null
    $win = New-Partition $disk.Number -UseMaximumSize -AssignDriveLetter
    Format-Volume -Partition $win -FileSystem NTFS -NewFileSystemLabel Windows | Out-Null
    $efi = $efi | Get-Partition; $win = $win | Get-Partition
    $root = "$($win.DriveLetter):\"

    $image = Mount-DiskImage $Iso -PassThru | Get-Volume
    try {
        $wim = "$($image.DriveLetter):\sources\install.wim"
        $index = (Get-WindowsImage -ImagePath $wim | Select-Object -First 1).ImageIndex
        "Applying Windows (index $index)..."
        Expand-WindowsImage -ImagePath $wim -Index $index -ApplyPath $root | Out-Null
    } finally { Dismount-DiskImage $Iso | Out-Null }
    bcdboot "$($root)Windows" /s "$($efi.DriveLetter):" /f UEFI | Out-Null

    # First start: no setup screens, the test account signs in by itself.
    $shell = 'name="Microsoft-Windows-Shell-Setup" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS"'
    $intl = 'name="Microsoft-Windows-International-Core" processorArchitecture="amd64" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS"'
    $pw = "<Password><Value>$password</Value><PlainText>true</PlainText></Password>"
    New-Item -ItemType Directory -Force "$($root)Windows\Panther" | Out-Null
    @"
<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
  <settings pass="specialize">
    <component $shell><ComputerName>RRTEST</ComputerName></component>
  </settings>
  <settings pass="oobeSystem">
    <component $intl>
      <InputLocale>en-US</InputLocale><SystemLocale>en-US</SystemLocale><UILanguage>en-US</UILanguage><UserLocale>en-US</UserLocale>
    </component>
    <component $shell>
      <OOBE>
        <HideEULAPage>true</HideEULAPage><HideOEMRegistrationScreen>true</HideOEMRegistrationScreen>
        <HideOnlineAccountScreens>true</HideOnlineAccountScreens><HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>
        <HideLocalAccountScreen>true</HideLocalAccountScreen><ProtectYourPC>3</ProtectYourPC>
      </OOBE>
      <UserAccounts><LocalAccounts><LocalAccount wcm:action="add">
        <Name>tester</Name><Group>Administrators</Group>$pw
      </LocalAccount></LocalAccounts></UserAccounts>
      <AutoLogon><Enabled>true</Enabled><Username>tester</Username>$pw<LogonCount>999999</LogonCount></AutoLogon>
      <TimeZone>UTC</TimeZone>
    </component>
  </settings>
</unattend>
"@ | Set-Content "$($root)Windows\Panther\unattend.xml" -Encoding utf8

    Copy-GpuDriver $root
} finally {
    Dismount-VHD $vhd
}

# The VM: no network, no checkpoints, a share of the NVIDIA GPU.
New-VM $Name -Generation 2 -MemoryStartupBytes ($MemoryGB * 1GB) -VHDPath $vhd -Path $Dir | Out-Null
Set-VM $Name -ProcessorCount $Cpus -StaticMemory -CheckpointType Disabled -AutomaticStopAction TurnOff `
    -AutomaticStartAction Nothing -GuestControlledCacheTypes $true `
    -LowMemoryMappedIoSpace 1GB -HighMemoryMappedIoSpace 32GB
Get-VMNetworkAdapter -VMName $Name | Remove-VMNetworkAdapter
$gpu = Get-VMHostPartitionableGpu | Where-Object Name -like '*VEN_10DE*' | Select-Object -First 1
if (-not $gpu) { throw 'The NVIDIA GPU cannot be partitioned' }
Add-VMGpuPartitionAdapter -VMName $Name -InstancePath $gpu.Name
$share = { param($max) [uint64]([decimal]$max * $GpuPercent / 100) }
Set-VMGpuPartitionAdapter -VMName $Name `
    -MinPartitionVRAM 0 -MaxPartitionVRAM (& $share $gpu.MaxPartitionVRAM) -OptimalPartitionVRAM (& $share $gpu.MaxPartitionVRAM) `
    -MinPartitionEncode 0 -MaxPartitionEncode (& $share $gpu.MaxPartitionEncode) -OptimalPartitionEncode (& $share $gpu.MaxPartitionEncode) `
    -MinPartitionDecode 0 -MaxPartitionDecode (& $share $gpu.MaxPartitionDecode) -OptimalPartitionDecode (& $share $gpu.MaxPartitionDecode) `
    -MinPartitionCompute 0 -MaxPartitionCompute (& $share $gpu.MaxPartitionCompute) -OptimalPartitionCompute (& $share $gpu.MaxPartitionCompute)
"VM $Name created. Start it with: Start-VM $Name"
