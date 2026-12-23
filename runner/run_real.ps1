<#
.SYNOPSIS
    Executa o emulador Xenon-Emu em modo de Teste Real (janela 720p HD ou headless),
    com escolha de backend GPU (`sw` ou `wgpu`), captura de frames PNG/BMP e métricas GPU.
.EXAMPLE
    .\runner\run_real.ps1 -Gpu wgpu -SkipBootAnim -Slice 250000 -GpuMetrics
    .\runner\run_real.ps1 -Gpu wgpu -Headless -SkipBootAnim -Slice 250000 -MaxFrames 1500 -CaptureDir "$env:TEMP\xenon_cap" -CaptureEvery 100
#>
param(
    [ValidateSet("sw", "wgpu")]
    [string]$Gpu = "sw",
    [switch]$Headless,
    [switch]$SkipBootAnim,
    [switch]$Offline,
    [switch]$GpuMetrics,
    [int]$Slice = 0,
    [int]$MaxFrames = 0,
    [string]$CaptureDir = "",
    [string]$CaptureFile = "",
    [int]$CaptureEvery = 0,
    [string]$CaptureFrames = "",
    [switch]$NoBuild,
    [switch]$KeepEnv,
    [string[]]$ExtraEnv = @()
)

$ErrorActionPreference = "Stop"
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$repoDir = Split-Path -Parent $scriptDir
$rootDir = Split-Path -Parent $repoDir

Write-Host "========================================================" -ForegroundColor Cyan
Write-Host "  [Xenon-Emu] Teste Real do Emulador Xbox 360" -ForegroundColor Cyan
Write-Host "========================================================" -ForegroundColor Cyan

# 1. Encerra processos residuais se houver
Get-Process -Name *xenon* -ErrorAction SilentlyContinue | Stop-Process -Force

# 2. Compilação automática do binário principal se não existir ou sem -NoBuild
$exe = Join-Path $repoDir "target\release\xenon-emu.exe"
if (-not $NoBuild -or -not (Test-Path $exe)) {
    Write-Host "[*] Verificando compilação (Release: xenon-emu)..." -ForegroundColor Yellow
    Push-Location $repoDir
    try {
        cargo build --release -p xenon-emu --bin xenon-emu
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build falhou com código $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

# 3. Limpa variáveis de diagnóstico antigas (a menos que -KeepEnv seja passado)
if (-not $KeepEnv) {
    Get-ChildItem Env: | Where-Object { $_.Name -like 'XENON_*' } | ForEach-Object { Remove-Item "Env:$($_.Name)" }
}

if ($Offline) {
    $env:XENON_HOST = 'offline'
    $env:XENON_NET_ONLINE = '0'
} else {
    if (-not $env:XENON_HOST) { $env:XENON_HOST = 'real' }
    if (-not $env:XENON_NET_ONLINE) { $env:XENON_NET_ONLINE = '1' }
}

$env:XENON_GPU = $Gpu
$env:XENON_HEADLESS = if ($Headless) { '1' } else { '0' }

if ($SkipBootAnim) {
    $env:XENON_SKIP_BOOTANIM = '1'
}
if ($Slice -gt 0) {
    $env:XENON_SLICE = "$Slice"
}
if ($MaxFrames -gt 0) {
    $env:XENON_MAX_FRAMES = "$MaxFrames"
}
if ($CaptureDir) {
    $env:XENON_CAPTURE_DIR = $CaptureDir
}
if ($CaptureFile) {
    $env:XENON_CAPTURE_FILE = $CaptureFile
}
if ($CaptureEvery -gt 0) {
    $env:XENON_CAPTURE_EVERY = "$CaptureEvery"
}
if ($CaptureFrames) {
    $env:XENON_CAPTURE_FRAMES = $CaptureFrames
}
if ($GpuMetrics -or $CaptureDir -or $CaptureFile) {
    $env:XENON_GPU_METRICS = '1'
}

foreach ($e in $ExtraEnv) {
    $k, $v = $e -split '=', 2
    Set-Item "Env:$k" $v
    Write-Host "[*] Variável customizada: $k=$v" -ForegroundColor DarkGray
}

Write-Host "[*] Executável: $exe" -ForegroundColor Green
Write-Host "[*] Diretório de trabalho: $rootDir" -ForegroundColor Green
Write-Host "[*] Variáveis XENON_* ativas:" -ForegroundColor Yellow
Get-ChildItem Env: | Where-Object { $_.Name -like 'XENON_*' } | Sort-Object Name | ForEach-Object {
    Write-Host ("    {0} = {1}" -f $_.Name, $_.Value) -ForegroundColor DarkGray
}

if (-not $Headless) {
    Write-Host "`n[*] Controles da Janela Interativa:" -ForegroundColor Cyan
    Write-Host "    - [WASD] / Setas: D-Pad e Analógico esquerdo"
    Write-Host "    - [Espaço] / [Enter]: Botão (A)"
    Write-Host "    - [Esc] / [Backspace]: Botão (B) / Cancelar"
    Write-Host "    - [X] / [Y]: Botões (X) e (Y)"
    Write-Host "    - [Q] / [E]: Bumpers (LB) e (RB)"
    Write-Host "    - [Z] / [V]: Gatilhos (LT) e (RT)"
    Write-Host "    - [F1] / [Home]: Start | [F2] / [Tab]: Back"
    Write-Host "    - [F12] (modo wgpu): Salvar captura PNG do frame atual"
    Write-Host "    - [Shift+ESC] ou clique no [X]: Fechar janela"
}
Write-Host "========================================================`n" -ForegroundColor Cyan

Push-Location $rootDir
try {
    & $exe
} finally {
    Pop-Location
}
