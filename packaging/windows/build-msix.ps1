param(
    [Parameter(Mandatory)][string]$Binary,
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$Output
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

if ($Version -notmatch '^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$') {
    throw 'Expected a stable major.minor.patch release'
}
$parts = [version]$Version
if ($parts.Major -ge 65535 -or $parts.Minor -gt 65535 -or $parts.Build -gt 65535) {
    throw 'Version out of range for the Microsoft Store'
}
$packageVersion = "$($parts.Major + 1).$($parts.Minor).$($parts.Build).0"
[xml]$manifest = Get-Content -Raw -LiteralPath "$PSScriptRoot/AppxManifest.xml"
$identity = $manifest.Package.Identity
$identity.Version = $packageVersion
$settings = @($env:STORE_IDENTITY_NAME, $env:STORE_PUBLISHER, $env:STORE_PUBLISHER_DISPLAY_NAME)
$configured = @($settings | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }).Count
if ($configured -eq 3) {
    $identity.Name = $env:STORE_IDENTITY_NAME
    $identity.Publisher = $env:STORE_PUBLISHER
    $manifest.Package.Properties.PublisherDisplayName = $env:STORE_PUBLISHER_DISPLAY_NAME
} elseif ($configured -ne 0) {
    throw 'Partner Center identity is incomplete'
}

$sdk = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\makeappx.exe" |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending |
    Select-Object -First 1
if (!$sdk) { throw 'Install the Windows SDK with MakeAppx' }

$work = [System.IO.Directory]::CreateTempSubdirectory('opendyv-msix-').FullName
try {
    $stage = Join-Path $work 'stage'
    $assets = New-Item -ItemType Directory -Path "$stage/Assets" -Force
    $manifest.Save("$stage/AppxManifest.xml")
    Copy-Item -LiteralPath $Binary -Destination "$stage/opendyv.exe"
    Copy-Item -LiteralPath "$PSScriptRoot/../../LICENSE", "$PSScriptRoot/../../NOTICE" -Destination $stage

    Add-Type -AssemblyName System.Drawing
    $icon = [System.Drawing.Image]::FromFile((Resolve-Path "$PSScriptRoot/../../assets/icon.png").Path)
    try {
        $logos = @{ StoreLogo = 50; Square44 = 44; Square150 = 150 }
        foreach ($logo in $logos.GetEnumerator()) {
            $bitmap = [System.Drawing.Bitmap]::new($icon, $logo.Value, $logo.Value)
            try {
                $bitmap.Save("$($assets.FullName)/$($logo.Key).png", [System.Drawing.Imaging.ImageFormat]::Png)
            } finally { $bitmap.Dispose() }
        }
    } finally { $icon.Dispose() }

    if ($configured -eq 0) {
        Write-Host 'Validating a disposable test package without a Partner Center identity.'
        $Output = Join-Path $work 'test.msix'
    }
    & $sdk.FullName pack /d $stage /p $Output
    if ($LASTEXITCODE) { throw 'MakeAppx pack failed' }
    & $sdk.FullName unpack /o /p $Output /d "$work/verify"
    if ($LASTEXITCODE) { throw 'MakeAppx unpack failed' }
    [xml]$packed = Get-Content -Raw -LiteralPath "$work/verify/AppxManifest.xml"
    foreach ($field in 'Name', 'Publisher', 'Version', 'ProcessorArchitecture') {
        if ($packed.Package.Identity.GetAttribute($field) -cne $identity.GetAttribute($field)) {
            throw "MSIX identity mismatch in $field"
        }
    }
    if ((Get-FileHash "$work/verify/opendyv.exe").Hash -ne (Get-FileHash -LiteralPath $Binary).Hash) {
        throw 'Packaged executable differs from the tested build'
    }
} finally { Remove-Item -Recurse -Force -LiteralPath $work }
