# ManifestOS: lists the apps in the Start menu, with their icons (generated; do not edit).
$ErrorActionPreference = 'SilentlyContinue'
$icons = "$PSScriptRoot\icons"; New-Item -ItemType Directory $icons -Force | Out-Null
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace Manifest -Name Icons -MemberDefinition '[DllImport("user32", CharSet = CharSet.Unicode)] public static extern int PrivateExtractIcons(string file, int index, int w, int h, IntPtr[] icon, int[] id, int n, int flags);'
$md5 = [Security.Cryptography.MD5]::Create()
function Save-Icon($exe) {
    $name = [BitConverter]::ToString($md5.ComputeHash([Text.Encoding]::UTF8.GetBytes($exe.ToLower()))).Replace('-', '').Substring(0, 16) + '.png'
    if (Test-Path "$icons\$name") { return $name }
    $h = [IntPtr[]]::new(1)
    if ([Manifest.Icons]::PrivateExtractIcons($exe, 0, 256, 256, $h, [int[]]::new(1), 1, 0) -lt 1 -or $h[0] -eq [IntPtr]::Zero) { return '' }
    [Drawing.Icon]::FromHandle($h[0]).ToBitmap().Save("$icons\$name", [Drawing.Imaging.ImageFormat]::Png)
    if (Test-Path "$icons\$name") { $name }
}
$sh = New-Object -ComObject WScript.Shell
$rows = foreach ($d in "$env:ProgramData\Microsoft\Windows\Start Menu\Programs", "$env:APPDATA\Microsoft\Windows\Start Menu\Programs") {
    foreach ($l in Get-ChildItem $d -Filter *.lnk -Recurse) {
        $t = $sh.CreateShortcut($l.FullName).TargetPath
        if ($t -notmatch '\.exe$' -or $t -match '\\windows\\' -or -not (Test-Path $t)) { continue }
        if ($l.BaseName -match 'uninstall|readme|help|licen|documentation|release notes|repair|modify') { continue }
        "$($l.BaseName)`t$t`t$(Save-Icon $t)"
    }
}
$rows | Sort-Object -Unique | Set-Content "$PSScriptRoot\apps.tsv" -Encoding UTF8
