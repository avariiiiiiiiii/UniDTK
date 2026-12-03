# ONNX Runtime (Windows x64 CPU)

`onnxruntime.dll` is loaded dynamically at runtime (`ort` `load-dynamic`, `api-27`)
only when the AI DJ classifier in `modules/mp3-player` actually runs inference.
It is never linked into the PE import table of `unidtk.exe` or `udtk.exe`, and it
does not depend on `DirectML.dll` or DirectX 12.

## Pinned Source

- Package: Microsoft official NuGet `Microsoft.ML.OnnxRuntime` `1.27.1`
- URL: `https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.27.1/microsoft.ml.onnxruntime.1.27.1.nupkg`
- Archive member: `runtimes/win-x64/native/onnxruntime.dll`
- Target path: `opt/onnxruntime/onnxruntime.dll` (gitignored, bundled by `toolchain/tauri.conf.json`)
- Expected SHA-256: `79df49bcbefb604c019785925daef859c0348280616364e28103d73d4152f6d7`

## Re-fetching

```powershell
$url = "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.27.1/microsoft.ml.onnxruntime.1.27.1.nupkg"
Invoke-WebRequest -Uri $url -OutFile "$env:TEMP\ort.nupkg"
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::OpenRead("$env:TEMP\ort.nupkg")
$entry = $zip.GetEntry("runtimes/win-x64/native/onnxruntime.dll")
[System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, "opt/onnxruntime/onnxruntime.dll", $true)
$zip.Dispose()
(Get-FileHash "opt/onnxruntime/onnxruntime.dll" -Algorithm SHA256).Hash.ToLower()
```
