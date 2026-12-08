<#
.SYNOPSIS
One-time setup inside the test VM made by New-TestVM.ps1: a virtual monitor on
the shared NVIDIA GPU.

.DESCRIPTION
The VM's own screen (Hyper-V Video) is drawn by the basic display driver, on
which ffmpeg cannot capture (no Direct3D 11 video device). This installs the
open-source Virtual Display Driver (an indirect display drawn by the GPU),
turns the Hyper-V screen off so the virtual monitor is the only one, restarts
the VM and prints the displays and GPUs it sees.
#>
param(
    [Parameter(Mandatory)] [string] $Dir,
    [string] $Name = 'ReplayRackTest'
)
$ErrorActionPreference = 'Stop'
$version = '26.12.3'
$sha256 = '9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066'
$zip = Join-Path $Dir "vdd-$version.zip"
if (-not (Test-Path $zip)) {
    curl.exe -fsSL -o $zip "https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/$version/VirtualDisplayDriver-x64.Driver.Only.zip"
}
if ((Get-FileHash $zip -Algorithm SHA256).Hash -ne $sha256) { Remove-Item $zip; throw 'driver download damaged' }
$files = Join-Path $Dir "vdd-$version"
Expand-Archive $zip $files -Force

$cred = Import-Clixml (Join-Path $Dir 'credential.xml')
if ((Get-VM $Name).State -ne 'Running') { Start-VM $Name }
$deadline = (Get-Date).AddMinutes(10)
function Connect {
    while ($true) {
        try { return New-PSSession -VMName $Name -Credential $cred -ErrorAction Stop }
        catch { if ((Get-Date) -gt $deadline) { throw "VM not reachable: $_" }; Start-Sleep 5 }
    }
}
$s = Connect
try {
    Invoke-Command -Session $s { New-Item -ItemType Directory -Force C:\VirtualDisplayDriver, C:\rr\vdd | Out-Null }
    Copy-Item "$files\*" -Destination C:\rr\vdd\ -Recurse -ToSession $s
    Invoke-Command -Session $s {
        # One 1920x1080 monitor at 60 Hz.
        $xml = [xml](Get-Content C:\rr\vdd\vdd_settings.xml)
        $res = $xml.vdd_settings.resolutions
        $res.SelectNodes('resolution') | Select-Object -Skip 1 | ForEach-Object { [void]$res.RemoveChild($_) }
        $xml.Save('C:\VirtualDisplayDriver\vdd_settings.xml')

        # Trust the driver's signer, as accepting Windows' prompt would (there is
        # no desktop here to show it on).
        $signer = (Get-AuthenticodeSignature C:\rr\vdd\MttVDD.cat).SignerCertificate
        $store = New-Object Security.Cryptography.X509Certificates.X509Store 'TrustedPublisher', 'LocalMachine'
        $store.Open('ReadWrite'); $store.Add($signer); $store.Close()

        # A root-enumerated device for the driver, as `devcon install` makes.
        Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class RootDevice {
    [StructLayout(LayoutKind.Sequential)]
    struct SP_DEVINFO_DATA { public int cbSize; public Guid ClassGuid; public int DevInst; public IntPtr Reserved; }
    [DllImport("setupapi.dll", SetLastError = true)]
    static extern IntPtr SetupDiCreateDeviceInfoList(ref Guid cls, IntPtr parent);
    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiCreateDeviceInfoW(IntPtr set, string name, ref Guid cls, string desc, IntPtr parent, int flags, ref SP_DEVINFO_DATA data);
    [DllImport("setupapi.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool SetupDiSetDeviceRegistryPropertyW(IntPtr set, ref SP_DEVINFO_DATA data, int prop, byte[] value, int size);
    [DllImport("setupapi.dll", SetLastError = true)]
    static extern bool SetupDiCallClassInstaller(int fn, IntPtr set, ref SP_DEVINFO_DATA data);
    [DllImport("setupapi.dll")]
    static extern bool SetupDiDestroyDeviceInfoList(IntPtr set);
    [DllImport("newdev.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool UpdateDriverForPlugAndPlayDevicesW(IntPtr hwnd, string id, string inf, int flags, out bool reboot);

    public static void Create(string hardwareId) {
        Guid display = new Guid("4d36e968-e325-11ce-bfc1-08002be10318");
        IntPtr set = SetupDiCreateDeviceInfoList(ref display, IntPtr.Zero);
        try {
            var data = new SP_DEVINFO_DATA { cbSize = Marshal.SizeOf(typeof(SP_DEVINFO_DATA)) };
            // DICD_GENERATE_ID; SPDRP_HARDWAREID; DIF_REGISTERDEVICE.
            if (!SetupDiCreateDeviceInfoW(set, "Display", ref display, null, IntPtr.Zero, 1, ref data)) throw new System.ComponentModel.Win32Exception();
            byte[] id = System.Text.Encoding.Unicode.GetBytes(hardwareId + "\0\0");
            if (!SetupDiSetDeviceRegistryPropertyW(set, ref data, 1, id, id.Length)) throw new System.ComponentModel.Win32Exception();
            if (!SetupDiCallClassInstaller(0x19, set, ref data)) throw new System.ComponentModel.Win32Exception();
        } finally { SetupDiDestroyDeviceInfoList(set); }
    }

    public static void InstallDriver(string hardwareId, string inf) {
        bool reboot;
        // INSTALLFLAG_FORCE
        if (!UpdateDriverForPlugAndPlayDevicesW(IntPtr.Zero, hardwareId, inf, 1, out reboot)) throw new System.ComponentModel.Win32Exception();
    }
}
'@
        if (-not (Get-PnpDevice -Class Display | Where-Object HardwareID -contains 'Root\MttVDD')) {
            [RootDevice]::Create('Root\MttVDD')
        }
        [RootDevice]::InstallDriver('Root\MttVDD', 'C:\rr\vdd\MttVDD.inf')
        Get-PnpDevice -FriendlyName 'Microsoft Hyper-V Video' -ErrorAction SilentlyContinue |
            Where-Object Status -eq OK | Disable-PnpDevice -Confirm:$false
        Restart-Computer -Force
    }
} finally { Remove-PSSession $s }

Start-Sleep 30
$deadline = (Get-Date).AddMinutes(10)
$s = Connect
try {
    Invoke-Command -Session $s {
        Get-PnpDevice -Class Display | Format-Table Status, FriendlyName -AutoSize
        Get-CimInstance Win32_VideoController |
            Format-Table Name, CurrentHorizontalResolution, CurrentVerticalResolution, CurrentRefreshRate -AutoSize
    }
} finally { Remove-PSSession $s }
