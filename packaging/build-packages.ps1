#Requires -Version 5.1
param(
    [string]$CertThumbprint = "F56F5DC5282CC0F23BA2ADAA33CB8398C237DB0C",
    [switch]$SkipSign
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $RepoRoot

try {
    # 1. Read version from Cargo.toml
    $cargoToml = Get-Content -LiteralPath (Join-Path $RepoRoot "Cargo.toml") -Raw
    if ($cargoToml -notmatch '(?m)^version\s*=\s*"(\d+\.\d+\.\d+)"') {
        throw "Could not parse package version from Cargo.toml"
    }
    $Version = $Matches[1]
    $MsixVersion = "$Version.0"
    Write-Host "=== Packaging GameShim v$Version (MSIX $MsixVersion) ===" -ForegroundColor Cyan

    # 2. Locate Windows 10/11 SDK x64 tools
    $SdkBin = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin\10.*" -Directory |
        Sort-Object { [version]$_.Name } -Descending |
        ForEach-Object { Join-Path $_.FullName "x64" } |
        Where-Object { Test-Path (Join-Path $_ "makeappx.exe") } |
        Select-Object -First 1

    if (-not $SdkBin) {
        throw "Windows 10/11 SDK x64 tools (makeappx.exe, makepri.exe, signtool.exe) not found."
    }
    $MakeAppx = Join-Path $SdkBin "makeappx.exe"
    $MakePri  = Join-Path $SdkBin "makepri.exe"
    $SignTool = Join-Path $SdkBin "signtool.exe"
    Write-Host "Using Windows SDK: $SdkBin"

    # 3. Run unit tests & build release binaries
    Write-Host "`n[1/5] Running unit tests & compiling release binaries..." -ForegroundColor Yellow
    & cargo test --manifest-path (Join-Path $RepoRoot "Cargo.toml")
    if ($LASTEXITCODE -ne 0) { throw "cargo test failed" }

    & cargo build --release --bin gameshim --manifest-path (Join-Path $RepoRoot "Cargo.toml")
    if ($LASTEXITCODE -ne 0) { throw "cargo build --bin gameshim failed" }

    & cargo build --release --bin gameshim-setup --features setup-installer --manifest-path (Join-Path $RepoRoot "Cargo.toml")
    if ($LASTEXITCODE -ne 0) { throw "cargo build --bin gameshim-setup failed" }

    $ExePath   = Join-Path $RepoRoot "target\release\gameshim.exe"
    $PdbPath   = Join-Path $RepoRoot "target\release\gameshim.pdb"
    $SetupPath = Join-Path $RepoRoot "target\release\gameshim-setup.exe"

    # 4. Prepare dist/ and MSIX staging directory
    $DistDir  = Join-Path $RepoRoot "dist"
    $StageDir = Join-Path $RepoRoot "target\msix-stage"
    if (Test-Path $DistDir) {
        Get-ChildItem -Path $DistDir -File | Remove-Item -Force
    } else {
        New-Item -ItemType Directory -Path $DistDir | Out-Null
    }
    if (Test-Path $StageDir) { Remove-Item $StageDir -Recurse -Force }
    New-Item -ItemType Directory -Path (Join-Path $StageDir "Assets") | Out-Null

    Write-Host "`n[2/5] Staging MSIX layout & compiling PRI resources..." -ForegroundColor Yellow
    Copy-Item -LiteralPath $ExePath -Destination (Join-Path $StageDir "gameshim.exe")
    Copy-Item -Path (Join-Path $RepoRoot "packaging\msix-assets\*.png") -Destination (Join-Path $StageDir "Assets")

    $ManifestTemplate = Get-Content -LiteralPath (Join-Path $RepoRoot "packaging\AppxManifest.template.xml") -Raw -Encoding UTF8
    $ManifestContent  = $ManifestTemplate.Replace("{{VERSION}}", $Version)
    $Utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText((Join-Path $StageDir "AppxManifest.xml"), $ManifestContent, $Utf8NoBom)

    $PriConfig = Join-Path $RepoRoot "target\priconfig.xml"
    if (Test-Path $PriConfig) { Remove-Item $PriConfig -Force }
    & $MakePri createconfig /cf $PriConfig /dq en-US /o | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "makepri createconfig failed" }

    # Strip <packaging> block so makepri merges all scale qualifiers into a single resources.pri
    # (Partner Center rejects split resources.scale-*.pri files inside single-architecture .msix packages).
    [xml]$PriXml = Get-Content -LiteralPath $PriConfig -Raw
    foreach ($pkgNode in @($PriXml.resources.packaging)) {
        if ($pkgNode) { [void]$PriXml.resources.RemoveChild($pkgNode) }
    }
    $PriXml.Save($PriConfig)

    & $MakePri new /pr $StageDir /cf $PriConfig /mn (Join-Path $StageDir "AppxManifest.xml") /of (Join-Path $StageDir "resources.pri") /o | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "makepri new failed" }

    # 5. Pack & Sign MSIX + Build .msixupload bundle
    Write-Host "`n[3/5] Packing & signing Microsoft Store MSIX..." -ForegroundColor Yellow
    $MsixFile       = Join-Path $DistDir "GameShim_${MsixVersion}_x64.msix"
    $AppxSymFile    = Join-Path $DistDir "GameShim_${MsixVersion}_x64.appxsym"
    $MsixUploadFile = Join-Path $DistDir "GameShim_${MsixVersion}_x64.msixupload"

    & $MakeAppx pack /d $StageDir /p $MsixFile /o
    if ($LASTEXITCODE -ne 0) { throw "makeappx pack failed" }

    if (-not $SkipSign) {
        $CertExists = Get-ChildItem "Cert:\CurrentUser\My\$CertThumbprint" -ErrorAction SilentlyContinue
        if ($CertExists) {
            & $SignTool sign /fd SHA256 /sha1 $CertThumbprint $MsixFile
            if ($LASTEXITCODE -ne 0) { throw "signtool sign failed on MSIX" }
        } else {
            Write-Warning "Partner Center cert $CertThumbprint not found in CurrentUser\My; leaving MSIX unsigned."
        }
    }

    if (Test-Path $PdbPath) {
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $SymStage = Join-Path $RepoRoot "target\sym-stage"
        if (Test-Path $SymStage) { Remove-Item $SymStage -Recurse -Force }
        New-Item -ItemType Directory -Path $SymStage | Out-Null
        Copy-Item -LiteralPath $PdbPath -Destination (Join-Path $SymStage "gameshim.pdb")
        [System.IO.Compression.ZipFile]::CreateFromDirectory($SymStage, $AppxSymFile)

        $UploadStage = Join-Path $RepoRoot "target\upload-stage"
        if (Test-Path $UploadStage) { Remove-Item $UploadStage -Recurse -Force }
        New-Item -ItemType Directory -Path $UploadStage | Out-Null
        Copy-Item -LiteralPath $MsixFile    -Destination $UploadStage
        Copy-Item -LiteralPath $AppxSymFile -Destination $UploadStage
        [System.IO.Compression.ZipFile]::CreateFromDirectory($UploadStage, $MsixUploadFile)
        Remove-Item $AppxSymFile -Force
    }

    # 6. Copy GitHub Releases Installer + Portable ZIP + SHA256SUMS
    Write-Host "`n[4/5] Building GitHub Releases Setup.exe & Portable.zip..." -ForegroundColor Yellow
    $GithubSetup = Join-Path $DistDir "GameShim-Setup-${Version}-x64.exe"
    Copy-Item -LiteralPath $SetupPath -Destination $GithubSetup

    $PortableStage = Join-Path $RepoRoot "target\portable-stage\GameShim"
    if (Test-Path (Split-Path $PortableStage)) { Remove-Item (Split-Path $PortableStage) -Recurse -Force }
    New-Item -ItemType Directory -Path $PortableStage | Out-Null
    Copy-Item -LiteralPath $ExePath -Destination (Join-Path $PortableStage "gameshim.exe")
    Copy-Item -LiteralPath (Join-Path $RepoRoot "README.md") -Destination (Join-Path $PortableStage "README.md")

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $PortableZip = Join-Path $DistDir "GameShim-${Version}-portable-x64.zip"
    [System.IO.Compression.ZipFile]::CreateFromDirectory((Split-Path $PortableStage), $PortableZip)

    Write-Host "`n[5/5] Writing SHA256SUMS.txt..." -ForegroundColor Yellow
    $SumLines = Get-ChildItem -Path $DistDir -File | Sort-Object Name | ForEach-Object {
        $hash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $($_.Name)"
    }
    [System.IO.File]::WriteAllLines((Join-Path $DistDir "SHA256SUMS.txt"), $SumLines, $Utf8NoBom)

    Write-Host "`n=== Build Complete: dist/ ===" -ForegroundColor Green
    Get-ChildItem -Path $DistDir | Select-Object Name, @{N="SizeKB";E={[math]::Round($_.Length / 1KB, 1)}} | Format-Table -AutoSize
}
finally {
    Pop-Location
}
