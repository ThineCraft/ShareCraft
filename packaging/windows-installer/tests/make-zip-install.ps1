# Makes a ShareCraft installed the way the zip installs it, for installer.Tests.ps1 to bring
# over: in the running account's own %LOCALAPPDATA% (the only place the installer brings one
# over from), with a database cluster of its own, left running. It is made with the zip's own
# functions (packaging\windows\scripts), so its files are what a real zip install leaves.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File make-zip-install.ps1 -PgRoot <folder>
#
# With -StartDatabase it makes nothing: it starts the database of the install made before, as
# the zip's start script does.
#
# Only for GitHub's runners: it writes into this account's real profile. Run it in Windows
# PowerShell 5.1, which the zip's scripts are written for. It needs an empty profile (no
# ShareCraft installed for this account) and changes nothing otherwise. It adds no
# administrator, no shortcut and no user variable: the tests do that. No password is printed.
#
# This file is kept ASCII so that Windows PowerShell reads it the same on every code page.
param(
    [string]$PgRoot,
    [switch]$StartDatabase,
    [int]$AppPort = 8790,
    [int]$PgPort = 5440,
    [int]$IcapPort = 1344
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$scripts = Join-Path $PSScriptRoot '..\..\windows\scripts'
$scripts = [System.IO.Path]::GetFullPath($scripts)
. (Join-Path $scripts 'common.ps1')
Clear-DatabaseEnvironment

if ($StartDatabase) {
    $paths = Get-ShareCraftPaths
    Start-Postgres -Paths $paths -PgBin $paths.PgBin
    exit 0
}
if (-not $PgRoot) { throw '-PgRoot is needed' }

# The cluster is made with install.ps1's own functions. The script itself would install, so
# only these functions are taken from it.
$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile((Join-Path $scripts 'install.ps1'), [ref]$tokens, [ref]$errors)
if ($errors) { throw "install.ps1 does not parse: $($errors[0].Message)" }
foreach ($name in 'New-Cluster', 'Write-ClusterSettings', 'New-ShareCraftDatabase') {
    $found = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if (-not $found) { throw "install.ps1 has no function $name" }
    . ([scriptblock]::Create($found.Extent.Text))
}

$paths = Get-ShareCraftPaths
foreach ($folder in $paths.Root, $paths.Program) {
    if (Test-Path -LiteralPath $folder) { throw "$folder is there already; it is left alone." }
}

New-Item -ItemType Directory -Force -Path (Join-Path $paths.Program 'pgsql') | Out-Null
Copy-Item -LiteralPath $scripts -Destination (Join-Path $paths.Program 'scripts') -Recurse
foreach ($part in 'bin', 'lib', 'share') {
    Copy-Item -LiteralPath (Join-Path $PgRoot $part) -Destination (Join-Path $paths.Program "pgsql\$part") -Recurse
}
Initialize-StateFolders -Paths $paths
Initialize-SafeTemp

$superPassword = New-RandomSecret
$rolePassword = New-RandomSecret
New-Cluster -Paths $paths -PgBin $paths.PgBin -SuperPassword $superPassword
Write-ClusterSettings -Paths $paths -Port $PgPort
Write-SettingsFile -Path $paths.SettingsFile -AppPort $AppPort -PgPort $PgPort -IcapPort $IcapPort
Start-Postgres -Paths $paths -PgBin $paths.PgBin
New-ShareCraftDatabase -Paths $paths -PgBin $paths.PgBin -Port $PgPort -SuperPassword $superPassword -RolePassword $rolePassword
Write-EnvFile -Path $paths.EnvFile -DatabaseUrl (New-DatabaseUrl -Password $rolePassword -Port $PgPort)
[System.IO.File]::WriteAllText((Join-Path $paths.Data 'from-the-zip.txt'), 'a file of the old install')
Write-Host "made a zip-style install in $($paths.Root)"
exit 0
