# configure-statusline.ps1 — invoked by NSIS install / uninstall hooks.
#
# Usage:
#   configure-statusline.ps1 install
#   configure-statusline.ps1 uninstall
#
# Works on `statusLine` in settings.json of the default Claude folder. Install
# adds our command where there is no status line, never replacing one. Uninstall
# removes our own command only, the one of older versions included. Other keys are preserved, and a file with
# nothing to change is not written. If the file isn't a JSON object, the script
# logs a warning and exits 0 without modifying it.

param(
    [Parameter(Position = 0, Mandatory = $true)]
    [ValidateSet('install', 'uninstall')]
    [string]$Mode
)

$ErrorActionPreference = 'Stop'

# The statusline command captures Claude Code's rate-limit payloads to
# rate_limits.json in the session's Claude folder on every prompt. Keep this in
# sync with the command documented in README.md.
$StatuslineCommand = "node -e ""const fs=require('fs');const p=require('path');const os=require('os');const d=fs.readFileSync(0,'utf-8');if(d){const parsed=JSON.parse(d);fs.writeFileSync(p.join(process.env.CLAUDE_CONFIG_DIR||p.join(os.homedir(),'.claude'),'rate_limits.json'),JSON.stringify({...parsed,captured_at:Date.now()}))}"""
# The command up to 2.2.13, which always saves to the default folder.
$OldCommand = $StatuslineCommand.Replace("process.env.CLAUDE_CONFIG_DIR||p.join(os.homedir(),'.claude')", "os.homedir(),'.claude'")
$Ours = @($StatuslineCommand, $OldCommand)

$ClaudeDir = Join-Path $env:USERPROFILE '.claude'
$SettingsPath = Join-Path $ClaudeDir 'settings.json'

$settings = [pscustomobject]@{}
if (Test-Path -LiteralPath $SettingsPath) {
    try {
        # Not Get-Content: Windows PowerShell reads a file without a BOM in the
        # system's code page, and the file is UTF-8. $true: other bytes are an
        # error, else they would be written back as replacement characters.
        $raw = [System.IO.File]::ReadAllText($SettingsPath, (New-Object System.Text.UTF8Encoding $false, $true))
        if (-not [string]::IsNullOrWhiteSpace($raw)) {
            $settings = ConvertFrom-Json -InputObject $raw -ErrorAction Stop
        }
    } catch {
        Write-Warning "ClawdPanel: $SettingsPath is not valid JSON; skipping statusline configuration."
        exit 0
    }
    if ($settings -isnot [System.Management.Automation.PSCustomObject]) {
        Write-Warning "ClawdPanel: $SettingsPath is not a JSON object; skipping statusline configuration."
        exit 0
    }
}

# Promote to a dictionary so we can add/remove keys without reflection gymnastics.
$bag = [ordered]@{}
$settings.PSObject.Properties | ForEach-Object { $bag[$_.Name] = $_.Value }

$changed = $false
$statusLine = $bag['statusLine']
$isOurs = $statusLine -is [System.Management.Automation.PSCustomObject] -and $Ours -ccontains $statusLine.command

if ($Mode -eq 'install') {
    if ($null -eq $statusLine) {
        $bag['statusLine'] = [ordered]@{ type = 'command'; command = $StatuslineCommand }
        $changed = $true
    } elseif (-not $isOurs) {
        Write-Output "ClawdPanel: $SettingsPath has a status line of your own; it is left as it is."
        Write-Output "  To capture usage with it, see 'How live usage capture works' in the README."
    }
} elseif ($isOurs) {
    $bag.Remove('statusLine')
    $changed = $true
}

# Old versions wrote the command under this key, which Claude Code never read.
if ($Ours -ccontains $bag['statuslineCommand']) {
    $bag.Remove('statuslineCommand')
    $changed = $true
}

if (-not $changed) { exit 0 }

if (-not (Test-Path -LiteralPath $ClaudeDir)) {
    New-Item -ItemType Directory -Force -Path $ClaudeDir | Out-Null
}

# Serialize. ConvertTo-Json default depth is 2 — bump to be safe for nested user keys.
$json = $bag | ConvertTo-Json -Depth 32

$tmp = "$SettingsPath.tmp"
# Without a BOM, which Set-Content would add in Windows PowerShell.
[System.IO.File]::WriteAllText($tmp, $json + "`n", (New-Object System.Text.UTF8Encoding $false))
Move-Item -Force -LiteralPath $tmp -Destination $SettingsPath
Write-Output "ClawdPanel: statusline $Mode complete ($SettingsPath)"
