# 校验 Windows Release 二进制中零仓库开发私钥字节残留。
# 用法：pwsh -NoProfile -ExecutionPolicy Bypass -File scripts\check-release-no-dev-key.ps1

param(
    [string]$ManifestPath = "Cargo.toml",
    [string[]]$Binaries = @(
        "target\release\rabbitcontrol.exe",
        "target\release\rabbitcontrol-win.exe",
        "target\release\rc-host-agent.exe",
        "target\release\rc-daemon.exe",
        "target\release\rc-cli.exe",
        "target\release\rcctl.exe"
    )
)

$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot
Push-Location $repoRoot
try {
    $metaJson = cargo metadata --format-version 1 --manifest-path $ManifestPath
    if ($LASTEXITCODE -ne 0) { throw "cargo metadata 执行失败" }
    $meta = $metaJson | ConvertFrom-Json
    $rcSessionPkg = $meta.packages | Where-Object { $_.name -eq "rc-session" } | Select-Object -First 1
    if (-not $rcSessionPkg) {
        throw "未在 cargo metadata 中找到 rc-session 包"
    }

    $keyPemPath = Join-Path (Split-Path -Parent $rcSessionPkg.manifest_path) "certs\dev-key.pem"
    if (-not (Test-Path $keyPemPath)) {
        throw "未找到开发私钥样本：$keyPemPath"
    }

    $needles = [System.Collections.Generic.List[string]]::new()
    $inPem = $false
    foreach ($rawLine in [System.IO.File]::ReadLines($keyPemPath, [System.Text.Encoding]::UTF8)) {
        $line = $rawLine.Trim()
        if ($line -eq "-----BEGIN PRIVATE KEY-----") {
            $inPem = $true
            continue
        }
        if ($line -eq "-----END PRIVATE KEY-----") {
            break
        }
        if ($inPem -and $line.Length -ge 32) {
            $needles.Add($line)
        }
    }
    if ($needles.Count -eq 0) {
        throw "未能从 $keyPemPath 提取有效的 PEM body 行"
    }

    $latin1 = [System.Text.Encoding]::GetEncoding("ISO-8859-1")
    $hits = [System.Collections.Generic.List[string]]::new()
    foreach ($bin in $Binaries) {
        if (-not (Test-Path $bin)) {
            throw "未找到待扫描二进制：$bin"
        }
        $bytes = [System.IO.File]::ReadAllBytes((Resolve-Path $bin).Path)
        $text = $latin1.GetString($bytes)
        foreach ($needle in $needles) {
            if ($text.IndexOf($needle, [System.StringComparison]::Ordinal) -ge 0) {
                $hits.Add($bin)
                break
            }
        }
    }

    if ($hits.Count -gt 0) {
        throw "检测到 Release 二进制残留开发私钥字节：$($hits -join ', ')"
    }
    Write-Host "OK: scanned $($Binaries.Count) Windows binaries against $($needles.Count) dev-key.pem line(s); zero hits."
} finally {
    Pop-Location
}
