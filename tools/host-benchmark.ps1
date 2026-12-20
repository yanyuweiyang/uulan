# A/B matrix, isolated logs, no server. Result timings are microseconds.
param([ValidateRange(1,120)][int]$Seconds=10,
      [string]$Exe=(Join-Path $PSScriptRoot '../target/release/uulan.exe'))
$ErrorActionPreference='Stop'
$exePath=(Resolve-Path -LiteralPath $Exe).Path
$root=Join-Path $env:TEMP ('uulan-bench-'+[guid]::NewGuid().ToString('N'))
$cases='20','10','11','21','21','11','10','20','10h','20w','10s'
$i=0
$rows=foreach($case in $cases){
    $i++
    $dir=Join-Path $root "$i-$case"
    New-Item -ItemType Directory -Path $dir | Out-Null
    $mode=switch($case){
        '10h' {'144 0 h264 auto'}
        '20w' {'144 0 hevc wgc'}
        '10s' {'60 1080 hevc auto'}
        default {'144 0 hevc auto'}
    }
    $psi=New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName=$exePath
    $psi.UseShellExecute=$false
    $psi.CreateNoWindow=$true
    $psi.RedirectStandardOutput=$true
    $psi.RedirectStandardError=$true
    $psi.Arguments="--host-benchmark $Seconds $mode"
    $psi.EnvironmentVariables['APPDATA']=$dir
    $psi.EnvironmentVariables['UULAN_NVENC_PRESET']=$case.Substring(0,1)
    $psi.EnvironmentVariables['UULAN_NVENC_SINGLE_PASS']=$case.Substring(1,1)
    $proc=[Diagnostics.Process]::Start($psi)
    try {
        $stdout=$proc.StandardOutput.ReadToEndAsync()
        $stderr=$proc.StandardError.ReadToEndAsync()
        if(!$proc.WaitForExit(($Seconds+25)*1000)){$proc.Kill();throw 'benchmark timed out'}
        $stderr.Result | Set-Content (Join-Path $dir 'error.txt') -Encoding UTF8
        if($proc.ExitCode -ne 0){Write-Warning "$case failed: $($stderr.Result)";continue}
        $stdout.Result | Set-Content (Join-Path $dir 'out.json') -Encoding UTF8
        $j=$stdout.Result | ConvertFrom-Json
        if(!$j.completed){throw "No measurements: $dir"}
        [pscustomobject]@{Run=$i;Mode=$mode;Encoder=$j.encoder;SinglePassRequested=$j.single_pass_requested;
            Width=$j.width;Height=$j.height;HEVC=$j.hevc;Fresh=$j.fresh;Repeated=$j.repeated;
            Submitted=$j.submitted;Completed=$j.completed;Blocked=$j.blocked;EncodeP95=$j.encode_us.p95;
            PipelineP50=$j.convert_to_output_us.p50;PipelineP95=$j.convert_to_output_us.p95;PipelineP99=$j.convert_to_output_us.p99}
    } finally {$proc.Dispose()}
}
$rows | Export-Csv (Join-Path $root 'summary.csv') -NoTypeInformation -Encoding UTF8
$rows | Format-Table Run,Encoder,Fresh,Repeated,Completed,PipelineP50,PipelineP95,PipelineP99
Write-Host "Results: $root"
if(@($rows).Count -ne $cases.Count){throw 'Incomplete matrix; check individual logs'}
