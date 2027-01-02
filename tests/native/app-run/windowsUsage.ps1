# Answers each line with one line of JSON: `family <process>` with the processes of an app and `usage <process> ...` with what they use.
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class AppRunUsage {
    [StructLayout(LayoutKind.Sequential)] struct Counters { public ulong ReadCount, WriteCount, OtherCount, Read, Written, Other; }
    [DllImport("kernel32.dll")] static extern bool GetProcessIoCounters(IntPtr process, out Counters counters);
    public static ulong Written(IntPtr process) { Counters counters; return GetProcessIoCounters(process, out counters) ? counters.Written : 0; }
}
'@
while ($null -ne ($line = [Console]::In.ReadLine())) {
    $word, $ids = $line.Trim() -split ' '
    if ($word -eq 'family') {
        $all = Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, CommandLine
        $family = New-Object 'Collections.Generic.List[int]'
        $family.Add([int]@($ids)[0])
        for ($at = 0; $at -lt $family.Count; $at++) { foreach ($entry in $all) { if ($entry.ParentProcessId -eq $family[$at] -and -not $family.Contains([int]$entry.ProcessId)) { $family.Add([int]$entry.ProcessId) } } }
        $page = @($all | Where-Object { $family.Contains([int]$_.ProcessId) -and $_.CommandLine -like '*--type=renderer*' } | ForEach-Object { [int]$_.ProcessId })
        $answer = @{ app = $family[0]; page = $page; rest = @($family | Select-Object -Skip 1 | Where-Object { $page -notcontains $_ }) }
    } else {
        $answer = @{}
        foreach ($id in $ids) {
            try {
                $process = [Diagnostics.Process]::GetProcessById([int]$id)
                $answer[$id] = @{ privateBytes = $process.PrivateMemorySize64; workingSet = $process.WorkingSet64; top = $process.PeakPagedMemorySize64; topWorkingSet = $process.PeakWorkingSet64; cpuMs = [math]::Round($process.TotalProcessorTime.TotalMilliseconds); written = [AppRunUsage]::Written($process.Handle) }
                $process.Dispose()
            } catch { }
        }
    }
    [Console]::Out.WriteLine((ConvertTo-Json $answer -Compress -Depth 4))
}
