#Requires -PSEdition Core
#Requires -Version 7.0
<#
.SYNOPSIS
Brings each release waiting on winget up to date with its pull request: once
winget validates it, the prerelease becomes the latest release; a merge or a
close is recorded on the release.

.DESCRIPTION
Run on a schedule: winget-pkgs cannot notify this repository. GH_TOKEN must
be able to edit this repository's releases; winget-pkgs is read anonymously.
#>
[CmdletBinding(SupportsShouldProcess)]
param([Parameter(Mandatory)][string] $Repository)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Import-Module (Join-Path $PSScriptRoot 'WingetRelease.psm1') -Force

# The label winget-pkgs' validation bot adds once the manifest and the
# installers it downloads pass; failures get Validation-* error labels instead.
$ValidatedLabel = 'Validation-Completed'

function Publish-WingetRelease($Release) {
    if ($PSCmdlet.ShouldProcess("$Repository $($Release.Tag)", 'make the latest release')) {
        gh release edit $Release.Tag --repo $Repository --prerelease=false --latest | Out-Null
    }
}

function Set-ReleaseState($Release, [string] $State) {
    Update-WingetReleaseStatus -Repository $Repository -Tag $Release.Tag -State $State -Url $Release.Winget.Url -WhatIf:$WhatIfPreference
}

$waiting = @(Get-WingetRelease -Repository $Repository | Where-Object { $_.Winget.State -in 'pending', 'validated' })
foreach ($release in $waiting) {
    $pullRequest = gh pr view $release.Winget.Url --json 'state,labels' | ConvertFrom-Json
    $isValidated = $pullRequest.labels.name -contains $ValidatedLabel
    Write-Verbose "$($release.Tag): $($release.Winget.Url) is $($pullRequest.state), validated: $isValidated"

    if ($pullRequest.state -eq 'CLOSED') {
        Write-Warning "$($release.Tag): $($release.Winget.Url) was closed without being merged."
        Set-ReleaseState $release closed
    }
    elseif ($pullRequest.state -eq 'MERGED' -or $isValidated) {
        if ($release.IsPrerelease) { Publish-WingetRelease $release }
        $state = $pullRequest.state -eq 'MERGED' ? 'published' : 'validated'
        if ($state -ne $release.Winget.State) { Set-ReleaseState $release $state }
    }

    [pscustomobject]@{ Tag = $release.Tag; PullRequest = $release.Winget.Url; State = $pullRequest.state; Validated = $isValidated }
}
