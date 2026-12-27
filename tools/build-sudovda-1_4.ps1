# Builds and signs a Windows 10 (IddCx 1.4, SDR) variant of SudoMaker/SudoVDA (MIT/CC0)
# from the pinned upstream commit a4b09fa2aa731a964d0cb5d139cb1e6240e4da12.
#
# Requirements:
#   - git
#   - Visual Studio 2022 with C++ Desktop + Windows Driver Kit (WDK) 10.0.26100.0
#   - Optional signing PFX via $env:UULAN_SUDOVDA_PFX and $env:UULAN_SUDOVDA_PFX_PASS
#     (otherwise a temporary self-signed CN=uulan-sudovda-v1.4 certificate is emitted).
param(
  [Parameter(Mandatory = $true)][string]$OutDir
)
$ErrorActionPreference = 'Stop'

$commit = 'a4b09fa2aa731a964d0cb5d139cb1e6240e4da12'
$out = [IO.Path]::GetFullPath($OutDir)
New-Item -ItemType Directory -Force $out | Out-Null

$pf = ${env:ProgramFiles(x86)}
$vswhere = Join-Path $pf 'Microsoft Visual Studio\Installer\vswhere.exe'
$msbuild = & $vswhere -latest -version '[17.0,18.0)' -products '*' -requires Microsoft.Component.MSBuild -find 'MSBuild\Current\Bin\MSBuild.exe'
if (-not $msbuild) { throw 'Visual Studio 2022 MSBuild not found' }

$kitBin = Join-Path $pf 'Windows Kits\10\bin\10.0.26100.0'
$signTool = Join-Path $kitBin 'x64\signtool.exe'
$inf2cat = Join-Path $kitBin 'x86\Inf2Cat.exe'
foreach ($tool in @($signTool, $inf2cat)) {
  if (-not (Test-Path $tool)) { throw "Missing WDK/SDK tool: $tool" }
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("uulan-sudovda-14-" + [guid]::NewGuid().ToString('N'))
$src = Join-Path $tmp 'src'
$pkg = Join-Path $tmp 'pkg'
New-Item -ItemType Directory -Force $pkg | Out-Null

try {
  git clone --no-checkout https://github.com/SudoMaker/SudoVDA.git $src
  if ($LASTEXITCODE -ne 0) { throw 'git clone failed' }
  git -C $src checkout $commit
  if ($LASTEXITCODE -ne 0) { throw 'git checkout failed' }

  $projDir = Join-Path $src 'Virtual Display Driver (HDR)\SudoVDA'
  $vcxproj = Join-Path $projDir 'SudoVDA.vcxproj'
  $xml = [IO.File]::ReadAllText($vcxproj)
  $xml = $xml -replace '<IDDCX_VERSION_MINOR>10</IDDCX_VERSION_MINOR>', '<IDDCX_VERSION_MINOR>4</IDDCX_VERSION_MINOR>'
  $xml = $xml -replace '<UMDF_VERSION_MINOR>25</UMDF_VERSION_MINOR>', '<UMDF_VERSION_MINOR>25</UMDF_VERSION_MINOR>'
  [IO.File]::WriteAllText($vcxproj, $xml, [Text.UTF8Encoding]::new($false))

  # Downgrade IddCx 1.10 HDR/WCG callbacks cleanly to SDR-only IddCx 1.4.
  $drv = Join-Path $projDir 'Driver.cpp'
  $cpp = [IO.File]::ReadAllText($drv)
  $cpp = $cpp -replace 'if\s*\(IDD_IS_FIELD_AVAILABLE\(IDD_CX_CLIENT_CONFIG,\s*EvtIddCxAdapterQueryTargetInfo\)\)', 'if (false)'
  $cpp = $cpp -replace 'isHDRSupported\s*=\s*false;', 'isHDRSupported = false;'
  [IO.File]::WriteAllText($drv, $cpp, [Text.UTF8Encoding]::new($false))

  $inf = Join-Path $projDir 'SudoVDA.inf'
  $infText = [IO.File]::ReadAllText($inf)
  $ver = '07/14/2025,1.4.0.1'
  $infText = $infText -replace 'DriverVer\s*=.*', "DriverVer = $ver"
  $infText = $infText -replace '\$ARCH\$', 'amd64'
  $infText = $infText -replace '\$UMDFVERSION\$', '2.25.0'
  [IO.File]::WriteAllText($inf, $infText, [Text.Encoding]::Unicode)

  & $msbuild $vcxproj /p:Configuration=Release /p:Platform=x64 /p:SignMode=Off /m
  if ($LASTEXITCODE -ne 0) { throw 'MSBuild failed' }

  $dll = Get-ChildItem -Path (Join-Path $src 'Virtual Display Driver (HDR)') -Filter 'SudoVDA.dll' -Recurse | Where-Object { $_.FullName -match 'x64\\Release' } | Select-Object -First 1
  if (-not $dll) { throw 'SudoVDA.dll output not found' }

  Copy-Item $dll.FullName (Join-Path $pkg 'SudoVDA.dll') -Force
  Copy-Item $inf (Join-Path $pkg 'SudoVDA.inf') -Force

  & $inf2cat "/driver:$pkg" '/os:10_VB_X64,10_NI_X64,ServerFE_X64'
  if ($LASTEXITCODE -ne 0) { throw 'Inf2Cat failed' }

  $cert = $null
  $removeCert = $false
  if ($env:UULAN_SUDOVDA_PFX -and $env:UULAN_SUDOVDA_PFX_PASS) {
    $cert = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2($env:UULAN_SUDOVDA_PFX, $env:UULAN_SUDOVDA_PFX_PASS, 'Exportable,PersistKeySet')
    $store = New-Object System.Security.Cryptography.X509Certificates.X509Store('My', 'CurrentUser')
    $store.Open('ReadWrite')
    $store.Add($cert)
    $store.Close()
  } else {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject 'CN=uulan-sudovda-v1.4' -CertStoreLocation 'Cert:\CurrentUser\My' -NotAfter (Get-Date).AddYears(5)
    $removeCert = $true
  }

  $cerPath = Join-Path $pkg 'sudovda.cer'
  [IO.File]::WriteAllBytes($cerPath, $cert.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Cert))

  foreach ($target in @((Join-Path $pkg 'SudoVDA.dll'), (Join-Path $pkg 'sudovda.cat'))) {
    & $signTool sign /s My /sha1 $cert.Thumbprint /fd SHA256 $target
    if ($LASTEXITCODE -ne 0) { throw "signtool failed for $target" }
    & $signTool timestamp /tr 'http://timestamp.digicert.com' /td SHA256 $target | Out-Null
  }

  if ($removeCert) {
    Remove-Item "Cert:\CurrentUser\My\$($cert.Thumbprint)" -ErrorAction SilentlyContinue
  }

  foreach ($f in @('SudoVDA.dll', 'SudoVDA.inf', 'sudovda.cat', 'sudovda.cer')) {
    Copy-Item (Join-Path $pkg $f) (Join-Path $out $f) -Force
  }
  Write-Output "Built and signed SudoVDA IddCx 1.4 package into $out"
} finally {
  if (Test-Path $tmp) { Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue }
}
