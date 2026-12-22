# Names the file in the app's own open save dialog and presses its save button.
param([Parameter(Mandatory)][int]$ProcessId, [Parameter(Mandatory)][string]$Path, [int]$TimeoutSeconds = 30)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class AppRunDialog {
    delegate bool Each(IntPtr window, IntPtr data);
    [DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr data);
    [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr parent, Each each, IntPtr data);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassName(IntPtr window, StringBuilder name, int size);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")] static extern IntPtr GetDlgItem(IntPtr window, int id);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr wide, string text);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr window, uint message, IntPtr wide, IntPtr data);
    static string Name(IntPtr window) { var name = new StringBuilder(128); GetClassName(window, name, 128); return name.ToString(); }
    public static bool Save(int process, string path) {
        IntPtr dialog = IntPtr.Zero;
        EnumWindows((window, data) => {
            uint owner; GetWindowThreadProcessId(window, out owner);
            if (owner == process && IsWindowVisible(window) && Name(window) == "#32770") dialog = window;
            return dialog == IntPtr.Zero;
        }, IntPtr.Zero);
        if (dialog == IntPtr.Zero) return false;
        IntPtr edit = IntPtr.Zero;
        EnumChildWindows(dialog, (window, data) => {
            if (Name(window) == "Edit" && IsWindowVisible(window)) edit = window;
            return edit == IntPtr.Zero;
        }, IntPtr.Zero);
        IntPtr button = GetDlgItem(dialog, 1);
        if (edit == IntPtr.Zero || button == IntPtr.Zero) return false;
        SendMessage(edit, 0x000C, IntPtr.Zero, path);
        return PostMessage(button, 0x00F5, IntPtr.Zero, IntPtr.Zero);
    }
}
'@
$end = [DateTime]::UtcNow.AddSeconds($TimeoutSeconds)
while (-not (Test-Path -LiteralPath $Path)) {
    if ([DateTime]::UtcNow -ge $end) { throw 'no save dialog took the file name' }
    [void][AppRunDialog]::Save($ProcessId, $Path)
    Start-Sleep -Milliseconds 700
}
