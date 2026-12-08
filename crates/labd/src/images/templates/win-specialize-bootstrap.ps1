# Testlab: baked into the golden image as C:\Windows\Setup\Scripts\testlab-specialize.ps1 and
# run as SYSTEM early in a clone's first boot (specialize pass; see win-generalize-unattend.xml).
# It only runs testlab\specialize.ps1 from the clone's seed disc (label TLSEED), so what happens
# at clone time can change without rebuilding golden images.
$log = 'C:\Windows\Temp\testlab-specialize.log'
$seed = $null
foreach ($i in 1..30) {
    $seed = [System.IO.DriveInfo]::GetDrives() |
        Where-Object { $_.IsReady -and $_.VolumeLabel -eq 'TLSEED' } |
        Select-Object -First 1
    if ($seed) { break }
    Start-Sleep -Seconds 1
}
if (-not $seed) {
    Add-Content -Path $log -Value "$(Get-Date -Format u) No seed disc (TLSEED): normal Windows setup"
    exit 0
}
$script = Join-Path $seed.RootDirectory.FullName 'testlab\specialize.ps1'
if (Test-Path $script) {
    & $script -Seed $seed.RootDirectory.FullName
} else {
    Add-Content -Path $log -Value "$(Get-Date -Format u) No testlab\specialize.ps1 on $($seed.Name)"
}
exit 0
