param([Parameter(Mandatory=$true)][string]$NativeRoot)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
$script:PhaseClock = [Diagnostics.Stopwatch]::StartNew()
function Write-Phase([string]$Stage) {
    try {
        [Console]::Error.WriteLine(([ordered]@{stage=$Stage;elapsed_ms=[int]$script:PhaseClock.ElapsedMilliseconds} | ConvertTo-Json -Compress))
    } catch { }
}
Write-Phase 'powershell_started'

function Test-Ordinary([string]$Path) {
    try {
        $full = [IO.Path]::GetFullPath($Path)
        $drive = [IO.Path]::GetPathRoot($full)
        $current = $drive
        foreach ($part in ($full.Substring($drive.Length).Split([char[]]@('\', '/')) | Where-Object { $_ })) {
            $current = Join-Path $current $part
            $item = Get-Item -LiteralPath $current -Force -ErrorAction Stop
            if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) { return $false }
        }
        return $true
    } catch { return $false }
}
function Get-OwnerSid($Process) {
    Write-Phase 'owner_begin'
    try { $owner = (Invoke-CimMethod -InputObject $Process -MethodName GetOwnerSid -ErrorAction Stop).Sid; Write-Phase 'owner_end'; return $owner } catch { Write-Phase 'owner_error'; return $null }
}
function Test-OpenAi([string]$Path) {
    try {
        Write-Phase 'signature_begin'
        $sig = Get-AuthenticodeSignature -LiteralPath $Path -ErrorAction Stop
        Write-Phase 'signature_end'
        return ($sig.Status -eq 'Valid' -and $sig.SignerCertificate.Subject -match '(^|,\s*)CN=("OpenAI OpCo, LLC"|OpenAI OpCo, LLC)(,|$)')
    } catch { Write-Phase 'signature_error'; return $false }
}
function Test-SignedOrdinaryPath([string]$Path) {
    $key = $Path.ToLowerInvariant()
    if ($script:VerifiedPaths.ContainsKey($key)) { return [bool]$script:VerifiedPaths[$key] }
    $ok = (Test-Ordinary $Path) -and (Test-OpenAi $Path)
    $script:VerifiedPaths[$key] = [bool]$ok
    return [bool]$ok
}
function Get-Identity([int]$ProcessIdValue, [string]$Name) {
    Write-Phase 'identity_recheck_begin'
    $identity = Get-CimInstance Win32_Process -Filter "ProcessId=$ProcessIdValue" -ErrorAction Stop | Where-Object { $_.Name -ceq $Name } | Select-Object -First 1
    Write-Phase 'identity_recheck_end'
    return $identity
}

try {
    # Use this Windows PowerShell installation even when the caller's module
    # search path was inherited from PowerShell 7.
    Write-Phase 'security_module_begin'
    Import-Module (Join-Path $PSHOME 'Modules/Microsoft.PowerShell.Security/Microsoft.PowerShell.Security.psd1') -ErrorAction Stop
    Write-Phase 'security_module_end'
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $root = [IO.Path]::GetFullPath($NativeRoot).TrimEnd('\')
    Write-Phase 'root_path_begin'
    if (-not (Test-Ordinary $root)) { exit 2 }
    Write-Phase 'root_path_end'
    Write-Phase 'process_catalog_begin'
    $rows = @(Get-CimInstance Win32_Process -Filter "Name='ChatGPT.exe' OR Name='codex.exe'" -ErrorAction Stop | Select-Object -First 257)
    Write-Phase 'process_catalog_end'
    if ($rows.Count -gt 256) { exit 3 }
    $script:VerifiedPaths = @{}
    $programFiles = [IO.Path]::GetFullPath($env:ProgramFiles).TrimEnd('\')
    $desktopPathPattern = '^' + [regex]::Escape($programFiles) + '\\WindowsApps\\OpenAI\.Codex_[^\\]+_x64__2p2nqsd0c76g0\\app\\ChatGPT\.exe$'
    $desktops = @{}
    foreach ($p in $rows | Where-Object { $_.Name -ceq 'ChatGPT.exe' }) {
        if ($p.ExecutablePath -match $desktopPathPattern) { $desktops[[int]$p.ProcessId] = $p }
    }
    $potentialPairs = @()
    foreach ($p in $rows | Where-Object { $_.Name -ceq 'codex.exe' }) {
        if (-not $desktops.ContainsKey([int]$p.ParentProcessId)) { continue }
        if ($p.ExecutablePath -notmatch '^(.+\\OpenAI\\Codex\\bin\\[0-9a-f]{16}\\)codex\.exe$') { continue }
        if (-not $p.ExecutablePath.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) { continue }
        if ($p.CommandLine -notmatch '(?i)(^|\s)app-server(\s|$)' -or $p.CommandLine -match '(?i)(^|\s)exec-server(\s|$)') { continue }
        $potentialPairs += [pscustomobject]@{ Cli=$p; Desktop=$desktops[[int]$p.ParentProcessId] }
    }
    $candidates = @()
    Write-Phase 'candidate_validation_begin'
    foreach ($pair in $potentialPairs) {
        if ((Get-OwnerSid $pair.Desktop) -ne $sid -or (Get-OwnerSid $pair.Cli) -ne $sid) { continue }
        $desktopVerified = Test-SignedOrdinaryPath $pair.Desktop.ExecutablePath
        $cliVerified = Test-SignedOrdinaryPath $pair.Cli.ExecutablePath
        if (-not $desktopVerified -or -not $cliVerified) { continue }
        $candidates += $pair
    }
    Write-Phase 'candidate_validation_end'
    $paths = @($candidates | ForEach-Object { $_.Cli.ExecutablePath } | Sort-Object -Unique)
    if ($paths.Count -ne 1) { exit 0 }
    $chosen = $candidates | Where-Object { $_.Cli.ExecutablePath -ceq $paths[0] } | Select-Object -First 1
    Write-Phase 'final_pid_recheck_begin'
    $desktop2 = Get-Identity ([int]$chosen.Desktop.ProcessId) 'ChatGPT.exe'
    $cli2 = Get-Identity ([int]$chosen.Cli.ProcessId) 'codex.exe'
    if ($null -eq $desktop2 -or $null -eq $cli2 -or [int]$cli2.ParentProcessId -ne [int]$desktop2.ProcessId -or
        $desktop2.CreationDate -ne $chosen.Desktop.CreationDate -or $cli2.CreationDate -ne $chosen.Cli.CreationDate -or
        $desktop2.ExecutablePath -cne $chosen.Desktop.ExecutablePath -or $cli2.ExecutablePath -cne $chosen.Cli.ExecutablePath) { exit 0 }
    Write-Phase 'final_pid_recheck_end'
    Write-Phase 'verified'
    [ordered]@{ executable=$chosen.Cli.ExecutablePath; desktop_pid=[int]$desktop2.ProcessId; cli_pid=[int]$cli2.ProcessId; status='verified' } |
        ConvertTo-Json -Compress | Write-Output
} catch { exit 4 }
