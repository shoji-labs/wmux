#Requires -Version 7.0

# Where a release stands on winget, kept at the top of its notes: a comment
# the workflows read, and a line a person reads.
#
#   <!-- winget: pending https://github.com/microsoft/winget-pkgs/pull/123 -->
#   > **winget:** pending review in [microsoft/winget-pkgs#123](https://...).

$script:StatusPattern = '(?s)\A<!-- winget: (?<State>\w+) (?<Url>\S+) -->\r?\n>[^\n]*\n(\r?\n)?'

# The words after "**winget:**" for each state; {0} is the link to the pull request.
$script:StatusText = @{
    pending    = 'pending validation in {0}. This release becomes the latest once winget validates it.'
    validated  = 'validated in {0}, waiting for winget to merge it.'
    published  = 'published by {0}.'
    superseded = 'not published: {0} was closed for a newer release.'
    closed     = '{0} was closed without being merged.'
}

<#
.SYNOPSIS
The winget state and pull request recorded at the top of release notes, or nothing.
#>
function Get-WingetStatus {
    [CmdletBinding()]
    param([Parameter(Mandatory)][AllowEmptyString()][string] $Notes)

    $found = [regex]::Match($Notes, $script:StatusPattern)
    if ($found.Success) {
        [pscustomobject]@{ State = $found.Groups['State'].Value; Url = $found.Groups['Url'].Value }
    }
}

<#
.SYNOPSIS
Release notes with their winget status replaced by (or given) the one for State and Url.
#>
function Set-WingetStatus {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $Notes,
        [Parameter(Mandatory)][ValidateSet('pending', 'validated', 'published', 'superseded', 'closed')][string] $State,
        [Parameter(Mandatory)][string] $Url
    )

    $link = "[$(Get-PullRequestName $Url)]($Url)"
    $line = "> **winget:** $($script:StatusText[$State] -f $link)"
    $rest = [regex]::Replace($Notes, $script:StatusPattern, '')
    "<!-- winget: $State $Url -->`n$line`n`n$rest"
}

# "owner/repo#123" for a pull request's URL.
function Get-PullRequestName([string] $Url) {
    $Url -replace '^https://github\.com/([^/]+/[^/]+)/pull/(\d+)$', '$1#$2'
}

<#
.SYNOPSIS
Rewrites the winget status at the top of a release's notes.
#>
function Update-WingetReleaseStatus {
    [CmdletBinding(SupportsShouldProcess)]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][string] $Tag,
        [Parameter(Mandatory)][string] $State,
        [Parameter(Mandatory)][string] $Url
    )

    $notes = (gh release view $Tag --repo $Repository --json body --jq .body) -join "`n"
    $updated = Set-WingetStatus -Notes $notes -State $State -Url $Url
    if ($PSCmdlet.ShouldProcess("$Repository $Tag", "winget status $State")) {
        $file = New-TemporaryFile
        try {
            Set-Content -LiteralPath $file -Value $updated -NoNewline
            gh release edit $Tag --repo $Repository --notes-file $file | Out-Null
        }
        finally {
            Remove-Item -LiteralPath $file
        }
    }
}

<#
.SYNOPSIS
The repository's releases, each with the winget status its notes record (or none).
#>
function Get-WingetRelease {
    [CmdletBinding()]
    param([Parameter(Mandatory)][string] $Repository)

    $releases = gh release list --repo $Repository --limit 100 --json 'tagName,isDraft,isPrerelease' | ConvertFrom-Json
    foreach ($release in $releases | Where-Object { -not $_.isDraft }) {
        $notes = (gh release view $release.tagName --repo $Repository --json body --jq .body) -join "`n"
        [pscustomobject]@{
            Tag          = $release.tagName
            IsPrerelease = $release.isPrerelease
            Winget       = Get-WingetStatus -Notes $notes
        }
    }
}

<#
.SYNOPSIS
An installer manifest whose NestedInstallerFiles list is replaced by Files,
each file with its command alias.

.DESCRIPTION
WinGet Releaser copies the previous version's NestedInstallerFiles, so a file
added to the zip is not installed as a command until the list names it. The
list is replaced wherever it appears (the manifest's root or an installer),
at that place's indentation; a manifest without one is an error.

.EXAMPLE
Set-WingetNestedInstallerFiles -Manifest $yaml -Files ([ordered]@{ 'wmux.exe' = 'wmux'; 'tmux.exe' = 'tmux' })
#>
function Set-WingetNestedInstallerFiles {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Manifest,
        # Relative file path to its PortableCommandAlias, in the order to list them.
        [Parameter(Mandatory)][System.Collections.Specialized.OrderedDictionary] $Files
    )

    $newline = if ($Manifest -match '\r\n') { "`r`n" } else { "`n" }
    $list = '(?m)^(?<indent>[ ]*)NestedInstallerFiles:\r?\n(?:\k<indent>- .*(?:\r?\n|$)(?:\k<indent>  .*(?:\r?\n|$))*)+'
    if ($Manifest -notmatch $list) {
        throw 'The manifest has no NestedInstallerFiles list to replace.'
    }
    [regex]::Replace($Manifest, $list, {
            param($found)
            $indent = $found.Groups['indent'].Value
            $lines = @("${indent}NestedInstallerFiles:")
            foreach ($file in $Files.GetEnumerator()) {
                $lines += "${indent}- RelativeFilePath: $($file.Key)"
                $lines += "${indent}  PortableCommandAlias: $($file.Value)"
            }
            ($lines -join $newline) + $newline
        })
}

Export-ModuleMember -Function Get-WingetStatus, Set-WingetStatus, Update-WingetReleaseStatus, Get-WingetRelease, Set-WingetNestedInstallerFiles
