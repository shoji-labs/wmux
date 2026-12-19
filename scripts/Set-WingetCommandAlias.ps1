#Requires -PSEdition Core
#Requires -Version 7.0
<#
.SYNOPSIS
Lists wmux.exe and tmux.exe, each with its command alias, in the installer
manifest of a release's winget pull request, so winget installs both commands.

.DESCRIPTION
WinGet Releaser writes the new version's manifest from the previous one, whose
NestedInstallerFiles named only wmux.exe; tmux.exe would be unpacked but never
put on PATH. This commits the full list to the pull request's branch, through
the GitHub API, as the account that opened it (WINGET_TOKEN). A manifest that
already lists them is left alone.
#>
[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)][string] $PullRequestUrl,
    [Parameter(Mandatory)][string] $Identifier,
    [Parameter(Mandatory)][string] $Version
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Import-Module (Join-Path $PSScriptRoot 'WingetRelease.psm1') -Force

$commands = [ordered]@{ 'wmux.exe' = 'wmux'; 'tmux.exe' = 'tmux' }

# gh as the account that opened the pull request.
function Invoke-WingetGh {
    param([Parameter(ValueFromRemainingArguments)][string[]] $GhArguments)
    $saved = $env:GH_TOKEN
    $env:GH_TOKEN = $env:WINGET_TOKEN
    try { gh @GhArguments }
    finally { $env:GH_TOKEN = $saved }
}

$head = Invoke-WingetGh pr view $PullRequestUrl --json 'headRefName,headRepositoryOwner,headRepository' | ConvertFrom-Json
$fork = "$($head.headRepositoryOwner.login)/$($head.headRepository.name)"
$publisher, $name = $Identifier -split '\.', 2
$path = "manifests/$($publisher.Substring(0, 1).ToLowerInvariant())/$publisher/$name/$Version/$Identifier.installer.yaml"
Write-Verbose "Installer manifest: $fork $($head.headRefName) $path"

$file = Invoke-WingetGh api "repos/$fork/contents/$($path)?ref=$($head.headRefName)" | ConvertFrom-Json
$manifest = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($file.content))
$updated = Set-WingetNestedInstallerFiles -Manifest $manifest -Files $commands
if ($updated -ceq $manifest) {
    Write-Verbose 'The manifest already lists every command.'
    return
}

if ($PSCmdlet.ShouldProcess("$fork $($head.headRefName) $path", 'list wmux.exe and tmux.exe with their command aliases')) {
    $body = @{
        message = "$Identifier $($Version): install tmux.exe as the tmux command too"
        content = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($updated))
        sha     = $file.sha
        branch  = $head.headRefName
    } | ConvertTo-Json -Compress
    # Invoke-WingetGh is an advanced function with no pipeline parameter, so
    # the body goes to gh through a file rather than stdin.
    $bodyFile = New-TemporaryFile
    try {
        Set-Content -LiteralPath $bodyFile -Value $body -NoNewline
        Invoke-WingetGh api -X PUT "repos/$fork/contents/$path" --input $bodyFile.FullName | Out-Null
    }
    finally { Remove-Item -LiteralPath $bodyFile }
}
[pscustomobject]@{ PullRequest = $PullRequestUrl; Manifest = $path; Commands = @($commands.Values) }
