#Requires -Version 5.1
<#
.SYNOPSIS
    Windows wrapper for fixtures/repos/scripts/generate.sh.
.DESCRIPTION
    Git for Windows ships the POSIX shell that generate.sh needs. This wrapper
    locates bash.exe, forwards the options, and returns its exit code.

    Examples:
      .\generate.ps1
      .\generate.ps1 -Bundle
      .\generate.ps1 -Out C:\tmp\akc-fixtures -Bundle
#>
[CmdletBinding()]
param(
    [string]$Out,
    [switch]$Bundle,
    [string]$Only,
    [switch]$Clean
)

$ErrorActionPreference = 'Stop'

$scriptPath = Join-Path $PSScriptRoot 'generate.sh'
if (-not (Test-Path -LiteralPath $scriptPath)) {
    throw "generate.sh not found beside this wrapper: $scriptPath"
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
    throw 'bash.exe was not found. Install Git for Windows (it includes bash.exe) or run generate.sh from Git Bash/WSL.'
}

$bashArgs = @($scriptPath -replace '\\', '/')
if ($PSBoundParameters.ContainsKey('Out')) {
    $resolvedOut = [System.IO.Path]::GetFullPath($Out)
    $bashArgs += @('--out', ($resolvedOut -replace '\\', '/'))
}
if ($Bundle) {
    $bashArgs += '--bundle'
}
if ($PSBoundParameters.ContainsKey('Only')) {
    $bashArgs += @('--only', $Only)
}
if ($Clean) {
    $bashArgs += '--clean'
}

& $bash @bashArgs
$code = $LASTEXITCODE
if ($code -ne 0) {
    throw "generate.sh failed with exit code $code"
}

Write-Host 'Generated control repositories. Next: .\verify.ps1'
