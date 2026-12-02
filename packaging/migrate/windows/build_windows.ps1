# Build standalone Windows GUI NexusMemoryMigrate.exe using PyInstaller
$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..\..")
Set-Location $RepoRoot

python -m pip install --upgrade pip pyinstaller
python -m PyInstaller --clean --noconfirm packaging/migrate/windows/nexus_memory_migrate.spec

Write-Host "Built Windows GUI binary at: $RepoRoot\dist\NexusMemoryMigrate.exe"
$SelfTestOut = Join-Path $env:TEMP "nexus_migrate_selftest.json"
$MatrixOut = Join-Path $env:TEMP "nexus_migrate_matrix.json"
& "$RepoRoot\dist\NexusMemoryMigrate.exe" --self-test --out-file $SelfTestOut
if ($LASTEXITCODE -ne 0) { throw "NexusMemoryMigrate.exe --self-test failed" }
Get-Content $SelfTestOut
& "$RepoRoot\dist\NexusMemoryMigrate.exe" --cli matrix --from codex-cli --to claude-code --out-file $MatrixOut
if ($LASTEXITCODE -ne 0) { throw "NexusMemoryMigrate.exe --cli matrix failed" }
Get-Content $MatrixOut
