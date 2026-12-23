# Xenon-Emu: Scripts de Compilação e Teste Real

Esta pasta dedicada contém os scripts para compilar e executar o emulador em **modo de teste real** com todos os subsistemas de host conectados ao sistema operacional.

---

## Conteúdo da Pasta

| Arquivo | Descrição |
|---|---|
| `build.bat` | Compila o binário `xenon-emu` em Release (ou `build.bat debug` / `build.bat all` para o workspace inteiro). |
| `build.ps1` | Script PowerShell para compilar `xenon-emu` (`-Profile Release\|Debug`, `-Workspace`). |
| `run_real.bat` | Executa o emulador preservando variáveis `XENON_*` pré-definidas (atalho: `run_real.bat wgpu` ou `run_real.bat sw`). |
| `run_real.ps1` | Script PowerShell completo com seleção de GPU (`-Gpu wgpu\|sw`), captura PNG/BMP, métricas GPU, slice/max frames e modo headless. |

---

> **Atenção:** `run_real.bat`/`run_real.ps1` ligam por padrão o host real (`XENON_HOST=real`: sistema de arquivos e relógio do PC) e a **rede real** (`XENON_NET_ONLINE=1`: sockets TCP/UDP e DNS do PC acessíveis ao guest). Use `-Offline` no `run_real.ps1` (ou `set XENON_HOST=offline` / `set XENON_NET_ONLINE=0` antes do `.bat`) para manter offline. O `run_real.ps1` também encerra processos `*xenon*` residuais antes de iniciar.

## Variáveis de Ambiente e Parâmetros Suportados

| Parâmetro (`run_real.ps1`) | Variável de Ambiente | Padrão | Descrição |
|---|---|---|---|
| `-Gpu wgpu\|sw` | `XENON_GPU` | `sw` | Seleciona backend GPU acelerado (`wgpu`) ou oráculo em CPU (`sw`). |
| `-Headless` | `XENON_HEADLESS` | `0` | Executa sem janela do SO (ideal para benchmarks e captura automatizada). |
| `-SkipBootAnim` | `XENON_SKIP_BOOTANIM` | *(unset)* | Pula a animação de boot e inicia direto na dashboard. |
| `-Slice <n>` | `XENON_SLICE` | `25000` | Instruções guest por thread/frame (ex.: `250000` acelera o boot da Metro Dashboard). |
| `-MaxFrames <n>` | `XENON_MAX_FRAMES` | *(unset)* | Encerra o loop de forma limpa após `n` frames. |
| `-CaptureDir <dir>` | `XENON_CAPTURE_DIR` | *(unset)* | Pasta de saída para capturas PNG do backend ativo (1º swap, periódicas e frame final). |
| `-CaptureFile <path>` | `XENON_CAPTURE_FILE` | *(unset)* | Salva apenas o frame final em `.png` ou `.bmp`. |
| `-CaptureEvery <n>` | `XENON_CAPTURE_EVERY` | `0` | Captura 1 PNG a cada `n` `XE_SWAP`s dentro de `XENON_CAPTURE_DIR`. |
| `-CaptureFrames "100,500"` | `XENON_CAPTURE_FRAMES` | *(unset)* | Captura frames específicos dentro de `XENON_CAPTURE_DIR`. |
| `-GpuMetrics` | `XENON_GPU_METRICS` | `1` (bat / com captura) | Imprime resumo de métricas da GPU (FPS, draws, copies, swaps, cache de shaders/PSOs, tempos e erros de validação). |
| `-Offline` | `XENON_HOST=offline`, `XENON_NET_ONLINE=0` | `real` / `1` | Desliga host/rede reais. |
| `-KeepEnv` | *(todos `XENON_*`)* | `false` | Mantém variáveis `XENON_*` já exportadas no shell em vez de limpá-las. |
| `-ExtraEnv "K=V",...` | qualquer `XENON_*` | `@()` | Injeta variáveis extras (ex.: `XENON_DRAW_LOG=1`, `XENON_PM4_LOG=1`). |

### Exemplos Rápidos

```powershell
# Janela interativa com GPU wgpu (pressione F12 para capturar PNG):
.\runner\run_real.ps1 -Gpu wgpu -SkipBootAnim -Slice 250000 -GpuMetrics

# Benchmark headless 1500 frames com captura de PNGs e métricas:
.\runner\run_real.ps1 -Gpu wgpu -Headless -SkipBootAnim -Slice 250000 -MaxFrames 1500 `
    -CaptureDir "$env:TEMP\xenon_captures" -CaptureEvery 100 -GpuMetrics
```

```bat
:: Via Batch (CMD) com wgpu e captura:
set XENON_SKIP_BOOTANIM=1
set XENON_SLICE=250000
set XENON_CAPTURE_DIR=%TEMP%\xenon_captures
runner\run_real.bat wgpu
```

## Ambiente Configurado no Teste Real

Ao executar `run_real.bat` ou `run_real.ps1`, as seguintes configurações de hardware/host são ativadas:

1. **Host Real (`XENON_HOST=real`):**
   - Utiliza o backend `HostReal` ([src/host/real.rs](file:///d:/XBOX%20360%20-%20Firmeware%20Emulator/xenon-emu/src/host/real.rs)).
   - Sistema de arquivos real ancorado no host.
   - Relógio de alta precisão sincronizado com o sistema operacional do PC.
2. **Rede Real Opt-in (`XENON_NET_ONLINE=1`):**
   - Ativação de sockets TCP e UDP reais via `std::net`.
   - Resolução de nomes DNS do host.
   - Detecção automática de IP local ativo via routing do SO.
3. **Interface Gráfica HD e Áudio:**
   - Janela de apresentação interativa 1280x720 HD @ 60 FPS (sem headless).
   - Buffer e processamento de áudio PCM / XAudio.
4. **Entrada Interativa e Gamepad:**
   - Mesclagem transparente de teclado host e gamepad físico XInput (Xbox 360 / Xbox One / Series).

---

## Mapeamento de Teclas (Janela do Emulador)

| Ação Xbox 360 | Teclado do Host |
|---|---|
| D-Pad / Analógico Esquerdo | **WASD** ou **Setas direcionais** |
| Botão (A) | **Espaço** ou **Enter** |
| Botão (B) / Cancelar | **Esc** ou **Backspace** |
| Botões (X) / (Y) | **X** / **Y** |
| Bumpers (LB / RB) | **Q** / **E** |
| Gatilhos (LT / RT) | **Z** / **V** |
| Botão Start | **F1** ou **Home** |
| Botão Back | **F2**, **Tab** ou **Delete** |
| Analógicos L3 / R3 | **Shift Esquerdo** / **Shift Direito** |
| Alternar Buffers (Guest vs Dump) | **B** |
| Alternar Cenas XUI | **1**, **2**, **3**, **4** |
| Capturar Screenshot PNG (`wgpu`) | **F12** |
| Fechar Janela com Segurança | **Shift + ESC** ou clique no **[X]** |
