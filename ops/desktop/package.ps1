# Package existing release binaries. The installer runs only when opened by the user.
$ErrorActionPreference = 'Stop'
$repo = Resolve-Path "$PSScriptRoot\..\.."
$out = (New-Item -ItemType Directory -Force "$repo\desktop\target\dist").FullName
$version = (Select-String -Path "$repo\desktop\Cargo.toml" -Pattern '^version = "([^"]+)"').Matches[0].Groups[1].Value
$name = "Ballast-$version-windows-x64.exe"
$compiler = Get-Command makensis.exe -ErrorAction SilentlyContinue
if ($compiler) {
    $nsis = $compiler.Source
} else {
    $nsis = Join-Path (Get-Item 'Env:ProgramFiles(x86)').Value 'NSIS\makensis.exe'
}
& $nsis "/DVERSION=$version" "/DOUTPUT=$out\$name" "$PSScriptRoot\installer.nsi"
if ($LASTEXITCODE -ne 0) { throw "NSIS failed with exit code $LASTEXITCODE" }
$hash = (Get-FileHash -Algorithm SHA256 "$out\$name").Hash.ToLowerInvariant()
"$hash  $name" | Set-Content -Encoding ascii "$out\$name.sha256"
