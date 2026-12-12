#requires -Version 5.1
param([switch]$Direct, [switch]$Reauthorize, [Parameter(ValueFromRemainingArguments=$true)][string[]]$Roles)
$ErrorActionPreference = 'Stop'
$origin = '__ORIGIN__'
$artifacts = $origin
if ($origin.StartsWith('__')) {
    $origin = 'https://proofmesh.dwknowledge.cloud'
    $artifacts = 'https://raw.githubusercontent.com/ProofMesh-org/ProofMesh/v3-dev-dist'
}
$python = Get-Command py.exe -CommandType Application -ErrorAction SilentlyContinue
$opts = @('-3')
if (!$python) { $python = Get-Command python.exe -CommandType Application; $opts = @() }
& $python.Source @opts -c 'import sys; sys.exit(sys.version_info < (3,11))'
if ($LASTEXITCODE) { throw 'Python 3.11+ required.' }
$dir = Join-Path $env:LOCALAPPDATA 'ProofMesh\v3-dev'
[IO.Directory]::CreateDirectory($dir) | Out-Null
$tmp = Join-Path $dir ('.client-' + [IO.Path]::GetRandomFileName())
try {
    Invoke-WebRequest -UseBasicParsing -MaximumRedirection 0 -Uri "$artifacts/client.pyz" -OutFile $tmp
    $digest = (Invoke-RestMethod -MaximumRedirection 0 -Uri "$artifacts/client.pyz.sha256").Trim()
    & $python.Source @opts -I -c 'import hashlib, pathlib, sys; sys.exit(hashlib.sha256(pathlib.Path(sys.argv[1]).read_bytes()).hexdigest() != sys.argv[2])' $tmp $digest
    if ($LASTEXITCODE) { throw 'client.pyz checksum mismatch' }
    if ($Reauthorize) { $Roles = @($Roles) + '--reauthorize' }
    if ($Direct) { $Roles = @($Roles) + '--direct' }
    & $python.Source @opts -I -X utf8 $tmp login --publish --url $origin --install @Roles
    if ($LASTEXITCODE) { throw "ProofMesh exited with code $LASTEXITCODE." }
} finally { if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp } }
