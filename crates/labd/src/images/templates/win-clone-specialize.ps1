# Testlab: on a clone's seed disc as testlab\specialize.ps1; run as SYSTEM in the specialize
# pass of the clone's first boot by the golden image's bootstrap script.
#  * sets the computer name (from the clone's answer file next to it),
#  * if the answer file's local account already exists (an image made from a machine, WP-21):
#    sets its password to the clone's own and leaves it out of the copied answer file, so
#    Windows Setup doesn't try to create it again,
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

$modified = $false
if ($x) {
    try {
        $acct = @($x.GetElementsByTagName('LocalAccount'))[0]
        if ($acct) {
            $user = @($acct.GetElementsByTagName('Name'))[0].InnerText
            & net.exe user $user *> $null
            if ($user -and $LASTEXITCODE -eq 0) {
                $pw = @($acct.GetElementsByTagName('Value'))[0].InnerText
                $u = [ADSI]"WinNT://./$user,user"
                $u.SetPassword($pw)
                # Enabled (clear ACCOUNTDISABLE), password never expires.
                $u.UserFlags.Value = ($u.UserFlags.Value -band (-bnot 0x2)) -bor 0x10000
                $u.SetInfo()
                & net.exe localgroup Administrators $user /add *> $null
                $accounts = $acct.ParentNode.ParentNode
                [void]$accounts.ParentNode.RemoveChild($accounts)
                $modified = $true
                Log "Account $user exists already (image made from a machine): password set"
            }
        }
    } catch { Log "Couldn't update the existing account: $_" }
}

$dir = 'C:\Windows\Panther\Unattend'
New-Item -Path $dir -ItemType Directory -Force | Out-Null
if ($modified) {
    $x.Save("$dir\Unattend.xml")
} else {
    Copy-Item -Path $src -Destination "$dir\Unattend.xml" -Force
}
Set-ItemProperty -Path 'HKLM:\SYSTEM\Setup' -Name UnattendFile -Value "$dir\Unattend.xml"
Log 'Clone answer file in place for the oobeSystem pass'
