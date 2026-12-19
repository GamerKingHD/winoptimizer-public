# Windows PowerShell 5.1. Keep tool selection local to this build and its children.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Set-Location -LiteralPath (Split-Path $PSScriptRoot)
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$tools = Join-Path $env:LOCALAPPDATA 'WinOptimizer\build-tools'
$hostTriple = 'x86_64-pc-windows-msvc'

function Get-VerifiedDownload($url, $file, $sha256) {
    Write-Host "[setup] Downloading $url"
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $file
    if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $sha256) {
        throw "SHA-256 mismatch for $url"
    }
}

function Test-Node {
    if (@(Get-Command node.exe,npm.cmd -ErrorAction SilentlyContinue).Count -ne 2) { return $false }
    $node = node.exe -v
    if ($LASTEXITCODE -or $node -notmatch '^v(24|26)\.\d+\.\d+$') { return $false }
    $version = [version]$node.Substring(1)
    if ($version.Major -eq 24 -and $version -lt [version]'24.22.1') { return $false }
    if ($version.Major -eq 26 -and $version -lt [version]'26.12.1') { return $false }
    $npm = npm.cmd -v
    if ($LASTEXITCODE -or $npm -notmatch '^(10|11)\.') { return $false }
    Write-Host "[setup] Node $node, npm $npm"
    return $true
}

function Initialize-Node {
    if (Test-Node) { return }
    $version = (Get-Content .nvmrc -Raw).Trim()
    $name = "node-v$version-win-x64"
    $dir = Join-Path $tools $name
    $env:Path = "$dir;$env:Path"
    if (Test-Node) { return }
    $url = "https://nodejs.org/dist/v$version"
    $checksums = (Invoke-WebRequest -UseBasicParsing "$url/SHASUMS256.txt").Content
    if ($checksums -notmatch "(?m)^([a-fA-F0-9]{64}) +$([regex]::Escape($name))\.zip\s*$") {
        throw "No checksum found for $name.zip"
    }
    $archive = Join-Path $tempDir 'node.zip'
    Get-VerifiedDownload "$url/$name.zip" $archive $Matches[1]
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::ExtractToDirectory($archive, $tempDir)
    if (Test-Path -LiteralPath $dir) { throw "Invalid cached Node installation at $dir. Move it aside and retry." }
    [IO.Directory]::Move((Join-Path $tempDir $name), $dir)
    if (!(Test-Node)) { throw "Node/npm verification failed in $dir" }
}

function Install-Packages {
    $stamp = 'node_modules\.winoptimizer-build'
    $key = ((Get-FileHash package.json,package-lock.json,.npmrc).Hash -join '-') + (node.exe -v)
    if ((Test-Path $stamp) -and ([string](Get-Content $stamp -Raw)).Trim() -eq $key -and (Test-Path node_modules\.bin\vite.cmd)) {
        npm.cmd ls --depth=0 --include=dev --silent *> $null
        if (!$LASTEXITCODE) { return }
    }
    Write-Host '[setup] Installing locked npm dependencies'
    npm.cmd ci --include=dev --no-audit --no-fund
    if ($LASTEXITCODE) { throw "npm ci failed ($LASTEXITCODE)" }
    Set-Content $stamp $key -Encoding ASCII
}

function Test-Native {
    if (!(Test-Path $vswhere)) { return $false }
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (!$vs) { return $false }
    $compiler = "$vs\VC\Tools\MSVC\*\bin\Hostx64\x64"
    if (!(Test-Path "$compiler\link.exe") -or !(Test-Path "$compiler\cl.exe")) { return $false }
    $kits = Get-ItemPropertyValue 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows Kits\Installed Roots' KitsRoot10 -ErrorAction SilentlyContinue
    if (!$kits) { return $false }
    foreach ($sdk in (Get-ChildItem "$kits\Lib" -Directory -ErrorAction SilentlyContinue)) {
        $v = $sdk.Name
        if ((Test-Path "$kits\bin\$v\x64\rc.exe") -and (Test-Path "$kits\Lib\$v\um\x64\kernel32.lib") -and
            (Test-Path "$kits\Lib\$v\ucrt\x64\ucrt.lib") -and (Test-Path "$kits\Include\$v\um\Windows.h")) {
            Write-Host "[setup] MSVC at $vs, Windows SDK $v"
            return $true
        }
    }
    return $false
}

function Initialize-Native {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Native) { return }
    Write-Host '[setup] Installing Microsoft C++ Build Tools and Windows SDK. Approve the Windows elevation prompt.'
    $exe = Join-Path $tempDir 'vs_BuildTools.exe'
    Invoke-WebRequest -UseBasicParsing 'https://aka.ms/vs/17/release/vs_BuildTools.exe' -OutFile $exe
    $signature = Get-AuthenticodeSignature $exe
    if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch '^CN=Microsoft Corporation,') {
        throw 'Microsoft Build Tools signature verification failed'
    }
    $options = '--wait --passive --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended'
    if (Test-Path $vswhere) {
        $existing = & $vswhere -latest -products Microsoft.VisualStudio.Product.BuildTools -version '[17,18)' -property installationPath
        if ($existing) { $options = 'modify --installPath "' + $existing + '" ' + $options }
    }
    $process = Start-Process -FilePath $exe -ArgumentList $options -Verb RunAs -Wait -PassThru -WindowStyle Hidden
    if ($process.ExitCode -in 3010,1641) { throw 'Restart Windows and run build.bat again to finish Build Tools setup.' }
    if ($process.ExitCode -or !(Test-Native)) { throw "Build Tools setup failed or components missing (exit $($process.ExitCode))" }
}

function Initialize-Rust {
    $homeDir = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { "$env:USERPROFILE\.cargo" }
    if (!(Get-Command rustup.exe -ErrorAction SilentlyContinue)) { $env:Path = "$homeDir\bin;$env:Path" }
    if (!(Get-Command rustup.exe -ErrorAction SilentlyContinue)) {
        $exe = Join-Path $tempDir 'rustup-init.exe'
        Get-VerifiedDownload "https://static.rust-lang.org/rustup/archive/1.29.4/$hostTriple/rustup-init.exe" $exe '0dc87b5146cae6cc2f7dd73ba0c44d5937cdbb50b3937d6a5bb3b9a8f303876b'
        & $exe -y --no-modify-path --default-toolchain none
        if ($LASTEXITCODE) { throw "Rustup installation failed ($LASTEXITCODE)" }
    }
    $channel = if ($env:NIGHTLY) { 'nightly' } elseif ((Get-Content rust-toolchain.toml -Raw) -match '(?m)^channel\s*=\s*"([^"]+)"') {
        $Matches[1]
    } else { throw 'Missing Rust channel in rust-toolchain.toml' }
    $toolchain = "$channel-$hostTriple"
    $env:RUSTUP_TOOLCHAIN = $toolchain
    if (!(rustup.exe toolchain list | Where-Object { ($_ -split ' ')[0] -eq $toolchain })) {
        Write-Host "[setup] Installing Rust $toolchain"
        rustup.exe toolchain install $toolchain --profile minimal --no-self-update
        if ($LASTEXITCODE) { throw "Failed to install $toolchain" }
    }
    $cargo = rustup.exe which cargo
    if ($LASTEXITCODE) { throw "Cargo missing from $toolchain" }
    $env:Path = "$(Split-Path $cargo);$env:Path"
    rustc.exe --version
    if ($LASTEXITCODE) { throw "rustc failed for $toolchain" }
    cargo.exe --version
    if ($LASTEXITCODE) { throw "cargo failed for $toolchain" }
}

try {
    if (![Environment]::Is64BitOperatingSystem -or $env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
        throw 'Run this build from a 64-bit shell on Windows x64.'
    }
    $tempDir = Join-Path $tools ([guid]::NewGuid().ToString())
    [void][IO.Directory]::CreateDirectory($tempDir)
    Initialize-Node
    Install-Packages
    if (!$env:FRONTEND_ONLY) {
        Initialize-Native
        Initialize-Rust
    }
    & "$PSScriptRoot\compile.cmd"
    exit $LASTEXITCODE
} catch {
    Write-Host "[setup] $($_.Exception.Message)" -ForegroundColor Red
    exit 1
} finally {
    if ($tempDir -and (Test-Path -LiteralPath $tempDir)) {
        Remove-Item -LiteralPath $tempDir -Force -Recurse
    }
}
