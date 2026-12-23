# Lists each display: device name, size, refresh rate, desktop position, whether it is the primary,
# and the refresh rates its current size offers. Read-only: the measurement harnesses record it as
# a run condition, because capture and pacing figures depend on the source's refresh rate.
# usage: powershell -NoProfile -ExecutionPolicy Bypass -File displays.ps1
Add-Type @"
using System; using System.Runtime.InteropServices;
public static class WsDisplays {
  [StructLayout(LayoutKind.Sequential, CharSet=CharSet.Unicode)]
  public struct DEVMODE {
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=32)] public string dmDeviceName;
    public short dmSpecVersion, dmDriverVersion, dmSize, dmDriverExtra; public int dmFields;
    public int dmPositionX, dmPositionY, dmDisplayOrientation, dmDisplayFixedOutput;
    public short dmColor, dmDuplex, dmYResolution, dmTTOption, dmCollate;
    [MarshalAs(UnmanagedType.ByValTStr, SizeConst=32)] public string dmFormName;
    public short dmLogPixels; public int dmBitsPerPel, dmPelsWidth, dmPelsHeight, dmDisplayFlags, dmDisplayFrequency;
    public int dmICMMethod, dmICMIntent, dmMediaType, dmDitherType, dmReserved1, dmReserved2, dmPanningWidth, dmPanningHeight;
  }
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool EnumDisplaySettings(string dev, int mode, ref DEVMODE dm);
}
"@
Add-Type -AssemblyName System.Windows.Forms
foreach ($scr in [System.Windows.Forms.Screen]::AllScreens) {
  $name = $scr.DeviceName
  $dm = New-Object WsDisplays+DEVMODE
  $dm.dmSize = [int16][Runtime.InteropServices.Marshal]::SizeOf([type][WsDisplays+DEVMODE])
  # -1 is ENUM_CURRENT_SETTINGS.
  [void][WsDisplays]::EnumDisplaySettings($name, -1, [ref]$dm)
  $rates = @{}
  $m = New-Object WsDisplays+DEVMODE
  $m.dmSize = $dm.dmSize
  for ($k = 0; [WsDisplays]::EnumDisplaySettings($name, $k, [ref]$m); $k++) {
    if ($m.dmPelsWidth -eq $dm.dmPelsWidth -and $m.dmPelsHeight -eq $dm.dmPelsHeight) { $rates[$m.dmDisplayFrequency] = 1 }
  }
  "{0} {1}x{2}@{3} at ({4},{5}) primary={6} rates={7}" -f $name, $dm.dmPelsWidth, $dm.dmPelsHeight, $dm.dmDisplayFrequency, $dm.dmPositionX, $dm.dmPositionY, $scr.Primary, (($rates.Keys | Sort-Object) -join ',')
}
