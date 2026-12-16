$ErrorActionPreference = 'Stop'
$verify = Join-Path $PSScriptRoot 'verify-signature.ps1'
$sample = [pscustomobject]@{
    Status = 'Valid'
    SignatureType = 'Authenticode'
    SignerCertificate = [pscustomobject]@{ Publisher = 'SignPath Foundation' }
    TimeStamperCertificate = 'timestamp'
}
$sample.SignerCertificate | Add-Member ScriptMethod GetNameInfo { $this.Publisher }
function Get-AuthenticodeSignature([string]$LiteralPath) {
    if ($LiteralPath -ne 'fixture.exe') { throw 'Unexpected signature path' }
    return $sample
}

& $verify -Binary fixture.exe
foreach ($field in 'Status', 'SignatureType', 'TimeStamperCertificate', 'SignerCertificate') {
    $saved = $sample.$field
    $sample.$field = $null
    if ($field -eq 'SignerCertificate') {
        $sample.SignerCertificate = [pscustomobject]@{}
        $sample.SignerCertificate | Add-Member ScriptMethod GetNameInfo { 'Another Publisher' }
    }
    $rejected = $false
    try { & $verify -Binary fixture.exe }
    catch {
        if ($_.Exception.Message -notmatch '^(Invalid Authenticode|Expected a timestamped)') { throw }
        $rejected = $true
    }
    if (!$rejected) { throw "Accepted invalid $field" }
    $sample.$field = $saved
}
