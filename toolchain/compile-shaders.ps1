# Compiles `core/ui/shaders/liquid_glass.hlsl` into the two precompiled shader archives the desk
# loads at runtime, and regenerates `core/ui/glass_shaders.rs` from the result.
#
#   DX12  : fxc.exe        /T vs_5_1 | ps_5_1 /O3            -> core/ui/shaders/liquid_glass.dxbc
#   Vulkan: dxc.exe -spirv -fspv-target-env=vulkan1.3 -DVULKAN -> core/ui/shaders/liquid_glass.spv
#
# Both archives are flat concatenations of the compiled blobs in ascending lookup-key order, which
# is the layout `rune-gpu`'s `builtin_dxbc` / `builtin_spv` readers binary-search. The script also
# verifies the generated DXBC resource definitions before packing: `glass_ps` and `blur_ps` must
# carry the sampler-index SRV `_SamplerIdx_0` at (space 0, t2) as a structured buffer with a bind
# count of 1, and the vertex stages must declare no SRV at all - otherwise `dx12/shader.rs` falls
# back to the WGSL compiler and the archive entry is useless.
#
# Usage: powershell -ExecutionPolicy Bypass -File toolchain/compile-shaders.ps1 [-KeepIntermediate]

[CmdletBinding()]
param(
    [switch]$KeepIntermediate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$shaderDir = Join-Path $repoRoot 'core\ui\shaders'
$sourcePath = Join-Path $shaderDir 'liquid_glass.hlsl'
$dxbcPath = Join-Path $shaderDir 'liquid_glass.dxbc'
$spvPath = Join-Path $shaderDir 'liquid_glass.spv'
$rustPath = Join-Path $repoRoot 'core\ui\glass_shaders.rs'

if (-not (Test-Path $sourcePath)) {
    throw "shader source not found: $sourcePath"
}

$workDir = Join-Path ([System.IO.Path]::GetTempPath()) ('unidtk-glass-' + [System.Guid]::NewGuid().ToString('N'))
[void](New-Item -ItemType Directory -Path $workDir)

# ---------------------------------------------------------------------------------------------
# Tool discovery: the latest x64 Windows SDK that ships the tool (no hardcoded user paths)
# ---------------------------------------------------------------------------------------------

function Find-WindowsSdkTool {
    param(
        [Parameter(Mandatory)][string]$ToolName,
        [Parameter(Mandatory)][string]$EnvironmentOverride
    )

    $override = [System.Environment]::GetEnvironmentVariable($EnvironmentOverride)
    if ($override) {
        if (-not (Test-Path $override)) {
            throw "$EnvironmentOverride points at a missing file: $override"
        }
        return (Resolve-Path $override).Path
    }

    $roots = @()
    if (${env:ProgramFiles(x86)}) { $roots += (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin') }
    if ($env:ProgramFiles) { $roots += (Join-Path $env:ProgramFiles 'Windows Kits\10\bin') }

    $candidates = @()
    foreach ($root in $roots) {
        if (-not (Test-Path $root)) { continue }
        foreach ($versionDir in Get-ChildItem -Path $root -Directory) {
            $exe = Join-Path $versionDir.FullName ('x64\' + $ToolName)
            if (-not (Test-Path $exe)) { continue }
            $version = [version]'0.0.0.0'
            [void][version]::TryParse($versionDir.Name, [ref]$version)
            $candidates += [pscustomobject]@{ Version = $version; Path = $exe }
        }
        $flat = Join-Path $root ('x64\' + $ToolName)
        if (Test-Path $flat) {
            $candidates += [pscustomobject]@{ Version = [version]'0.0.0.0'; Path = $flat }
        }
    }

    if ($candidates.Count -eq 0) {
        throw ("{0} not found under the Windows 10/11 SDK bins; set {1} to its full path" -f $ToolName, $EnvironmentOverride)
    }
    $best = $candidates | Sort-Object -Property Version -Descending | Select-Object -First 1
    return (Resolve-Path $best.Path).Path
}

function Find-GlslcTool {
    $override = [System.Environment]::GetEnvironmentVariable('UNIDTK_GLSLC')
    if ($override) {
        if (-not (Test-Path $override)) {
            throw "UNIDTK_GLSLC points at a missing file: $override"
        }
        return (Resolve-Path $override).Path
    }

    $inPath = Get-Command 'glslc.exe' -ErrorAction SilentlyContinue
    if ($inPath) {
        return $inPath.Source
    }

    $sdkRoots = @()
    if ($env:ANDROID_NDK_HOME) {
        $direct = Join-Path $env:ANDROID_NDK_HOME 'shader-tools\windows-x86_64\glslc.exe'
        if (Test-Path $direct) { return (Resolve-Path $direct).Path }
    }
    if ($env:ANDROID_HOME) { $sdkRoots += $env:ANDROID_HOME }
    if ($env:LOCALAPPDATA) { $sdkRoots += (Join-Path $env:LOCALAPPDATA 'Android\Sdk') }
    if ($env:USERPROFILE)  { $sdkRoots += (Join-Path $env:USERPROFILE '_devhome\android-build\sdk') }

    $candidates = @()
    foreach ($sdk in $sdkRoots) {
        $ndkRoot = Join-Path $sdk 'ndk'
        if (-not (Test-Path $ndkRoot)) { continue }
        foreach ($verDir in Get-ChildItem -Path $ndkRoot -Directory -ErrorAction SilentlyContinue) {
            $exe = Join-Path $verDir.FullName 'shader-tools\windows-x86_64\glslc.exe'
            if (-not (Test-Path $exe)) { continue }
            $version = [version]'0.0.0.0'
            [void][version]::TryParse($verDir.Name, [ref]$version)
            $candidates += [pscustomobject]@{ Version = $version; Path = $exe }
        }
    }
    if ($candidates.Count -eq 0) {
        throw 'glslc.exe not found in PATH or Android NDK shader-tools; set UNIDTK_GLSLC or ANDROID_HOME'
    }
    $best = $candidates | Sort-Object -Property Version -Descending | Select-Object -First 1
    return (Resolve-Path $best.Path).Path
}

$fxc = Find-WindowsSdkTool -ToolName 'fxc.exe' -EnvironmentOverride 'UNIDTK_FXC'
$glslc = Find-GlslcTool

Write-Host ("fxc:   {0}" -f $fxc)
Write-Host ("glslc: {0}" -f $glslc)

function Invoke-ShaderCompiler {
    param(
        [Parameter(Mandatory)][string]$Exe,
        [Parameter(Mandatory)][string[]]$Arguments
    )
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $Exe @Arguments 2>&1
        $code = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $prev
    }
    $text = ($output | Out-String).Trim()
    if ($code -ne 0) {
        throw ("{0} exited with code {1}`n{2}" -f (Split-Path -Leaf $Exe), $code, $text)
    }
    if ($text) {
        Write-Host ("  {0}" -f $text)
    }
}

# ---------------------------------------------------------------------------------------------
# DXBC inspection: RDEF bound resources, the layout `dx12/shader.rs` validates
# ---------------------------------------------------------------------------------------------

function Read-LeU32 {
    param([byte[]]$Bytes, [int]$Offset)
    return [int][System.BitConverter]::ToUInt32($Bytes, $Offset)
}

function Get-DxbcChunkPayload {
    param([byte[]]$Blob, [string]$FourCc)
    $chunkCount = Read-LeU32 -Bytes $Blob -Offset 28
    for ($i = 0; $i -lt $chunkCount; $i++) {
        $chunkOffset = Read-LeU32 -Bytes $Blob -Offset (32 + 4 * $i)
        $fourCcAt = [System.Text.Encoding]::ASCII.GetString($Blob, $chunkOffset, 4)
        $payloadLength = Read-LeU32 -Bytes $Blob -Offset ($chunkOffset + 4)
        if ($fourCcAt -eq $FourCc) {
            $payload = New-Object byte[] $payloadLength
            [System.Array]::Copy($Blob, $chunkOffset + 8, $payload, 0, $payloadLength)
            return $payload
        }
    }
    return $null
}

function Get-DxbcBindings {
    param([byte[]]$Blob)

    $rdef = Get-DxbcChunkPayload -Blob $Blob -FourCc 'RDEF'
    if ($null -eq $rdef) {
        throw 'DXBC container has no RDEF chunk to verify'
    }

    $minor = [int]$rdef[16]
    $major = [int]$rdef[17]
    $stride = if ($major -gt 5 -or ($major -eq 5 -and $minor -ge 1)) { 40 } else { 32 }

    $count = Read-LeU32 -Bytes $rdef -Offset 8
    $offset = Read-LeU32 -Bytes $rdef -Offset 12

    $bindings = @()
    for ($i = 0; $i -lt $count; $i++) {
        $entryOffset = $offset + $i * $stride
        $nameOffset = Read-LeU32 -Bytes $rdef -Offset $entryOffset
        $nameEnd = $nameOffset
        while ($rdef[$nameEnd] -ne 0) { $nameEnd++ }
        $name = [System.Text.Encoding]::ASCII.GetString($rdef, $nameOffset, $nameEnd - $nameOffset)
        $space = if ($stride -eq 40) { Read-LeU32 -Bytes $rdef -Offset ($entryOffset + 32) } else { 0 }
        $bindings += [pscustomobject]@{
            Name       = $name
            Type       = Read-LeU32 -Bytes $rdef -Offset ($entryOffset + 4)
            BindPoint  = Read-LeU32 -Bytes $rdef -Offset ($entryOffset + 20)
            BindCount  = Read-LeU32 -Bytes $rdef -Offset ($entryOffset + 24)
            Space      = $space
        }
    }
    return $bindings
}

# D3D_SHADER_INPUT_TYPE values as fxc emits them in RDEF (matches `core/rune/rune-gpu/src/dx12/shader.rs`):
#   0 = CBUFFER, 1 = TBUFFER, 2 = TEXTURE, 3 = SAMPLER, 5 = STRUCTURED, 7 = BYTEADDRESS
$srvTypes = @(1, 2, 5, 7)   # TBUFFER, TEXTURE, STRUCTURED, BYTEADDRESS

function Assert-DxbcLayout {
    param(
        [Parameter(Mandatory)][string]$EntryPoint,
        [Parameter(Mandatory)][byte[]]$Blob,
        [Parameter(Mandatory)][bool]$Fragment
    )

    $bindings = Get-DxbcBindings -Blob $Blob
    $summary = ($bindings | ForEach-Object {
        "    {0,-14} type={1} bind_point={2} bind_count={3} space={4}" -f `
            $_.Name, $_.Type, $_.BindPoint, $_.BindCount, $_.Space
    }) -join "`n"
    Write-Host ("  RDEF {0}:`n{1}" -f $EntryPoint, $summary)

    $uniforms = $bindings | Where-Object { $_.Type -eq 0 -and $_.BindPoint -eq 0 -and $_.Space -eq 0 }
    if ($EntryPoint -ne 'blur_vs' -and -not $uniforms) {
        throw "$EntryPoint does not declare a constant buffer at (space 0, b0)"
    }

    $srvs = @($bindings | Where-Object { $srvTypes -contains $_.Type })

    if (-not $Fragment) {
        if ($srvs.Count -ne 0) {
            throw ("{0} must not reference any SRV, found {1}" -f $EntryPoint, ($srvs.Name -join ', '))
        }
        return
    }

    $samplerIndex = @($srvs | Where-Object { $_.Name -eq '_SamplerIdx_0' })
    if ($samplerIndex.Count -ne 1) {
        throw "$EntryPoint does not reference _SamplerIdx_0, so DX12 would drop it from the RDEF"
    }
    $samplerIndex = $samplerIndex[0]
    if ($samplerIndex.Type -ne 5 -or $samplerIndex.Space -ne 0 -or $samplerIndex.BindPoint -ne 2 -or $samplerIndex.BindCount -ne 1) {
        throw ("{0} resolves _SamplerIdx_0 to the wrong slot: type={1} (space {2}, t{3}), bind_count={4}; expected STRUCTURED (5) at (space 0, t2) with bind_count 1" -f `
            $EntryPoint, $samplerIndex.Type, $samplerIndex.Space, $samplerIndex.BindPoint, $samplerIndex.BindCount)
    }

    foreach ($srv in $srvs) {
        if ($srv.Name -eq '_SamplerIdx_0') { continue }
        if ($srv.Space -eq 0 -and $srv.BindPoint -ge 2) {
            throw ("{0} overlaps the reserved sampler-index slot with {1} at (space 0, t{2})" -f $EntryPoint, $srv.Name, $srv.BindPoint)
        }
    }

    $textures = @($srvs | Where-Object { $_.Type -eq 2 })
    if ($textures.Count -lt 1 -or $textures.Count -gt 2) {
        throw ("{0} must declare 1 or 2 textures (t0[, t1]), found {1}" -f $EntryPoint, $textures.Count)
    }
}

# ---------------------------------------------------------------------------------------------
# Compile the four stages for both ABIs
# ---------------------------------------------------------------------------------------------

$stages = @(
    [pscustomobject]@{ Entry = 'glass_vs'; DxbcTarget = 'vs_5_1'; GlslcStage = 'vert'; Fragment = $false },
    [pscustomobject]@{ Entry = 'glass_ps'; DxbcTarget = 'ps_5_1'; GlslcStage = 'frag'; Fragment = $true  },
    [pscustomobject]@{ Entry = 'blur_vs';  DxbcTarget = 'vs_5_1'; GlslcStage = 'vert'; Fragment = $false },
    [pscustomobject]@{ Entry = 'blur_ps';  DxbcTarget = 'ps_5_1'; GlslcStage = 'frag'; Fragment = $true  }
)

function New-StageSentinel {
    param([Parameter(Mandatory)][string]$EntryPoint)

    $label = 'unidtk/liquid_glass.hlsl:' + $EntryPoint
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $digest = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($label))
    }
    finally {
        $sha.Dispose()
    }
    return 'b3:' + (($digest | ForEach-Object { $_.ToString('x2') }) -join '')
}

$compiled = @()
foreach ($stage in $stages) {
    Write-Host ("compiling {0} ({1} / vulkan-{2})" -f $stage.Entry, $stage.DxbcTarget, $stage.GlslcStage)

    $dxbcOut = Join-Path $workDir ($stage.Entry + '.dxbc')
    Invoke-ShaderCompiler -Exe $fxc -Arguments @(
        '/nologo', '/O3', '/T', $stage.DxbcTarget, '/E', $stage.Entry,
        ('/Fo' + $dxbcOut), $sourcePath
    )
    if (-not (Test-Path $dxbcOut)) { throw "fxc produced no DXBC for $($stage.Entry)" }
    $dxbcBytes = [System.IO.File]::ReadAllBytes($dxbcOut)
    if ($dxbcBytes.Length -lt 32) { throw "fxc produced a short DXBC blob for $($stage.Entry)" }
    if ([System.Text.Encoding]::ASCII.GetString($dxbcBytes, 0, 4) -ne 'DXBC') {
        throw "fxc output for $($stage.Entry) has no DXBC magic"
    }
    Assert-DxbcLayout -EntryPoint $stage.Entry -Blob $dxbcBytes -Fragment $stage.Fragment

    $spvOut = Join-Path $workDir ($stage.Entry + '.spv')
    Invoke-ShaderCompiler -Exe $glslc -Arguments @(
        '-x', 'hlsl', ('-fshader-stage=' + $stage.GlslcStage), ('-fentry-point=' + $stage.Entry),
        '--target-env=vulkan1.3', '-O', '-o', $spvOut, $sourcePath
    )
    if (-not (Test-Path $spvOut)) { throw "glslc produced no SPIR-V for $($stage.Entry)" }
    $spvBytes = [System.IO.File]::ReadAllBytes($spvOut)
    if ($spvBytes.Length -lt 20) { throw "glslc produced a short SPIR-V module for $($stage.Entry)" }
    if (($spvBytes.Length % 4) -ne 0) { throw "glslc produced a non-word-aligned SPIR-V module for $($stage.Entry)" }
    if ([System.BitConverter]::ToUInt32($spvBytes, 0) -ne 0x07230203) {
        throw "glslc output for $($stage.Entry) is not a SPIR-V module"
    }

    $sentinel = New-StageSentinel -EntryPoint $stage.Entry
    $compiled += [pscustomobject]@{
        Entry     = $stage.Entry
        Sentinel  = $sentinel
        Prefix    = $sentinel.Substring(3, 32)
        DxbcKey   = $sentinel.Substring(3, 32) + ':' + $stage.Entry
        Dxbc      = $dxbcBytes
        Spv       = $spvBytes
    }
}

$prefixes = @($compiled | ForEach-Object { $_.Prefix })
if (($prefixes | Sort-Object -Unique).Count -ne $prefixes.Count) {
    throw 'the four stage sentinels collide; the archives would shadow each other'
}

# ---------------------------------------------------------------------------------------------
# Pack the archives in ascending lookup-key order
# ---------------------------------------------------------------------------------------------

function Add-AlignedBlob {
    param(
        [Parameter(Mandatory)][System.IO.MemoryStream]$Stream,
        [Parameter(Mandatory)][byte[]]$Blob
    )
    $offset = [int]$Stream.Position
    $Stream.Write($Blob, 0, $Blob.Length)
    $pad = (4 - ($Blob.Length % 4)) % 4
    if ($pad -gt 0) {
        $Stream.Write((New-Object byte[] $pad), 0, $pad)
    }
    return $offset
}

$byDxbcKey = $compiled | Sort-Object -Property DxbcKey
$dxbcStream = New-Object System.IO.MemoryStream
$dxbcEntries = @()
foreach ($item in $byDxbcKey) {
    $offset = Add-AlignedBlob -Stream $dxbcStream -Blob $item.Dxbc
    $dxbcEntries += [pscustomobject]@{
        Key    = $item.DxbcKey
        Offset = $offset
        Length = $item.Dxbc.Length
    }
}
$dxbcArchive = $dxbcStream.ToArray()
$dxbcStream.Dispose()
if ($dxbcArchive.Length -lt 32 -or [System.Text.Encoding]::ASCII.GetString($dxbcArchive, 0, 4) -ne 'DXBC') {
    throw 'the packed DXBC archive does not start with the DXBC magic'
}
[System.IO.File]::WriteAllBytes($dxbcPath, $dxbcArchive)

$bySpvKey = $compiled | Sort-Object -Property Prefix
$spvStream = New-Object System.IO.MemoryStream
$spvEntries = @()
foreach ($item in $bySpvKey) {
    $byteOffset = Add-AlignedBlob -Stream $spvStream -Blob $item.Spv
    if (($byteOffset % 4) -ne 0) { throw "SPIR-V entry $($item.Entry) is not word aligned" }
    $spvEntries += [pscustomobject]@{
        Key        = $item.Prefix
        WordOffset = [int]($byteOffset / 4)
        WordLength = [int]($item.Spv.Length / 4)
    }
}
$spvArchive = $spvStream.ToArray()
$spvStream.Dispose()
if ($spvArchive.Length -lt 20 -or ($spvArchive.Length % 4) -ne 0) {
    throw 'the packed SPIR-V archive is empty or not word aligned'
}
[System.IO.File]::WriteAllBytes($spvPath, $spvArchive)

foreach ($entry in $dxbcEntries) {
    $slice = New-Object byte[] $entry.Length
    [System.Array]::Copy($dxbcArchive, $entry.Offset, $slice, 0, $entry.Length)
    if ([System.Text.Encoding]::ASCII.GetString($slice, 0, 4) -ne 'DXBC') {
        throw "packed DXBC entry $($entry.Key) does not resolve to a container"
    }
}
foreach ($entry in $spvEntries) {
    $word = [System.BitConverter]::ToUInt32($spvArchive, $entry.WordOffset * 4)
    if ($word -ne 0x07230203) {
        throw "packed SPIR-V entry $($entry.Key) does not resolve to a module"
    }
}

Write-Host ("liquid_glass.dxbc: {0} bytes, {1} entries" -f $dxbcArchive.Length, $dxbcEntries.Count)
Write-Host ("liquid_glass.spv : {0} bytes, {1} entries" -f $spvArchive.Length, $spvEntries.Count)

# ---------------------------------------------------------------------------------------------
# Generate core/ui/glass_shaders.rs
# ---------------------------------------------------------------------------------------------

$dxbcEntryLines = ($dxbcEntries | ForEach-Object {
    '    BuiltinDxbcEntry {{ key: "{0}", byte_offset: {1}, byte_len: {2} }},' -f $_.Key, $_.Offset, $_.Length
}) -join "`n"

$spvEntryLines = ($spvEntries | ForEach-Object {
    '    BuiltinSpvEntry {{ key: "{0}", word_offset: {1}, word_len: {2} }},' -f $_.Key, $_.WordOffset, $_.WordLength
}) -join "`n"

function Get-Sentinel {
    param([Parameter(Mandatory)][string]$EntryPoint)
    return ($compiled | Where-Object { $_.Entry -eq $EntryPoint }).Sentinel
}

$template = @'
//! Precompiled Liquid Glass shader archives (`shaders/liquid_glass.dxbc` and
//! `shaders/liquid_glass.spv`) and their registration with `rune-gpu`.
//!
//! GENERATED by `toolchain/compile-shaders.ps1`: the sentinels and the two entry tables below are
//! derived from `core/ui/shaders/liquid_glass.hlsl`. Change the HLSL and re-run the script instead
//! of editing this file by hand.
//!
//! One source produces the four stages of the glass pipeline: `glass_vs` draws the rounded box,
//! `glass_ps` is the optical glass itself, and `blur_vs` / `blur_ps` are the separable pre-blur
//! that feeds its live backdrop. Windows resolves them as DXBC SM 5.1 through `builtin_dxbc`,
//! Linux and Android as SPIR-V for Vulkan 1.3 through `builtin_spv`.
//!
//! Registration is lazy and idempotent, and it never blocks the main thread: a binary that paints
//! no glass never pulls the archive bytes in, and the compositor registers them once on its own
//! worker before the first glass frame (r[install.embed-or-bundle]).

use std::sync::OnceLock;

#[cfg(any(target_os = "windows", test))]
use rune::wgpu::BuiltinDxbcEntry;
#[cfg(any(target_os = "linux", target_os = "android", test))]
use rune::wgpu::BuiltinSpvEntry;

/// Lookup prefix of the glass quad vertex stage.
pub const GLASS_VS_SENTINEL: &str = "__GLASS_VS_SENTINEL__";
/// Lookup prefix of the optical glass fragment stage.
pub const GLASS_PS_SENTINEL: &str = "__GLASS_PS_SENTINEL__";
/// Lookup prefix of the separable blur vertex stage.
pub const BLUR_VS_SENTINEL: &str = "__BLUR_VS_SENTINEL__";
/// Lookup prefix of the separable blur fragment stage.
pub const BLUR_PS_SENTINEL: &str = "__BLUR_PS_SENTINEL__";

/// Entry point name of the glass quad vertex stage.
pub const GLASS_VS_ENTRY: &str = "glass_vs";
/// Entry point name of the optical glass fragment stage.
pub const GLASS_PS_ENTRY: &str = "glass_ps";
/// Entry point name of the separable blur vertex stage.
pub const BLUR_VS_ENTRY: &str = "blur_vs";
/// Entry point name of the separable blur fragment stage.
pub const BLUR_PS_ENTRY: &str = "blur_ps";

#[cfg(any(target_os = "windows", test))]
static DXBC_ARCHIVE: &[u8] = include_bytes!("shaders/liquid_glass.dxbc");

/// Sorted DXBC SM 5.1 lookup table of `liquid_glass.dxbc`, keyed `"<32-hex>:<entry_point>"`.
#[cfg(any(target_os = "windows", test))]
#[rustfmt::skip]
static DXBC_ENTRIES: &[BuiltinDxbcEntry] = &[
__DXBC_ENTRIES__
];

#[cfg(any(target_os = "linux", target_os = "android", test))]
static SPV_ARCHIVE: &rune::wgpu::AlignedSpv<[u8]> =
    &rune::wgpu::AlignedSpv(*include_bytes!("shaders/liquid_glass.spv"));

/// Sorted SPIR-V lookup table of `liquid_glass.spv`, keyed `"<32-hex>"`.
#[cfg(any(target_os = "linux", target_os = "android", test))]
#[rustfmt::skip]
static SPV_ENTRIES: &[BuiltinSpvEntry] = &[
__SPV_ENTRIES__
];

/// Registers the Liquid Glass archives with `rune-gpu` exactly once per process.
///
/// A no-op repeated call is free, and each call only ever touches the registry of the backend this
/// build actually ships: DXBC on Windows, SPIR-V on Linux and Android.
pub fn register_once() {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    let _ = REGISTERED.get_or_init(|| {
        #[cfg(target_os = "windows")]
        rune::wgpu::register_builtin_dxbc_library(DXBC_ARCHIVE, DXBC_ENTRIES);
        #[cfg(any(target_os = "linux", target_os = "android"))]
        rune::wgpu::register_builtin_spv_library(SPV_ARCHIVE, SPV_ENTRIES);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SPIR-V binary magic word (`0x07230203`), the same one `rune-gpu` validates on lookup.
    const SPIRV_MAGIC: u32 = 0x0723_0203;

    #[test]
    fn entry_tables_are_strictly_ascending() {
        #[cfg(any(target_os = "windows", test))]
        {
            assert_eq!(DXBC_ENTRIES.len(), 4);
            let mut previous: Option<&str> = None;
            for entry in DXBC_ENTRIES {
                if let Some(last) = previous {
                    assert!(last < entry.key, "DXBC table is not ascending at {}", entry.key);
                }
                previous = Some(entry.key);
            }
        }

        #[cfg(any(target_os = "linux", target_os = "android", test))]
        {
            assert_eq!(SPV_ENTRIES.len(), 4);
            let mut previous: Option<&str> = None;
            for entry in SPV_ENTRIES {
                if let Some(last) = previous {
                    assert!(last < entry.key, "SPIR-V table is not ascending at {}", entry.key);
                }
                previous = Some(entry.key);
            }
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn dxbc_archive_resolves_every_stage_to_a_container() {
        assert!(DXBC_ARCHIVE.len() >= 32, "the DXBC archive is too short");
        assert_eq!(&DXBC_ARCHIVE[..4], b"DXBC", "the DXBC archive lacks the container magic");

        register_once();

        let stages = [
            (GLASS_VS_SENTINEL, GLASS_VS_ENTRY),
            (GLASS_PS_SENTINEL, GLASS_PS_ENTRY),
            (BLUR_VS_SENTINEL, BLUR_VS_ENTRY),
            (BLUR_PS_SENTINEL, BLUR_PS_ENTRY),
        ];
        for (sentinel, entry_point) in stages {
            let blob = rune::wgpu::lookup_builtin_dxbc(sentinel, entry_point)
                .unwrap_or_else(|| panic!("no DXBC entry for {entry_point}"));
            assert!(blob.len() >= 32, "short DXBC blob for {entry_point}");
            assert_eq!(&blob[..4], b"DXBC", "missing container magic for {entry_point}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android", test))]
    #[test]
    fn spv_archive_is_word_aligned_and_holds_spirv_modules() {
        let bytes = SPV_ARCHIVE.as_bytes();
        assert!(bytes.len() >= 20, "the SPIR-V archive is too short");
        assert_eq!(bytes.len() % 4, 0, "the SPIR-V archive is not word aligned");

        let words: Vec<u32> = bytes
            .chunks_exact(4)
            .map(|chunk| u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect();

        for entry in SPV_ENTRIES {
            let start = entry.word_offset as usize;
            let end = start + entry.word_len as usize;
            assert!(end <= words.len(), "entry {} runs past the archive", entry.key);
            assert!(entry.word_len >= 5, "entry {} is shorter than a SPIR-V header", entry.key);
            assert_eq!(words[start], SPIRV_MAGIC, "entry {} is not SPIR-V", entry.key);
        }
    }

    #[test]
    fn register_once_is_idempotent() {
        register_once();
        register_once();
    }
}
'@

$rust = $template
$rust = $rust.Replace('__GLASS_VS_SENTINEL__', (Get-Sentinel -EntryPoint 'glass_vs'))
$rust = $rust.Replace('__GLASS_PS_SENTINEL__', (Get-Sentinel -EntryPoint 'glass_ps'))
$rust = $rust.Replace('__BLUR_VS_SENTINEL__', (Get-Sentinel -EntryPoint 'blur_vs'))
$rust = $rust.Replace('__BLUR_PS_SENTINEL__', (Get-Sentinel -EntryPoint 'blur_ps'))
$rust = $rust.Replace('__DXBC_ENTRIES__', $dxbcEntryLines)
$rust = $rust.Replace('__SPV_ENTRIES__', $spvEntryLines)

$utf8 = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($rustPath, $rust, $utf8)
Write-Host ("glass_shaders.rs: {0} bytes" -f $rust.Length)

if (-not $KeepIntermediate) {
    Remove-Item -Recurse -Force $workDir
} else {
    Write-Host ("intermediate DXBC/SPIR-V kept in {0}" -f $workDir)
}

Write-Host 'shaders compiled and packed'
exit 0
