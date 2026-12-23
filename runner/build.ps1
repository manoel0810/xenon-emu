<#
.SYNOPSIS
    Script de compilacao do Xenon-Emu (Release ou Debug).
.EXAMPLE
    .\runner\build.ps1
    .\runner\build.ps1 -Profile Debug
    .\runner\build.ps1 -Workspace
#>
param(
    [ValidateSet("Release", "Debug")]
    [string]$Profile = "Release",
    [switch]$Workspace
)

$ErrorActionPreference = "Stop"
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$repoDir = Split-Path -Parent $scriptDir

Write-Host "========================================================" -ForegroundColor Cyan
Write-Host "  [Xenon-Emu] Compilação do Emulador Xbox 360" -ForegroundColor Cyan
Write-Host "========================================================" -ForegroundColor Cyan
Write-Host "[*] Repositório: $repoDir"
Write-Host "[*] Perfil de compilação: $Profile"
Write-Host "[*] Alvo: $(if ($Workspace) { 'workspace completo (xenon-emu + tools)' } else { 'binário xenon-emu' })"

Push-Location $repoDir
try {
    $argsList = @("build")
    if ($Profile -eq "Release") {
        $argsList += "--release"
    }
    if ($Workspace) {
        $argsList += "--workspace"
    } else {
        $argsList += @("-p", "xenon-emu", "--bin", "xenon-emu")
    }
    & cargo @argsList
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build falhou com código $LASTEXITCODE"
    }
    Write-Host "`n[+] Compilação concluída com sucesso!" -ForegroundColor Green
    $binPath = Join-Path $repoDir "target\$($Profile.ToLower())\xenon-emu.exe"
    Write-Host "[+] Binário disponível em: $binPath" -ForegroundColor Green
} finally {
    Pop-Location
}
