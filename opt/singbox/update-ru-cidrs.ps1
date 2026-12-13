<#
.SYNOPSIS
    Regenerates modules/vpn/rust/ru_ipv4.bin from the official RIPE NCC
    delegated IPv4 allocation table (RU assigned + allocated entries).

.DESCRIPTION
    Downloads https://ftp.ripe.net/pub/stats/ripencc/delegated-ripencc-extended-latest,
    extracts every `ripencc|RU|ipv4|...` record with status `allocated` or `assigned`,
    merges contiguous/overlapping ranges, decomposes each range into minimal canonical
    CIDR blocks, and writes packed sorted 5-byte `[a, b, c, d, prefix_len]` records
    to `modules/vpn/rust/ru_ipv4.bin`.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File opt\singbox\update-ru-cidrs.ps1
#>
[CmdletBinding()]
param(
    [string]$SourceUrl = 'https://ftp.ripe.net/pub/stats/ripencc/delegated-ripencc-extended-latest',
    [string]$OutPath = (Join-Path (Split-Path -Parent (Split-Path -Parent $PSScriptRoot)) 'modules\vpn\rust\ru_ipv4.bin')
)

$ErrorActionPreference = 'Stop'

Write-Host "Fetching $SourceUrl ..."
$tmp = Join-Path $env:TEMP ("ripe-delegated-{0}.txt" -f $PID)
try {
    & curl.exe --noproxy '*' -fsSL --max-time 60 -o $tmp $SourceUrl
    if ($LASTEXITCODE -ne 0) {
        throw "curl failed with exit code $LASTEXITCODE"
    }

    $ranges = New-Object System.Collections.Generic.List[object]
    foreach ($line in [IO.File]::ReadLines($tmp)) {
        if (-not $line.StartsWith('ripencc|RU|ipv4|')) { continue }
        $parts = $line.Split('|')
        if ($parts.Length -lt 7) { continue }
        $status = $parts[6].Trim()
        if ($status -ne 'allocated' -and $status -ne 'assigned') { continue }
        $octets = $parts[3].Split('.')
        if ($octets.Length -ne 4) { continue }
        [uint64]$start = ([uint64][byte]$octets[0] -shl 24) -bor
                         ([uint64][byte]$octets[1] -shl 16) -bor
                         ([uint64][byte]$octets[2] -shl 8)  -bor
                         ([uint64][byte]$octets[3])
        [uint64]$count = [uint64]$parts[4]
        if ($count -eq 0) { continue }
        $ranges.Add(@($start, ($start + $count - 1)))
    }

    if ($ranges.Count -lt 1000) {
        throw "Unexpectedly few RIPE RU IPv4 records: $($ranges.Count)"
    }

    # Sort by start ascending, merge contiguous/overlapping ranges.
    $sorted = $ranges | Sort-Object { $_[0] }, { $_[1] }
    $merged = New-Object System.Collections.Generic.List[object]
    [uint64]$curS = $sorted[0][0]
    [uint64]$curE = $sorted[0][1]
    for ($i = 1; $i -lt $sorted.Count; $i++) {
        [uint64]$s = $sorted[$i][0]
        [uint64]$e = $sorted[$i][1]
        if ($s -le ($curE + 1)) {
            if ($e -gt $curE) { $curE = $e }
        } else {
            $merged.Add(@($curS, $curE))
            $curS = $s
            $curE = $e
        }
    }
    $merged.Add(@($curS, $curE))

    # Decompose each merged [start, end] into minimal canonical CIDR blocks.
    $buf = New-Object System.Collections.Generic.List[byte]
    [uint64]$totalIps = 0
    $cidrCount = 0
    foreach ($r in $merged) {
        [uint64]$cur = $r[0]
        [uint64]$end = $r[1]
        while ($cur -le $end) {
            # Find largest power-of-2 block aligned to $cur that fits within [$cur, $end].
            $bits = 0
            while ($bits -lt 24) {
                [uint64]$nextSize = [uint64]1 -shl ($bits + 1)
                if (($cur % $nextSize) -ne 0) { break }
                if (($cur + $nextSize - 1) -gt $end) { break }
                $bits++
            }
            $prefix = [byte](32 - $bits)
            $buf.Add([byte](($cur -shr 24) -band 0xFF))
            $buf.Add([byte](($cur -shr 16) -band 0xFF))
            $buf.Add([byte](($cur -shr 8) -band 0xFF))
            $buf.Add([byte]($cur -band 0xFF))
            $buf.Add($prefix)
            [uint64]$size = [uint64]1 -shl $bits
            $totalIps += $size
            $cidrCount++
            $cur += $size
        }
    }

    $parent = Split-Path -Parent $OutPath
    if (-not (Test-Path $parent)) { New-Item -ItemType Directory -Path $parent | Out-Null }
    [IO.File]::WriteAllBytes($OutPath, $buf.ToArray())
    Write-Host "Wrote $OutPath : $cidrCount CIDRs, $($buf.Count) bytes, $totalIps IPs (from $($ranges.Count) RIPE records)"
} finally {
    if (Test-Path $tmp) { Remove-Item $tmp -Force -ErrorAction SilentlyContinue }
}
