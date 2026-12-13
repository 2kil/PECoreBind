#Requires -Version 7.0
<#
.SYNOPSIS
    一键构建 CPU大小核管理器（Tauri 2 + Rust + Vite）。

.DESCRIPTION
    依次执行：检查构建环境 → 安装前端依赖 → 构建前端 → 运行 Rust 单元测试 → 构建 Release exe，
    可选生成 NSIS 安装包。任一步失败立即停止并返回非零退出码。

.PARAMETER Bundle
    同时生成 NSIS 安装包（首次打包时 Tauri 会联网下载 NSIS 工具）。

.PARAMETER SkipTests
    跳过 cargo test。

.PARAMETER Lint
    额外运行 cargo clippy（警告视为错误）和 rustfmt 检查（只提示，不中断构建）。

.PARAMETER CleanInstall
    强制使用 npm ci 重新安装前端依赖。

.EXAMPLE
    ./build.ps1
    构建 Release exe。

.EXAMPLE
    ./build.ps1 -Bundle -Lint
    运行 clippy，构建 exe 和 NSIS 安装包。
#>
[CmdletBinding()]
param(
    [switch]$Bundle,
    [switch]$SkipTests,
    [switch]$Lint,
    [switch]$CleanInstall
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$root = $PSScriptRoot
$manifest = Join-Path $root 'src-tauri/Cargo.toml'
$exePath = Join-Path $root 'target/release/process-affinity-manager.exe'
$nsisDir = Join-Path $root 'target/release/bundle/nsis'
$minNode = [version]'22.0.0'
$minRust = [version]'1.82.0'
$timer = [Diagnostics.Stopwatch]::StartNew()

function Write-Step([string]$Message) {
    Write-Host "`n==> $Message" -ForegroundColor Cyan
}

function Invoke-Native {
    param(
        [Parameter(Mandatory)][string]$FilePath,
        [string[]]$Arguments = @()
    )
    Write-Host "    > $FilePath $($Arguments -join ' ')" -ForegroundColor DarkGray
    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "命令失败（退出码 $LASTEXITCODE）：$FilePath $($Arguments -join ' ')"
    }
}

function Assert-Command([string]$Name, [string]$Hint) {
    if (-not (Get-Command $Name -ErrorAction SilentlyContinue)) {
        throw "未找到 $Name。$Hint"
    }
}

function Get-VersionNumber([string]$Text) {
    if ($Text -match '(\d+)\.(\d+)\.(\d+)') { return [version]$Matches[0] }
    throw "无法解析版本号：$Text"
}

Push-Location $root
try {
    Write-Step '检查构建环境'
    if (-not $IsWindows) { throw '只能在 Windows 10/11 上构建。' }
    Assert-Command 'node' "请安装 Node.js $minNode 或更高版本。"
    Assert-Command 'npm.cmd' '请安装 Node.js 自带的 npm。'
    Assert-Command 'cargo' '请通过 rustup 安装 Rust stable（MSVC 工具链）。'
    Assert-Command 'rustc' '请通过 rustup 安装 Rust stable（MSVC 工具链）。'

    $nodeVersion = Get-VersionNumber (& node --version)
    if ($nodeVersion -lt $minNode) { throw "Node.js 版本过低：$nodeVersion，需要 $minNode 或更高。" }

    $rustInfo = & rustc -vV
    $rustVersion = Get-VersionNumber (($rustInfo | Select-String '^release:').Line)
    $rustHost = (($rustInfo | Select-String '^host:').Line -split ':', 2)[1].Trim()
    if ($rustVersion -lt $minRust) { throw "Rust 版本过低：$rustVersion，需要 $minRust 或更高，请执行 rustup update stable。" }
    if ($rustHost -notlike '*-pc-windows-msvc') {
        throw "当前 Rust 工具链为 $rustHost，需要 MSVC 工具链：rustup default stable-x86_64-pc-windows-msvc"
    }
    Write-Host "    Node.js $nodeVersion · Rust $rustVersion ($rustHost)"

    Write-Step '安装前端依赖'
    $installedLock = Join-Path $root 'node_modules/.package-lock.json'
    $packageLock = Join-Path $root 'package-lock.json'
    $stale = -not (Test-Path -LiteralPath $installedLock) -or
        ((Get-Item -LiteralPath $packageLock).LastWriteTime -gt (Get-Item -LiteralPath $installedLock).LastWriteTime)
    if ($CleanInstall -or $stale) {
        Invoke-Native 'npm.cmd' @('ci')
    } else {
        Write-Host '    依赖已是最新，跳过（使用 -CleanInstall 强制重装）'
    }

    # cargo test 编译时会嵌入 dist/，因此要先构建前端。
    Write-Step '构建前端（TypeScript 检查 + Vite）'
    Invoke-Native 'npm.cmd' @('run', 'build')

    if ($SkipTests) {
        Write-Step '跳过 Rust 单元测试（-SkipTests）'
    } else {
        Write-Step '运行 Rust 单元测试'
        Invoke-Native 'cargo' @('test', '--manifest-path', $manifest)
    }

    if ($Lint) {
        Write-Step '运行 clippy'
        Invoke-Native 'cargo' @('clippy', '--manifest-path', $manifest, '--all-targets', '--', '-D', 'warnings')
        Write-Step '检查 rustfmt 格式（仅提示）'
        & cargo fmt --all -- --check *> $null
        if ($LASTEXITCODE -ne 0) {
            Write-Warning '部分 Rust 文件未按 rustfmt 格式化（cargo fmt --all -- --check 查看差异，cargo fmt --all 自动格式化）；不影响本次构建。'
        } else {
            Write-Host '    格式检查通过'
        }
    }

    if ($Bundle) {
        Write-Step '构建 Release exe 与 NSIS 安装包'
        Invoke-Native 'npm.cmd' @('run', 'tauri', '--', 'build', '--bundles', 'nsis')
    } else {
        Write-Step '构建 Release exe'
        Invoke-Native 'npm.cmd' @('run', 'tauri:build')
    }

    Write-Step '构建产物'
    if (-not (Test-Path -LiteralPath $exePath)) { throw "未找到生成的程序：$exePath" }
    $artifacts = @(Get-Item -LiteralPath $exePath)
    if ($Bundle) {
        $installer = Get-ChildItem -LiteralPath $nsisDir -Filter '*-setup.exe' -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if (-not $installer) { throw "未在 $nsisDir 找到 NSIS 安装包。" }
        $artifacts += $installer
    }
    foreach ($item in $artifacts) {
        $hash = (Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256).Hash
        $relative = [IO.Path]::GetRelativePath($root, $item.FullName)
        Write-Host ("    {0}" -f $relative) -ForegroundColor Green
        Write-Host ("      {0:N1} MB · {1:yyyy-MM-dd HH:mm:ss} · SHA256 {2}" -f ($item.Length / 1MB), $item.LastWriteTime, $hash)
    }

    Write-Host ("`n构建完成，用时 {0:mm\:ss}。" -f $timer.Elapsed) -ForegroundColor Green
} catch {
    Write-Host "`n构建失败：$($_.Exception.Message)" -ForegroundColor Red
    exit 1
} finally {
    Pop-Location
}
