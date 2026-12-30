# Runs the Windows installer for real: it installs, upgrades, fails on purpose, uninstalls and
# brings a zip install over, and checks services, folders, permissions, firewall rules and exit
# codes (installers plan 2, task 11).
#
# THIS CHANGES THE COMPUTER. It installs services, firewall rules and programs, and writes into
# the running account's profile. It is for GitHub's Windows runner only and is skipped unless
# all of these hold: SHARECRAFT_INSTALLER_TESTS=1, CI is set, the process is elevated. It also
# refuses to start where anything of a ShareCraft is already there.
#
# Needs Pester 5 and PowerShell 7, and these variables:
#   SHARECRAFT_INSTALLER   the test build of the installer (cargo xtask installer --without-editors)
#   SHARECRAFT_SERVER_EXE  the sharecraft-server.exe it was built from (to make the old zip
#                          install's administrator)
#   SHARECRAFT_MAKENSIS    makensis.exe
#   PGROOT                 the PostgreSQL the installer was built with
#
# The tests are one ordered story: each assumes the ones before it passed. Passwords are made
# afresh for the run, go to programs on standard input only and are never printed.

BeforeDiscovery {
    $script:Skip = $true
    if ($env:SHARECRAFT_INSTALLER_TESTS -eq '1' -and $env:CI -and $IsWindows) {
        $me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
        $script:Skip = -not $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    }
}

Describe 'The Windows installer' -Skip:$Skip {
    BeforeAll {
        $ErrorActionPreference = 'Stop'
        # Set once the computer is found clean: until then AfterAll may remove nothing.
        $script:Clean = $false

        foreach ($name in 'SHARECRAFT_INSTALLER', 'SHARECRAFT_SERVER_EXE', 'SHARECRAFT_MAKENSIS', 'PGROOT') {
            if (-not [Environment]::GetEnvironmentVariable($name)) { throw "$name is not set" }
        }
        $script:Installer = (Resolve-Path -LiteralPath $env:SHARECRAFT_INSTALLER).Path
        $script:ServerExe = (Resolve-Path -LiteralPath $env:SHARECRAFT_SERVER_EXE).Path
        $script:Tests = $PSScriptRoot
        $script:Repository = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path

        $script:Program = Join-Path $env:ProgramFiles 'ShareCraft'
        $script:Exe = Join-Path $script:Program 'sharecraft-server.exe'
        $script:State = Join-Path $env:ProgramData 'ShareCraft'
        $script:Settings = Join-Path $script:State 'sharecraft.env'
        $script:Services = 'ShareCraft', 'ShareCraftPostgreSQL', 'ShareCraftScanner'
        $script:UninstallKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\ShareCraft'
        $script:EventKey = 'HKLM:\SYSTEM\CurrentControlSet\Services\EventLog\Application\ShareCraft'
        $script:Local = 'http://127.0.0.1:8787'

        # The old zip install the bringing-over tests make, in this account's own profile.
        $script:OldRoot = Join-Path $env:LOCALAPPDATA 'ShareCraft'
        $script:OldProgram = Join-Path $env:LOCALAPPDATA 'Programs\ShareCraft'
        $script:StartMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\ShareCraft'
        $script:StartupLink = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Startup\ShareCraft.lnk'
        $script:CertFolder = Join-Path $env:ProgramData 'ShareCraftInstallerTestCerts'

        # Nothing of a ShareCraft may be here: the tests delete what they find at these places.
        foreach ($path in $script:Program, $script:State, $script:OldRoot, $script:OldProgram,
            $script:StartMenu, $script:StartupLink, $script:CertFolder, $script:UninstallKey) {
            if (Test-Path -LiteralPath $path) { throw "$path is there already; these tests only run on a clean computer" }
        }
        if (Get-Service -Name $script:Services -ErrorAction SilentlyContinue) {
            throw 'a ShareCraft service is there already; these tests only run on a clean computer'
        }
        if ([Environment]::GetEnvironmentVariable('SHARECRAFT_LIVE_EDITORS', 'User')) {
            throw 'the user variable SHARECRAFT_LIVE_EDITORS is set already'
        }
        $script:Clean = $true

        $base = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { $env:TEMP }
        $script:Work = Join-Path $base ('sc-installer-tests-' + [guid]::NewGuid().ToString('N').Substring(0, 8))
        $script:Diagnostics = Join-Path $base 'installer-logs'
        New-Item -ItemType Directory -Force -Path $script:Work, $script:Diagnostics | Out-Null

        $script:Email = 'admin@example.test'
        $script:Password = 'Test pass ' + [guid]::NewGuid().ToString('N')
        $script:OldEmail = 'zip-admin@example.test'
        $script:OldPassword = 'Zip pass ' + [guid]::NewGuid().ToString('N')
        $script:StartedW3svc = $false

        # --- Running programs ------------------------------------------------------------------

        function Invoke-Program {
            # Runs a program with its command line exactly as given; its exit code.
            param([string]$Path, [string]$Arguments = '', [int]$TimeoutSeconds = 900)
            $info = [System.Diagnostics.ProcessStartInfo]::new($Path, $Arguments)
            $info.UseShellExecute = $false
            $info.WorkingDirectory = $script:Work
            # As started from Explorer: PowerShell 7's own module path would reach the Windows
            # PowerShell that bringing over runs the old stop.ps1 with.
            $info.Environment['PSModulePath'] = [Environment]::GetEnvironmentVariable('PSModulePath', 'Machine')
            $process = [System.Diagnostics.Process]::Start($info)
            if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
                $process.Kill($true)
                Show-Logs
                throw "$Path did not end within $TimeoutSeconds s"
            }
            $process.ExitCode
        }

        function Invoke-Captured {
            # Runs a program with separate arguments, `InputText` on its standard input; its exit
            # code and what it printed.
            param([string]$Path, [string[]]$Arguments, [string]$InputText, [string]$Folder = $script:Work)
            $info = [System.Diagnostics.ProcessStartInfo]::new($Path)
            foreach ($argument in $Arguments) { $info.ArgumentList.Add($argument) }
            $info.UseShellExecute = $false
            $info.WorkingDirectory = $Folder
            $info.RedirectStandardInput = $true
            $info.RedirectStandardOutput = $true
            $info.RedirectStandardError = $true
            $info.StandardInputEncoding = [System.Text.UTF8Encoding]::new($false)
            $process = [System.Diagnostics.Process]::Start($info)
            $out = $process.StandardOutput.ReadToEndAsync()
            $err = $process.StandardError.ReadToEndAsync()
            if ($InputText) { $process.StandardInput.Write($InputText + "`n") }
            $process.StandardInput.Close()
            if (-not $process.WaitForExit(300000)) {
                $process.Kill($true)
                throw "$Path did not end within 300 s"
            }
            $said = $out.Result + $err.Result
            if ($process.ExitCode -ne 0) { Write-Host ($said -replace 'postgres(ql)?://\S+', '<database address>') }
            [pscustomobject]@{ Code = $process.ExitCode; Output = $said }
        }

        function Show-Logs {
            # The end of the newest install and server logs, for reading a failure on GitHub.
            $logs = Join-Path $script:State 'logs'
            if (-not (Test-Path -LiteralPath $logs)) {
                # prepare failed before it made the logs folder: what is there says how far it got.
                Write-Host "----- no $logs; the state folder holds:"
                Get-ChildItem -LiteralPath $script:State -Force -ErrorAction SilentlyContinue |
                    ForEach-Object { Write-Host "  $($_.Name)" }
            }
            foreach ($filter in 'install-*.log', 'sharecraft-*.log') {
                $newest = Get-ChildItem -Path (Join-Path $script:State 'logs') -Filter $filter -ErrorAction SilentlyContinue |
                    Sort-Object LastWriteTime | Select-Object -Last 1
                if ($newest) {
                    Write-Host "----- the end of $($newest.Name)"
                    Get-Content -LiteralPath $newest.FullName -Tail 40 |
                        ForEach-Object { Write-Host ($_ -replace 'postgres(ql)?://\S+', '<database address>') }
                }
            }
            Get-CimInstance Win32_Service -Filter "Name LIKE 'ShareCraft%'" -ErrorAction SilentlyContinue |
                ForEach-Object { Write-Host "service $($_.Name): $($_.State), $($_.StartMode), exit $($_.ExitCode)/$($_.ServiceSpecificExitCode), $($_.StartName)" }
        }

        function Install {
            param([string]$Options = '')
            $code = Invoke-Program $script:Installer ("/S $Options".Trim())
            Write-Host "installer /S $Options : exit $code"
            if ($code -ne 0) { Show-Logs }
            $code
        }

        function Uninstall {
            # The uninstaller copied aside and told where ShareCraft is (_?=), as Windows itself
            # runs it from %TEMP%: that way it is waited for, its exit code is ours and it can
            # remove its own file in the program folder. _?= comes last and is never quoted.
            param([string]$Options = '', [string]$Copy)
            if (-not $Copy) {
                $Copy = Join-Path $script:Work "un-$([guid]::NewGuid().ToString('N').Substring(0, 6)).exe"
                Copy-Item -LiteralPath (Join-Path $script:Program 'uninstall.exe') -Destination $Copy
            }
            $arguments = "/S $Options".Trim() + " _?=$($script:Program)"
            $code = Invoke-Program $Copy $arguments
            Write-Host "uninstaller /S $Options : exit $code"
            if ($code -ne 0) { Show-Logs }
            $code
        }

        function Save-Logs {
            $logs = Join-Path $script:State 'logs'
            if (Test-Path -LiteralPath $logs) {
                $to = Join-Path $script:Diagnostics ([DateTime]::Now.ToString('HHmmss-fff'))
                Copy-Item -LiteralPath $logs -Destination $to -Recurse -ErrorAction SilentlyContinue
            }
        }

        function Remove-State {
            # The state folder these tests made, its logs kept aside first.
            Save-Logs
            if (Test-Path -LiteralPath $script:State) { Remove-Item -LiteralPath $script:State -Recurse -Force }
        }

        # --- Looking at what is there ----------------------------------------------------------

        function Get-Status {
            # The status an address answers with, or 0 for none. Redirects are not followed and
            # certificates are not checked.
            param([string]$Url)
            $handler = [System.Net.Http.HttpClientHandler]::new()
            $handler.AllowAutoRedirect = $false
            $handler.UseProxy = $false
            $handler.ServerCertificateCustomValidationCallback = [System.Net.Http.HttpClientHandler]::DangerousAcceptAnyServerCertificateValidator
            $client = [System.Net.Http.HttpClient]::new($handler)
            $client.Timeout = [TimeSpan]::FromSeconds(10)
            try { [int]$client.GetAsync($Url).GetAwaiter().GetResult().StatusCode }
            catch { 0 }
            finally { $client.Dispose() }
        }

        function Wait-Answer {
            param([string]$Url, [int]$Seconds = 90)
            $end = [DateTime]::Now.AddSeconds($Seconds)
            do {
                $status = Get-Status $Url
                if ($status -ne 0) { return $status }
                Start-Sleep -Milliseconds 500
            } while ([DateTime]::Now -lt $end)
            0
        }

        function Test-SignIn {
            # Signs in as the sign-in page does (POST /api/session), then asks who is signed in.
            param([string]$Email, [string]$Password, [string]$Base = $script:Local)
            $handler = [System.Net.Http.HttpClientHandler]::new()
            $handler.UseCookies = $false
            $handler.UseProxy = $false
            $client = [System.Net.Http.HttpClient]::new($handler)
            try {
                $request = [System.Net.Http.HttpRequestMessage]::new([System.Net.Http.HttpMethod]::Post, "$Base/api/session")
                $request.Headers.Add('Origin', $Base)
                $body = @{ email = $Email; password = $Password } | ConvertTo-Json -Compress
                $request.Content = [System.Net.Http.StringContent]::new($body, [System.Text.Encoding]::UTF8, 'application/json')
                $answer = $client.SendAsync($request).GetAwaiter().GetResult()
                if ([int]$answer.StatusCode -ne 204) {
                    Write-Host "signing in answered $([int]$answer.StatusCode)"
                    return $false
                }
                $cookie = ($answer.Headers.GetValues('Set-Cookie') | Select-Object -First 1).Split(';')[0]
                $me = [System.Net.Http.HttpRequestMessage]::new([System.Net.Http.HttpMethod]::Get, "$Base/api/me")
                $me.Headers.Add('Cookie', $cookie)
                $answer = $client.SendAsync($me).GetAwaiter().GetResult()
                $text = $answer.Content.ReadAsStringAsync().GetAwaiter().GetResult()
                [int]$answer.StatusCode -eq 200 -and ($text | ConvertFrom-Json).email -eq $Email
            } finally { $client.Dispose() }
        }

        function Assert-Running {
            # All three services running, started automatically, each as its own virtual account.
            foreach ($name in $script:Services) {
                $end = [DateTime]::Now.AddSeconds(90)
                while ((Get-Service -Name $name).Status -ne 'Running' -and [DateTime]::Now -lt $end) { Start-Sleep -Seconds 1 }
                $service = Get-CimInstance Win32_Service -Filter "Name='$name'"
                $service.State | Should -Be 'Running' -Because "service $name should run"
                $service.StartName | Should -Be "NT SERVICE\$name"
                $service.StartMode | Should -Be 'Auto'
            }
        }

        function Assert-NoServices {
            $end = [DateTime]::Now.AddSeconds(30)
            while ((Get-Service -Name $script:Services -ErrorAction SilentlyContinue) -and [DateTime]::Now -lt $end) {
                Start-Sleep -Seconds 1
            }
            @(Get-Service -Name $script:Services -ErrorAction SilentlyContinue).Name | Should -BeNullOrEmpty
        }

        function Get-Rules {
            @(Get-NetFirewallRule -DisplayName 'ShareCraft*' -ErrorAction SilentlyContinue)
        }

        function Assert-Private {
            # The settings file is open to no ordinary user.
            $text = (& icacls.exe $script:Settings) -join "`n"
            $LASTEXITCODE | Should -Be 0
            $text | Should -Not -Match '\\Users:|Authenticated Users|Everyone'
            $others = (Get-Acl -LiteralPath $script:Settings).GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]) |
                Where-Object { $_.IdentityReference.Value -in 'S-1-1-0', 'S-1-5-11', 'S-1-5-32-545' }
            @($others) | Should -BeNullOrEmpty
        }

        function Get-Files {
            # Every file below a folder, as "relative path|size", sorted.
            param([string]$Folder)
            if (-not (Test-Path -LiteralPath $Folder)) { return @() }
            $full = (Get-Item -LiteralPath $Folder).FullName
            @(Get-ChildItem -LiteralPath $full -Recurse -File -Force |
                ForEach-Object { "$($_.FullName.Substring($full.Length + 1))|$($_.Length)" } | Sort-Object)
        }

        function Get-ClusterFiles {
            # The files of a database cluster that stopping and starting it leave in place:
            # not the pid file, the write-ahead log, the statistics or temporary files.
            param([string]$Folder)
            @(Get-Files $Folder | ForEach-Object { $_.Split('|')[0] } |
                Where-Object { $_ -notmatch '^(pg_wal|pg_stat|pg_stat_tmp|pg_subtrans|pg_notify)\\|^postmaster\.|pgsql_tmp|pg_internal\.init' })
        }

        function Assert-ClusterKept {
            param([string[]]$Before, [string]$Folder)
            $now = [System.Collections.Generic.HashSet[string]]::new([string[]](Get-ClusterFiles $Folder))
            @($Before | Where-Object { -not $now.Contains($_) }) | Should -BeNullOrEmpty -Because "no file of the database in $Folder may go"
        }

        function Get-ProgramMark {
            "$((Get-FileHash -LiteralPath $script:Exe).Hash)|$((Get-Item -LiteralPath $script:Exe).LastWriteTimeUtc.Ticks)|$((Get-Files $script:Program).Count)"
        }

        function Get-InstallLog {
            @(Get-ChildItem -Path (Join-Path $script:State 'logs') -Filter 'install-*.log' -ErrorAction SilentlyContinue |
                Sort-Object Name | ForEach-Object { Get-Content -LiteralPath $_.FullName })
        }

        function Open-Port {
            # Holds 127.0.0.1:<port>, so that ShareCraft cannot listen there.
            param([int]$Port = 8787)
            $end = [DateTime]::Now.AddSeconds(30)
            while ($true) {
                $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, $Port)
                $listener.ExclusiveAddressUse = $true
                try { $listener.Start(); return $listener }
                catch {
                    if ([DateTime]::Now -gt $end) { throw }
                    Start-Sleep -Seconds 1
                }
            }
        }

        function Test-OldDatabaseRuns {
            $pgCtl = Join-Path $script:OldProgram 'pgsql\bin\pg_ctl.exe'
            & $pgCtl status -D (Join-Path $script:OldRoot 'db') | Out-Null
            $LASTEXITCODE -eq 0
        }

        function New-Certificate {
            # A self-signed certificate for localhost and its key, as PEM files kept where only
            # Administrators and SYSTEM may read them, as an administrator keeps a key: the
            # service's account cannot read them there, so the installer must copy them
            # (ruling S12b).
            New-Item -ItemType Directory -Force -Path $script:CertFolder | Out-Null
            & icacls.exe $script:CertFolder /inheritance:r /grant:r '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
            $LASTEXITCODE | Should -Be 0
            $key = [System.Security.Cryptography.RSA]::Create(2048)
            $request = [System.Security.Cryptography.X509Certificates.CertificateRequest]::new(
                'CN=localhost', $key, [System.Security.Cryptography.HashAlgorithmName]::SHA256,
                [System.Security.Cryptography.RSASignaturePadding]::Pkcs1)
            $names = [System.Security.Cryptography.X509Certificates.SubjectAlternativeNameBuilder]::new()
            $names.AddDnsName('localhost')
            $names.AddIpAddress([System.Net.IPAddress]::Loopback)
            $request.CertificateExtensions.Add($names.Build())
            $certificate = $request.CreateSelfSigned([DateTimeOffset]::Now.AddDays(-1), [DateTimeOffset]::Now.AddDays(30))
            Set-Content -LiteralPath (Join-Path $script:CertFolder 'cert.pem') -Value $certificate.ExportCertificatePem() -Encoding ascii
            Set-Content -LiteralPath (Join-Path $script:CertFolder 'key.pem') -Value $key.ExportPkcs8PrivateKeyPem() -Encoding ascii
        }

        function Assert-HttpsRule {
            $rules = @(Get-Rules)
            $rules.DisplayName | Should -Be 'ShareCraft HTTPS'
            "$($rules[0].Direction) $($rules[0].Action) $($rules[0].Enabled)" | Should -Be 'Inbound Allow True'
            $ports = $rules[0] | Get-NetFirewallPortFilter
            $ports.Protocol | Should -Be 'TCP'
            @($ports.LocalPort) | Should -Contain '443'
            @($ports.LocalPort) | Should -Contain '80'
            ($rules[0] | Get-NetFirewallApplicationFilter).Program | Should -Be $script:Exe
        }
    }

    AfterAll {
        # Whatever a failed test left is taken away again; every step is tried.
        $ErrorActionPreference = 'Continue'
        if (-not $script:Clean) { return }
        Save-Logs
        if (Test-Path -LiteralPath (Join-Path $script:Program 'uninstall.exe')) {
            try { Uninstall | Out-Null } catch { Write-Host "cleaning up: $_" }
        }
        foreach ($name in $script:Services) {
            if (Get-Service -Name $name -ErrorAction SilentlyContinue) {
                Stop-Service -Name $name -Force -ErrorAction SilentlyContinue
                & sc.exe delete $name | Out-Null
            }
        }
        Get-Rules | Remove-NetFirewallRule -ErrorAction SilentlyContinue
        Remove-Item -LiteralPath $script:EventKey, $script:UninstallKey -Recurse -Force -ErrorAction SilentlyContinue
        $pgCtl = Join-Path $script:OldProgram 'pgsql\bin\pg_ctl.exe'
        if ((Test-Path -LiteralPath $pgCtl) -and (Test-OldDatabaseRuns)) {
            & $pgCtl stop -m immediate -D (Join-Path $script:OldRoot 'db') | Out-Null
        }
        [Environment]::SetEnvironmentVariable('SHARECRAFT_LIVE_EDITORS', $null, 'User')
        # A junction is removed as a link first, so that nothing is deleted through it.
        $link = Join-Path $script:State 'data\linked'
        if (Test-Path -LiteralPath $link) { [System.IO.Directory]::Delete($link) }
        foreach ($path in $script:State, $script:Program, $script:OldRoot, $script:OldProgram,
            $script:StartMenu, $script:StartupLink, $script:CertFolder, $script:Work) {
            if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Recurse -Force -ErrorAction SilentlyContinue }
        }
        if ($script:StartedW3svc) { Start-Service -Name W3SVC -ErrorAction SilentlyContinue }
    }

    It '01 passes passwords to a program byte for byte (ExecWithInput)' {
        $test = Join-Path $script:Work 'exec-with-input-test.exe'
        & $env:SHARECRAFT_MAKENSIS /V2 /INPUTCHARSET UTF8 "/DOUTFILE=$test" (Join-Path $script:Tests 'exec-with-input.nsi') | Out-Host
        $LASTEXITCODE | Should -Be 0
        $received = Join-Path $script:Work 'received.bin'
        $code = Invoke-Program $test "/OUT=`"$received`"" 120
        if (Test-Path -LiteralPath "$received.result") { Get-Content -LiteralPath "$received.result" | Out-Host }
        $code | Should -Be 0
    }

    It '02 refuses options it cannot carry out, changing nothing' {
        Install '/DATABASE=existing' | Should -Be 2
        # Without quotes the address is cut at its "/".
        Install '/ADDRESS=https /PUBLIC=https://localhost' | Should -Be 2
        Test-Path -LiteralPath $script:Program | Should -BeFalse
        Test-Path -LiteralPath $script:State | Should -BeFalse
        Test-Path -LiteralPath $script:UninstallKey | Should -BeFalse
    }

    It '03 installs silently: services, web pages, permissions, Apps entry, log' {
        Install | Should -Be 0
        Assert-Running
        Wait-Answer "$($script:Local)/healthz" | Should -Be 200
        # Below 500 would also pass with the web pages missing (404): the front page must be there.
        Get-Status "$($script:Local)/" | Should -Be 200
        Assert-Private
        $entry = Get-ItemProperty -LiteralPath $script:UninstallKey
        $entry.DisplayName | Should -Be 'ShareCraft'
        $entry.VersionNumber | Should -Be ([System.Diagnostics.FileVersionInfo]::GetVersionInfo($script:Installer).FileVersion)
        $entry.InstallLocation | Should -Be $script:Program
        Test-Path -LiteralPath (Join-Path $script:Program 'uninstall.exe') | Should -BeTrue
        Test-Path -LiteralPath $script:EventKey | Should -BeTrue
        Get-Rules | Should -BeNullOrEmpty -Because 'ShareCraft is reached from this computer only'
        $log = @(Get-InstallLog)
        $log.Count | Should -BeGreaterThan 0
        @($log | Where-Object { $_ -match 'postgres(ql)?://' }).Count | Should -Be 0
    }

    It '04 lets an administrator be added and sign in' {
        $added = Invoke-Captured $script:Exe @('--settings', $script:Settings, 'add-user', '--email', $script:Email, '--name', 'Admin', '--admin') $script:Password
        $added.Code | Should -Be 0
        Test-SignIn $script:Email $script:Password | Should -BeTrue
    }

    It '05 runs setup again with the services running (review focus 1)' {
        $done = Invoke-Captured $script:Exe @('--settings', $script:Settings, 'setup', '--live-editors', 'gridcraft')
        $done.Code | Should -Be 0
        (Get-Content -LiteralPath $script:Settings -Raw) | Should -Match "(?m)^SHARECRAFT_LIVE_EDITORS='?gridcraft'?\r?$"
        Assert-Private
        Restart-Service -Name ShareCraft
        Assert-Running
        Wait-Answer "$($script:Local)/healthz" | Should -Be 200
        Test-SignIn $script:Email $script:Password | Should -BeTrue
    }

    It '06 upgrades over itself and keeps the administrator' {
        $settings = (Get-FileHash -LiteralPath $script:Settings).Hash
        Install | Should -Be 0
        Assert-Running
        Wait-Answer "$($script:Local)/healthz" | Should -Be 200
        (Get-FileHash -LiteralPath $script:Settings).Hash | Should -Be $settings
        Test-SignIn $script:Email $script:Password | Should -BeTrue
    }

    It '07 says so when ShareCraft does not come back after an upgrade (review focus 5)' {
        $settings = (Get-FileHash -LiteralPath $script:Settings).Hash
        $cluster = (Get-Item -LiteralPath (Join-Path $script:State 'db\PG_VERSION')).LastWriteTimeUtc
        $before = @(Get-InstallLog).Count
        Stop-Service -Name ShareCraft
        $held = Open-Port
        try {
            Install | Should -Be 2
        } finally {
            $held.Stop()
        }
        # A silent installer prints nothing: the install log is where it names the logs.
        $said = @(Get-InstallLog | Select-Object -Skip $before) -join "`n"
        $said | Should -Match "start: failed: .*$([regex]::Escape((Join-Path $script:State 'logs')))"
        @(Get-Service -Name $script:Services).Count | Should -Be 3
        (Get-FileHash -LiteralPath $script:Settings).Hash | Should -Be $settings
        (Get-Item -LiteralPath (Join-Path $script:State 'db\PG_VERSION')).LastWriteTimeUtc | Should -Be $cluster
        if ((Get-Service -Name ShareCraft).Status -ne 'Running') { Start-Service -Name ShareCraft -ErrorAction SilentlyContinue }
        Assert-Running
        Wait-Answer "$($script:Local)/healthz" | Should -Be 200
        Test-SignIn $script:Email $script:Password | Should -BeTrue
    }

    It '08 fails an upgrade over a locked file, and finishes when run again' {
        $held = [System.IO.File]::Open((Join-Path $script:Program 'LICENCES.html'), 'Open', 'Read', 'None')
        try {
            Install | Should -Be 2
        } finally {
            $held.Dispose()
        }
        # Past the point where the old program is removed: the services are left stopped and disabled.
        foreach ($name in $script:Services) {
            $service = Get-CimInstance Win32_Service -Filter "Name='$name'"
            "$($service.State) $($service.StartMode)" | Should -Be 'Stopped Disabled' -Because $name
        }
        Install | Should -Be 0
        Assert-Running
        Wait-Answer "$($script:Local)/healthz" | Should -Be 200
        Test-SignIn $script:Email $script:Password | Should -BeTrue
    }

    It '09 starts the old ShareCraft again when an upgrade cannot stop it' {
        # Administrators may not stop the scanner, so `install-windows stop` fails after it has
        # stopped ShareCraft, before anything is replaced.
        $permissions = (& sc.exe sdshow ShareCraftScanner | Where-Object { $_ }) -join ''
        $permissions | Should -Match '^D:'
        $mark = Get-ProgramMark
        $before = @(Get-InstallLog).Count
        & sc.exe sdset ShareCraftScanner ($permissions -replace '^D:(P|AI|AR)*', '$0(D;;WP;;;BA)') | Out-Null
        $LASTEXITCODE | Should -Be 0
        try {
            Install | Should -Be 2
            # ShareCraft itself was stopped before the scanner refused: it was started again.
            (@(Get-InstallLog | Select-Object -Skip $before) -join "`n") | Should -Match '(?m)stop: stopped service ShareCraft$'
            Assert-Running
            Get-ProgramMark | Should -Be $mark
            Wait-Answer "$($script:Local)/healthz" | Should -Be 200
            Test-SignIn $script:Email $script:Password | Should -BeTrue
        } finally {
            & sc.exe sdset ShareCraftScanner $permissions | Out-Null
        }
    }

    It '10 refuses to install over a newer ShareCraft' {
        $entry = (Get-ItemProperty -LiteralPath $script:UninstallKey).VersionNumber
        $mark = Get-ProgramMark
        Set-ItemProperty -LiteralPath $script:UninstallKey -Name VersionNumber -Value '99.0.0.0'
        try {
            Install | Should -Be 3
            Get-ProgramMark | Should -Be $mark
            Assert-Running
        } finally {
            Set-ItemProperty -LiteralPath $script:UninstallKey -Name VersionNumber -Value $entry
        }
    }

    It '11 uninstalls with the services running, keeping the data and other files' {
        $note = Join-Path $script:Program 'note.txt'
        Set-Content -LiteralPath $note -Value 'not ShareCraft''s'
        $script:KeptUninstaller = Join-Path $script:Work 'kept-uninstall.exe'
        Copy-Item -LiteralPath (Join-Path $script:Program 'uninstall.exe') -Destination $script:KeptUninstaller
        $settings = (Get-FileHash -LiteralPath $script:Settings).Hash
        # A file of the data, so that a listing of nothing cannot pass for one that was kept.
        $marker = Join-Path $script:State 'data\kept-marker.txt'
        Set-Content -LiteralPath $marker -Value 'kept through uninstall'
        $markerHash = (Get-FileHash -LiteralPath $marker).Hash
        $data = Get-Files (Join-Path $script:State 'data')
        $cluster = Get-ClusterFiles (Join-Path $script:State 'db')
        $cluster.Count | Should -BeGreaterThan 100

        Uninstall | Should -Be 0

        Assert-NoServices
        Get-Rules | Should -BeNullOrEmpty
        Test-Path -LiteralPath $script:EventKey | Should -BeFalse
        Test-Path -LiteralPath $script:UninstallKey | Should -BeFalse
        @(Get-ChildItem -LiteralPath $script:Program -Force).Name | Should -Be 'note.txt'
        (Get-FileHash -LiteralPath $script:Settings).Hash | Should -Be $settings
        Test-Path -LiteralPath (Join-Path $script:State 'data') -PathType Container | Should -BeTrue
        $kept = @(Get-Files (Join-Path $script:State 'data'))
        $kept.Count | Should -BeGreaterThan 0
        $kept | Should -Be $data
        (Get-FileHash -LiteralPath $marker).Hash | Should -Be $markerHash
        Assert-ClusterKept $cluster (Join-Path $script:State 'db')
    }

    It '12 uninstalls a second time without error' {
        Uninstall -Copy $script:KeptUninstaller | Should -Be 0
        Test-Path -LiteralPath (Join-Path $script:Program 'note.txt') | Should -BeTrue
        Test-Path -LiteralPath $script:Settings | Should -BeTrue
        Remove-Item -LiteralPath $script:Program -Recurse -Force
    }

    It '13 installs again on the kept data (review focus 2)' {
        $cluster = (Get-Item -LiteralPath (Join-Path $script:State 'db\PG_VERSION')).LastWriteTimeUtc
        Install | Should -Be 0
        Assert-Running
        (Get-Item -LiteralPath (Join-Path $script:State 'db\PG_VERSION')).LastWriteTimeUtc | Should -Be $cluster
        Wait-Answer "$($script:Local)/healthz" | Should -Be 200
        Test-SignIn $script:Email $script:Password | Should -BeTrue
    }

    It '14 serves HTTPS with its own certificate, behind firewall rules it removes again' {
        Uninstall | Should -Be 0
        Assert-NoServices
        Remove-State
        New-Certificate
        # The runner's web server holds port 80.
        $web = Get-Service -Name W3SVC -ErrorAction SilentlyContinue
        if ($web -and $web.Status -eq 'Running') {
            Stop-Service -Name W3SVC -Force
            $script:StartedW3svc = $true
        }
        Get-NetTCPConnection -State Listen -LocalPort 80, 443 -ErrorAction SilentlyContinue |
            ForEach-Object { Write-Host "port $($_.LocalPort) is held by process $($_.OwningProcess)" }
        $cert = Join-Path $script:CertFolder 'cert.pem'
        $key = Join-Path $script:CertFolder 'key.pem'

        Install "/ADDRESS=https /PUBLIC=`"https://localhost`" /TLS=files /CERT=`"$cert`" /KEY=`"$key`"" | Should -Be 0

        Assert-Running
        Assert-HttpsRule
        Assert-Private
        # The copies in the state folder's tls folder, which no ordinary user may read, are
        # what the settings name (ruling S12b).
        $tls = Join-Path $script:State 'tls'
        foreach ($name in 'certificate.pem', 'key.pem') {
            Test-Path -LiteralPath (Join-Path $tls $name) | Should -BeTrue
        }
        (Get-FileHash -LiteralPath (Join-Path $tls 'key.pem')).Hash | Should -Be (Get-FileHash -LiteralPath $key).Hash
        $settingsText = Get-Content -LiteralPath $script:Settings -Raw
        $settingsText | Should -Match ([regex]::Escape((Join-Path $tls 'certificate.pem')))
        $settingsText | Should -Match ([regex]::Escape((Join-Path $tls 'key.pem')))
        $settingsText | Should -Not -Match ([regex]::Escape($script:CertFolder))
        foreach ($path in $tls, (Join-Path $tls 'key.pem')) {
            $others = (Get-Acl -LiteralPath $path).GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier]) |
                Where-Object { $_.IdentityReference.Value -in 'S-1-1-0', 'S-1-5-11', 'S-1-5-32-545' }
            @($others) | Should -BeNullOrEmpty
        }
        $status = Wait-Answer 'https://127.0.0.1/'
        $status | Should -BeGreaterThan 0
        $status | Should -BeLessThan 500

        Uninstall | Should -Be 0
        Assert-NoServices
        Get-Rules | Should -BeNullOrEmpty
    }

    It '15 uninstalls when the program is gone, rules and services included' {
        Install | Should -Be 0
        Assert-HttpsRule
        foreach ($name in 'ShareCraft', 'ShareCraftScanner', 'ShareCraftPostgreSQL') {
            Stop-Service -Name $name -Force
        }
        Remove-Item -LiteralPath $script:Exe -Force

        Uninstall | Should -Be 0

        Assert-NoServices
        Get-Rules | Should -BeNullOrEmpty
        Test-Path -LiteralPath $script:EventKey | Should -BeFalse
        Test-Path -LiteralPath $script:UninstallKey | Should -BeFalse
        Test-Path -LiteralPath $script:Program | Should -BeFalse
        Test-Path -LiteralPath $script:Settings | Should -BeTrue
    }

    It '16 makes a zip install to bring over' {
        Remove-State
        $script:OldBase = 'http://127.0.0.1:8790'
        & "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass `
            -File (Join-Path $script:Tests 'make-zip-install.ps1') -PgRoot $env:PGROOT | Out-Host
        $LASTEXITCODE | Should -Be 0
        $added = Invoke-Captured $script:ServerExe @('add-user', '--email', $script:OldEmail, '--name', 'Zip admin', '--admin') $script:OldPassword $script:OldRoot
        $added.Code | Should -Be 0
        $shell = New-Object -ComObject WScript.Shell
        New-Item -ItemType Directory -Force -Path $script:StartMenu | Out-Null
        foreach ($path in $script:StartupLink, (Join-Path $script:StartMenu 'ShareCraft.lnk')) {
            $link = $shell.CreateShortcut($path)
            $link.TargetPath = "$env:SystemRoot\System32\notepad.exe"
            $link.Save()
        }
        [Environment]::SetEnvironmentVariable('SHARECRAFT_LIVE_EDITORS', 'gridcraft', 'User')
        Test-OldDatabaseRuns | Should -BeTrue
    }

    It '17 leaves the old ShareCraft running when bringing over is refused before anything changes' {
        # Another PostgreSQL major version, on the install itself: the installer brings over only
        # from the account's own Local AppData, with the data where settings.cmd says.
        $version = Join-Path $script:OldRoot 'db\PG_VERSION'
        $real = Get-Content -LiteralPath $version -Raw
        Set-Content -LiteralPath $version -Value '12' -Encoding ascii
        try {
            Install "/BRINGOVER=`"$($script:OldRoot)`"" | Should -Be 2
        } finally {
            Set-Content -LiteralPath $version -Value $real -NoNewline -Encoding ascii
        }
        (Get-InstallLog) -join "`n" | Should -Match 'was made by PostgreSQL 12'
        Test-OldDatabaseRuns | Should -BeTrue
        Test-Path -LiteralPath $script:StartupLink | Should -BeTrue
        Test-Path -LiteralPath $script:Settings | Should -BeFalse
        # prepare makes the empty folders; nothing of the old install is left in them.
        Get-Files (Join-Path $script:State 'db') | Should -BeNullOrEmpty
        Get-Files (Join-Path $script:State 'data') | Should -BeNullOrEmpty
        @(Get-Service -Name $script:Services -ErrorAction SilentlyContinue).Count | Should -Be 0
    }

    It '17b puts everything back when bringing over fails after stopping the old ShareCraft' {
        # A file of the old data that cannot be read: the copy fails after stop.ps1 has run
        # and the database has been copied.
        $data = Get-Files (Join-Path $script:OldRoot 'data')
        $before = @(Get-InstallLog).Count
        $held = [System.IO.File]::Open((Join-Path $script:OldRoot 'data\from-the-zip.txt'), 'Open', 'Read', 'None')
        try {
            Install "/BRINGOVER=`"$($script:OldRoot)`"" | Should -Be 2
        } finally {
            $held.Dispose()
        }

        $said = @(Get-InstallLog | Select-Object -Skip $before) -join "`n"
        $said | Should -Match 'bring-over: stopped the old ShareCraft'
        $said | Should -Match 'Nothing was brought over'
        $said | Should -Match 'Start ShareCraft again'
        foreach ($name in 'db', 'data', 'tls') {
            Get-Files (Join-Path $script:State $name) | Should -BeNullOrEmpty -Because "nothing may stay in $name"
        }
        Test-Path -LiteralPath $script:Settings | Should -BeFalse
        Test-Path -LiteralPath $script:StartupLink | Should -BeTrue
        Test-Path -LiteralPath (Join-Path $script:StartMenu 'ShareCraft.lnk') | Should -BeTrue
        @(Get-ChildItem -LiteralPath $script:OldRoot -Filter '*.lnk.off') | Should -BeNullOrEmpty
        @(Get-Service -Name $script:Services -ErrorAction SilentlyContinue).Count | Should -Be 0
        Get-Files (Join-Path $script:OldRoot 'data') | Should -Be $data

        # The installer never starts the old ShareCraft again (rulings S8, S12a): it is left
        # stopped, with the instruction above. Its database is started here for the next test.
        Test-OldDatabaseRuns | Should -BeFalse
        & "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass `
            -File (Join-Path $script:Tests 'make-zip-install.ps1') -StartDatabase | Out-Host
        $LASTEXITCODE | Should -Be 0
        Test-OldDatabaseRuns | Should -BeTrue
    }

    It '18 brings the zip install over' {
        $data = Get-Files (Join-Path $script:OldRoot 'data')
        $program = Get-Files $script:OldProgram
        $cluster = Get-ClusterFiles (Join-Path $script:OldRoot 'db')

        Install "/BRINGOVER=`"$($script:OldRoot)`"" | Should -Be 0

        Assert-Running
        Wait-Answer "$($script:OldBase)/healthz" | Should -Be 200
        Test-SignIn $script:OldEmail $script:OldPassword $script:OldBase | Should -BeTrue
        $settings = Get-Content -LiteralPath $script:Settings -Raw
        $settings | Should -Match "(?m)^SHARECRAFT_LIVE_EDITORS='?gridcraft'?\r?$"
        $settings | Should -Match "(?m)^SHARECRAFT_ADDR='?127\.0\.0\.1:8790'?\r?$"
        Assert-Private
        Test-Path -LiteralPath (Join-Path $script:State 'data\from-the-zip.txt') | Should -BeTrue
        Test-Path -LiteralPath $script:StartupLink | Should -BeFalse
        Test-Path -LiteralPath (Join-Path $script:OldRoot 'ShareCraft-startup.lnk.off') | Should -BeTrue
        Test-Path -LiteralPath (Join-Path $script:StartMenu 'ShareCraft.lnk') | Should -BeFalse
        Test-Path -LiteralPath (Join-Path $script:OldRoot 'ShareCraft-startmenu.lnk.off') | Should -BeTrue
        Test-OldDatabaseRuns | Should -BeFalse
        Get-Files (Join-Path $script:OldRoot 'data') | Should -Be $data
        Get-Files $script:OldProgram | Should -Be $program
        Assert-ClusterKept $cluster (Join-Path $script:OldRoot 'db')
    }

    It '19 deletes the data when told to, and leaves the old zip folders' {
        $old = Get-Files $script:OldRoot
        $program = Get-Files $script:OldProgram
        Uninstall '/DELETEDATA=yes' | Should -Be 0
        Assert-NoServices
        Test-Path -LiteralPath $script:State | Should -BeFalse
        Test-Path -LiteralPath $script:Program | Should -BeFalse
        Get-Files $script:OldRoot | Should -Be $old
        Get-Files $script:OldProgram | Should -Be $program
    }

    It '20 never deletes through a junction in the data folder' {
        Install | Should -Be 0
        $target = Join-Path $script:Work 'junction-target'
        New-Item -ItemType Directory -Force -Path $target | Out-Null
        Set-Content -LiteralPath (Join-Path $target 'keep.txt') -Value 'keep'
        $link = Join-Path $script:State 'data\linked'
        New-Item -ItemType Junction -Path $link -Target $target | Out-Null

        Uninstall '/DELETEDATA=yes' | Should -Be 0

        Test-Path -LiteralPath (Join-Path $target 'keep.txt') | Should -BeTrue
        Test-Path -LiteralPath $script:Settings | Should -BeFalse
        Test-Path -LiteralPath (Join-Path $script:State 'db\PG_VERSION') | Should -BeFalse
        # The link is left where it is (and so are the folders above it).
        (Get-Item -LiteralPath $link -Force).LinkType | Should -Be 'Junction'
        [System.IO.Directory]::Delete($link)
        Remove-State
    }

    It '21 copies the program only with /SETUP=later, and uninstalls that' {
        Install '/DATABASE=existing /SETUP=later' | Should -Be 0
        Test-Path -LiteralPath $script:Exe | Should -BeTrue
        Test-Path -LiteralPath $script:UninstallKey | Should -BeTrue
        Test-Path -LiteralPath $script:State | Should -BeTrue
        Test-Path -LiteralPath $script:Settings | Should -BeFalse
        Assert-NoServices
        Get-Rules | Should -BeNullOrEmpty

        Uninstall | Should -Be 0

        Test-Path -LiteralPath $script:Program | Should -BeFalse
        Test-Path -LiteralPath $script:UninstallKey | Should -BeFalse
        Test-Path -LiteralPath $script:State | Should -BeTrue
        Assert-NoServices
    }

    It '22 finishes a /SETUP=later install when run again' {
        Install '/SETUP=later' | Should -Be 0
        Assert-NoServices
        Install | Should -Be 0
        Assert-Running
        Wait-Answer "$($script:Local)/healthz" | Should -Be 200
        Uninstall '/DELETEDATA=yes' | Should -Be 0
        Test-Path -LiteralPath $script:State | Should -BeFalse
    }

    It '23 uninstalls what a failed first install left' {
        $before = @(Get-InstallLog).Count
        $held = Open-Port
        try {
            Install | Should -Be 2
        } finally {
            $held.Stop()
        }
        (@(Get-InstallLog | Select-Object -Skip $before) -join "`n") | Should -Match 'start: failed: '
        Test-Path -LiteralPath $script:UninstallKey | Should -BeTrue
        Uninstall | Should -Be 0
        Assert-NoServices
        Get-Rules | Should -BeNullOrEmpty
        Test-Path -LiteralPath $script:Program | Should -BeFalse
        Test-Path -LiteralPath $script:UninstallKey | Should -BeFalse
    }
}
