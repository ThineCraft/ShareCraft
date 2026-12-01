<#
.SYNOPSIS
    Creates or updates a "ShareCraft Setup" app registration after one admin sign-in.

.DESCRIPTION
    ShareCraft Setup is the public client an admin signs in through when they click "Set up with
    Microsoft". It is registered in the Microsoft organisation that will own it: each ShareCraft
    installation can register its own through its setup command (which serves this script with
    -ShareCraft and -Code filled in), and a publisher can register one to build in as
    DEFAULT_SETUP_CLIENT_ID. It holds no secret, so its id is safe to share.

    This script signs you in in your browser (the authorization code flow with PKCE, answered on a
    short-lived http://localhost address) through Microsoft's own "Microsoft Graph Command Line Tools"
    public client (used only for this one-off job), then creates the registration, or brings an
    existing one up to date. Run it again at any time: it never makes a second copy. A
    registration deleted in the last 30 days is brought back from deleted items, because Microsoft
    keeps its name and will not make a new one under it.

    The registration it writes:
      - name "ShareCraft Setup", accounts in any organisational directory
      - public client flows allowed, native redirect URI, plus (with -ShareCraft) that ShareCraft's
        own sign-in callback address; redirect addresses already on the registration are kept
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
    ShareCraft serves this script with both already filled in. The script registers
    <ShareCraft>/api/microsoft365/signin-callback as a redirect address and posts it back too.
    With -ShareCraft alone (no -Code) it only registers that redirect address and posts nothing;
    use this for a ShareCraft whose setup client is fixed by SHARECRAFT_GRAPH_SETUP_CLIENT_ID.

.PARAMETER Code
    The one-time code of the setup command (with -ShareCraft).

.PARAMETER NoBrowser
    Print the sign-in address instead of opening the browser (to paste it yourself, or to test).

.EXAMPLE
    .\scripts\register-sharecraft-setup.ps1
    Registers the client for a publisher (then register each ShareCraft address, as below).

.EXAMPLE
    .\scripts\register-sharecraft-setup.ps1 -ShareCraft https://sharecraft.example.com
    Also registers that ShareCraft's sign-in callback; prints the client id to set as
    SHARECRAFT_GRAPH_SETUP_CLIENT_ID on that ShareCraft.
#>
[CmdletBinding()]
param(
    [string]$Tenant = 'organizations',
    [string]$LoginBase = 'https://login.microsoftonline.com',
    [string]$GraphBase = 'https://graph.microsoft.com',
    [string]$ShareCraft = '',
    [string]$Code = '',
    [switch]$NoBrowser
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($Code -and -not $ShareCraft) {
    Write-Warning 'Give -ShareCraft with -Code.'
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
    foreach ($name in @('id_token', 'access_token')) {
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
    # Windows PowerShell 5 sometimes leaves ErrorDetails empty; read the answer itself then.
    if (-not $text) {
        try {
            $response = $ErrorRecord.Exception.Response
            if ($response -and ($response.PSObject.Methods.Name -contains 'GetResponseStream')) {
                $stream = $response.GetResponseStream()
                if ($stream.CanSeek) { $stream.Position = 0 }
                $text = (New-Object IO.StreamReader($stream)).ReadToEnd()
            }
        } catch { $text = $null }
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

# True when Microsoft refused in a way that means the Graph CLI app or the sign-in is
# blocked for this organisation: Conditional Access, consent, unverified app, app not found.
function Test-SignInBlocked {
    param($Body)
    if (-not $Body) { return $false }
    $names = $Body.PSObject.Properties.Name
    $error_ = if ($names -contains 'error') { [string]$Body.error } else { '' }
    if ($error_ -eq 'access_denied' -or $error_ -eq 'unauthorized_client') { return $true }
    $text = if ($names -contains 'error_description') { [string]$Body.error_description } else { '' }
    if ($names -contains 'error_codes') { $text += ' ' + (($Body.error_codes | ForEach-Object { "AADSTS$_" }) -join ' ') }
    return [bool]($text -match 'AADSTS(5300[0-4]|530035|65001|90094|90095|700016)(?!\d)')
}

function Get-SignInFailure {
    param([string]$Prefix, $ErrorRecord)
    $body = Get-ErrorBody $ErrorRecord
    $detail = if ($body -and ($body.PSObject.Properties.Name -contains 'error_description')) { $body.error_description } else { $ErrorRecord.Exception.Message }
    $message = "${Prefix}: $detail"
    if (Test-SignInBlocked $body) { $message += " $ByHandSentence" }
    return $message
}

# 32 random bytes, base64url without padding (verifier, state and nonce).
function New-RandomToken {
    $bytes = New-Object byte[] 32
    $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
    return [Convert]::ToBase64String($bytes).TrimEnd('=').Replace('+', '-').Replace('/', '_')
}

function Get-Sha256Base64Url {
    param([string]$Text)
    $sha = [Security.Cryptography.SHA256]::Create()
    try { $hash = $sha.ComputeHash([Text.Encoding]::ASCII.GetBytes($Text)) } finally { $sha.Dispose() }
    return [Convert]::ToBase64String($hash).TrimEnd('=').Replace('+', '-').Replace('/', '_')
}

# A free local port: bind port 0 on the loopback address, read it, let it go.
function Get-FreeLoopbackPort {
    $probe = New-Object Net.Sockets.TcpListener ([Net.IPAddress]::Loopback), 0
    try {
        $probe.Start()
        return ([Net.IPEndPoint]$probe.LocalEndpoint).Port
    } finally {
        $probe.Stop()
    }
}

function Open-InBrowser {
    param([string]$Url)
    try {
        if ($PSVersionTable.PSVersion.Major -lt 6 -or $IsWindows) {
            Start-Process $Url
        } elseif ($IsMacOS) {
            Start-Process 'open' -ArgumentList $Url
        } else {
            Start-Process 'xdg-open' -ArgumentList $Url
        }
        return $true
    } catch {
        return $false
    }
}

function Send-BrowserPage {
    param($Context, [int]$Status, [string]$Sentence)
    $page = "<!doctype html><html><head><meta charset=`"utf-8`"><title>ShareCraft Setup</title></head><body><p>$Sentence</p></body></html>"
    $bytes = [Text.Encoding]::UTF8.GetBytes($page)
    # A browser that already hung up (favicon abort, closed tab) must not end the sign-in.
    try {
        $Context.Response.StatusCode = $Status
        $Context.Response.ContentType = 'text/html; charset=utf-8'
        $Context.Response.Headers.Add('Cache-Control', 'no-store')
        $Context.Response.Headers.Add('Referrer-Policy', 'no-referrer')
        $Context.Response.ContentLength64 = $bytes.Length
        $Context.Response.OutputStream.Write($bytes, 0, $bytes.Length)
    } catch {
        $null = $_
    }
    try { $Context.Response.Close() } catch { $null = $_ }
}
# Waits for Microsoft's redirect to the loopback address. Returns the code; throws a plain
# sentence when the sign-in is refused or never arrives. Always stops the listener.
function Receive-AuthorizationCode {
    param([string]$Redirect, [string]$State, [string]$Url)
    $listener = New-Object Net.HttpListener
    $listener.Prefixes.Add($Redirect)
    try {
        $listener.Start()
        Write-Host ''
        if ($ShareCraft) {
            Write-Host 'Sign in as an administrator of your Microsoft organisation (Global Administrator,'
            Write-Host 'Application Administrator or Cloud Application Administrator).'
        } else {
            Write-Host 'Sign in as an administrator of the Microsoft organisation that will own ShareCraft Setup'
            Write-Host '(Global Administrator, Application Administrator or Cloud Application Administrator).'
        }
        Write-Host 'Microsoft will name the app "Microsoft Graph Command Line Tools"; that is expected.'
        Write-Host ''
        if ($NoBrowser) {
            Write-Host 'Open this address in your browser:'
        } elseif (Open-InBrowser $Url) {
            Write-Host 'Your browser should open at Microsoft''s sign-in page. If it does not, open this address:'
        } else {
            Write-Host 'Could not open a browser. Open this address yourself:'
        }
        Write-Host ''
        Write-Host $Url
        Write-Host ''
        Write-Host 'Waiting for you to finish (up to 5 minutes)...'

        $deadline = (Get-Date).AddMinutes(5)
        $pending = $listener.BeginGetContext($null, $null)
        while ($true) {
            # Short slices, so Ctrl+C still works.
            while (-not $pending.AsyncWaitHandle.WaitOne(300)) {
                if ((Get-Date) -ge $deadline) {
                    throw 'No sign-in arrived within 5 minutes. Run the script again.'
                }
            }
            if ((Get-Date) -ge $deadline) { throw 'No sign-in arrived within 5 minutes. Run the script again.' }
            $context = $listener.EndGetContext($pending)
            $query = $context.Request.QueryString
            $gotState = $query['state']
            if ((-not $gotState) -or ($gotState -cne $State) -or (-not ($query['code'] -or $query['error']))) {
                # A favicon request or a stray visit: not the answer.
                Send-BrowserPage $context 404 'Nothing here.'
                $pending = $listener.BeginGetContext($null, $null)
                continue
            }
            if ($query['error']) {
                Send-BrowserPage $context 200 'The sign-in did not finish. Go back to PowerShell.'
                $refusal = [pscustomobject]@{ error = [string]$query['error']; error_description = [string]$query['error_description'] }
                $detail = if ($refusal.error_description) { $refusal.error_description } else { $refusal.error }
                $message = "The sign-in failed: $detail"
                if (Test-SignInBlocked $refusal) { $message += " $ByHandSentence" }
                throw $message
            }
            $authCode = [string]$query['code']
            Send-BrowserPage $context 200 'Signed in. You can close this tab and go back to PowerShell.'
            return $authCode
        }
    } finally {
        $listener.Stop()
        $listener.Close()
    }
}

function Invoke-SetupSignIn {
    $scope = 'openid profile https://graph.microsoft.com/Application.ReadWrite.All'
    $port = Get-FreeLoopbackPort
    # Microsoft ignores the port of a localhost address, so any free port matches the registered one.
    $redirect = "http://localhost:$port/"
    $verifier = New-RandomToken
    $state = New-RandomToken
    $nonce = New-RandomToken
    $parts = [ordered]@{
        client_id             = $GraphCliClientId
        response_type         = 'code'
        redirect_uri          = $redirect
        response_mode         = 'query'
        scope                 = $scope
        state                 = $state
        nonce                 = $nonce
        code_challenge        = (Get-Sha256Base64Url $verifier)
        code_challenge_method = 'S256'
        prompt                = 'select_account'
    }
    $pairs = foreach ($key in $parts.Keys) { "$key=$([Uri]::EscapeDataString([string]$parts[$key]))" }
    $url = "$LoginBase/$Tenant/oauth2/v2.0/authorize?" + ($pairs -join '&')

    $authCode = Receive-AuthorizationCode -Redirect $redirect -State $state -Url $url

    try {
        $token = Invoke-RestMethod -Method Post -Uri "$LoginBase/$Tenant/oauth2/v2.0/token" `
            -ContentType 'application/x-www-form-urlencoded' `
            -Body @{
                grant_type    = 'authorization_code'
                client_id     = $GraphCliClientId
                code          = $authCode
                redirect_uri  = $redirect
                code_verifier = $verifier
                scope         = $scope
            }
    } catch {
        throw (Get-SignInFailure 'The sign-in failed' $_)
    }
    if ($token.PSObject.Properties.Name -contains 'id_token') {
        $claims = Get-TokenClaims ([string]$token.id_token)
        if (-not $claims -or -not ($claims.PSObject.Properties.Name -contains 'nonce') -or $claims.nonce -cne $nonce) {
            throw 'The sign-in answer did not match this run. Run the script again.'
        }
    }
    return $token
}
function Invoke-Graph {
    param(
        [string]$Method,
        [string]$Path,
        $Body = $null,
        [hashtable]$Headers = @{},
        [switch]$NotFoundIsNull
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
        if ($NotFoundIsNull -and $status -eq 404) { return $null }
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

    # PATCH replaces the whole redirect list, so read what is registered and send the merged list.
    $existing = Invoke-Graph -Method Get -Path "applications(uniqueName='$UniqueName')?`$select=id,appId,publicClient" -NotFoundIsNull
    $restored = $null
    if (-not $existing) {
        # A registration deleted in the last 30 days still holds its unique name, and Microsoft
        # refuses to make a new one under it. Bring the deleted one back and bring it up to date.
        $next = "directory/deletedItems/microsoft.graph.application?`$select=id,appId,uniqueName,publicClient&`$top=999"
        while ($next -and -not $existing) {
            $page = Invoke-Graph -Method Get -Path $next
            $existing = @($page.value | Where-Object {
                ($_.PSObject.Properties.Name -contains 'uniqueName') -and $_.uniqueName -eq $UniqueName
            }) | Select-Object -First 1
            $next = $null
            if ($page.PSObject.Properties.Name -contains '@odata.nextLink') {
                $next = ([string]$page.'@odata.nextLink').Substring("$GraphBase/v1.0/".Length)
            }
        }
        if ($existing) {
            # An empty JSON body: with none, PowerShell sends a form content type, which Graph refuses (415).
            Invoke-Graph -Method Post -Path "directory/deletedItems/$($existing.id)/restore" -Body @{} | Out-Null
            $restored = $existing
            Write-Host "Brought back the '$DisplayName' registration from deleted items (Microsoft keeps a deleted registration's name for 30 days)."
        }
    }
    $redirects = New-Object Collections.Generic.List[string]
    if ($existing -and ($existing.PSObject.Properties.Name -contains 'publicClient') -and $existing.publicClient `
            -and ($existing.publicClient.PSObject.Properties.Name -contains 'redirectUris')) {
        foreach ($uri in @($existing.publicClient.redirectUris)) { if ($uri) { $redirects.Add([string]$uri) } }
    }
    $callback = if ($ShareCraft) { "$ShareCraft/api/microsoft365/signin-callback" } else { '' }
    foreach ($uri in @($NativeRedirect, $callback)) {
        if ($uri -and -not ($redirects | Where-Object { $_ -ieq $uri })) { $redirects.Add($uri) }
    }

    $registration = @{
        displayName            = $DisplayName
        signInAudience         = 'AzureADMultipleOrgs'
        isFallbackPublicClient = $true
        publicClient           = @{ redirectUris = @($redirects) }
        requiredResourceAccess = @(@{ resourceAppId = $GraphAppId; resourceAccess = @($access) })
    }

    # A registration just brought back can take a few seconds to be writable everywhere.
    $tries = if ($restored) { 6 } else { 1 }
    for ($try = 1; ; $try++) {
        try {
            $created = Invoke-Graph -Method Patch -Path "applications(uniqueName='$UniqueName')" `
                -Body $registration -Headers @{ Prefer = 'create-if-missing' }
            break
        } catch {
            if ($try -ge $tries) { throw }
            Start-Sleep -Seconds 5
        }
    }
    if ($created -and ($created.PSObject.Properties.Name -contains 'appId')) {
        $app = $created
        Write-Host "Created the '$DisplayName' registration."
    } else {
        $app = Invoke-Graph -Method Get -Path "applications(uniqueName='$UniqueName')?`$select=id,appId,displayName" -NotFoundIsNull
        if (-not $app -and $restored) { $app = $restored }
        if (-not $app) { throw "Microsoft did not return the '$DisplayName' registration. Run this again in a minute." }
        Write-Host "Updated the existing '$DisplayName' registration."
    }

    if ($ShareCraft -and $Code) {
        if (-not $TenantId) { throw 'The sign-in did not say which organisation it belongs to.' }
        $payload = @{ client_id = [string]$app.appId; tenant_id = $TenantId; redirect_uri = $callback } | ConvertTo-Json -Compress
        try {
            Invoke-RestMethod -Method Post -Uri "$ShareCraft/api/microsoft365/setup-script/$Code" `
                -ContentType 'application/json' -Body ([Text.Encoding]::UTF8.GetBytes($payload)) | Out-Null
        } catch {
            if ((Get-StatusCode $_) -eq 410) {
                throw 'This setup command was already used. Make a new one in ShareCraft.'
            }
            $status = Get-StatusCode $_
            if ($status -eq 0) { throw "ShareCraft could not be reached at $ShareCraft. Check the address and make a new setup command in ShareCraft." }
            throw "ShareCraft did not accept the setup client ($status). Make a new setup command in ShareCraft."
        }
        Write-Host ''
        Write-Host 'ShareCraft has the setup client. Go back to your browser.'
    } else {
        Write-Host ''
        Write-Host "Application (client) id: $($app.appId)"
        Write-Host ''
        if ($ShareCraft) {
            Write-Host "Registered the ShareCraft address $callback. Set SHARECRAFT_GRAPH_SETUP_CLIENT_ID=$($app.appId) on that ShareCraft."
        } else {
            Write-Host 'This id is not secret. Put it into ShareCraft as DEFAULT_SETUP_CLIENT_ID'
            Write-Host '(crates/server/src/config.rs), or set SHARECRAFT_GRAPH_SETUP_CLIENT_ID to try it first.'
            Write-Host 'ShareCraft''s own sign-in also needs its address registered: run this again with'
            Write-Host '-ShareCraft <address>, or add <address>/api/microsoft365/signin-callback under'
            Write-Host 'Mobile and desktop applications on the registration.'
        }
        Write-Host 'Microsoft can take a few minutes to make a new registration usable everywhere.'
    }
} catch {
    # Plain words, no red error record: under `irm | iex` that would show script positions.
    Write-Warning $_.Exception.Message
} finally {
    $Token = $null
    $TenantId = $null
}
