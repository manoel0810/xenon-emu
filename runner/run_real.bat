@echo off
setlocal enabledelayedexpansion

echo ========================================================
echo   [Xenon-Emu] Inicializacao para Teste Real do Host
echo ========================================================

cd /d "%~dp0\.."
set REPO_DIR=%CD%
cd ..
set ROOT_DIR=%CD%

rem Atalho opcional no 1o argumento: run_real.bat wgpu | run_real.bat sw
if /i "%~1"=="wgpu" (
    set XENON_GPU=wgpu
    shift
) else if /i "%~1"=="sw" (
    set XENON_GPU=sw
    shift
)

set EXE=%REPO_DIR%\target\release\xenon-emu.exe
if not exist "%EXE%" (
    echo [!] Executavel nao encontrado em: %EXE%
    echo [*] Compilando xenon-emu em modo Release primeiro...
    cd /d "%REPO_DIR%"
    cargo build --release -p xenon-emu --bin xenon-emu
    if !ERRORLEVEL! NEQ 0 (
        echo [!] Falha na compilacao!
        pause
        exit /b !ERRORLEVEL!
    )
    cd /d "%ROOT_DIR%"
)

rem Preserva variaveis XENON_* definidas antes da chamada e aplica padroes de teste real
if not defined XENON_HOST set XENON_HOST=real
if not defined XENON_NET_ONLINE set XENON_NET_ONLINE=1
if not defined XENON_HEADLESS set XENON_HEADLESS=0
if not defined XENON_GPU set XENON_GPU=sw
if not defined XENON_GPU_METRICS set XENON_GPU_METRICS=1

echo [*] Configurando ambiente de teste real:
echo     - GPU Backend:           XENON_GPU=%XENON_GPU%
echo     - Host Real (OS-backed): XENON_HOST=%XENON_HOST%
echo     - Rede Real Opt-in:      XENON_NET_ONLINE=%XENON_NET_ONLINE%
echo     - Headless:              XENON_HEADLESS=%XENON_HEADLESS%
echo     - Metricas GPU:          XENON_GPU_METRICS=%XENON_GPU_METRICS%
if defined XENON_SKIP_BOOTANIM echo     - Skip BootAnim:         XENON_SKIP_BOOTANIM=%XENON_SKIP_BOOTANIM%
if defined XENON_SLICE echo     - Slice CPU/frame:       XENON_SLICE=%XENON_SLICE%
if defined XENON_MAX_FRAMES echo     - Max Frames:            XENON_MAX_FRAMES=%XENON_MAX_FRAMES%
if defined XENON_CAPTURE_DIR echo     - Captura Dir:           XENON_CAPTURE_DIR=%XENON_CAPTURE_DIR%
if defined XENON_CAPTURE_FILE echo     - Captura Arquivo:       XENON_CAPTURE_FILE=%XENON_CAPTURE_FILE%
if defined XENON_CAPTURE_EVERY echo     - Captura a cada swap:   XENON_CAPTURE_EVERY=%XENON_CAPTURE_EVERY%
if defined XENON_CAPTURE_FRAMES echo     - Captura frames:        XENON_CAPTURE_FRAMES=%XENON_CAPTURE_FRAMES%

echo.
echo [*] Executando xenon-emu a partir de: %ROOT_DIR%
echo ========================================================
"%EXE%" %*

if %ERRORLEVEL% NEQ 0 (
    echo.
    echo [!] O emulador encerrou com codigo de saida: %ERRORLEVEL%
) else (
    echo.
    echo [+] Execucao finalizada normalmente.
)
pause
