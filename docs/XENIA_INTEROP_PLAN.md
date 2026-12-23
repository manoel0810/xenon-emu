# Plano Arquitetural e Roadmap — Branch `Xenia-interop`

Documento de estratégia técnica para evoluir o `xenon-emu` na branch `Xenia-interop` rumo à performance do modelo Xenia/Canary, corrigir a renderização de fontes/strings na Metro Dashboard (17559) e consolidar a ponte de hardware HLE (`xe-host`) com o sistema operacional real.

---

## 1. Diagnóstico Técnico do Estado Atual

Com base na auditoria do código-fonte e nas medições até a Atualização 45 do `HANDOFF.md`:

### 1.1 Onde está o gargalo de performance (CPU vs. GPU)
- **GPU em Software (~80% do tempo total):** Nos 1500 frames até o Hub da Metro Dash (`XENON_SLICE=250000`), a CPU emulada leva ~8,1 s para executar ~850 milhões de instruções (~105 MIPS com a *page table* de 4 KB em `src/memory/bus.rs`), enquanto o rasterizador em software (`src/gpu/rasterizer.rs` + `src/gpu/shader_interp.rs`) consome **~25 a 38 s** sombreando ~990 milhões de pixels na CPU.
- **Recompilação redundante e criação de threads por draw:**
  - `XenosGpu::draw` (`src/gpu/xenos.rs`) recompila `CompiledShader` e `BatchShader` a cada draw call (> 6.000 vezes até o hub).
  - `rasterize_triangle` (`src/gpu/rasterizer.rs`) invoca `std::thread::scope` a cada triângulo grande, criando e destruindo threads do sistema operacional repetidamente.
- **Overhead do Interpretador PowerPC:**
  - `ppc_mask32` e `ppc_mask64` (`src/cpu/interpreter.rs`) calculam máscaras de bits com laços de 32 e 64 iterações em tempo de execução a cada instrução de rotação (`rlwinm`, `rlwimi`, `rldicl`, `rldicr`, etc.).
  - Cada instrução sofre dispatch individual (`match opcode` / `match xo`) e extração de campos de bits em tempo real, sem cache de instruções pré-decodificadas (*Decoded Instruction Cache* / *Basic Blocks*).

### 1.2 Causa Raiz do Problema na Renderização de Strings / Fontes
1. **Formatos de Textura Comprimidos/Empacotados Ausentes (`src/gpu/texture.rs`):**
   - `GpuTextureSampler::sample_texel` atualmente decodifica apenas **3 formatos**:
     - `6` (`k_8_8_8_8`)
     - `2` (`k_8`)
     - `25` (`k_16_16`)
   - Qualquer outro formato cai no braço `other => [1.0, 1.0, 1.0, 1.0]` (**branco opaco**) e registra um aviso em `UNSUPPORTED_FORMATS`.
   - O subsistema de fontes e UI da XUI (`XenonJKLatin.xtt` + `.xttp1`) utiliza texturas em formatos comprimidos/empacotados (como **DXT1 (`18`), DXT2/3 (`19`), DXT4/5 (`20`), DXN (`49`), CTX1 (`59`), `k_4_4_4_4` (`4`), `k_8_8` (`7`)**) ou parâmetros específicos de canal/alfa/gamma no `tfetch`. Quando o sampler retorna `[1.0, 1.0, 1.0, 1.0]` para o atlas de glifos (inclusive `alpha = 1.0`), cada glifo vira um bloco branco sólido ou corrompe a máscara de alfa do texto.
2. **Fluxo de Leitura Parcial e Mapeamento de Fontes no VFS (`src/kernel/xboxkrnl/nt.rs` e `src/kernel/xam/misc.rs`):**
   - O motor de fontes da Dash abre `file://media:/XenonJKLatin.xtt` e `file://media:/XenonJKLatin.xttp1` e realiza leituras posicionadas (`NtReadFile` com `ByteOffset`, `SetFilePointer`, `NtQueryInformationFile`, `NtQueryVolumeInformationFile`). Qualquer falha silenciosa na resolução do caminho, busca de offset ou leitura parcial impede a descompressão dos glifos pelo XUI.

### 1.3 Lacunas na Ponte de Hardware com o Host (`xe-host` & HLE)
- **Rede (`src/kernel/xam/net.rs`):** `NetDll_socket` (`0x0003`) chama `self.host.net().socket(...)`, ignora o `sock_id` retornado pelo host e retorna um handle `0xF800...` da `ObjectTable`. Nas chamadas seguintes (`bind`, `connect`, `send`, `recv`), o guest passa `0xF800...` e o `RealNet` não encontra o socket (esperava `1, 2, ...`).
- **Armazenamento e USB (`src/kernel/xam/content.rs` e `src/kernel/xboxkrnl/nt.rs`):** `NtCreateFile`/`NtReadFile` ainda usam `self.vfs_files` (um `HashMap<String, Vec<u8>>` legado) em vez de operar diretamente nos dispositivos `VfsDevice` montados (`hdd0:`, `usb0:`, `flash:`). Além disso, `XamContentCreateDeviceEnumerator` e `XamEnumerate` (`0x0250`) retornam `STATUS_NO_MORE_FILES` estático.

---

## 2. Roadmap Estratégico em 4 Fases

```mermaid
flowchart LR
    P1["Fase 1: Strings, Fontes & Texturas Xenos"] --> P2["Fase 2: Performance CPU (LUTs + Decoded Cache)"]
    P2 --> P3["Fase 3: Performance GPU (Shader Cache, Thread Pool & wgpu)"]
    P3 --> P4["Fase 4: Drivers HLE & Host Interop (Storage, USB, Net, Audio)"]
```

---

### Fase 1: Correção da Renderização de Strings, Fontes e Texturas Xenos (Prioridade Imediata)

**Objetivo:** Renderizar todos os textos, títulos de abas, botões e glifos da Metro Dashboard 17559 com fidelidade ao console real.

1. **Diagnóstico e Rastreamento do Pipeline de Texto da XUI:**
   - Capturar logs de execução no frame 1500 (Hub da Dash) verificando:
     - Quais formatos de textura disparam `[TEXTURE] format X is not decoded yet` em `src/gpu/texture.rs`.
     - Como os arquivos `XenonJKLatin.xtt`, `XenonJKLatin.xttp1` e `strings.xus` são abertos e lidos pelo guest (`NtOpenFile`, `NtCreateFile`, `NtReadFile`, `NtQueryInformationFile`).
     - Quais pixel shaders e fetch constants (`TextureFetchConstant`) são usados nos draws de texto (`XENON_DRAW_LOG` / `XENON_SHADER_DISASM`).
2. **Implementação dos Decodificadores de Textura Xenos (baseado em `texture_util.cc` / `texture_conversion.cc` do Xenia Canary):**
   - **Formatos Comprimidos em Blocos 4×4 (BC1/BC2/BC3/BC5/CTX1):**
     - `k_DXT1` (`18`): blocos de 8 bytes (`log2_bpp = 3`), 2 cores RGB565 (`c0`, `c1`) + tabela de 2 bits por texel (4×4).
     - `k_DXT2_3` (`19`): blocos de 16 bytes (`log2_bpp = 4`), 8 bytes de alfa explícito (4 bits por texel) + 8 bytes de cor DXT1.
     - `k_DXT4_5` (`20`): blocos de 16 bytes (`log2_bpp = 4`), 8 bytes de alfa interpolado (2 endpoints de 8 bits + índices de 3 bits por texel) + 8 bytes de cor DXT1.
     - `k_DXN` (`49`, BC5 / ATI2N): blocos de 16 bytes (`log2_bpp = 4`), dois canais de 8 bits interpolados (R e G).
     - `k_CTX1` (`59`): blocos de 8 bytes (`log2_bpp = 3`), endpoints R8G8 + índices de 2 bits.
     - **Atenção ao Tiling e Endianness de Blocos no Xenos:** Para texturas comprimidas em blocos 4×4, as coordenadas passadas ao `tiled_offset_2d` são em unidades de **blocos** (`block_x = x >> 2`, `block_y = y >> 2`), o pitch em blocos é `pitch_texels(width) >> 2` (alinhado a 32 blocos no macro-tile), e cada `u32` lido do bloco passa por `guest_endian_swap(word, constant.endianness())` (normalmente `k8in16`, trocando os half-words de 16 bits!).
   - **Formatos Empacotados de UI e Glifos:**
     - `k_4_4_4_4` (`4`, 16 bpp), `k_1_5_5_5` (`3`, 16 bpp), `k_5_6_5` (`5`, 16 bpp), `k_8_8` (`7`, 16 bpp), `k_8_A` (`10`), `k_8_B` (`11`), `k_16` (`24`).
   - **Degamma (`TextureSign::kGamma = 3`):**
     - Implementar a curva piecewise-linear de sRGB/gamma do Xenos conforme `spirv_shader_translator_fetch.cc` do Xenia.
3. **Verificação de Integridade do Carregamento da Fonte `.xtt` / `.xttp1`:**
   - Garantir que todas as chamadas de arquivo e memória usadas pelo decodificador de fontes XUI (incluindo `NtQueryInformationFile`, `NtSetInformationFile`, `NtQueryVolumeInformationFile` e `ReadFile`/`SetFilePointer`) retornem dados exatos.

---

### Fase 2: Otimização de Performance da CPU PowerPC

**Objetivo:** Elevar substancialmente a taxa de MIPS do emulador mantendo compatibilidade total com o modelo determinístico.

1. **Tabelas Lookup (`const` LUTs) para `ppc_mask32` e `ppc_mask64`:**
   - Pré-computar em tempo de compilação `PPC_MASK32: [[u32; 32]; 32]` e `PPC_MASK64: [[u64; 64]; 64]`, transformando `ppc_mask32(mb, me)` e `ppc_mask64(mb, me)` em acessos $O(1)$ diretos à tabela.
2. **Cache de Instruções Pré-Decodificadas por Página (Decoded Instruction Cache):**
   - Criar páginas espelho de instruções decodificadas associadas à `page_table` de 4 KB (`src/memory/bus.rs`).
   - Cada instrução PPC de 32 bits é decodificada uma única vez em um formato intermediário compacto (ponteiro de função / enum plano + operandos já extraídos) e invalidada apenas se a página sofrer escrita.
3. **Execução em Basic Blocks (Super-instruções):**
   - Executar sequências lineares de instruções dentro do mesmo bloco básico até encontrar uma instrução de desvio/syscall, atualizando `pc`, `step_count` e `timebase` em lote ao final do bloco.

---

### Fase 3: Otimização de Performance da GPU Xenos

**Objetivo:** Reduzir drasticamente os 80% de tempo de frame gastos na rasterização.

1. **Cache de Shaders Compilados (`CompiledShader` / `BatchShader`):**
   - Cachear a estrutura decodificada do microcódigo por hash (`shader_hash`), evitando re-parsear o controle de fluxo e as instruções ALU nos > 6.000 draws do Hub.
2. **Pool de Threads Persistente no Rasterizador:**
   - Substituir a criação efêmera de threads em `std::thread::scope` por um pool de workers persistentes sincronizados por barreira atômica leve.
3. **Backend Gráfico Acelerado por Hardware Host (`wgpu` / SPIR-V / WGSL):**
   - Seguindo o modelo do Xenia (`spirv_shader_translator.cc`), traduzir o microcódigo Xenos decodificado em `src/gpu/ucode.rs` para shaders nativos da GPU do PC (`wgpu`), mantendo o rasterizador em CPU como referência (*golden oracle*) para testes automatizados.

---

### Fase 4: Interceptação Completa de Hardware para o Host (`xe-host` & HLE)

**Objetivo:** Conectar todas as funcionalidades da Dash (Armazenamento, USB, Rede, Áudio, Perfis) ao hardware real do PC através da camada `src/host/`.

1. **Armazenamento Real e Dispositivos USB (`HostStorage` + VFS + `xam_content.rs`):**
   - Montar diretórios reais do host para `hdd0:`, `usb0:` / `mass0:` e `flash:`.
   - Implementar `XamContentCreateDeviceEnumerator` (`0x025E`), `XamContentGetDeviceData` (`0x0263`), `XamContentGetDeviceState` (`0x0264`) e `XamEnumerate` (`0x0250`) baseados em `xam_content_device.cc` do Xenia.
   - Implementar `NtQueryDirectoryFile` (`0x00E6`) e `NtQueryVolumeInformationFile` (`0x00EF`) com tamanho livre/total real do diretório do host.
2. **Rede Completa (`HostNet` + `xam_net.rs`):**
   - Corrigir a tabela de mapeamento `guest_socket_handle <-> host_socket_id` em `src/kernel/xam/net.rs`.
   - Portar `NetDll_select`, `NetDll_ioctlsocket`, `NetDll_setsockopt`, `NetDll_getsockname`, `NetDll_sendto`, `NetDll_recvfrom` e `NetDll_DnsLookup` (`xsocket.cc` / `xam_net.cc` do Xenia).
   - Retornar o IP local real do host em `NetDll_XNetGetTitleXnAddr` (`0x0049`) quando `XENON_NET_ONLINE=1`.
3. **Áudio em Tempo Real (`HostAudio`):**
   - Adicionar thread de reprodução de áudio no host (WASAPI) consumindo `HostAudio::drain_pcm` e disparando os callbacks registrados via `XAudioRegisterRenderDriverClient` na cadência de 256 amostras por canal.
4. **Persistência de Configurações (`XConfig` e Perfis):**
   - Salvar e carregar os blocos do `XConfig` (`src/kernel/xconfig.rs`) e configurações de perfil do usuário em disco no host.

