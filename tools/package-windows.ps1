# Builds the Windows exe and wraps it in the setup program (installer/uulan.nsi):
#   dist\uulan.exe          the portable exe
#   dist\uulan-setup.exe    the installer: installs to Program Files (or a chosen folder), can install the system
#                           service (with the SudoVDA virtual monitor driver, installer\vdd.env),
#                           updates an installed copy
#
# Needs Rust (MSVC toolchain), the Windows SDK (GPUI compiles its shaders with its fxc.exe; it
# comes with the Visual Studio C++ build tools) and NSIS 3 (https://nsis.sourceforge.io).
#   -SkipBuild   package the last build in target\release as it is
#   -FetchOnly   only download and verify SudoVDA driver files into dist\vdd\
param([switch]$SkipBuild, [switch]$FetchOnly)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

$pin = @{}
Get-Content installer\vdd.env | Where-Object { $_ -match '^(\w+)=(.+)$' } | ForEach-Object { $pin[$Matches[1]] = $Matches[2].Trim() }

$vddRoot = "$PWD\dist\vdd"
$v110 = "$vddRoot\v1_10"
New-Item -ItemType Directory -Force $v110 | Out-Null

$files = @(
  @{ Name = 'SudoVDA.dll'; Hash = $pin.SUDOVDA_DLL_SHA256 },
  @{ Name = 'SudoVDA.inf'; Hash = $pin.SUDOVDA_INF_SHA256 },
  @{ Name = 'sudovda.cat'; Hash = $pin.SUDOVDA_CAT_SHA256 },
  @{ Name = 'sudovda.cer'; Hash = $pin.SUDOVDA_CER_SHA256 }
)
foreach ($f in $files) {
  $dst = Join-Path $v110 $f.Name
  $want = $f.Hash.ToUpper()
  if (-not (Test-Path $dst) -or (Get-FileHash $dst -Algorithm SHA256).Hash -ne $want) {
    $url = "$($pin.SUDOVDA_BASE_URL)/$($f.Name)"
    Invoke-WebRequest -Uri $url -OutFile $dst -UseBasicParsing
  }
  $got = (Get-FileHash $dst -Algorithm SHA256).Hash
  if ($got -ne $want) {
    throw "SudoVDA v1.10 $($f.Name) SHA-256 mismatch: expected $want, got $got"
  }
}
Write-Output "Verified SudoVDA v1.10 driver files in $v110"

# Optional Windows 10 IddCx 1.4 SDR package staged into dist\vdd\v1_4.
$v14 = "$vddRoot\v1_4"
$v14Ready = $false
if ($env:SUDOVDA_14_DIR -and (Test-Path $env:SUDOVDA_14_DIR)) {
  if (Test-Path $v14) { Remove-Item -Recurse -Force $v14 }
  New-Item -ItemType Directory -Force $v14 | Out-Null
  foreach ($n in @('SudoVDA.dll', 'SudoVDA.inf', 'sudovda.cat', 'sudovda.cer')) {
    Copy-Item (Join-Path $env:SUDOVDA_14_DIR $n) (Join-Path $v14 $n) -Force
  }
} elseif ($pin.SUDOVDA_14_ZIP_URL -and $pin.SUDOVDA_14_ZIP_SHA256) {
  $zip14 = "$PWD\dist\sudovda-1_4.zip"
  $want14 = $pin.SUDOVDA_14_ZIP_SHA256.ToUpper()
  if (-not (Test-Path $zip14) -or (Get-FileHash $zip14 -Algorithm SHA256).Hash -ne $want14) {
    Invoke-WebRequest -Uri $pin.SUDOVDA_14_ZIP_URL -OutFile $zip14 -UseBasicParsing
  }
  if ((Get-FileHash $zip14 -Algorithm SHA256).Hash -ne $want14) {
    throw 'SudoVDA 1.4 download: SHA-256 mismatch'
  }
  if (Test-Path $v14) { Remove-Item -Recurse -Force $v14 }
  Expand-Archive $zip14 -DestinationPath $v14
}
if ((Test-Path "$v14\SudoVDA.dll") -and (Test-Path "$v14\SudoVDA.inf") -and (Test-Path "$v14\sudovda.cat") -and (Test-Path "$v14\sudovda.cer")) {
  $v14Ready = $true
  Write-Output "Including optional SudoVDA v1.4 (Win10 IddCx 1.4) from $v14"
}

if ($FetchOnly) { exit 0 }

$m = Select-String -Path client\Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1
$version = $m.Matches[0].Groups[1].Value
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "unexpected version '$version' in client\Cargo.toml" }

if (-not $SkipBuild) {
  cargo build --release -p uulan
  if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
}
New-Item -ItemType Directory -Force dist | Out-Null
Copy-Item target\release\uulan.exe dist\uulan.exe

$makensis = (Get-Command makensis -ErrorAction SilentlyContinue).Source
if (-not $makensis) {
  $makensis = Join-Path ${env:ProgramFiles(x86)} 'NSIS\makensis.exe'
  if (-not (Test-Path $makensis)) { throw 'makensis not found: install NSIS 3 (https://nsis.sourceforge.io)' }
}
$nsisArgs = @('/V2', '/WX', '/INPUTCHARSET', 'UTF8', "/DVERSION=$version", "/DEXE=$PWD\dist\uulan.exe", "/DVDD=$v110", "/DOUTFILE=$PWD\dist\uulan-setup.exe")
if ($v14Ready) {
  $nsisArgs += "/DVDD14=$v14"
}
$nsisArgs += 'installer\uulan.nsi'
& $makensis @nsisArgs
if ($LASTEXITCODE -ne 0) { throw 'makensis failed' }
"dist\uulan.exe, dist\uulan-setup.exe $version"
