# Presses the save button of the app's own open save dialog.
param([Parameter(Mandatory)][int]$ProcessId, [int]$TimeoutSeconds = 30)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class AppRunDialog {
    delegate bool Each(IntPtr window, IntPtr data);
    [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr data);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr window, StringBuilder name, int size);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr GetDlgItem(IntPtr window, int id);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern bool PostMessage(IntPtr window, uint message, IntPtr wide, IntPtr data);
    static string Name(IntPtr window) { var name = new StringBuilder(128); GetClassName(window, name, 128); return name.ToString(); }
    public static bool Press(int process) {
        IntPtr dialog = IntPtr.Zero;
        EnumWindows((window, data) => {
            uint owner; GetWindowThreadProcessId(window, out owner);
            if (owner == process && IsWindowVisible(window) && Name(window) == "#32770") dialog = window;
            return dialog == IntPtr.Zero;
        }, IntPtr.Zero);
        IntPtr button = dialog == IntPtr.Zero ? IntPtr.Zero : GetDlgItem(dialog, 1);
        return button != IntPtr.Zero && PostMessage(button, 0x00F5, IntPtr.Zero, IntPtr.Zero);
    }
}
'@
$end = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
$pressed = $false
while ($true) {
    if ([AppRunDialog]::Press($ProcessId)) { $pressed = $true }
    elseif ($pressed) { exit 0 }
    if ([DateTime]::UtcNow -ge $end) { exit 1 }
    Start-Sleep -Milliseconds 700
}
