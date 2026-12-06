<#
.SYNOPSIS
    Download and verify Microsoft's official Microsoft.Windows.Console.ConPTY NuGet package
    and extract conpty.dll + OpenConsole.exe for bundling alongside mica.exe (#189).
.EXAMPLE
    pwsh -File scripts/fetch-conpty.ps1 -OutDir target/conpty -Arch x64
#>
[CmdletBinding()]
param(
    [string]$OutDir = "target/conpty",
    [ValidateSet("x64", "arm64", "x86")]
    [string]$Arch = "x64",
    [string]$Version = "1.25.261109001",
    [string]$ExpectedSha256 = "3D77F535DF848E44225C2A8912AC844FECB23F3057732B639F3034B587496F09"
)

$ErrorActionPreference = "Stop"

$pkgLower = "microsoft.windows.console.conpty"
$url = "https://api.nuget.org/v3-flatcontainer/$pkgLower/$Version/$pkgLower.$Version.nupkg"
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("mica-conpty-" + [System.Guid]::NewGuid().ToString("N"))
$nupkgPath = Join-Path $tmpDir "$pkgLower.$Version.nupkg"

New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

try {
    Write-Host "[conpty] Fetching Microsoft.Windows.Console.ConPTY $Version ($Arch)..."
    Invoke-WebRequest -Uri $url -OutFile $nupkgPath -UseBasicParsing

    $actualHash = (Get-FileHash -Path $nupkgPath -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($Version -eq "1.25.261109001" -or $PSBoundParameters.ContainsKey("ExpectedSha256")) {
        $wantHash = $ExpectedSha256.ToUpperInvariant()
        if ($actualHash -ne $wantHash) {
            throw "SHA256 mismatch for $pkgLower.$Version.nupkg: expected $wantHash, got $actualHash"
        }
        Write-Host "[conpty] Verified SHA256: $actualHash"
    } else {
        Write-Host "[conpty] Downloaded SHA256: $actualHash (custom version; no pinned hash check)"
    }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($nupkgPath)
    try {
        $targets = @{
            "conpty.dll"      = "runtimes/win-$Arch/native/conpty.dll"
            "OpenConsole.exe" = "build/native/runtimes/$Arch/OpenConsole.exe"
        }
        foreach ($name in $targets.Keys) {
            $entryPath = $targets[$name]
            $entry = $zip.GetEntry($entryPath)
            if (-not $entry) {
                throw "Expected entry '$entryPath' not found inside $pkgLower.$Version.nupkg"
            }
            $dest = Join-Path $OutDir $name
            $stage = Join-Path $OutDir ("$name.staging." + [System.Diagnostics.Process]::GetCurrentProcess().Id)
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $stage, $true)
            if (Test-Path $dest) {
                $backup = "$dest.old." + [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
                try {
                    Move-Item -Force -Path $dest -Destination $backup
                    Move-Item -Force -Path $stage -Destination $dest
                    Remove-Item -Force -ErrorAction SilentlyContinue -Path $backup
                } catch {
                    # Fallback if file is currently mapped by a running process:
                    # stage remains cleaned up and error is surfaced clearly.
                    Remove-Item -Force -ErrorAction SilentlyContinue -Path $stage
                    throw
                }
            } else {
                Move-Item -Force -Path $stage -Destination $dest
            }
            $fileHash = (Get-FileHash -Path $dest -Algorithm SHA256).Hash
            $len = (Get-Item $dest).Length
            Write-Host "[conpty] Extracted $name ($len bytes, SHA256=$fileHash)"
        }
    } finally {
        $zip.Dispose()
    }
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue -Path $tmpDir
}
