param([Parameter(Mandatory)][string]$Binary)

$ErrorActionPreference = 'Stop'
$signature = Get-AuthenticodeSignature -LiteralPath $Binary
if ($signature.Status -ne 'Valid' -or $signature.SignatureType -ne 'Authenticode') {
    throw "Invalid Authenticode signature on $Binary"
}
$publisher = $signature.SignerCertificate.GetNameInfo('SimpleName', $false)
if ($publisher -cne 'SignPath Foundation' -or !$signature.TimeStamperCertificate) {
    throw 'Expected a timestamped SignPath Foundation signature'
}
