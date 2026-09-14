[CmdletBinding()]
param(
    [string]$OutputPath = '',
    [ValidateRange(5, 300)]
    [int]$TimeoutSeconds = 60,
    [switch]$ValidateOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$sourceUrl = 'https://ygocdb.com/api/v0/cards.zip'
$checksumUrl = 'https://ygocdb.com/api/v0/cards.zip.md5'
$maximumJsonBytes = 64MB
if ([string]::IsNullOrWhiteSpace($OutputPath)) {
    $OutputPath = Join-Path $PSScriptRoot '..\data\cards.json'
}
$target = [System.IO.Path]::GetFullPath($OutputPath)
$temporary = $null
$client = $null

function Get-ContentDigest {
    param([byte[]]$Bytes, [ValidateSet('MD5', 'SHA256')][string]$Algorithm)
    $hasher = [System.Security.Cryptography.HashAlgorithm]::Create($Algorithm)
    try {
        return ([System.BitConverter]::ToString($hasher.ComputeHash($Bytes))).Replace('-', '').ToLowerInvariant()
    } finally {
        $hasher.Dispose()
    }
}

function Test-CardDatabase {
    param([byte[]]$Bytes)
    if ($Bytes.Length -eq 0 -or $Bytes.Length -gt $maximumJsonBytes) {
        throw 'Card database size is outside the accepted bounds.'
    }
    $utf8 = New-Object System.Text.UTF8Encoding($false, $true)
    $database = ConvertFrom-Json -InputObject $utf8.GetString($Bytes)
    if ($null -eq $database -or $database -is [System.Array]) {
        throw 'Card database must be a JSON object keyed by official CID.'
    }
    $records = @($database.PSObject.Properties)
    if ($records.Count -lt 10000 -or $records.Count -gt 100000) {
        throw 'Card database does not look like the complete bulk export.'
    }

    # Old and recent known cards make a partial/obsolete cache fail explicitly.
    # pdesc may be empty; desc and a Chinese name must be present for these cards.
    foreach ($cid in @(4007, 22971)) {
        $property = $database.PSObject.Properties[[string]$cid]
        if ($null -eq $property) {
            throw "Required public card CID $cid is missing from the bulk database."
        }
        $record = $property.Value
        if ($record.cid -ne $cid -or $record.id -le 0) {
            throw "Required public card CID $cid has invalid identifiers."
        }
        $name = $record.PSObject.Properties['md_name']
        if ($null -eq $name -or [string]::IsNullOrWhiteSpace([string]$name.Value)) {
            $name = $record.PSObject.Properties['cn_name']
        }
        if ($null -eq $name -or [string]::IsNullOrWhiteSpace([string]$name.Value)) {
            throw "Required public card CID $cid has no Chinese name."
        }
        foreach ($field in @('types', 'pdesc', 'desc')) {
            $textField = $record.text.PSObject.Properties[$field]
            if ($null -eq $textField -or $textField.Value -isnot [string]) {
                throw "Required public card CID $cid has an invalid text.$field field."
            }
            if ($field -ne 'pdesc' -and [string]::IsNullOrWhiteSpace($textField.Value)) {
                throw "Required public card CID $cid has an empty text.$field field."
            }
        }
    }
    return $records.Count
}

function Write-CacheResult {
    param([string]$Status, [byte[]]$Bytes, [int]$CardCount)
    [pscustomobject]@{
        status = $Status
        path = $target
        source = $sourceUrl
        cards = $CardCount
        bytes = $Bytes.Length
        md5 = (Get-ContentDigest -Bytes $Bytes -Algorithm MD5)
        sha256 = (Get-ContentDigest -Bytes $Bytes -Algorithm SHA256)
    }
}

try {
    if ($ValidateOnly) {
        if (-not [System.IO.File]::Exists($target)) {
            throw 'No local card database is available to validate.'
        }
        $cached = [System.IO.File]::ReadAllBytes($target)
        $count = Test-CardDatabase -Bytes $cached
        Write-CacheResult -Status 'validated_offline' -Bytes $cached -CardCount $count
        return
    }

    Add-Type -AssemblyName System.Net.Http
    Add-Type -AssemblyName System.IO.Compression
    $client = New-Object System.Net.Http.HttpClient
    $client.Timeout = [TimeSpan]::FromSeconds($TimeoutSeconds)
    $client.DefaultRequestHeaders.UserAgent.ParseAdd('md-state-card-db/0.1')
    # These are fixed public GET endpoints. No card state, deck, names, PID or
    # credentials are sent. The app itself can keep using this cache offline.
    $checksumText = $client.GetStringAsync($checksumUrl).GetAwaiter().GetResult().Trim()
    $expectedMd5 = $checksumText.Trim('"').ToLowerInvariant()
    if ($expectedMd5 -notmatch '^[a-f0-9]{32}$') {
        throw 'The public checksum endpoint returned an invalid MD5 value.'
    }
    if ([System.IO.File]::Exists($target)) {
        $cached = [System.IO.File]::ReadAllBytes($target)
        if ((Get-ContentDigest -Bytes $cached -Algorithm MD5) -eq $expectedMd5) {
            $count = Test-CardDatabase -Bytes $cached
            Write-CacheResult -Status 'unchanged' -Bytes $cached -CardCount $count
            return
        }
    }

    $compressed = $client.GetByteArrayAsync($sourceUrl).GetAwaiter().GetResult()
    if ($compressed.Length -eq 0 -or $compressed.Length -gt 32MB) {
        throw 'The bulk ZIP size is outside the accepted bounds.'
    }
    $zipStream = New-Object System.IO.MemoryStream(,$compressed)
    $archive = $null
    $entryStream = $null
    $jsonStream = $null
    try {
        $archive = New-Object System.IO.Compression.ZipArchive($zipStream, [System.IO.Compression.ZipArchiveMode]::Read)
        $entry = $archive.GetEntry('cards.json')
        if ($null -eq $entry -or $entry.Length -le 0 -or $entry.Length -gt $maximumJsonBytes) {
            throw 'The bulk ZIP has no bounded cards.json entry.'
        }
        # Read the single named entry; never extract arbitrary ZIP paths.
        $entryStream = $entry.Open()
        $jsonStream = New-Object System.IO.MemoryStream
        $entryStream.CopyTo($jsonStream)
        $jsonBytes = $jsonStream.ToArray()
    } finally {
        if ($null -ne $entryStream) { $entryStream.Dispose() }
        if ($null -ne $jsonStream) { $jsonStream.Dispose() }
        if ($null -ne $archive) { $archive.Dispose() }
        $zipStream.Dispose()
    }

    # The API checksum covers the uncompressed JSON, not the ZIP archive.
    if ((Get-ContentDigest -Bytes $jsonBytes -Algorithm MD5) -ne $expectedMd5) {
        throw 'Bulk JSON checksum mismatch. Existing cache was preserved; rerun after the source settles.'
    }
    $count = Test-CardDatabase -Bytes $jsonBytes
    $directory = [System.IO.Path]::GetDirectoryName($target)
    [System.IO.Directory]::CreateDirectory($directory) | Out-Null
    $temporary = Join-Path $directory (([System.IO.Path]::GetFileName($target)) + '.' + [Guid]::NewGuid().ToString('N') + '.tmp')
    [System.IO.File]::WriteAllBytes($temporary, $jsonBytes)
    if ([System.IO.File]::Exists($target)) {
        [System.IO.File]::Replace($temporary, $target, $target + '.previous', $true)
    } else {
        [System.IO.File]::Move($temporary, $target)
    }
    $temporary = $null
    Write-CacheResult -Status 'updated' -Bytes $jsonBytes -CardCount $count
} finally {
    if ($null -ne $client) { $client.Dispose() }
    # This is only the exact temporary file created beside the selected output.
    if ($null -ne $temporary -and [System.IO.File]::Exists($temporary)) {
        [System.IO.File]::Delete($temporary)
    }
}
