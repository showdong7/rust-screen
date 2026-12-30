<#
.SYNOPSIS
Builds the release executables and packages them for a GitHub release.

.DESCRIPTION
Writes rust-screen.zip, rust-screen-mcp.zip, SHA256SUMS.txt and release-notes.md to
dist\release. The version comes from Cargo.toml, and the notes from that version's section
under "版本紀錄" in README.md. Publishes nothing. The release workflow runs this script too.

.PARAMETER Tag
Fails unless this tag is "v" followed by the version in Cargo.toml.

.PARAMETER SkipBuild
Packages the executables already in target\release.
#>
param(
    [string]$Tag,
    [switch]$SkipBuild
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Push-Location -LiteralPath $root
try {
    $metadata = & cargo metadata --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata failed with exit code $LASTEXITCODE" }
    $version = ($metadata | ConvertFrom-Json).packages[0].version
    if ($Tag -and $Tag -cne "v$version") {
        throw "Tag $Tag does not match version $version in Cargo.toml."
    }

    # Everything under "### <version>（date）" up to the next heading.
    $readme = [IO.File]::ReadAllText((Join-Path $root 'README.md')) -replace "`r`n", "`n"
    $section = [regex]::Match($readme, "(?ms)^### $([regex]::Escape($version))（[^`n]*`n(.*?)(?=^#|\z)")
    $changes = $section.Groups[1].Value.Trim()
    if (-not $changes) { throw "README.md has no '### $version（日期）' section with changes." }

    if (-not $SkipBuild) { & (Join-Path $root 'run.ps1') -Release -BuildOnly }

    # The built server must start and answer; the GUI needs a desktop, so it is not run. The
    # empty first line absorbs the byte order mark that Windows PowerShell 5.1 can add.
    $request = '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}'
    $replies = "`n$request" | & (Join-Path $root 'target\release\rust-screen-mcp.exe') | ForEach-Object { ConvertFrom-Json $_ }
    if (@($replies.result.serverInfo.version) -cnotcontains $version) { throw 'rust-screen-mcp.exe did not answer with its version.' }

    $output = Join-Path $root 'dist\release'
    if (Test-Path -LiteralPath $output) { Remove-Item -LiteralPath $output -Recurse -Force }
    [void](New-Item -ItemType Directory -Path $output)
    $hashes = foreach ($name in 'rust-screen', 'rust-screen-mcp') {
        $exe = Join-Path $root "target\release\$name.exe"
        $built = (Get-Item -LiteralPath $exe).VersionInfo.ProductVersion
        if ($built -cne $version) { throw "$name.exe is version '$built', expected $version. Build it again." }
        $zip = Join-Path $output "$name.zip"
        Compress-Archive -LiteralPath $exe -DestinationPath $zip
        [pscustomobject]@{
            Name   = "$name.zip"
            Sha256 = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
            Size   = (Get-Item -LiteralPath $zip).Length
        }
    }

    # Single quotes: backticks and $ in the template stay as they are.
    $notes = @'
Rust Screen v{0}，適用於 Windows 10／11。

## 本版更新

{1}

## 下載

| 檔案 | 用途 | SHA-256 |
| --- | --- | --- |
| `rust-screen.zip` | 桌面截圖工具。解壓縮後啟動 `rust-screen.exe`，即可用快捷鍵截圖。 | `{2}` |
| `rust-screen-mcp.zip` | MCP 伺服器。請在 MCP 用戶端設定 `rust-screen-mcp.exe` 的完整路徑，無需開啟主程式。 | `{3}` |

更新前請先用「退出程式」結束舊版本（按 X 只會隱藏到系統匣）。

執行檔沒有數位簽章，第一次開啟時 Windows 可能顯示 SmartScreen 警告。可在 PowerShell 執行 `Get-FileHash .\rust-screen.zip`，確認結果與上表相同。
'@ -f $version, $changes, $hashes[0].Sha256, $hashes[1].Sha256
    $utf8 = New-Object Text.UTF8Encoding $false
    $sums = ($hashes | ForEach-Object { "$($_.Sha256)  $($_.Name)`n" }) -join ''
    [IO.File]::WriteAllText((Join-Path $output 'SHA256SUMS.txt'), $sums, $utf8)
    [IO.File]::WriteAllText((Join-Path $output 'release-notes.md'), ($notes -replace "`r`n", "`n") + "`n", $utf8)

    Write-Host "Packaged $version in $output"
    $hashes | Format-Table Name, Size, Sha256 -AutoSize | Out-String -Width 200 | Write-Host
} finally {
    Pop-Location
}
