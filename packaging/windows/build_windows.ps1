# Build standalone Windows Nexus Memory v2 suite (5 Rust binaries + NexusMemory.exe GUI + optional WiX MSI)
$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $RepoRoot

# 1. Build all 5 native Rust v1.0.0 Windows binaries
cargo build --release --manifest-path crates\nexus-core\Cargo.toml
$RustOut = Join-Path $RepoRoot "crates\nexus-core\target\release"
$RustBins = @("nexus.exe", "nexusd.exe", "nexus-hook.exe", "nexus-acp-proxy.exe", "nexus-mcp-broker.exe")
foreach ($b in $RustBins) {
    $bp = Join-Path $RustOut $b
    if (!(Test-Path $bp)) { throw "Missing Rust binary: $bp" }
    & $bp --version
    if ($LASTEXITCODE -ne 0) { throw "$b --version failed" }
}

# 2. Build standalone Python v0.0.1 fallback GUI NexusMemory.exe
python -m pip install --upgrade pip pyinstaller
python -m PyInstaller --clean --noconfirm packaging\windows\nexus_memory.spec

$SelfTestOut = Join-Path $env:TEMP "nexus_selftest.json"
$MatrixOut = Join-Path $env:TEMP "nexus_matrix.json"
& "$RepoRoot\dist\NexusMemory.exe" --self-test --out-file $SelfTestOut
if ($LASTEXITCODE -ne 0) { throw "NexusMemory.exe --self-test failed" }
& "$RepoRoot\dist\NexusMemory.exe" --cli matrix --from codex-cli --to claude-code --out-file $MatrixOut
if ($LASTEXITCODE -ne 0) { throw "NexusMemory.exe --cli matrix failed" }

# 3. Stage unified Windows x64 zip bundle
$StageDir = Join-Path $RepoRoot "dist\windows-stage"
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "sdk") | Out-Null
Copy-Item "$RepoRoot\dist\NexusMemory.exe" $StageDir
foreach ($b in $RustBins) {
    Copy-Item (Join-Path $RustOut $b) $StageDir
}
Copy-Item "$RepoRoot\schemas\nexus.adapter.v1.schema.json" (Join-Path $StageDir "sdk")
Copy-Item -Recurse "$RepoRoot\examples\adapters" (Join-Path $StageDir "sdk\examples")

$ZipPath = Join-Path $RepoRoot "dist\NexusMemory-Windows-x64.zip"
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
Compress-Archive -Path "$StageDir\*" -DestinationPath $ZipPath -Force

# 4. Build MSI via WiX v4 if available on PATH
if (Get-Command wix -ErrorAction SilentlyContinue) {
    $MsiPath = Join-Path $RepoRoot "dist\NexusMemory-Windows-x64.msi"
    wix build -d StageDir="$StageDir" -o $MsiPath packaging\windows\nexus-memory.wxs
    if ($LASTEXITCODE -ne 0) { throw "WiX MSI build failed" }
    Write-Host "Built Windows MSI: $MsiPath"
}

Write-Host "Built Windows release suite in $RepoRoot\dist"
