# Testlab: on a clone's seed disc as testlab\specialize.ps1; run as SYSTEM in the specialize
# pass of the clone's first boot by the golden image's bootstrap script.
#  * sets the computer name (from the clone's answer file next to it),
#  * notes when the answer file's local account already exists (an image made from a machine,
#    custom image): Windows Setup then keeps the account and its profile and sets its password from
#    the answer file in the oobeSystem pass (seen live). Changing it here doesn't work: the
#    Workstation service isn't running yet in this pass,
#  * sets machine policies: no automatic Store app updates, no Server Manager at sign-in,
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

$x = $null
try { [xml]$x = Get-Content -Path $src -Raw } catch { Log "Couldn't read the answer file: $_" }

if ($x) {
    try {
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
    } catch { Log "Couldn't set the computer name: $_" }
}

if ($x) {
    try {
        $acct = @($x.GetElementsByTagName('LocalAccount'))[0]
        if ($acct) {
            $user = @($acct.GetElementsByTagName('Name'))[0].InnerText
            & net.exe user $user *> $null
            if ($user -and $LASTEXITCODE -eq 0) {
                Log "Account $user exists already (image made from a machine); setup sets its password"
            }
        }
    } catch { Log "Couldn't look up the local account: $_" }
}

# Machine policies, also applied to clones of older images that predate them in the golden
# build: no automatic Store app updates (sysprep refuses Store apps updated for one user, so
# "Make base image" would have to remove them), no suggested Store apps, no Server Manager
# at sign-in on Windows Server. To let the Store update apps on one machine, delete the
# AutoDownload values (see Testlab's docs: Images > Base image from a machine).
$policies = @(
    @('HKLM:\SOFTWARE\Policies\Microsoft\WindowsStore', 'AutoDownload', 2),
    @('HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsStore\WindowsUpdate', 'AutoDownload', 2),
    @('HKLM:\SOFTWARE\Policies\Microsoft\Windows\CloudContent', 'DisableWindowsConsumerFeatures', 1),
    @('HKLM:\SOFTWARE\Policies\Microsoft\Windows\Server\ServerManager', 'DoNotOpenAtLogon', 1),
    @('HKLM:\SOFTWARE\Policies\Microsoft\Windows\Personalization', 'NoLockScreen', 1),
    @('HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System', 'DisableCAD', 1),
    @('HKLM:\SYSTEM\CurrentControlSet\Control\TimeZoneInformation', 'RealTimeIsUniversal', 1)
)
foreach ($p in $policies) {
    try {
        # New-Item -Force on a key that exists would empty it.
        if (-not (Test-Path $p[0])) { New-Item -Path $p[0] -Force -ErrorAction Stop | Out-Null }
        New-ItemProperty -Path $p[0] -Name $p[1] -Value $p[2] -PropertyType DWord -Force -ErrorAction Stop | Out-Null
        Log "Policy $($p[0]) $($p[1]) = $($p[2])"
    } catch { Log "Couldn't set $($p[0]) $($p[1]): $_" }
}
try {
    & tzutil.exe /s 'UTC'
    Log 'Timezone set to UTC'
} catch { Log "Couldn't set timezone to UTC: $_" }

$dir = 'C:\Windows\Panther\Unattend'
New-Item -Path $dir -ItemType Directory -Force | Out-Null
Copy-Item -Path $src -Destination "$dir\Unattend.xml" -Force
Set-ItemProperty -Path 'HKLM:\SYSTEM\Setup' -Name UnattendFile -Value "$dir\Unattend.xml"
Log 'Clone answer file in place for the oobeSystem pass'
