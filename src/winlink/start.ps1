# ManifestOS: what each connection to Windows starts, unseen (generated; do not edit).
# First the helper that opens apps, then what an installed Windows may still lack.
$ErrorActionPreference = 'SilentlyContinue'
$dir = $PSScriptRoot

# Consoles in the old window, not in Windows Terminal: that shows even those that ask to be hidden.
$c = 'HKCU:\Console\%%Startup'; New-Item $c -Force | Out-Null
foreach ($n in 'DelegationConsole', 'DelegationTerminal') { Set-ItemProperty $c $n '{B23D10C0-E52E-411E-9D5B-C09FDF709C7D}' }

# The choice of layouts at the maximize button is about a screen Windows doesn't have.
$e = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced'
foreach ($n in 'EnableSnapAssistFlyout', 'EnableSnapBar') { Set-ItemProperty $e $n 0 -Type DWord }

# Windows remembers what a shared folder had in it for 10 seconds. A request has to be seen at once.
if ((Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\LanmanWorkstation\Parameters').FileNotFoundCacheLifetime -ne 0) {
    Set-SmbClientConfiguration -DirectoryCacheLifetime 0 -FileInfoCacheLifetime 0 -FileNotFoundCacheLifetime 0 -Force
}

$own = 'C:\ProgramData\ManifestOS'; New-Item -ItemType Directory $own -Force | Out-Null
$exe = "$own\agent-$((Get-FileHash "$dir\agent.cs").Hash.Substring(0, 12)).exe"
if (-not (Test-Path $exe)) {
    Remove-Item "$own\agent-*.exe"
    Copy-Item "$dir\agent.cs" "$own\agent.cs"
    & C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /target:winexe /out:$exe /r:System.Windows.Forms.dll "$own\agent.cs" 2>&1 | Set-Content "$dir\build.log"
}
$agent = Start-Process $exe -ArgumentList "`"$dir`"" -PassThru

# The folder both sides have, as a drive by the same name and at the side of each Open and Save dialog.
$share = '\\host.lan\Data\Windows Transfer'
$label = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\MountPoints2\$($share.Replace('\', '#'))"
New-Item $label -Force | Out-Null; Set-ItemProperty $label '_LabelFromReg' 'Windows Transfer'
if (-not (Test-Path 'S:\')) { net use S: $share /persistent:no 2>&1 | Out-Null }
$shell = New-Object -ComObject Shell.Application
if ('S:\' -notin $shell.Namespace('shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}').Items().Path) { $shell.Namespace('S:\').Self.InvokeVerb('pintohome') }

# The rest once for each version of it.
$k = 'HKLM:\SOFTWARE\ManifestOS'; New-Item $k | Out-Null
$had = Get-ItemProperty $k
if ($had.Policy -ne '#VERSION#') {
#POLICY#
    # Both opened a terminal at every sign-in. One waits for the WinApps launcher, which isn't used, the other told nobody.
    foreach ($t in 'TimeSync', 'ManifestOS Browser Watch') { Unregister-ScheduledTask $t -Confirm:$false }
    Set-ItemProperty $k 'Policy' '#VERSION#'
}

# A bigger disk is only room behind C: until C: gets it. Windows puts its recovery partition in between,
# and one that never starts it can do without.
$want = "$(Get-Content "$dir\disk")".Trim()
if ($want -and $had.Disk -ne $want) {
    $p = Get-Partition -DriveLetter C
    if ((Get-Disk $p.DiskNumber).LargestFreeExtent -gt 1GB) {
        $rec = Get-Partition -DiskNumber $p.DiskNumber | Where-Object { $_.Offset -gt $p.Offset -and $_.Type -eq 'Recovery' }
        if ($rec) {
            reagentc /disable | Out-Null
            $rec | ForEach-Object { Remove-Partition -DiskNumber $p.DiskNumber -PartitionNumber $_.PartitionNumber -Confirm:$false }
        }
        Resize-Partition -DriveLetter C -Size (Get-PartitionSupportedSize -DriveLetter C).SizeMax
    }
    Set-ItemProperty $k 'Disk' $want
}

# It stood still while the computer slept.
Start-Service w32time; w32tm /resync | Out-Null

# Without it nothing opens, and the connection stays silent.
if ($agent.HasExited -and $agent.ExitCode -ne 0) { Start-Process $exe -ArgumentList "`"$dir`"" }
