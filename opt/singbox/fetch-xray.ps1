# Windows x64, official XTLS/Xray-core release. No installer, services or network changes.
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$version='v26.11.9'
$archiveHash='1262522266337b824f07beb8e1375786b437683b3890105469088f8e17e0a69d'
$repoDir=if($PSScriptRoot){$PSScriptRoot}else{(Get-Location).Path}
$file=Join-Path $repoDir 'unidtk-xray-core.exe'
$uri="https://github.com/XTLS/Xray-core/releases/download/$version/Xray-windows-64.zip"
$zip=Join-Path $repoDir ('xray-'+[guid]::NewGuid().ToString('N')+'.zip')
$tmp=$zip+'.tmp'
try {
    Invoke-WebRequest -UseBasicParsing -Uri $uri -OutFile $zip -TimeoutSec 120
    if((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $archiveHash){throw 'Xray release SHA-256 mismatch'}
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $arc=[System.IO.Compression.ZipFile]::OpenRead($zip)
    try{
        $entry=$arc.GetEntry('xray.exe')
        if(!$entry -or $entry.Length -gt 100MB){throw 'Unexpected Windows archive'}
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry,$tmp,$false)
        $lic=$arc.GetEntry('LICENSE')
        if($lic -and !(Test-Path -LiteralPath (Join-Path $repoDir 'LICENSE.xray'))){[System.IO.Compression.ZipFileExtensions]::ExtractToFile($lic,(Join-Path $repoDir 'LICENSE.xray'),$false)}
    }finally{$arc.Dispose()}
    $hash=(Get-FileHash -LiteralPath $tmp -Algorithm SHA256).Hash
    if($hash -ne '1ca7a2cf61ba2c5d20b21a80d405b57933939751081cb289f07bd8ddf7cc3185'){throw 'Xray executable SHA-256 mismatch'}
    if(Test-Path -LiteralPath $file){
        if((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $hash){throw 'Different local Xray executable already exists; review before replacement'}
    }else{[IO.File]::Move($tmp,$file)}
    'verified dependency '+$version+' exe-sha256='+$hash
}finally{
    if(Test-Path -LiteralPath $tmp){Remove-Item -LiteralPath $tmp -Force}
    if(Test-Path -LiteralPath $zip){Remove-Item -LiteralPath $zip -Force}
}
