$ErrorActionPreference = 'Stop'

function Emit-Decision {
    param([string]$Decision, [string]$Reason = '')
    $obj = @{ decision = $Decision }
    if ($Reason) { $obj.reason = $Reason }
    [Console]::Out.Write(($obj | ConvertTo-Json -Compress))
    exit 0
}

try {
    $raw = [Console]::In.ReadToEnd()
    if ([string]::IsNullOrWhiteSpace($raw)) {
        Emit-Decision 'allow'
    }
    $payload = $raw | ConvertFrom-Json
    $cmd = ''
    if ($payload.toolCall -and $payload.toolCall.args -and $payload.toolCall.args.CommandLine) {
        $cmd = [string]$payload.toolCall.args.CommandLine
    }
    if ([string]::IsNullOrWhiteSpace($cmd)) {
        Emit-Decision 'allow'
    }

    # Block direct issue/PR submissions to external/third-party curation repositories
    $blockedRepos = @(
        'ruanyf/weekly',
        '521xueweihan/HelloGitHub',
        'rust-lang/this-week-in-rust',
        'rust-unofficial/awesome-rust',
        'ScoopInstaller/Extras',
        'microsoft/winget-pkgs'
    )
    if ($cmd -match '(?i)\bgh\s+(issue|pr)\s+create\b') {
        foreach ($repo in $blockedRepos) {
            if ($cmd -match ('(?i)' + [regex]::Escape($repo))) {
                Emit-Decision 'deny' "Human-in-the-loop guardrail: automated submission to '$repo' is blocked. Write a draft to marketing/drafts/ instead."
            }
        }
    }

    # Block direct HTTP POST / email sends to social, forum, or media submission endpoints
    $blockedHosts = @(
        'api.x.com',
        'api.twitter.com',
        'oauth.reddit.com',
        'www.reddit.com',
        'old.reddit.com',
        'news.ycombinator.com',
        'v2ex.com',
        'news.hada.io',
        'api.producthunt.com',
        'alternativeto.net'
    )
    $isMutatingHttp = ($cmd -match '(?i)\b(curl|curl\.exe)\b.*(-X\s*POST|-d\s|--data|--json|-F\s|--form)') -or
                      ($cmd -match '(?i)\b(Invoke-RestMethod|Invoke-WebRequest|irm|iwr)\b.*(-Method\s+["'']?POST|POST\b)')
    if ($isMutatingHttp) {
        foreach ($h in $blockedHosts) {
            if ($cmd -match ('(?i)' + [regex]::Escape($h))) {
                Emit-Decision 'deny' "Human-in-the-loop guardrail: direct POST to '$h' is blocked. Save drafts under marketing/drafts/ for manual review."
            }
        }
    }

    if ($cmd -match '(?i)\bSend-MailMessage\b') {
        Emit-Decision 'deny' 'Human-in-the-loop guardrail: automated outbound email sending is blocked.'
    }

    Emit-Decision 'allow'
} catch {
    # Fail open cleanly on unexpected input parse issues
    Emit-Decision 'allow'
}
