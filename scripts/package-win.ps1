# RabbitControl Windows 发布打包（M6 v1）：
# cargo build --locked --release → 产物 + 文档打包 zip。
# MSIX/签名待后续；CI 与发布流水线见 .github/workflows/ci.yml。
#
# 用法：powershell -ExecutionPolicy Bypass -File scripts\package-win.ps1 [-OutDir dist]

param(
    [string]$OutDir = "dist"
)

$ErrorActionPreference = "Stop"
$repoRoot = Split-Path -Parent $PSScriptRoot

Push-Location $repoRoot
try {
    Write-Host "==> cargo build --locked --release"
    cargo build --locked --release -p rc-ui -p rc-daemon -p rc-host-win
    if ($LASTEXITCODE -ne 0) { throw "release 构建失败" }

    $exe = Join-Path $repoRoot "target\release\rabbitcontrol-win.exe"
    $launcher = Join-Path $repoRoot "target\release\rabbitcontrol.exe"
    $daemon = Join-Path $repoRoot "target\release\rc-daemon.exe"
    $agent = Join-Path $repoRoot "target\release\rc-host-agent.exe"
    if (-not (Test-Path $exe)) { throw "未找到产物 $exe" }
    if (-not (Test-Path $launcher)) { throw "未找到产物 $launcher（给用户双击的启动器）" }
    if (-not (Test-Path $daemon)) { throw "未找到产物 $daemon（开机自启服务）" }
    if (-not (Test-Path $agent)) { throw "未找到产物 $agent（后台被控进程）" }

    Write-Host "==> 校验构建产物零仓库开发私钥残留"
    & (Join-Path $PSScriptRoot "check-release-no-dev-key.ps1") -Binaries @($launcher, $exe, $agent, $daemon)
    if ($LASTEXITCODE -ne 0) { throw "开发私钥零残留门禁失败" }

    # 主程序是图形程序，终端里跑 --version 的输出收不进变量：版本直接从工作区清单读
    $version = (Select-String -Path (Join-Path $repoRoot "Cargo.toml") -Pattern '^\s*version\s*=\s*"([^"]+)"' |
        Select-Object -First 1).Matches.Groups[1].Value
    if ([string]::IsNullOrWhiteSpace($version)) { $version = "0.1.0" }
    $stage = Join-Path $repoRoot "$OutDir\rabbitcontrol-win-$version"
    if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null

    # 四个可执行文件必须放在同一目录：启动器按自身位置找主程序，主界面按自身位置找后台进程，
    # 守护服务同理。用户双击的是 rabbitcontrol.exe（启动器）：它拉起主程序后自己退出。
    Copy-Item $launcher $stage
    Copy-Item $exe $stage
    Copy-Item $daemon $stage
    Copy-Item $agent $stage
    foreach ($doc in @("README.md", "LICENSE")) {
        $src = Join-Path $repoRoot $doc
        if (Test-Path $src) { Copy-Item $src $stage }
    }

    $zip = "$stage.zip"
    if (Test-Path $zip) { Remove-Item -Force $zip }
    Write-Host "==> Compress-Archive → $zip"
    Compress-Archive -Path $stage -DestinationPath $zip
    Write-Host "打包完成：$zip"
} finally {
    Pop-Location
}
