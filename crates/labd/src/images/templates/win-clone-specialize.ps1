# Testlab: on a clone's seed disc as testlab\specialize.ps1; run as SYSTEM in the specialize
# pass of the clone's first boot by the golden image's bootstrap script.
#  * sets the computer name (from the clone's answer file next to it),
#  * puts that answer file where Windows Setup looks for the oobeSystem pass (skip the setup
#    screens, create the local account, sign it in once). Setup rewrites
#    C:\Windows\Panther\unattend.xml at the end of this pass, so the file goes to
#    C:\Windows\Panther\Unattend\Unattend.xml and HKLM\SYSTEM\Setup\UnattendFile points at it.
# Never logs the answer file's contents (it holds the account's password).
param([string]$Seed)
$ErrorActionPreference = 'Continue'
$log = 'C:\Windows\Temp\testlab-specialize.log'
function Log($m) { Add-Content -Path $log -Value ("{0} {1}" -f (Get-Date -Format u), $m) }

$src = Join-Path $Seed 'autounattend.xml'
if (-not (Test-Path $src)) { Log "No answer file on $Seed"; exit 0 }
Log "Seed disc: $Seed"

try {
    [xml]$x = Get-Content -Path $src -Raw
    $name = $x.unattend.settings |
        Where-Object { $_.pass -eq 'specialize' } |
        ForEach-Object { $_.component } |
        ForEach-Object { $_.ComputerName } |
        Where-Object { $_ } |
        Select-Object -First 1
    if ($name) {
        $cn = 'HKLM:\SYSTEM\CurrentControlSet\Control\ComputerName'
        Set-ItemProperty -Path "$cn\ComputerName" -Name ComputerName -Value $name
        $tcp = 'HKLM:\SYSTEM\CurrentControlSet\Services\Tcpip\Parameters'
        Set-ItemProperty -Path $tcp -Name 'NV Hostname' -Value $name
        Log "Computer name: $name"
    }
} catch { Log "Couldn't read the computer name: $_" }

$dir = 'C:\Windows\Panther\Unattend'
New-Item -Path $dir -ItemType Directory -Force | Out-Null
Copy-Item -Path $src -Destination "$dir\Unattend.xml" -Force
Set-ItemProperty -Path 'HKLM:\SYSTEM\Setup' -Name UnattendFile -Value "$dir\Unattend.xml"
Log 'Clone answer file in place for the oobeSystem pass'
