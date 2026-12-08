<#
.SYNOPSIS
    FleetStats Windows Telemetry Agent (fleetd) Installer
.DESCRIPTION
    Installs fleetd.exe as a hardened native Windows Service bound to Tailscale + loopback,
    configures NTFS ACLs on config/state directories, and adds a Tailscale-scoped Windows
    Firewall rule.
.EXAMPLE
    irm https://raw.githubusercontent.com/erskingardner/fleet-stats/main/scripts/install-windows.ps1 | iex
.EXAMPLE
    & ([scriptblock]::Create((irm https://raw.githubusercontent.com/erskingardner/fleet-stats/main/scripts/install-windows.ps1))) -RequireToken
.EXAMPLE
    .\install-windows.ps1 -LocalBinary .\fleetd.exe
.EXAMPLE
    .\install-windows.ps1 -Uninstall
#>

[CmdletBinding()]
param(
    [string]$Token = "",
    [switch]$RequireToken,
    [switch]$NoToken,
    [string]$Bind = "tailscale:9470",
    [string]$Version = "latest",
    [string]$Repo = "erskingardner/fleet-stats",
    [string]$LocalBinary = "",
    [switch]$Uninstall
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Ensure Administrator privileges
$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Please run this script from an elevated (Administrator) PowerShell session."
    exit 1
}

$ServiceName = "fleetd"
$FirewallRuleName = "FleetStats fleetd (Tailscale)"
$InstallDir = Join-Path $env:ProgramFiles "FleetStats"
$BinaryPath = Join-Path $InstallDir "fleetd.exe"
$DataDir = Join-Path $env:ProgramData "FleetStats\fleetd"
$ConfigPath = Join-Path $DataDir "config.toml"
$DbPath = Join-Path $DataDir "fleetd.db"

function Stop-FleetdService {
    $svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if ($null -ne $svc) {
        if ($svc.Status -ne "Stopped") {
            Write-Host "==> Stopping existing $ServiceName service..."
            Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
            $deadline = (Get-Date).AddSeconds(15)
            while ((Get-Date) -lt $deadline) {
                $svc.Refresh()
                if ($svc.Status -eq "Stopped") { break }
                Start-Sleep -Milliseconds 300
            }
        }
    }
}

if ($Uninstall) {
    Stop-FleetdService
    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        Write-Host "==> Removing $ServiceName Windows service..."
        & sc.exe delete $ServiceName | Out-Null
    }
    if (Get-NetFirewallRule -DisplayName $FirewallRuleName -ErrorAction SilentlyContinue) {
        Write-Host "==> Removing Windows Firewall rule..."
        Remove-NetFirewallRule -DisplayName $FirewallRuleName -ErrorAction SilentlyContinue
    }
    if (Test-Path $BinaryPath) {
        Remove-Item -Path $BinaryPath -Force -ErrorAction SilentlyContinue
    }
    Write-Host "==> fleetd uninstalled. Config and history preserved at $DataDir"
    exit 0
}

# Detect architecture
$archEnv = $env:PROCESSOR_ARCHITECTURE
switch ($archEnv) {
    "AMD64" { $Arch = "x86_64" }
    "ARM64" { $Arch = "aarch64" }
    default {
        Write-Error "Unsupported Windows architecture: $archEnv"
        exit 1
    }
}

$Asset = "fleetd-windows-$Arch.exe"
$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("fleetd-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $StagedBin = Join-Path $TmpDir $Asset

    if (-not [string]::IsNullOrWhiteSpace($LocalBinary)) {
        if (-not (Test-Path $LocalBinary)) {
            Write-Error "Local binary not found: $LocalBinary"
            exit 1
        }
        Write-Host "==> Using local binary: $LocalBinary"
        Copy-Item -Path $LocalBinary -Destination $StagedBin -Force
    } else {
        [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor [Net.SecurityProtocolType]::Tls13
        if ($Version -eq "latest") {
            $BaseUrl = "https://github.com/$Repo/releases/latest/download"
        } else {
            $BaseUrl = "https://github.com/$Repo/releases/download/$Version"
        }
        $DownloadUrl = "$BaseUrl/$Asset"
        $SumsUrl = "$BaseUrl/SHA256SUMS.txt"
        $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"

        Write-Host "==> Downloading $Asset & SHA256SUMS.txt from $Repo ($Version)..."
        Invoke-WebRequest -Uri $DownloadUrl -OutFile $StagedBin -UseBasicParsing
        Invoke-WebRequest -Uri $SumsUrl -OutFile $SumsPath -UseBasicParsing

        Write-Host "==> Verifying SHA-256 checksum..."
        $ExpectedSha = $null
        foreach ($line in (Get-Content -Path $SumsPath)) {
            if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
                if ($Matches[2] -eq $Asset) {
                    $ExpectedSha = $Matches[1].ToLowerInvariant()
                    break
                }
            }
        }
        if (-not $ExpectedSha) {
            Write-Error "No SHA-256 entry found for $Asset in SHA256SUMS.txt"
            exit 1
        }
        $ActualSha = (Get-FileHash -Path $StagedBin -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($ActualSha -ne $ExpectedSha) {
            Write-Error "SHA-256 checksum mismatch for $Asset! Expected: $ExpectedSha, Actual: $ActualSha"
            exit 1
        }
        Write-Host "    Checksum OK ($ActualSha)"
    }

    Stop-FleetdService

    Write-Host "==> Installing $BinaryPath..."
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Copy-Item -Path $StagedBin -Destination $BinaryPath -Force

    # Prepare hardened ProgramData directory (SYSTEM + Administrators only)
    New-Item -ItemType Directory -Path $DataDir -Force | Out-Null
    & icacls.exe $DataDir /inheritance:r /grant:r "SYSTEM:(OI)(CI)F" "Administrators:(OI)(CI)F" | Out-Null

    $needsInit = (-not (Test-Path $ConfigPath)) -or (-not [string]::IsNullOrWhiteSpace($Token)) -or $RequireToken -or $NoToken
    if ($needsInit) {
        $initArgs = @("--config", $ConfigPath, "init", "--bind", $Bind)
        if ($RequireToken) { $initArgs += "--require-token" }
        if ($NoToken) { $initArgs += "--no-token" }

        $prevEnvToken = $env:FLEETD_TOKEN
        try {
            $env:FLEETD_TOKEN = $Token
            & $BinaryPath @initArgs | Out-Null
        } finally {
            $env:FLEETD_TOKEN = $prevEnvToken
        }

        # Point db_path to ProgramData so LocalSystem service has persistent storage
        $rawCfg = Get-Content -Path $ConfigPath -Raw
        $escapedDb = $DbPath.Replace('\', '\\')
        if ($rawCfg -match '(?m)^db_path\s*=.*$') {
            $rawCfg = [regex]::Replace($rawCfg, '(?m)^db_path\s*=.*$', "db_path = `"$escapedDb`"")
        } else {
            $rawCfg = $rawCfg.TrimEnd() + "`ndb_path = `"$escapedDb`"`n"
        }
        Set-Content -Path $ConfigPath -Value $rawCfg -Encoding UTF8 -NoNewline
    }

    # Parse bind port for scoped Tailscale firewall rule
    $BindPort = 9470
    if ($Bind -match ':(\d+)(?:$|,)') {
        $BindPort = [int]$Matches[1]
    }

    Write-Host "==> Configuring Tailscale-only Windows Firewall rule (TCP $BindPort)..."
    if (Get-NetFirewallRule -DisplayName $FirewallRuleName -ErrorAction SilentlyContinue) {
        Remove-NetFirewallRule -DisplayName $FirewallRuleName -ErrorAction SilentlyContinue
    }
    New-NetFirewallRule `
        -DisplayName $FirewallRuleName `
        -Direction Inbound `
        -Action Allow `
        -Protocol TCP `
        -LocalPort $BindPort `
        -RemoteAddress @("100.64.0.0/10", "fd7a:115c:a1e0::/48") `
        -Program $BinaryPath `
        -Profile Any `
        -Description "Allow FleetStats monitoring over Tailscale only" | Out-Null

    # Register or update native Windows Service
    $binCmd = "`"$BinaryPath`" --config `"$ConfigPath`" serve --service"
    $svcDesc = "Lightweight system telemetry agent for FleetStats (Tailscale-only)"
    $existingSvc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if ($null -eq $existingSvc) {
        Write-Host "==> Creating Windows Service '$ServiceName'..."
        New-Service `
            -Name $ServiceName `
            -BinaryPathName $binCmd `
            -DisplayName "FleetStats Telemetry Agent (fleetd)" `
            -Description $svcDesc `
            -StartupType Automatic | Out-Null
    } else {
        Write-Host "==> Updating Windows Service '$ServiceName'..."
        Set-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\$ServiceName" -Name ImagePath -Value $binCmd
        Set-Service -Name $ServiceName -StartupType Automatic -Description $svcDesc
    }
    if (Get-Service -Name "Tailscale" -ErrorAction SilentlyContinue) {
        & sc.exe config $ServiceName depend= Tailscale | Out-Null
    }
    # Auto-restart after 3s on unexpected failure
    & sc.exe failure $ServiceName reset= 86400 actions= restart/3000/restart/3000/restart/5000 | Out-Null

    Write-Host "==> Starting $ServiceName service..."
    Start-Service -Name $ServiceName
    Start-Sleep -Seconds 2
    $svcState = (Get-Service -Name $ServiceName).Status
    if ($svcState -ne "Running") {
        Write-Error "Service '$ServiceName' failed to stay running (state: $svcState)"
        exit 1
    }

    $FinalToken = ""
    try {
        $FinalToken = (& $BinaryPath --config $ConfigPath print-token 2>$null | Out-String).Trim()
    } catch {}
    $TsIp = $null
    $tsCli = Join-Path $env:ProgramFiles "Tailscale\tailscale.exe"
    if (Test-Path $tsCli) {
        try {
            $prevEap = $ErrorActionPreference
            $ErrorActionPreference = "Continue"
            $TsIp = (& $tsCli ip -4 2>$null | Select-Object -First 1)
            $ErrorActionPreference = $prevEap
        } catch {}
    }
    if ([string]::IsNullOrWhiteSpace($TsIp)) {
        $TsIp = $env:COMPUTERNAME
    }

    Write-Host ""
    Write-Host "============================================================"
    Write-Host "  fleetd is installed and $svcState (Windows Service, Tailscale-only)!"
    Write-Host "  Host / Tailscale IP : $TsIp"
    Write-Host "  Bind                : $Bind"
    Write-Host "  Config              : $ConfigPath"
    if (-not [string]::IsNullOrWhiteSpace($FinalToken)) {
        Write-Host "  Auth                : Bearer token required"
        Write-Host "  Bearer Token        : $FinalToken"
    } else {
        Write-Host "  Auth                : Tailscale-only (zero-token, browser requests blocked)"
    }
    Write-Host "============================================================"
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
