<#
.SYNOPSIS
    Creates or updates a "ShareCraft Setup" app registration after one admin sign-in.

.DESCRIPTION
    ShareCraft Setup is the public client an admin signs in through when they click "Set up with
    Microsoft". It is registered in the Microsoft organisation that will own it: each ShareCraft
    installation can register its own through its setup command (which serves this script with
    -ShareCraft and -Code filled in), and a publisher can register one to build in as
    DEFAULT_SETUP_CLIENT_ID. It holds no secret, so its id is safe to share.

    This script signs you in with a device code through Microsoft's own "Microsoft Graph Command
    Line Tools" public client (used only for this one-off job), then creates the registration,
    or brings an existing one up to date. Run it again at any time: it never makes a second copy.

    The registration it writes:
      - name "ShareCraft Setup", accounts in any organisational directory
      - public client flows allowed, native redirect URI
      - delegated Microsoft Graph permissions: openid, Application.ReadWrite.All,
        AppRoleAssignment.ReadWrite.All, Sites.FullControl.All (no consent granted here;
        each customer's admin consents when they sign in)

    The sign-in token stays in memory and is never printed or written to disk.

.PARAMETER Tenant
    The tenant to sign in to: "organizations" (default) for your work account's home tenant, or
    the tenant id or domain of the organisation that will own ShareCraft Setup if your account belongs to several.

.PARAMETER LoginBase
    The sign-in service. Change it only to test against `cargo xtask fake-graph`.

.PARAMETER GraphBase
    Microsoft Graph's address. Change it only to test against `cargo xtask fake-graph`.

.PARAMETER ShareCraft
    The address of a ShareCraft server that made a one-time setup command (with -Code). When both
    are given, the script posts the new client id and the organisation id back to that server.
    ShareCraft serves this script with both already filled in.

.PARAMETER Code
    The one-time code of the setup command (with -ShareCraft).

.EXAMPLE
    .\scripts\register-sharecraft-setup.ps1
#>
[CmdletBinding()]
param(
    [string]$Tenant = 'organizations',
    [string]$LoginBase = 'https://login.microsoftonline.com',
    [string]$GraphBase = 'https://graph.microsoft.com',
    [string]$ShareCraft = '',
    [string]$Code = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ([bool]$ShareCraft -ne [bool]$Code) {
    Write-Warning 'Give both -ShareCraft and -Code, or neither.'
    return
}
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

# Microsoft's "Microsoft Graph Command Line Tools" public client (the one Graph PowerShell uses).
$GraphCliClientId = '14d82eec-204b-4c2f-b7e8-296a70dab67e'
# Microsoft Graph's own application id.
$GraphAppId = '00000003-0000-0000-c000-000000000000'
# Fixed unique name, so running again updates the same registration.
$UniqueName = 'thinecraft-sharecraft-setup'
$DisplayName = 'ShareCraft Setup'
$NativeRedirect = 'https://login.microsoftonline.com/common/oauth2/nativeclient'
$DelegatedScopes = @('openid', 'Application.ReadWrite.All', 'AppRoleAssignment.ReadWrite.All', 'Sites.FullControl.All')

$LoginBase = $LoginBase.TrimEnd('/')
$GraphBase = $GraphBase.TrimEnd('/')
$ShareCraft = $ShareCraft.TrimEnd('/')

# The claims in the middle part of a token, or $null when it is not a readable token.
function Get-TokenClaims {
    param([string]$Jwt)
    $parts = $Jwt.Split('.')
    if ($parts.Count -lt 2 -or -not $parts[1]) { return $null }
    $middle = $parts[1].Replace('-', '+').Replace('_', '/')
    while ($middle.Length % 4 -ne 0) { $middle += '=' }
    try {
        return [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($middle)) | ConvertFrom-Json
    } catch {
        return $null
    }
}

# The organisation (tenant) id the signed-in token belongs to: from the access token, or from the
# ID token when the access token is not a readable one.
function Get-TenantId {
    param($TokenAnswer)
    foreach ($name in @('access_token', 'id_token')) {
        if ($TokenAnswer.PSObject.Properties.Name -notcontains $name) { continue }
        $claims = Get-TokenClaims ([string]$TokenAnswer.$name)
        if ($claims -and ($claims.PSObject.Properties.Name -contains 'tid') -and $claims.tid) {
            return [string]$claims.tid
        }
    }
    return $null
}

function Get-ErrorBody {
    param($ErrorRecord)
    $text = $null
    if ($ErrorRecord.ErrorDetails -and $ErrorRecord.ErrorDetails.Message) {
        $text = $ErrorRecord.ErrorDetails.Message
    }
    if (-not $text) { return $null }
    try { return $text | ConvertFrom-Json } catch { return $null }
}

function Get-StatusCode {
    param($ErrorRecord)
    $response = $ErrorRecord.Exception.Response
    if ($response) { return [int]$response.StatusCode }
    return 0
}

$ByHandSentence = 'If your organisation blocks this, set ShareCraft up by hand with the steps on the Sharing settings page.'

# True when Microsoft refused in a way that means the Graph CLI app or device-code sign-in is
# blocked for this organisation: Conditional Access, consent, unverified app, app not found.
function Test-SignInBlocked {
    param($Body)
    if (-not $Body) { return $false }
    $names = $Body.PSObject.Properties.Name
    $error_ = if ($names -contains 'error') { [string]$Body.error } else { '' }
    if ($error_ -eq 'access_denied' -or $error_ -eq 'unauthorized_client') { return $true }
    $text = if ($names -contains 'error_description') { [string]$Body.error_description } else { '' }
    if ($names -contains 'error_codes') { $text += ' ' + (($Body.error_codes | ForEach-Object { "AADSTS$_" }) -join ' ') }
    return [bool]($text -match 'AADSTS(5300[0-4]|65001|90094|90095|700016)(?!\d)')
}

function Get-SignInFailure {
    param([string]$Prefix, $ErrorRecord)
    $body = Get-ErrorBody $ErrorRecord
    $detail = if ($body -and ($body.PSObject.Properties.Name -contains 'error_description')) { $body.error_description } else { $ErrorRecord.Exception.Message }
    $message = "${Prefix}: $detail"
    if (Test-SignInBlocked $body) { $message += " $ByHandSentence" }
    return $message
}

function Invoke-SetupSignIn {
    $scope = 'openid https://graph.microsoft.com/Application.ReadWrite.All'
    try {
        $device = Invoke-RestMethod -Method Post -Uri "$LoginBase/$Tenant/oauth2/v2.0/devicecode" `
            -ContentType 'application/x-www-form-urlencoded' `
            -Body @{ client_id = $GraphCliClientId; scope = $scope }
    } catch {
        throw (Get-SignInFailure 'The sign-in could not start' $_)
    }

    Write-Host ''
    if ($ShareCraft) {
        Write-Host 'Sign in as an administrator of your Microsoft organisation (Global Administrator,'
        Write-Host 'Application Administrator or Cloud Application Administrator):'
    } else {
        Write-Host 'Sign in as an administrator of the Microsoft organisation that will own ShareCraft Setup'
        Write-Host '(Global Administrator, Application Administrator or Cloud Application Administrator):'
    }
    Write-Host ''
    Write-Host "  1. Open  $($device.verification_uri)"
    Write-Host "  2. Enter $($device.user_code)"
    Write-Host ''
    Write-Host 'Microsoft will name the app "Microsoft Graph Command Line Tools"; that is expected.'
    Write-Host 'Waiting for you to finish...'

    $interval = [Math]::Max([int]$device.interval, 1)
    $deadline = (Get-Date).AddSeconds([int]$device.expires_in)
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Seconds $interval
        try {
            $token = Invoke-RestMethod -Method Post -Uri "$LoginBase/$Tenant/oauth2/v2.0/token" `
                -ContentType 'application/x-www-form-urlencoded' `
                -Body @{
                    grant_type  = 'urn:ietf:params:oauth:grant-type:device_code'
                    client_id   = $GraphCliClientId
                    device_code = $device.device_code
                }
            return $token
        } catch {
            $failure = $_
            $body = Get-ErrorBody $failure
            $code = if ($body -and ($body.PSObject.Properties.Name -contains 'error')) { $body.error } else { $null }
            switch ($code) {
                'authorization_pending' { continue }
                'slow_down' { $interval += 5; continue }
                'authorization_declined' { throw 'The sign-in was declined.' }
                'expired_token' { throw 'The code expired before the sign-in finished. Run the script again.' }
                'bad_verification_code' { throw 'Microsoft did not recognise the code. Run the script again.' }
                default { throw (Get-SignInFailure 'The sign-in failed' $failure) }
            }
        }
    }
    throw 'The code expired before the sign-in finished. Run the script again.'
}

function Invoke-Graph {
    param(
        [string]$Method,
        [string]$Path,
        $Body = $null,
        [hashtable]$Headers = @{}
    )
    $all = @{ Authorization = "Bearer $Token" }
    foreach ($key in $Headers.Keys) { $all[$key] = $Headers[$key] }
    $arguments = @{ Method = $Method; Uri = "$GraphBase/v1.0/$Path"; Headers = $all }
    if ($null -ne $Body) {
        $arguments.ContentType = 'application/json'
        $arguments.Body = [Text.Encoding]::UTF8.GetBytes(($Body | ConvertTo-Json -Depth 10))
    }
    try {
        return Invoke-RestMethod @arguments
    } catch {
        $status = Get-StatusCode $_
        $body = Get-ErrorBody $_
        $message = if ($body -and ($body.PSObject.Properties.Name -contains 'error')) { $body.error.message } else { $_.Exception.Message }
        if ($status -eq 403) {
            throw "Microsoft refused '$Method $Path': your account needs Global Administrator, Application Administrator or Cloud Application Administrator. ($message)"
        }
        throw "Microsoft refused '$Method $Path' ($status): $message"
    }
}

# The token lives in this scope only (not $script:), so a script run with `irm | iex` leaves
# nothing behind in the caller's session.
$Token = $null
try {
    $answer = Invoke-SetupSignIn
    $Token = $answer.access_token
    $TenantId = Get-TenantId $answer
    $answer = $null
    Write-Host 'Signed in.'

    # Look the delegated permission ids up by name rather than trusting copied GUIDs.
    $graphSp = Invoke-Graph -Method Get -Path "servicePrincipals(appId='$GraphAppId')?`$select=id,appId,oauth2PermissionScopes"
    $access = foreach ($name in $DelegatedScopes) {
        $found = @($graphSp.oauth2PermissionScopes | Where-Object { $_.value -eq $name })
        if ($found.Count -ne 1) { throw "Microsoft Graph has no delegated permission named $name." }
        @{ id = $found[0].id; type = 'Scope' }
    }

    $registration = @{
        displayName            = $DisplayName
        signInAudience         = 'AzureADMultipleOrgs'
        isFallbackPublicClient = $true
        publicClient           = @{ redirectUris = @($NativeRedirect) }
        requiredResourceAccess = @(@{ resourceAppId = $GraphAppId; resourceAccess = @($access) })
    }

    $created = Invoke-Graph -Method Patch -Path "applications(uniqueName='$UniqueName')" `
        -Body $registration -Headers @{ Prefer = 'create-if-missing' }
    if ($created -and ($created.PSObject.Properties.Name -contains 'appId')) {
        $app = $created
        Write-Host "Created the '$DisplayName' registration."
    } else {
        $app = Invoke-Graph -Method Get -Path "applications(uniqueName='$UniqueName')?`$select=id,appId,displayName"
        Write-Host "Updated the existing '$DisplayName' registration."
    }

    if ($ShareCraft) {
        if (-not $TenantId) { throw 'The sign-in did not say which organisation it belongs to.' }
        $payload = @{ client_id = [string]$app.appId; tenant_id = $TenantId } | ConvertTo-Json -Compress
        try {
            Invoke-RestMethod -Method Post -Uri "$ShareCraft/api/microsoft365/setup-script/$Code" `
                -ContentType 'application/json' -Body ([Text.Encoding]::UTF8.GetBytes($payload)) | Out-Null
        } catch {
            if ((Get-StatusCode $_) -eq 410) {
                throw 'This setup command was already used. Make a new one in ShareCraft.'
            }
            throw "ShareCraft did not accept the setup client ($(Get-StatusCode $_)). Make a new setup command in ShareCraft."
        }
        Write-Host ''
        Write-Host 'ShareCraft has the setup client. Go back to your browser.'
    } else {
        Write-Host ''
        Write-Host "Application (client) id: $($app.appId)"
        Write-Host ''
        Write-Host 'This id is not secret. Put it into ShareCraft as DEFAULT_SETUP_CLIENT_ID'
        Write-Host '(crates/server/src/config.rs), or set SHARECRAFT_GRAPH_SETUP_CLIENT_ID to try it first.'
        Write-Host 'Microsoft can take a few minutes to make a new registration usable everywhere.'
    }
} catch {
    # Plain words, no red error record: under `irm | iex` that would show script positions.
    Write-Warning $_.Exception.Message
} finally {
    $Token = $null
    $TenantId = $null
}
