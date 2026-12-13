#Requires -PSEdition Core
#Requires -Version 7.0
<#
.SYNOPSIS
After a release's winget pull request is opened: links it at the top of the
release's notes, and closes the package's older open winget pull requests,
which it supersedes, marking their releases as such.

.DESCRIPTION
GH_TOKEN edits this repository's releases; WINGET_TOKEN, the token that opened
the pull requests, closes them in microsoft/winget-pkgs.
#>
[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory)][string] $Repository,
    [Parameter(Mandatory)][string] $Tag,
    [Parameter(Mandatory)][string] $PullRequestUrl,
    [Parameter(Mandatory)][string] $Identifier,
    [Parameter(Mandatory)][string] $ForkUser,
    [string] $WingetRepository = 'microsoft/winget-pkgs'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Import-Module (Join-Path $PSScriptRoot 'WingetRelease.psm1') -Force

# gh against winget-pkgs, as the account that opened the pull requests.
function Invoke-WingetGh {
    param([Parameter(ValueFromRemainingArguments)][string[]] $GhArguments)
    $saved = $env:GH_TOKEN
    $env:GH_TOKEN = $env:WINGET_TOKEN
    try { gh @GhArguments }
    finally { $env:GH_TOKEN = $saved }
}

function Get-SupersededPullRequest {
    $open = Invoke-WingetGh pr list --repo $WingetRepository --author $ForkUser --state open --search "$Identifier in:title" --json 'url,title' --limit 50 | ConvertFrom-Json
    $own = [regex]::Escape($Identifier)
    $open | Where-Object { $_.title -match "(^|\s)$own(\s|$)" -and $_.url -ne $PullRequestUrl }
}

function Close-SupersededPullRequest($PullRequest, $Releases) {
    Write-Verbose "Superseded: $($PullRequest.url) ($($PullRequest.title))"
    if ($PSCmdlet.ShouldProcess($PullRequest.url, 'close as superseded')) {
        Invoke-WingetGh pr close $PullRequest.url --comment "Superseded by $PullRequestUrl ($Identifier $($Tag -replace '^v')), which replaces this version." | Out-Null
    }

    foreach ($release in $Releases | Where-Object { $_.Winget.Url -eq $PullRequest.url }) {
        Update-WingetReleaseStatus -Repository $Repository -Tag $release.Tag -State superseded -Url $PullRequest.url -WhatIf:$WhatIfPreference
    }
}

Update-WingetReleaseStatus -Repository $Repository -Tag $Tag -State pending -Url $PullRequestUrl -WhatIf:$WhatIfPreference
$superseded = @(Get-SupersededPullRequest)
if ($superseded) {
    $releases = @(Get-WingetRelease -Repository $Repository)
    foreach ($pullRequest in $superseded) {
        Close-SupersededPullRequest $pullRequest $releases
    }
}

[pscustomobject]@{ Tag = $Tag; PullRequest = $PullRequestUrl; Superseded = @($superseded.url) }
