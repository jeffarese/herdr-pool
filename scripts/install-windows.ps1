# Run from a checkout on the Windows host. Leaves PATH and all logins alone.
[CmdletBinding()]
param([switch]$Update)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT' -or $env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    throw 'Use 64-bit PowerShell on x64 Windows.'
}
if (!(Test-Path -LiteralPath 'C:\Program Files\Git\bin\bash.exe')) {
    throw 'Install Git for Windows in its default directory first.'
}
if (!(Get-Command herdr-core.exe -ErrorAction SilentlyContinue) -and !(Get-Command hc.exe -ErrorAction SilentlyContinue)) {
    throw 'Install native herdr-core on this account first.'
}
$root = Join-Path $HOME '.local'
$bin = Join-Path $root 'bin'
$exe = Join-Path $bin 'herdr-pool.exe'
$python = Join-Path $root 'share\herdr-pool\python'
if ((Test-Path -LiteralPath $exe) -and !$Update) {
    throw 'An existing binary was found. Pass -Update to replace it.'
}
$source = Split-Path -Parent $PSScriptRoot
$stamp = [guid]::NewGuid().ToString('N')
$temp = Join-Path $bin "herdr-pool-$stamp.exe"
$work = Join-Path $root "herdr-pool-build-$stamp"
[void][IO.Directory]::CreateDirectory($bin)
[void](New-Item -ItemType Directory -Path $work)
try {
    # Use a private, isolated interpreter for inventory and JSON probes.
    # https://www.python.org/downloads/release/python-31411/
    $zip = Join-Path $work 'python.zip'
    $expected = '52b9775fe08eb7344068fb2ea161482cd78fdccbbe921603271cd60aaaec5964'
    if (!(Test-Path -LiteralPath $python)) {
        Invoke-WebRequest -UseBasicParsing -Uri 'https://www.python.org/ftp/python/3.14.11/python-3.14.11-embed-amd64.zip' -OutFile $zip
        if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $expected) {
            throw 'Unexpected Python archive checksum.'
        }
        $runtime = Join-Path $work 'python'
        Expand-Archive -LiteralPath $zip -DestinationPath $runtime
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $python))
        [IO.Directory]::Move($runtime, $python)
    }
    & (Join-Path $python 'python.exe') -I -S -c 'import json, hashlib, subprocess, sys; sys.exit(sys.version_info < (3, 13))'
    if ($LASTEXITCODE) { throw 'The private Python runtime failed verification.' }
    $target = Join-Path $source 'target'
    & cargo.exe build --release --locked --bin herdr-pool --manifest-path (Join-Path $source 'Cargo.toml') --target-dir $target
    if ($LASTEXITCODE) { throw 'Build failed.' }
    $built = Join-Path $target 'release\herdr-pool.exe'
    [IO.File]::Copy($built, $temp, $false)
    if ((Get-FileHash -LiteralPath $temp).Hash -ne (Get-FileHash -LiteralPath $built).Hash) { throw 'Copy verification failed.' }
    & $temp __win-host | Out-Null
    if ($LASTEXITCODE) { throw 'Host probe failed.' }
    if ($Update -and (Test-Path -LiteralPath $exe)) {
        [IO.File]::Replace($temp, $exe, (Join-Path $work 'previous.exe'))
    } else {
        [IO.File]::Move($temp, $exe)
    }
    & $exe --version
    # The short name, unless another program has it.
    $short = Join-Path $bin 'hp.exe'
    if (!(Test-Path -LiteralPath $short) -or "$(& $short --version)" -like 'herdr-pool *') {
        Copy-Item -LiteralPath $exe -Destination $short -Force
    } else {
        Write-Warning "$short is another program; use herdr-pool where the help says hp."
    }
    if (($env:PATH -split ';') -notcontains $bin) { Write-Warning "Add $bin to the user PATH and open a new terminal." }
} finally {
    if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp }
    Remove-Item -LiteralPath $work -Recurse -Force
}
