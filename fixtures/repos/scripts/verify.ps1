#Requires -Version 5.1
<#
.SYNOPSIS
    Windows wrapper for fixtures/repos/scripts/verify.sh.
#>
[CmdletBinding()]
param(
    [string]$Out
)

$ErrorActionPreference = 'Stop'

$scriptPath = Join-Path $PSScriptRoot 'verify.sh'
if (-not (Test-Path -LiteralPath $scriptPath)) {
    throw "verify.sh not found beside this wrapper: $scriptPath"
}

$bash = $null
$bashCommand = Get-Command bash.exe -ErrorAction SilentlyContinue
if ($null -ne $bashCommand) {
    $bash = $bashCommand.Source
}
if (-not $bash) {
    $gitCommand = Get-Command git.exe -ErrorAction SilentlyContinue
    if ($null -ne $gitCommand) {
        $gitRoot = Split-Path -Parent (Split-Path -Parent $gitCommand.Source)
        foreach ($candidate in @(
                (Join-Path $gitRoot 'bin\bash.exe'),
                (Join-Path $gitRoot 'usr\bin\bash.exe')
            )) {
            if (Test-Path -LiteralPath $candidate) {
                $bash = $candidate
                break
            }
        }
    }
}
if (-not $bash) {
    throw 'bash.exe was not found. Install Git for Windows (it includes bash.exe) or run verify.sh from Git Bash/WSL.'
}

$bashArgs = @($scriptPath -replace '\\', '/')
if ($PSBoundParameters.ContainsKey('Out')) {
    $resolvedOut = [System.IO.Path]::GetFullPath($Out)
    $bashArgs += @('--out', ($resolvedOut -replace '\\', '/'))
}

& $bash @bashArgs
$code = $LASTEXITCODE
if ($code -ne 0) {
    throw "verify.sh failed with exit code $code"
}
