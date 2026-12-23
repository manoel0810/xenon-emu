# Auditoria Arquitetural, Padronização de Testes e Plano de Migração da GPU (Estilo Xenia)

> **Escopo e alinhamento:** Este documento consolida a auditoria somente-leitura do repositório `xenon-emu` (nenhum código-fonte foi alterado nesta etapa) e define um plano técnico acionável para refatoração, padronização de testes e migração da GPU.
>
> **Alinhamento documental:**
> - `Cargo.toml` e `tools/Cargo.toml`: workspace com `default-members = [".", "tools"]` (`xenon-emu` + `xenon-tools`), sem crates de GPU acelerada ainda (`minifb = "0.29.0"`, `image = "0.25.10"`).
> - `runner/README.md`: documenta os scripts de teste real (`XENON_HOST=real` + `XENON_NET_ONLINE=1`). **Observação:** não existe `README.md` na raiz do repositório `xenon-emu/`.
> - `docs/RESTRUCTURING_PLAN.md`: respeita as regras de execução (separar refactor mecânico de mudança de comportamento, validar com `scripts/build_ref.ps1`, `cmp_diag.ps1` e `trapscan.ps1`).
> - `docs/BASELINE.md`: baseline de referência (400 frames iniciais / 3000 frames com `dash.xex` 17559 e `console_flash`).
> - `docs/HANDOFF.md`: atualizado até a **Atualização 45** (pixel shader em lotes de 16 pixels e fast paths de blend).
> - `docs/XENIA_INTEROP_PLAN.md`: diagnóstico de desempenho da GPU em software (~80% do frame time) e prioridade de formatos DXT/BCn/empacotados para fontes e UI.
> - `docs/THIRD_PARTY.md`: política fechada de **Estratégia A** (portar para Rust idiomático usando Xenia Canary — commit fixado `451f915566d57436555c6eb4ee77bb4717eb01de`, branch `canary_experimental` — como especificação) + **Estratégia B pontual** (FFI C/C++ isolado em `vendor/` somente quando justificado). **Proibido:** fork do Xenia ou embutir seu runtime. Todo arquivo derivado exige cabeçalho de atribuição BSD 3-Clause e registro em `docs/THIRD_PARTY.md`; **nenhum** dado proprietário do console (`dash.xex`, NAND, chaves, `.xzp`/`.xur`/`.xtt`, dumps) pode ser versionado no repositório.

---

## 1. Resumo Executivo

### Fotografia quantitativa do repositório

| Dimensão | Estado Atual (verificado) |
|---|---|
| Código em `src/` | **102 arquivos `.rs`** (`src/gpu/` 19 arq. / 9.730 LOC; `src/cpu/` 13 arq. / 3.782 LOC; `src/memory/` 2 arq. / 520 LOC; `src/loader/` 7 arq. / 1.468 LOC; `src/crypto/` 2 arq. / 64 LOC; restante em `kernel/`, `app/`, `host/`, `diag/`, `ui/`). |
| Ferramentas em `tools/src/bin/` | **41 binários** (4.907 LOC), incluídos em `default-members` (compilados em todo `cargo build`/`test` sem `-p`). Apenas 3/41 aceitam argumentos CLI. |
| Testes automatizados | **192 funções `#[test]` em 47 arquivos** (185 na lib `xenon-emu`: 180 passando e 5 `#[ignore]`; 5 em `src/app/threads.rs` apenas no binário; 2 em `tools/src/bin/unpack_xex.rs`). **0 testes** em `tests/` (diretório ausente). **56 de 102 arquivos de `src/`** não têm nenhum teste. |
| Qualidade estática & CI | **194 warnings no `cargo clippy --lib --bin xenon-emu`** (69 `collapsible_if`, 26 `needless_range_loop`, 11 `unnecessary_cast`, 8 `chunks_exact_to_as_chunks`, 8 `new_without_default`, 7 `too_many_arguments`, 7 `manual_range_contains`, 7 `identity_op`, etc.). **313 `println!`** em `src/`. Ausentes: `README.md` na raiz, `rustfmt.toml`, `clippy.toml`, `.cargo/config.toml` e `.github/`. |
| Desempenho da GPU | Rasterização em software + interpretação de shaders consomem **~80% do tempo** (`HANDOFF.md` Atualizações 35–45 e `XENIA_INTEROP_PLAN.md`): 1.500 frames levam **33,4 s** headless / **49,4 s** com janela (vs ~8–10 s com `XENON_RASTER=0`); 3.000 frames levam **52–118 s** (vs 9–10 s sem rasterização). Em 1.500 frames são **~990 M pixels** sombreados, com **72%** do tempo dentro do pixel shader interpretado (`shader_interp.rs`). |

### Top 5 gargalos arquiteturais e prioridades imediatas

| # | Gargalo / Risco | Impacto | Ação Prioritária |
|---|---|---|---|
| 1 | **`src/gpu/display.rs` (1.902 L) + acoplamento do CP em `src/gpu/xenos.rs` (906 L)** — God object de apresentação com `unsafe` potencialmente UB (`from_raw_parts` sem garantia de alinhamento), corrupção de pixels pretos, recompilação de shaders a cada draw e `last_swap` ignorado. | **Crítico** | Extrair trait `GpuBackend`, separar `SoftwareBackend` (oráculo) em `src/gpu/sw/`, adicionar cache de shaders por `shader_hash` e substituir `display.rs` por presenter `winit` + `wgpu`. |
| 2 | **Bugs reais de correção em `MemoryBus`, `NetDll_socket` e `XamUserGetSigninInfo`** — acesso não-`u32` ao MMIO `0x7FC8_xxxx` corrompe `page_table` (bypass permanente de MMIO); leituras multi-byte cruzando chunk de 64 KB vazam para RAM adjacente; `NetDll_socket` descarta o ID do host; `user_signed_in(0xFF)` torna ramo morto. | **Crítico** | Corrigir esses bugs pontuais (P0) e cobrir imediatamente com testes unitários herméticos antes de grandes refactors. |
| 3 | **Tripla camada de VFS, `KernelDispatcher` god struct (44 campos `pub`) e `OfflineStorage` com perda de escrita** — `HostStorage` nunca é chamado; `register_vfs_file` clona até 9 cópias; `app` e `ui` vivem apenas no binário (`src/main.rs`), impedindo testes de integração. | **Crítico** | Unificar VFS em `VirtualFileSystem` + ligar `HostStorage`, restringir visibilidade, expor API de sessão em `src/lib.rs` e injetar `DiagConfig`. |
| 4 | **Pipeline de GPU em CPU sem tradutor para GPU host e com apenas 3 formatos de textura** — `shader_interp.rs` recompila e interpreta por CPU; `texture.rs` suporta apenas `k_8_8_8_8`, `k_8` e `k_16_16` (fontes/UI saem brancas em outros formatos). | **Alto** | Executar o roadmap GPU Fases 0 → 4: abstração `GpuBackend` → `wgpu` swapchain → tradutor `ucode.rs` → IR → WGSL → `TextureCache`/BCn + `RenderTargetCache`/resolve em compute. |
| 5 | **Baixa cobertura de CPU/Loaders/App, 5 testes ad-hoc em `tools/` e scripts duplicados** — `ops/vmx.rs`, `altivec.rs`, `ops/float.rs`, `ops/branch.rs`, `pe.rs`, `xur.rs`, `xzp.rs`, `xus.rs`, `crypto/` e `frame_loop.rs` têm 0 testes; 41 binários compilados por padrão em `tools/`. | **Médio** | Remover `"tools"` de `default-members`, criar `tests/` com `HostOffline` + microsserviços PPC sintéticos, migrar `test_*.rs` ad-hoc e configurar `rustfmt`/`clippy`. |

---

## 2. Auditoria de Organização de Módulos, Structs/Traits e Manutenibilidade

### 2.1 Mapa de arquivos monolíticos e acoplamento

*(Contagens físicas exatas de linhas verificadas no repositório.)*

| Arquivo | Linhas | Principais responsabilidades misturadas / problemas centrais |
|---|---:|---|
| `src/gpu/display.rs` | 1.902 | God object com 7 responsabilidades: janela `minifb`, input/XInput (`GamepadManager`), `resolve_path`, 2 algoritmos de untile duplicando `texture.rs` (~14,7 MB em LUTs), export BMP, animação de boot procedural (290 L), UI Blades legada (472 L) e viewer XUI direto (164 L). |
| `src/gpu/shader_interp.rs` | 1.670 | Interpretador escalar completo + `CompiledShader` + `BatchShader` (16 lanes). Muito bem testado (17 testes, 2 `#[ignore]`), ideal como oráculo, mas duplica parsing/CF com `ucode_disasm.rs`. |
| `src/cpu/ops/int.rs` | 938 | `exec_int_x31` tem **612 linhas** (um `match xo` de 608 L) e `exec_int` tem **269 linhas**. Apenas 2 testes. |
| `src/kernel/strings.rs` | 907 | Motor `printf` MSVC completo (`format_core` 207 L, `conversion` 95 L com `#[allow(clippy::too_many_arguments)]`) + funções `RtlUnicodeToMultiByteN`/`RtlMultiByteToUnicodeN` anexadas ao fim. |
| `src/gpu/xenos.rs` | 906 | Mistura Command Processor (ring, IBs aninhados, `WAIT_REG_MEM`, fences, writeback, endianness) com backend de renderização em software (`Edram`, `color_buffer` morto, `CompiledShader::compile` sem cache). `execute_packet` tem **280 linhas**. |
| `src/gpu/edram.rs` | 885 | Modelo de tiles de 10 MiB (2048×80×16) + estado de renderização + blend/depth/stencil + resolve multi-thread. Só suporta `k_8_8_8_8` e `D24S8`. |
| `src/loader/xex.rs` | 789 | Mistura 5 responsabilidades: parser de cabeçalho XEX2, criptografia AES/SHA-1 (com `unsafe` eliminável), descompressão (raw/basic/LZX), 27 `println!` (`print_summary` etc.) e patching de thunks PPC acoplado a `MemoryBus`. Contém **byte NUL literal `0x00`** na linha 127. |
| `src/kernel/objects.rs` | 746 | Mistura `ObjectTable` (handles), primitivas de sincronização em memória guest (Event, Semaphore, Mutant, CriticalSection) e layout/ciclo de vida de `KTHREAD`. |
| `src/kernel/xboxkrnl/nt.rs` | 716 | `KernelDispatcher::xboxkrnl_nt` é um **único `match` de 657 linhas** (L21–677) misturando memória virtual, objetos, VFS, esperas e `Ob*`. Apenas 1 teste. |
| `src/cpu/ops/vmx.rs` | 713 | `exec_vmx` (487 L) + `exec_vmx_x31` (183 L). Duplica helpers e semântica com `src/cpu/altivec.rs`, duplica load/store entre op4 e op31 e duplica `vsro128`. **0 testes.** |
| `src/host/real.rs` | 704 | Agrega 6 backends distintos de SO (`RealNet`, `RealStorage`, `RealTime`, `RealInput` com FFI XInput Win32, `RealAudio` stub, `RealProfile`) em um único arquivo. |
| `src/cpu/ops/loadstore.rs` | 656 | `exec_loadstore` (282 L) + `exec_loadstore_x31` (257 L). Apenas 5 testes. |
| `src/gpu/texture.rs` | 605 | Mistura `tiled_offset_2d` + `GpuTextureSampler` (3 formatos) com `Texture`/`TextureAtlas` legados de UI contendo **caminho absoluto do desenvolvedor** (L443). |
| `src/kernel/vfs.rs` | 600 | `VirtualFileSystem` + devices (`MemoryDevice`, `HostDirectoryDevice`, `StfsDevice`), coexistindo com `vfs_files`/`vfs_handles` legados em `dispatcher.rs`. |
| `src/kernel/xam/misc.rs` | 573 | `KernelDispatcher::xam_misc` é um **`match` catch-all de 414 linhas** (L20–433) misturando NUI, pacotes, XDF, avatares, fontes, Win32 file/time I/O e stubs. |
| `src/kernel/dispatcher.rs` | 533 | God struct `KernelDispatcher` com **44 campos, TODOS `pub`**, acoplada diretamente a `diag::config()` e montando `console_flash` do CWD no `new()`. |
| `src/memory/bus.rs` | 518 | Mistura RAM/SRAM/page table com `gpu_regs`, `cp_rb_wptr`, `timebase`, campos de diagnóstico/watchpoint, `diag::config()` e `println!`. |
| `src/app/frame_loop.rs` | 453 | Função única `run()` de **441 linhas** (L13–453) misturando scheduler, execução CPU, dispatch de syscalls, DPC/DllMain, watchdog/profiler/hooks, CP da GPU, dumps BMP hardcoded e `GpuDisplay`. |
| `src/app/threads.rs` | 452 | Mistura primitivas genéricas de thread/KPCR/stack/trampolines com 6 entry points hardcoded do dashboard Blades legado (L238–341). |
| `src/app/legacy.rs` | 395 | `run_init_phases` (386 L) com 5 loops copy-pasted para o caminho `!is_metro` (Blades 4532), divergente de `frame_loop.rs`. |

---

### 2.2 Achados classificados por impacto

#### CRÍTICO

1. **`src/gpu/display.rs` (1.902 L) — God Object, UB em `unsafe` e corrupção de pixels**
   - **Evidência:** L725 e L822 executam `std::slice::from_raw_parts(dump.as_ptr() as *const u32, dump.len() / 4)` sobre `Vec<u8>` (`calibrated_fb`), cujo alinhamento garantido pelo alocador é `1`, não `4` (**UB**).
   - **Contrato incorreto de apresentação:** `src/app/frame_loop.rs` L398–410 passa `kernel.active_frontbuffer()` em vez de `xenos_gpu.last_swap` (que hoje só é lido em `XENON_FB_DUMP`). `render_untiled_guest_buffer` assume 1280×720 fixo, ignora dimensões/formato/pitch escritos por `VdSwap` em `SHADER_CONSTANT_FETCH_00_0` e trata `raw == 0` como "vazio" (substituindo preto real `0x00000000` por `gpu_color_buffer` ou `0x000E141E`).
   - **Duplicação:** reimplementa untiling (`tiled_offset_2d_xenia` L112 e `xg_untile_variant` L128) duplicando `texture::tiled_offset_2d` e pré-aloca duas LUTs de 921.600 entradas (~14,7 MB) em `GpuDisplay::new`.
   - **Direção:** substituir por presenter baseado em `winit` + swapchain `wgpu` dirigido por `XE_SWAP`; mover input/gamepad para `ui/input.rs` ou `host/input.rs`; mover `resolve_path` para utilitário de app; quarentenar/remover UI Blades, viewer XUI e animação de boot procedural.

2. **`src/memory/bus.rs` (518 L) — Bypass permanente de MMIO, vazamento entre chunks e God Object**
   - **Bug de MMIO:** `GPU_MMIO_BASE` (`0x7FC8_0000..0x7FC9_0000`) fica **dentro** de `WINDOW_START..WINDOW_END` (`0x4000_0000..0x9000_0000`), mas apenas `read_u32` (L355) e `write_u32` (L366) verificam `mmio_offset`. Qualquer `write_u8`, `write_u16`, `write_u64` ou `load_bytes` nesse intervalo cai em `translate_address_mut` → `window_addr` (L188–206), aloca um chunk de 64 KB de RAM e sobrescreve a `page_table` com offset de RAM — **desabilitando o MMIO da GPU permanentemente** no caminho rápido `fast_offset`.
   - **Bug cross-chunk / cross-image:** `translate_address` (L222–251) e `translate_address_mut` (L178–220) retornam `&self.ram[off..]` até o fim dos 512 MB em vez de limitar ao fim do chunk de 64 KB ou da imagem mapeada. Um acesso multi-byte cruzando fronteira de página/chunk perde `fast_offset` e lê/grava RAM fisicamente adjacente em silêncio.
   - **Outros riscos:** `read_u32_le` (L392–398) ignora `fast_offset` e `mmio_offset`; `map_image` (L264–281) não valida sobreposição com `WINDOW_START..WINDOW_END`/`GPU_MMIO_BASE` nem overflow de 32 bits (`(base >> PAGE_SHIFT) + i`); `MemoryBus::new()` aloca ~516,5 MB eager a cada instância (inclusive em todo teste unitário); `check_watch` (L145–158) duplica `backchain` (L285–298) verbatim.
   - **Direção:** checar `mmio_offset` e fronteira de chunk em todos os acessos (ou separar o intervalo MMIO fora do `window_addr`), fatiar o retorno de `translate_address(_mut)` no limite real da região, remover `diag::config()`/`println!` do bus e estudar alocação sob demanda para testes.

3. **`src/gpu/xenos.rs` (906 L) — Command Processor acoplado ao rasterizador em software e zero cache de shaders**
   - **Evidência:** `XenosGpu` possui diretamente `pub edram: Edram` e `pub color_buffer: Vec<u32>` (buffer legado não escrito pelo pipeline real). `execute_packet` tem 280 linhas (L299–579). Em `draw()` (L247–250), `CompiledShader::compile` roda para VS e PS **em todo draw call** (mais de 6.000 recompilações até o Hub segundo `XENIA_INTEROP_PLAN.md`).
   - **Lacunas e duplicação:** `WAIT_REG_MEM` (L384–393) e `COND_WRITE` (L447–450) duplicam a comparação de 8 modos; `PM4_INVALIDATE_STATE`, `PM4_VIZ_QUERY`, `PM4_EVENT_WRITE_EXT`, `PM4_EVENT_WRITE_ZPD`, `PM4_SET_STATE`, `PM4_SET_SHADER_BASES`, `PM4_COND_EXEC`, `PM4_WAIT_REG_EQ`/`GTE`, `PM4_MEM_WRITE_CNTR` e `PM4_IM_STORE` são no-ops; `shader_exec::draw_indices` não trata índices imediatos (`source_select == 1`); erros de memória em comandos CP são silenciados com `.unwrap_or(0)` / `let _ = ...`.
   - **Direção:** desacoplar o CP via trait `GpuBackend`, adicionar cache de shaders imediatamente e mover `draw_indices` e `DrawInitiator` para módulos não diagnósticos.

4. **`src/kernel/dispatcher.rs` (533 L), `src/kernel/vfs.rs` (600 L), `src/kernel/xam/net.rs` & `src/host/` — God Struct, VFS triplo e bugs reais de host**
   - **God struct:** `KernelDispatcher` (L32–109) expõe **todos os 44 campos como `pub`** (`valloc_bump`, `phys_bump`, `rng_state`, `objects`, `timers`, `io_completions`, `queued_dpcs`, `vfs_files`, `vfs_handles`, `host`, etc.), impedindo a garantia de invariantes.
   - **VFS triplo & `HostStorage` morto:** coexistem `vfs: VirtualFileSystem` (L103), `vfs_files: HashMap<String, Vec<u8>>` (L84) e `vfs_handles: HashMap<u32, VfsFileHandle>` (L101). `register_vfs_file` (L344–366) clona até **9 cópias** do `Vec<u8>` de cada arquivo; `find_vfs_file` (L369–421) faz fallback direto para `std::fs::read("../extracted_xui/...")`. `VfsFileHandle` duplica `MemoryFile` (`vfs.rs:48`) e `OfflineFile` (`host/offline.rs:61`). `host.storage()` **nunca é chamado** em `kernel/` ou `app/`.
   - **Bug de perda de escrita em `OfflineStorage` (`src/host/offline.rs:119-148`):** `open()` clona `Vec<u8>` para dentro de `OfflineFile` sem gravar de volta no mapa ao dropar/flush — qualquer escrita se perde na próxima leitura.
   - **Bug real de rede em `src/kernel/xam/net.rs:47-136`:** `NetDll_socket` (L52–54) descarta o ID retornado por `self.host.net().socket(...)` (`let _ = ...`) e devolve um handle de `ObjectTable` (`slot << 2`: 0, 4, 8...). Depois, `bind`/`connect`/`send`/`recv`/`close_socket` passam esse handle para `RealNet`, que indexa seu `HashMap<u32, RealSocket>` por IDs sequenciais (1, 2, 3...) — **toda operação de socket real falha com `HostErr::NotFound`**.
   - **Isolamento quebrado e divergência temporal:** `KernelDispatcher::new()` (L166) monta `console_flash` do CWD automaticamente se o diretório existir; `bus.timebase` e `OfflineTime` (`AtomicU64` auto-incrementado em 50.000 ticks por leitura em `offline.rs:219-227`) divergem entre `KeQuerySystemTime` (`ke.rs:188-194`) e `GetTickCount`/`QueryPerformanceCounter` (`xam/misc.rs:323-336`).

5. **`src/main.rs` vs `src/lib.rs` & `src/app/boot.rs` — Bloqueio de testes de integração**
   - **Evidência:** `src/lib.rs` (8 L) não expõe `app` nem `ui` (declarados em `src/main.rs`). `boot()` (295 L em `src/app/boot.rs`) exige arquivos externos (`Corona 16mb/CB_A_enc.bin`, `default.xex` — parseado e descartado!, `dash.xex`, `../extracted_xui`) e escaneia/parseia pacotes `XUIZ` duas vezes (L136–156 só para log e L242–254 para o VFS). `frame_loop.rs` exige `GpuDisplay` concreto e grava BMPs hardcoded nos frames 70, 180 e 290 (L396–402).
   - **Abort abrupto na lib:** `src/app/frame_loop.rs:174` e `src/diag/watchdog.rs:30` chamam `std::process::exit(86)` diretamente, impedindo unwinding e testes em processo.

#### ALTO

6. **CPU monolítica e duplicação AltiVec/VMX128 (`src/cpu/`)**
   - `exec_int_x31` (612 L), `exec_vmx` (487 L), `exec_loadstore` (282 L), `exec_int` (269 L), `exec_vx` (258 L).
   - **Duplicação verbatim:** `altivec.rs:10-21` (`w_of`, `set_w`, `f_of`, `set_f`, `round_even`, `fmax`, `fmin`) == `ops/vmx.rs:689-713` (`vw`, `set_vw`, `vf`, `set_vf`, `round_ties_even_f32`, `fmax_ppc`, `fmin_ppc`). Além disso, `altivec.rs` e `ops/vmx.rs` reimplementam `vpk*`, `vcmp*`+CR6, `vslo`/`vsro`, `vsplt*`, `vupk*`, `vrefp`, `vrsqrtefp`, `vexptefp`, `vlogefp`, `vperm`, `vsldoi`, `vsel`, `vmaddfp`, `vnmsubfp`; `ops/vmx.rs` duplica load/store vetorial entre opcode 4 (`op7`, L125–219) e opcode 31 (`xo`, L505–677) e duplica `vsro128` (L319–327 e L467–470).
   - **Dispatch duplicado:** `interpreter.rs:95-116` lista dezenas de opcodes/`xo` em `|` e os `ops/*.rs` re-testam os mesmos números terminando em `unreachable!` (11 sites).
   - **Desperdício em hot path:** `d3d_pack.rs:77,82,89,101,115` aloca `Vec<u32>` no heap (`.collect()`) a cada `vpkd3d128`; `ppc_mask32`/`ppc_mask64` (`interpreter.rs:6-37`) rodam loops de 32/64 iterações em vez de aritmética de bits O(1); `lvx`/`stvx`/`dcbz` fazem loops byte-a-byte via `read_u8`/`write_u8`.
   - **Lacunas semânticas:** `registers.rs` omite `XER[SO]` em CR bit 3 e `update_cr_cmpld` (feito manualmente em `ops/int.rs`); `ops/branch.rs` promete ops CR-lógicas no doc comment mas não implementa nenhuma e duplica avaliação BO/CTR/CR; `ops/float.rs` ignora `Rc=1`, máscara `FM` de `mtfsf` e modo de arredondamento de `fctiw`/`fctid`; `ops/system.rs` copia a lógica `TO` de trap 4 vezes e não trata SPRs `XER` (1) / `VRSAVE` (256).

7. **Kernel monolítico e bugs em exports (`nt.rs`, `xam/misc.rs`, `objects.rs`, `strings.rs`, `xam/user.rs`, `vd.rs`)**
   - `xboxkrnl_nt` (657 L em um `match`), `xam_misc` (414 L em um `match` catch-all), `objects.rs` misturando `ObjectTable` + primitivas + layout de `KTHREAD`.
   - **Bug em `src/kernel/xam/user.rs:179-192`:** `XamUserGetSigninInfo(0xFF)` tem ramo morto — `user_signed_in` (L15–22) retorna `false` para `user_index >= 4`, impedindo o ramo `user_index == 0xFF` em L185.
   - **Duplicação:** `0x020C` (`XamUserGetGamerTag`) e `0x020E` (`XamUserGetName`) em `xam/user.rs` são 100% idênticos; lógica de abrir/ler arquivo VFS é duplicada em `nt.rs`, `xam/misc.rs` e `xam/content.rs`; `vd.rs:41-50` (`VdGetCurrentDisplayInformation`) e `xam/misc.rs:230-241` (`XGetVideoMode`) hardcodam 1280×720@60 ignorando `self.video`; `read_vfs_path` (`kernel/util.rs`) duplica loops de leitura de C-string/`ANSI_STRING` e `GuestMem::read_cstr`; `diag/hooks.rs:7-15` duplica `KernelDispatcher::read_utf16`.

8. **`src/loader/xex.rs` (789 L), `pe.rs` (201 L), `stfs.rs` (144 L) — Fronteiras quebradas e panics em parsing**
   - `xex.rs` contém **byte literal `0x00`** na linha 127 (`*b"shrdres\x00"`), fazendo editores/ferramentas tratarem o arquivo como binário; possui o único `unsafe` da camada loader/CPU/memória (L409–414 em `decrypt_image_payload`, facilmente removível com `chunks_exact_mut(16)`); acopla parser de formato a `MemoryBus` e geração de thunks PowerPC (`setup_imports`); possui 27 `println!`; duplica cópia do payload inteiro na descriptografia; `str_end` em L296 não é truncado em `data.len()` (panic potencial em L300).
   - `pe.rs`: mistura parsing e `load_into_memory` (sem zerar `.bss` quando `virtual_size > raw_data_size`); indexação sem checagem de bounds em L57–61, L93 e L142; truncamento silencioso de exports (`num_names.min(4096)`, `num_functions.min(1024)`).
   - `stfs.rs`: hardcoda offset de file table `0xC000` (1 bloco) e assume blocos contíguos ignorando cadeias de hash para arquivos fragmentados (flag `0x40`).
   - `xur.rs`/`xus.rs`/`xzp.rs`: parsers heurísticos (`xur.rs` gera layout em grade sintética; `xus.rs` trata header binário como UTF-16BE e recomputa `to_lowercase()` em loop; `xzp.rs` duplica decode UTF-16BE).

9. **Papel de `src/app/legacy.rs` (395 L), `frame_loop.rs`, `threads.rs` e acoplamento de `src/diag/`**
   - **Avaliação de `src/app/legacy.rs`:** *não* é código morto para o compilador — é chamado em `src/app/mod.rs:16-18` quando `!b.is_metro` (fallback para `$flash_dash.xex` / Blades build 4532 em `$SystemUpdate/su20076000_00000000`). Porém está **gravemente defasado**: contém 5 loops copy-pasted (Fases 1–5), patch hardcoded em `0x926E95C4`, passa apenas **6 argumentos** (`r3..r8`) em vez de 8 (`r3..r10`), ignora `current_thread`/`current_kthread`/`current_pcr`, `pending_wait`, `pending_dpc_call`, `new_thunks`, `pending_entry_call` e `title_terminated`, relê cada opcode via `dash_cpu.step(bus)` e tem 40 `println!` incondicionais. Deve ser isolado atrás de feature/módulo explícito ou aposentado caso o foco seja apenas Metro 17559.
   - **Acoplamento de `src/diag/` no caminho crítico:** `diag::config()` (`OnceLock` global) é lido dentro do loop por instrução (`frame_loop.rs:170-209`), por syscall (`dispatcher.rs:520`, `watchdog.rs:48` chamando `to_ascii_lowercase().contains("xam")`!), em todo `write_u32` de MMIO (`bus.rs:368`) e em cada draw (`xenos.rs:263`). `diag/profile.rs:20` aloca uma `String` (`thread.to_string()`) **por instrução** quando `pc_profile` está ativo. `diag/watchdog.rs` mantém 9 `static AtomicU64` globais e spawna thread destacada sem shutdown.
   - **Panic potencial em `src/app/threads.rs:29`:** `assert!(n < MAX_DYNAMIC_THREADS)` aborta o emulador após 768 threads criadas (sem reciclagem de TIDs).

10. **Acoplamento diagnóstico e dívida técnica em `src/gpu/`**
    - Caminho absoluto de máquina de desenvolvimento hardcoded em `src/gpu/texture.rs:443` (`D:\XBOX 360 - Firmeware Emulator\extracted_xui\named`).
    - Tipos centrais de produção presos em módulos diagnósticos: `DrawInitiator` (`draw_log.rs`) e `draw_indices` (`shader_exec.rs`).
    - Duplicação de `shader_hash` (FNV-1a idêntico em `draw_log.rs:105` e `shader_log.rs:18`), `tiled_offset_2d` (`texture.rs` vs `display.rs`) e constantes `PA_CL_VTE_CNTL`/`PA_CL_VPORT_*` (`shader_exec.rs` vs `primitive.rs`).
    - Helpers legados de UI 2D (`blend_pixel`, `rasterize_rounded_card` em `rasterizer.rs:261-397`, `Texture`/`TextureAtlas` em `texture.rs:250-523`, `font.rs` 253 L) poluindo `src/gpu/`.
    - `GpuTextureSampler` (`texture.rs:121-169`) decodifica apenas **3 formatos** (`k_8_8_8_8`, `k_8`, `k_16_16`); todo o resto (DXT1/3/5, DXN, CTX1, 4_4_4_4, 1_5_5_5, 5_6_5, 8_8, 8_A, `kGamma`) retorna branco opaco `[1.0; 4]`.

#### MÉDIO

11. **Fronteira `src/` vs `tools/` vs `scripts/` vs `runner/`**
    - `tools/` (41 binários, 4.907 LOC) está em `default-members`, penalizando todo build/teste da raiz. Apenas 3 binários aceitam CLI (`extract_xam_resources`, `ppcdis`, `unpack_xex`); 38 usam caminhos relativos fixos ou IP LAN `192.168.3.6:730`. `gen_exports.rs` hardcoda caminho local `C:/Users/manoe/.gemini/...`.
    - Scripts duplicados em 3 locais: `..\COMPILAR.bat`, `..\RODAR_EMULADOR.bat` (**CWD errado:** executa dentro de `xenon-emu\` enquanto `scripts/` e `runner/` executam no diretório pai!), `runner/{build,run_real}.{bat,ps1}` e `scripts/{build_ref,cmp_diag,iter,time_runs,trapscan}.ps1`. Além disso, `COMPILAR.bat`, `runner/*` e `iter.ps1` rodam `cargo build --release` sem `-p xenon-emu`.
    - Artefatos residuais soltos na raiz de `xenon-emu/`: `run.log` (1,9 MB), `trace_out.txt`, `dash_17559_framebuffer.png`, `xbox360_real_framebuffer.raw`, `target_dbg/` e `target_prof/`.
    - **Consolidação proposta:**
      1. Remover `"tools"` de `default-members` em `Cargo.toml`.
      2. Unificar utilitários reutilizáveis (`ppcdis`, `unpack-xex`, `extract-xam-resources`, `gen-exports`, `xbdm` opcional) em um único binário com subcomandos (`xenon-cli`) + `tools/src/lib.rs` (cliente XBDM compartilhado entre os 6 binários que duplicam TCP `192.168.3.6:730`).
      3. Arquivar/remover probes descartáveis de uma única sessão (`crop_jewel`, `find_jewel`, `inspect_img_header`, `inspect_vect`, `test_image_load`, etc.) e os tracers legados STFS duplicados (`trace_dash`, `trace_dash_execution`).
      4. Consolidar scripts em `scripts/` (PowerShell como fonte única, com wrappers `.bat` finos apenas se desejado) e corrigir `..\RODAR_EMULADOR.bat`.

12. **Idiomaticidade Rust, portabilidade e lints**
    - **Erros:** 100% das APIs falíveis em CPU/Memória/Loader usam `Result<T, String>`; `app/` e `ui/` usam `Box<dyn Error>`; `vfs.rs:282` retorna `String` mesmo definindo `VfsError`. Recomenda-se enums tipados (`CpuError`, `MemoryError`, `LoaderError`, `GpuError`) com `thiserror` ou `std::error::Error` manual.
    - **Logging:** 313 `println!` em `src/` (incluindo logs ruidosos incondicionais em `nt.rs`, `mm.rs`, `ke.rs:322`, `boot.rs`, `frame_loop.rs`). Migrar para `tracing` (ou `log`) com níveis controláveis.
    - **Portabilidade e FFI:** `src/kernel/input.rs:46` faz `#[link(name = "kernel32")]` **sem `#[cfg(windows)]`** e duplica integralmente a FFI XInput de `src/host/real.rs:411-551`; ambos vazam o handle de `LoadLibraryA` (sem `FreeLibrary`). Além disso, `frame_loop.rs` faz polling de XInput duas vezes quando `HostReal` está ativo.
    - **Dependência não utilizada:** `ms-compress = "0.2.1"` em `Cargo.toml:12` tem 0 referências no código.
    - **Visibilidade:** uso mínimo de `pub(crate)` (0 itens nos 24 arquivos de CPU/Memória/Loader); `host/mod.rs` usa glob re-exports (`pub use traits::*`, `offline::*`, `real::*`); `MemoryBus`, `KernelDispatcher`, `HostOffline`, `HostReal`, `XexFile` e `PeImage` expõem quase todos os campos como `pub`.
    - **Resumo de `cargo clippy --lib --bin xenon-emu` (194 warnings):** `collapsible_if` (69), `needless_range_loop` (26), `unnecessary_cast` (11), `chunks_exact_to_as_chunks` (8), `new_without_default` (8), `manual_range_contains` (7), `too_many_arguments` (7), `identity_op` (7), `manual_is_multiple_of` (4), `manual_range_patterns` (4), `redundant_closure` (4), demais 19 regras (37).

#### BAIXO

13. **Código morto e limpezas pontuais**
    - `altivec.rs:7`: `#[allow(dead_code)]` em `b_of` (não usado).
    - `xex.rs`: `XEX2_DEVKIT_KEY` (L13), `PeSectionHeader` (L36–43, cópia exata de `pe::PeSection`) e `XexFile::pe_sections` (sempre vazio).
    - `registers.rs:111-124`: `dump_key_registers` não utilizado (e contém `println!`).
    - `kernel/dispatcher.rs`: campos `signin_state`/`perf_counter` escritos mas nunca lidos; `KernelFunction` (L7–10) não usado; ramo morto em `active_frontbuffer` (L501).
    - `src/app/xui.rs:17-73`: `XuiManager` é populado e imediatamente descartado.
    - `src/gpu/xenos.rs:616`: `OnceLock<bool>` redundante embrulhando `diag::config().pm4_log`.
    - `src/host/real.rs`: `RealStorage::resolve_path` (L304–307) não bloqueia traversal `..` e não reutiliza `map_io_err`; `RealAudio` é idêntico ao stub de buffer em memória de `OfflineAudio`.

---

## 3. Blueprint de Padronização de Testes e Garantia de Qualidade

### 3.1 Inventário atual e avaliação dos testes ad-hoc

- **Total no workspace:** **192 `#[test]` em 47 arquivos** (187 ativos, **5 `#[ignore]`**, 0 `#[should_panic]`).

| Subsistema | Arquivos c/ teste | `#[test]` | `#[ignore]` | Principais lacunas (0 testes) |
|---|---:|---:|---:|---|
| `src/kernel/` | 22 | 79 | 0 | `dispatcher.rs`, `xboxkrnl/vd.rs`, `user_module.rs`, `util.rs`, `input.rs`, `xam/{content,notify,ui}.rs`, `xboxkrnl/{mm,xe_crypt}.rs` |
| `src/gpu/` | 12 | 73 | 5 | `display.rs` (1.902 L), `ucode.rs` (só indireto), `font.rs`, `ring_buffer.rs`, `shader_log.rs` |
| `src/cpu/` | 4 | 17 | 0 | `ops/vmx.rs` (713 L), `altivec.rs` (281 L), `ops/system.rs`, `ops/float.rs`, `ops/branch.rs`, `interpreter.rs`, `registers.rs`, >95% de `int.rs`/`loadstore.rs` |
| `src/host/` | 1 (`mod.rs`) | 8 | 0 | Testes internos isolados de `OfflineStorage` (mascaram perda de escrita) e `RealStorage` |
| `src/app/` | 1 (`threads.rs`) | 5 | 0 | `frame_loop.rs`, `boot.rs`, `legacy.rs`, `xui.rs` (todos fora da lib!) |
| `src/memory/` | 1 (`bus.rs`) | 4 | 0 | Acesso MMIO não-`u32`, acesso cross-chunk, `map_image` wrap, `read_bytes`/`load_bytes`, `watch_addr` |
| `src/loader/` | 2 | 3 | 0 | `pe.rs`, `xur.rs`, `xzp.rs`, `xus.rs`, quase todo `xex.rs`; **`stfs.rs::test_stfs_dump` não é hermético e tem 0 asserções!** |
| `tools/src/bin/` | 1 (`unpack_xex.rs`) | 2 | 0 | Demais 40 binários |
| `src/diag/` | 1 (`mod.rs`) | 1 | 0 | `hooks.rs`, `profile.rs`, `trace.rs`, `watchdog.rs` |
| `src/crypto/`, `src/ui/` | 0 | 0 | 0 | `Rc4`, `derive_cba_key`, `decrypt_bootloader_stage`, `window.rs` |

**Defeitos em testes existentes na lib:**
1. `src/loader/stfs.rs:126` (`test_stfs_dump`): lê `../$SystemUpdate/su20076000_00000000` com `.unwrap()`, faz apenas `println!` e tem **0 asserções**.
2. `src/kernel/vfs.rs:588` (`test_vfs_stfs_package_mounting`): passa silenciosamente se o arquivo externo não existir; L522 cria diretório temporário em `std::env::temp_dir()`.
3. Os 5 testes `#[ignore]` em `src/gpu/` (`edram::bench_resolve`, `rasterizer::bench_full_screen`, `shader_interp::dumped_shaders_run_to_their_end`, `shader_interp::bench_dumped_pixel_shaders`, `ucode_disasm::dumped_shaders_decode_without_issues`) dependem de `XENON_SHADER_DIR` ou servem como microbenchmark.

**Plano de migração dos 5 binários ad-hoc `tools/src/bin/test_*.rs`:**

| Binário atual | Problemas encontrados | Destino padronizado |
|---|---|---|
| `tools/src/bin/test_vblank_cb.rs` (111 L) | Usa layout obsoleto de pilha dentro da imagem (pré-`4dcf6ef`), exige `dash.xex` externo e tem 0 asserções. | Migrar para **`tests/gpu_interrupts.rs`**: mini-programa PPC sintético registrando `VdSetGraphicsInterruptCallback` + `HostOffline` + asserções sobre `r3..r5` e retorno em `ENTRY_RETURN_TRAMPOLINE`. |
| `tools/src/bin/test_xur_extract.rs` (59 L) | Scanner heurístico em 5 `.xur` externos, 0 asserções. | Converter em testes unitários herméticos em `src/loader/xur.rs` com buffers `XUIB`/`VECT` sintéticos mínimos. |
| `tools/src/bin/test_xzp_offsets.rs` (39 L) | Probe de depuração em `dashmain.xur` externo, 0 asserções. | Converter em testes unitários herméticos em `src/loader/xzp.rs` validando cabeçalho `XUIZ`, nomes ASCII/UTF-16BE e offsets. |
| `tools/src/bin/test_image_load.rs` (27 L) | Testa 7 PNG/JPG legados em `../extracted_xui/named/`. | **Remover/arquivar** junto com a UI Blades legada (`TextureAtlas`). |
| `tools/src/bin/test_xbdm_download.rs` (45 L) | Probe de hardware real via TCP (`192.168.3.6:730`). | Não é teste automatizado: consolidar como subcomando `xenon-cli xbdm probe-getfile` (ou remover após validação). |

---

### 3.2 Estrutura alvo de testes (3 camadas)

```text
xenon-emu/
├── src/                      # Camada 1: Testes unitários (#[cfg(test)]) herméticos
├── tests/                    # Camada 2: Testes de integração (sem arquivos proprietários!)
│   ├── common/mod.rs         # Builders de Machine/EmulatorSession, mini-assembler PPC, PM4 helpers
│   ├── boot_and_syscalls.rs  # Execução de código PPC sintético + dispatch HLE determinístico
│   ├── kernel_scheduler.rs   # Esperas bloqueantes, timers, DPC, DllMain, ExTerminateThread
│   ├── gpu_cp_ring.rs        # Ring buffer, IBs aninhados, WAIT_REG_MEM, EVENT_WRITE_SHD, XE_SWAP
│   ├── gpu_interrupts.rs     # Callback VBlank/CP (substitui test_vblank_cb.rs)
│   ├── host_offline.rs       # Ciclo completo HostOffline (storage R/W, net, time, input, audio)
│   └── gpu_golden.rs         # Camada 3: Regressão visual/golden e diferencial SW vs WGPU
└── scripts/                  # Camada 3b: Regressão local opt-in com dash.xex (BASELINE.md)
```

1. **Camada 1 — Testes unitários (`#[cfg(test)]`):**
   - **CPU PPC/VMX:** cobrir `ops/int.rs` (carry/extended, rotates, shifts `XER[CA]`, `div*`, `cntlzd`, `ext*`, `Rc`), `ops/branch.rs`, `ops/loadstore.rs` (update, algebraic, byte-reversed), `ops/float.rs`, `ops/system.rs` (`sc`, traps, SPRs), `altivec.rs` e `ops/vmx.rs` (incluindo decodificação de `vpkd3d128`/`vupkd3d128`). Adaptar vetores conceituais de `cpu/ppc/testing` do Xenia (registrando origem em `THIRD_PARTY.md`).
   - **Memória:** testes de acesso `u8`/`u16`/`u64`/`read_u32_le` sobre `0x7FC8_xxxx`, travessia de fronteira de 64 KB, sobreposição em `map_image`, `watch_addr` e `backchain`.
   - **GPU:** `ring_buffer.rs` (wrap, `size < 4`), `pm4.rs`, `ucode.rs` (usando `ucode_test.rs`), `edram.rs` (aliasing de tiles 4×→2×, formatos, resolve) e `texture.rs` (DXT1/3/5, DXN, CTX1, empacotados, `kGamma`, untile).
   - **Loaders & Crypto:** `xex.rs` (headers válidos/truncados, AES-128-CBC, SHA-1 de blocos LZX, `setup_imports`), `pe.rs` (bounds, exports >1024, `.bss`), `stfs.rs` (L0/L1/L2 + fragmentados, sem arquivo externo), `xur.rs`/`xzp.rs`/`xus.rs`, `crypto/rc4.rs` (vetores RFC 6229) e `derive_cba_key`.

2. **Camada 2 — Testes de integração (`tests/`):**
   - Pré-requisitos arquiteturais: expor `Machine` / `EmulatorSession` em `src/lib.rs`, injetar `DiagConfig` em vez de ler `OnceLock` global, adicionar trait `DisplaySink` / `Presenter` (headless null sink para testes) e corrigir `OfflineStorage` + `NetDll_socket`.
   - Todos os testes usam **`HostOffline`** e código/pacotes sintéticos: zero dependência de `dash.xex`, `$SystemUpdate`, `console_flash` ou rede.

3. **Camada 3 — Regressão visual / golden e diferencial (SW Oracle vs HW GPU):**
   - **Cenas sintéticas versionadas em código** (sem assets Microsoft): clear de cor, quad texturizado (DXT1/RGBA8), `RECTLIST` com alpha blend, clear de profundidade 4× aliasando cor 2×, resolve EDRAM → memória guest.
   - **Execução dupla:** rodar cada cena no `SoftwareBackend` (hash exato SHA-256/FNV-1a determinístico) e no futuro `WgpuBackend` (adapter headless / WARP no Windows / Lavapipe no Linux) comparando por tolerância de canal (`<= 1–2` LSB ou PSNR) + comparação de *draw logs* PM4.
   - **Suíte local `#[ignore]`:** testes que dependem de `dash.xex` / `XENON_SHADER_DIR` ficam marcados com `#[ignore]` e continuam validados via `scripts/trapscan.ps1`, `scripts/cmp_diag.ps1` e `scripts/time_runs.ps1` contra `docs/BASELINE.md`.

### 3.3 Convenções, configuração e checklist de PR

- **Nomenclatura:** testes descritivos `<sujeito>_<comportamento>` (ex.: `mmio_u8_write_does_not_overwrite_page_table`); benchmarks/dados locais com prefixo `bench_` ou `local_` + `#[ignore]`.
- **Fixtures:** apenas dados sintéticos gerados em memória ou pequenos fixtures licenciados/originais. **Proibido** commitar assets extraídos do console (`THIRD_PARTY.md`).
- **Arquivos de configuração recomendados na raiz:**
  - `rustfmt.toml` (`edition = "2024"`, `max_width = 120`, `use_field_init_shorthand = true`).
  - `clippy.toml` (`too-many-arguments-threshold = 8` enquanto `strings.rs`/GPU são migrados; alvo final padrão).
  - `[workspace.lints.clippy]` (ou CI `.github/workflows/ci.yml` após estabilizar os 194 warnings).
- **Comandos padrão de validação:**
  ```powershell
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --lib
  cargo test --tests
  # Quando houver refactor ou mudança de emulação (timeout obrigatório):
  .\scripts\trapscan.ps1 -Frames 400 -TimeoutSec 150
  ```
- **Checklist mínimo para PR / feature:**
  - [ ] Refactor mecânico separado de mudança de comportamento (`RESTRUCTURING_PLAN.md`).
  - [ ] Nenhum novo `unsafe` sem comentário `// SAFETY:` justificado; nenhum `unwrap()`/`panic!()` em parsing de entrada guest.
  - [ ] Testes unitários herméticos cobrindo caminhos nominais e de erro (zero `#[test]` dependendo de arquivo externo sem `#[ignore]`).
  - [ ] `cargo fmt --check`, `cargo clippy` (sem novos warnings) e `cargo test` passando.
  - [ ] Se derivado do Xenia: cabeçalho BSD 3-Clause + linha em `docs/THIRD_PARTY.md` com commit fixado.
  - [ ] Se tocar CPU/CP/Kernel: `scripts/cmp_diag.ps1` ou atualização documentada de `docs/BASELINE.md`.

---

## 4. Plano Técnico de Migração da GPU: Software → Shaders Compilados (Referência: Xenia)

### 4.1 Diagnóstico do pipeline atual

```text
CPU Guest (PowerPC)
  │  MMIO writes (0x7FC8_0000..0x7FC8_FFFF, CP_RB_WPTR = 0x01C5)
  ▼
MemoryBus (src/memory/bus.rs) ──► RegisterFile (0x5003 regs, register_file.rs)
  │
  │  [1x por frame em src/app/frame_loop.rs]
  ▼
RingBuffer (ring_buffer.rs) ──► Pm4Packet::decode (pm4.rs, aloca Vec por pacote)
  ▼
XenosGpu CP (xenos.rs: execute_ring → run_ib_stack → execute_packet)
  ├──► WAIT_REG_MEM / EVENT_WRITE_SHD / COND_WRITE / MEM_WRITE / REG_TO_MEM
  ├──► INTERRUPT ──► pending_cp_interrupts ──► thread callback VBlank/CP
  ├──► XE_SWAP   ──► last_swap (IGNORADO pelo display.rs!)
  ├──► IM_LOAD*  ──► microcódigo bruto VS/PS + ShaderLog (shader_log.rs)
  └──► DRAW_INDX* (draw_log.rs + shader_exec::draw_indices)
         │
         ├─ [RB_MODECONTROL == kCopy (6)] ──► Edram::resolve() ──► bus.ram (tiled)
         │
         └─ [Draw normal]
              ├─ CompiledShader::compile() (SEM CACHE! Recompila em TODO draw)
              ├─ shader_interp.rs (VS em CPU) + shader_env.rs (vfetch/constantes)
              ├─ primitive.rs (assemble → clip → project + RECTLIST espelhado)
              ├─ rasterizer.rs (std::thread::scope POR triângulo grande!)
              │    ├─ shader_interp.rs (PS escalar ou BatchShader 16 lanes — 72% CPU!)
              │    ├─ texture.rs::GpuTextureSampler (SÓ 3 formatos: 8888, 8, 16_16)
              │    └─ edram.rs (2048 tiles AtomicU32, SÓ k_8_8_8_8 e D24S8)
              ▼
         display.rs (lê kernel.active_frontbuffer() em vez de last_swap,
                     assume 1280x720, untile por LUT 14.7MB, minifb::update_with_buffer)
```

**Principais gargalos observados:**
1. **Recompilação redundante:** `CompiledShader`/`BatchShader` são recompilados a cada draw (>6.000× até o Hub).
2. **Overhead de paralelismo:** `rasterizer.rs` usa `std::thread::scope` criando/juntando threads do SO por triângulo grande.
3. **Execução em CPU:** ~990 M pixels interpretados em 1.500 frames (72% do tempo de rasterização).
4. **Alocação por pacote:** `ring_buffer::peek_words` e `pm4::decode` alocam `Vec<u32>` por pacote PM4.
5. **Desconexão no swap:** `display.rs` não consome `xenos_gpu.last_swap` nem `FETCH_00` e exige readback/untile em CPU todo frame.

---

### 4.2 Mapa de reaproveitamento de `src/gpu/` (19 arquivos + `ui/` + `app/gpu.rs`)

| Arquivo | LOC | Classificação | Destino / Justificativa |
|---|---:|---|---|
| `src/gpu/mod.rs` | 30 | **Refatorar** | Expor trait `GpuBackend`, `cp`, `sw` (oráculo) e `hw` (`wgpu`); remover re-exports de UI legada. |
| `src/gpu/ring_buffer.rs` | 64 | **Reaproveitar** | Adicionar `peek_u32` zero-alloc, checagem `size >= 4` e testes unitários. |
| `src/gpu/register_file.rs` | 74 | **Reaproveitar** | Adicionar dirty bitset / listeners de escrita (invalidação de PSO/RT/constantes) e structs de bitfields tipados. |
| `src/gpu/pm4.rs` | 234 | **Reaproveitar** | Opcionalmente retornar slices emprestados `&'a [u32]` no `decode` para eliminar alocações. |
| `src/gpu/xenos.rs` | 906 | **Refatorar** | Isolar máquina de estados do CP em `src/gpu/cp/`; delegar `draw`/`resolve`/`swap`/`set_shader`/`invalidate_state` ao trait `GpuBackend`. Remover `color_buffer` legado e deduplicar comparadores `WAIT_REG_MEM`/`COND_WRITE`. |
| `src/gpu/ucode.rs` | 647 | **Reaproveitar** | **Base direta** do front-end do tradutor de shaders (`XenosShaderIr`). Adicionar etapa `AnalyzeUcode` (uso de regs, constantes, interpoladores, fetches e memexport). |
| `src/gpu/ucode_disasm.rs` | 817 | **Reaproveitar** | Validação e depuração de shaders traduzidos; compartilhar parsing/CF com `ucode.rs` e `shader_interp.rs`. |
| `src/gpu/ucode_test.rs` | 70 | **Reaproveitar** | Encoder sintético de testes — reutilizar para testar o tradutor WGSL/SPIR-V! |
| `src/gpu/shader_env.rs` | 359 | **Refatorar** | Extrair `TextureFetchConstant` (estender com 1D/3D/Cube/mips) e criar `VertexFetchConstant` em módulo compartilhado `descriptors.rs`. Manter `GpuShaderEnv`/`unpack_vertex` no oráculo `sw/`. |
| `src/gpu/shader_interp.rs` | 1.670 | **Substituir (Manter como Oráculo)** | Mover para `src/gpu/sw/`. Referência exata de semântica SM3/Xenos para validação diferencial do tradutor HW. |
| `src/gpu/shader_exec.rs` | 193 | **Refatorar** | Extrair `draw_indices` (e adicionar `source_select == 1` + primitive restart) para módulo de produção `draw_util.rs`; manter `ShaderExec` puramente diagnóstico. |
| `src/gpu/shader_log.rs` | 50 | **Reaproveitar** | Unificar `shader_hash` em `ucode.rs` (chave de cache HW/SW). |
| `src/gpu/draw_log.rs` | 183 | **Refatorar** | Extrair `DrawInitiator` para `descriptors.rs`; remover `shader_hash` duplicado. |
| `src/gpu/primitive.rs` | 267 | **Substituir (Manter como Oráculo)** | Mover para `src/gpu/sw/`; reaproveitar constantes/matemática de viewport/clip/pixel-center e espelhamento de `RECTLIST` para constantes de sistema do VS e expansão de índices HW. |
| `src/gpu/rasterizer.rs` | 557 | **Substituir (Manter como Oráculo)** | Mover rasterizador 3D para `src/gpu/sw/` (trocar `thread::scope` por pool persistente opcional). Remover/quarentenar `blend_pixel` e `rasterize_rounded_card`. |
| `src/gpu/texture.rs` | 605 | **Refatorar / Dividir** | Reaproveitar `tiled_offset_2d` em `tiling.rs` (estendido para 3D/BCn); substituir sampling SW pelo `TextureCache` HW (compute untiling). Manter `GpuTextureSampler` no oráculo `sw/`. Remover/quarentenar `Texture`/`TextureAtlas` (L443 path hardcoded). |
| `src/gpu/edram.rs` | 885 | **Substituir (Manter como Oráculo)** | Reaproveitar constantes, `surface_pitch_tiles`, `DepthControl`, `BlendControl`, `scissor` e matemática de resolve (`GetResolveInfo`). Mover `Edram` de 10 MiB para `src/gpu/sw/`. |
| `src/gpu/display.rs` | 1.902 | **Substituir / Remover** | Substituir por presenter `winit` + swapchain `wgpu` (`src/ui/`). Extrair input/gamepad e `resolve_path`. Quarentenar UI Blades, viewer XUI, bootanim e dump calibrado. |
| `src/gpu/font.rs` | 253 | **Remover / Quarentenar** | Apenas usado pela UI falsa legada em `display.rs`. |
| `src/ui/window.rs` | 58 | **Substituir** | Trocar `minifb` + banners legados por loop de eventos `winit` + superfície `wgpu` + modo headless. |
| `src/app/gpu.rs` | 16 | **Refatorar** | Selecionar `SoftwareBackend` vs `WgpuBackend` via configuração (`XENON_GPU=sw|wgpu`). |

---

### 4.3 Arquitetura alvo inspirada no Xenia

```text
MemoryBus (MMIO + RAM + dirty-page tracker)
  │
  ▼
CommandProcessor (src/gpu/cp/) ──► RegisterFile + Dirty Bitset
  │  (via trait GpuBackend)
  ├───────────────────────────────────────────────┐
  ▼                                               ▼
SoftwareBackend (src/gpu/sw/ — Oráculo)      WgpuBackend (src/gpu/hw/)
  ├─ CompiledShader / BatchShader (cache)      ├─ ShaderTranslator (ucode.rs → IR → WGSL)
  ├─ primitive.rs / rasterizer.rs              ├─ ShaderCache & PipelineCache (PSO)
  ├─ GpuTextureSampler                         ├─ SharedMemory (dirty pages → SSBO)
  └─ Edram (2048 tiles + resolve CPU)          ├─ TextureCache (compute untile BCn/UI)
                                               ├─ RenderTargetCache (aliasing + resolve)
                                               └─ Swapchain Presenter (XE_SWAP → winit)
```

1. **Abstração de Backend (`GpuBackend` trait):**
   ```rust
   pub trait GpuBackend {
       fn on_register_write(&mut self, reg: u32, value: u32);
       fn set_shader(&mut self, stage: ShaderType, hash: u64, words: &[u32]);
       fn issue_draw(&mut self, bus: &mut MemoryBus, initiator: DrawInitiator, indices: &[u32]);
       fn issue_copy(&mut self, bus: &mut MemoryBus); // RB_MODECONTROL = kCopy (resolve + clear)
       fn issue_swap(&mut self, bus: &MemoryBus, frontbuffer_phys: u32, width: u32, height: u32);
       fn invalidate_state(&mut self, mask: u32);
       fn readback_frontbuffer(&mut self, dst: &mut [u32], width: u32, height: u32); // headless/golden
   }
   ```
   O `CommandProcessor` não conhece `wgpu`, `minifb`, `Edram` nem `rasterizer`. Isso permite alternar em runtime/teste entre `SoftwareBackend` (oráculo determinístico) e `WgpuBackend`.

2. **Tradutor de Microcódigo Xenos (`ucode.rs` → `XenosShaderIr` → WGSL/SPIR-V):**
   - **Etapa 1 — Análise e IR intermediária (`XenosShaderIr`):** construir sobre `ucode.rs` uma representação comum (seguindo `Shader::AnalyzeUcode` do Xenia) contendo CFG (blocos `Exec`, `CondExec`, `Loop`), registradores temporários usados, constantes float (`c0..c255` + relativas `a0`/`aL`), bools/loops, interpoladores (`0..15`), bindings de `vfetch`/`tfetch` e flag de `memexport`. A IR desacopla a tradução da API gráfica (WGSL via `naga` hoje; SPIR-V direto para `ash`/Vulkan no futuro).
   - **Etapa 2 — Semântica crítica na emissão WGSL:**
     - **ALU dual-issue:** respeitar `ps` (resultado escalar anterior), clamps `[0,1]`, write masks, `kill` → `discard`, e semântica SM3 (`0.0 * NaN = +0.0` via helper WGSL `mul_sm3`).
     - **Vertex Fetch (pull-model):** assim como o Xenia, ler atributos diretamente de um `storage buffer` de memória compartilhada no VS a partir dos `VertexFetchConstant` (evita limites de input attributes do host e suporta `vfetch_full`/`vfetch_mini`, `vf_exp_adjust`, swizzle e endianness de 32/16 bits).
     - **Texture Fetch:** estender `TextureFetchConstant` (1D/2D/3D/Cube, mipmaps, `TextureSign::kGamma`, `exp_adjust`, swizzle, borda) e amostrar do `TextureCache` com metadados por constant/sampler.
     - **Constantes:** bloco UBO/SSBO contendo `c0..c255` (VS e PS), máscaras bool/loop e *system constants* (viewport, `PA_CL_VTE_CNTL`, offset de centro de pixel D3D9 `0.5`, `dx_clip_space_def`, `clip_disable`).
     - **Primitivas especiais (`RECTLIST`, `QUADLIST`):** como WGSL não possui Geometry Shaders, expandir `RECTLIST` (espelhamento da diagonal mais longa, já documentado em `primitive.rs:139`) e `QUADLIST` em compute/index buffer ou vertex-pull antes do `draw`.
     - **Memexport (`eA`/`eM0..4`):** mapear para `storage buffer` gravável com sincronização/readback seletivo para memória guest quando usado.

3. **Cache de Shaders e Pipelines (PSO Cache):**
   - **Nível 1 (Shader Cache):** chave `(ShaderType, ucode_hash, host_variant_bits)` (ex.: interpoladores/modificadores que exigem variante WGSL). O mesmo cache por `ucode_hash` já acelera imediatamente o `SoftwareBackend` na Fase 0.
   - **Nível 2 (PSO Cache):** chave compacta empacotada (hash de `vs_key`, `ps_key`, topologia, formatos de RT, MSAA, `BlendControl`, `DepthControl`, máscaras de cor, culling/winding) evitando stutter em runtime; persistência em disco opcional na Fase 4.

4. **Emulação de EDRAM, Render Targets, Texturas e Sincronização CPU/GPU:**
   - **`SharedMemory`:** rastrear páginas sujas (4 KB ou 64 KB) escritas pela CPU em `MemoryBus` (com número de época), fazendo upload incremental apenas dos ranges modificados para o buffer GPU compartilhado (nunca copiar 512 MB).
   - **`RenderTargetCache` (modelo `kHost` inspirado no Xenia):** mapear cada superfície `(edram_base_tiles, pitch_tiles, format, msaa)` para texturas host de cor/profundidade. Usar `RenderState::tile_spans` para detectar **aliasing de tiles** — crítico para o clear da Metro Dash (draw só de profundidade 4× que aliasa os tiles de cor 2×!) — traduzindo sobreposição em passes compute de clear/reinterpretação entre texturas.
   - **Resolve (`RB_MODECONTROL = kCopy`):** executar compute shader seguindo a lógica validada de `edram.rs` (`GetResolveInfo`: retângulo do `FETCH_00`, alinhamento de 8 px, média MSAA, `exp_bias`, troca R/B, tiling 2D e endian swap) gravando no buffer de `SharedMemory`; manter textura resolvida residente na GPU para o `XE_SWAP` apresentar com **zero readback** para CPU (readback apenas quando a CPU guest ler a região ou em testes golden).
   - **`TextureCache`:** substituir o fallback branco de `texture.rs` por upload + untile em compute shaders (portando `tiled_offset_2d` e fórmulas de bloco 4×4 do Xenia `texture_util.cc`), com cache por `(base_addr, format, dims, endian, dirty_epoch)`. Formatos prioritários (`XENIA_INTEROP_PLAN.md`): `k_DXT1` (18), `k_DXT2_3` (19), `k_DXT4_5` (20), `k_DXN` (49), `k_CTX1` (59), `k_4_4_4_4` (4), `k_1_5_5_5` (3), `k_5_6_5` (5), `k_8_8` (7), `k_8_A` (10), `k_8_B` (11), `k_16` (24) e degamma `TextureSign::kGamma` (3).

5. **Decisão de API gráfica em Rust: `wgpu` vs `ash` (Vulkan direto)**

| Critério | `wgpu` + `naga` (WGSL) | `ash` (Vulkan direto + SPIR-V) |
|---|---|---|
| Segurança e ergonomia em Rust | Alta (API segura, zero gerenciamento manual de barreiras/memória). | Baixa (quase 100% `unsafe`, alta complexidade de sincronização e lifetime). |
| Portabilidade Windows / Linux / macOS | Nativa (DX12, Vulkan, Metal) com único backend. | Apenas Vulkan (exige MoltenVK no macOS, sem DX12 nativo). |
| Velocidade de entrega | Muito mais rápida para Fases 1–3; integração simples com `winit` e headless WARP/Lavapipe em CI. | Lenta; grande custo de boilerplate antes do primeiro triângulo. |
| Extensões estilo Xenia (ROV / Fragment Shader Interlock) | Limitada / indisponível de forma portátil em WGSL padrão (emulação `kHost` RT cache). | Completa (`VK_EXT_fragment_shader_interlock`, `VK_EXT_shader_stencil_export`, geometry shaders nativos) — permite emulação EDRAM bit-exata futura. |
| Compatibilidade com `XenosShaderIr` | Emissor WGSL direto (ou SPIR-V via `naga`). | Emissor SPIR-V direto ou via `naga`. |

**Recomendação:** adotar **`wgpu` + `naga` (emissor WGSL)** para as Fases 1–4 (alinhado com `docs/XENIA_INTEROP_PLAN.md`), mantendo **`XenosShaderIr` e `GpuBackend` agnósticos à API**. Isso destrava aceleração real em DX12/Vulkan no Windows rapidamente e com baixo risco de bugs de memória. Se jogos futuros exigirem aliasing bit-a-bit de EDRAM (onde `kHost` falha), um backend `ash`/Vulkan com `VK_EXT_fragment_shader_interlock` poderá ser plugado sem reescrever o CP nem o front-end do tradutor.

---

### 4.4 Roadmap faseado de migração

#### Fase 0 — Abstração de Backend, Cache SW e Traces/Draw Logs
- **Objetivo:** desacoplar CP do pipeline em software, eliminar recompilação redundante e congelar golden traces antes de tocar em GPU host.
- **Entregas:** trait `GpuBackend`; mover oráculo para `src/gpu/sw/`; centralizar `registers.rs`, `descriptors.rs` (`TextureFetchConstant`, `VertexFetchConstant`, `DrawInitiator`) e `tiling.rs`; unificar `shader_hash` em `ucode.rs`; adicionar cache de `CompiledShader`/`BatchShader` no SW; ligar `display` a `last_swap`; corrigir `unsafe` UB e pixel preto em `display.rs`; serializador/replay mínimo de draw stream PM4 + snapshot de registradores.
- **Critérios de conclusão:** baseline de 3.000 frames idêntica (com redução drástica de recompilações); hash de framebuffer SW preservado; 100% dos testes unitários existentes passando.
- **Riscos e mitigações:** regressão silenciosa na reorganização de `src/gpu/` → validar com `scripts/cmp_diag.ps1` e hash do framebuffer (`XENON_FB_DUMP`).
- **Dependências de crates:** nenhuma nova (zero impacto no tempo de build).

#### Fase 1 — Backend `wgpu` Mínimo (Apresentação, Clear, `RECTLIST` e Swapchain)
- **Objetivo:** substituir `minifb` por janela/swapchain `wgpu` + `winit`, renderizar clears e quads/retângulos simples via `WgpuBackend` e suportar modo headless para testes.
- **Entregas:** `WgpuBackend` implementando `GpuBackend`; presenter `winit` + surface `wgpu` (com trait `DisplaySink` para headless); leitura de dimensões/formato de `XE_SWAP`/`FETCH_00`; pipeline fixo de teste para clears e `RECTLIST` expandido; teste golden comparando `WgpuBackend` (headless) vs `SoftwareBackend`.
- **Critérios de conclusão:** janela abre a 60 FPS apresentando textura resolvida via `XE_SWAP` sem cópia de 1280×720 em CPU; testes headless `clear` + `rect` batem com o oráculo SW.
- **Riscos e mitigações:** ausência de GPU física em CI → usar adapter software (`WARP` no Windows / `Lavapipe` no Linux) via fallback de `wgpu::Instance`; incompatibilidade de versão `winit`/`raw-window-handle` → fixar versões compatíveis no `Cargo.toml`.
- **Dependências de crates:** `wgpu`, `winit`, `pollster` (ou runtime leve para `request_adapter`/`request_device`), `bytemuck` (já transitiva).

#### Fase 2 — Tradutor de Shaders Xenos (`ucode.rs` → `XenosShaderIr` → WGSL) para VS/PS Básicos
- **Objetivo:** eliminar o interpretador CPU dos draws básicos traduzindo microcódigo real da dash para WGSL compilado.
- **Entregas:** `AnalyzeUcode` + `XenosShaderIr` sobre `ucode.rs`; emissor WGSL cobrindo CF (`Exec`, `CondExec`, `Loop`), ALU dual-issue (semântica SM3 `mul_sm3`, clamps, `kill`→`discard`, `ps`), pull-model `vfetch`, constantes float/bool/loop + system constants de VTE/viewport/pixel-center, interpoladores `0..15`.
- **Critérios de conclusão:** todos os **9 shaders distintos da Metro Dash** (4 VS, 5 PS) compilam em WGSL sem erro (`naga` validation) e passam em testes diferenciais automáticos (usando `ucode_test.rs` + casos de `shader_interp.rs`) contra o oráculo SW com erro `< 1e-4` (exceto casos documentados de precisão FP/NaN).
- **Riscos e mitigações:** divergências de `0 * NaN`, `exp`/`log`, `rcp`/`rsq` e ordem de interpolação → helpers WGSL explícitos e testes unitários por opcode; loops dinâmicos sem limite → contador de segurança ou análise estruturada de CF para satisfazer validadores WGSL.
- **Dependências de crates:** `naga` (já incluída via `wgpu`, com feature `wgsl-out`/`validate` para testes), opcionalmente `rustc-hash` (`FxHashMap` para cache).

#### Fase 3 — Texturas (`TextureCache`), Blending, Depth/Stencil e EDRAM Resolve
- **Objetivo:** atingir paridade visual com a Metro Dash (incluindo anel de carregamento, fontes e UI) com aceleração total em GPU.
- **Entregas:** `SharedMemory` com rastreamento de páginas sujas no `MemoryBus`; `TextureCache` com compute shaders de untile e decodificação para `k_8_8_8_8`, `k_8`, `k_16_16`, `k_DXT1/2_3/4_5`, `k_DXN`, `k_CTX1`, `k_4_4_4_4`, `k_1_5_5_5`, `k_5_6_5`, `k_8_8`, `k_8_A`, `k_8_B`, `k_16` e `kGamma`; estados D3D9 completos de blend/depth/stencil/cull/scissor; `RenderTargetCache` com detecção de aliasing via `tile_spans` (clear 4× profundidade → 2× cor); compute shader de resolve (`GetResolveInfo`) + clears de `RB_COPY_CONTROL`.
- **Critérios de conclusão:** Metro Dash (3.000 frames com `console_flash`) renderiza fundo + `loadingRing.png` + glifos/texturas com diferença média `<= 2` LSB vs oráculo SW e **redução de pelo menos 5×** no tempo total de rasterização (saindo de 52–118 s para próximo do teto da CPU em ~10 s).
- **Riscos e mitigações:** bugs de endianness e swizzle em formatos BCn → portar diretamente de `texture_util.cc` / `texture_conversion.cc` (Xenia Canary) com atribuição BSD e validar com testes sintéticos 4×4; aliasing de EDRAM complexo → iniciar pelo caso real da dash e expandir tabela de reinterpretação conforme evidências de trace.
- **Dependências de crates:** nenhuma adicional obrigatória além de `wgpu` (compute shaders em WGSL).

#### Fase 4 — Paridade Completa, Cache de Pipelines, Memexport e Otimizações
- **Objetivo:** robustez para avançar além da tela de carregamento da dash e suportar títulos mais complexos.
- **Entregas:** cache de PSO e shaders (memória + disco versionado por hash do tradutor); suporte a índices imediatos (`source_select == 1`) e primitive restart; `memexport` (`eA`/`eM0..4`) em storage buffer; paridade de resolve MSAA/profundidade; execução assíncrona opcional do CP em thread dedicada; suíte contínua de testes diferenciais SW vs `WgpuBackend`. **Gate de decisão:** avaliar se algum título/tela exige backend `ash`/Vulkan com `VK_EXT_fragment_shader_interlock` (ROV) para aliasing EDRAM bit-exato.
- **Critérios de conclusão:** zero stutter por recompilação em reexecuções (cache hit >99%); todos os testes diferenciais e regressão de 3.000+ frames estáveis sem traps ou validation errors do `wgpu`.
- **Riscos e mitigações:** invalidação incorreta de cache em disco → incluir versão do compilador + hash de flags de variante na chave; race conditions em CP assíncrono → manter modo síncrono determinístico como padrão para testes e CI.
- **Dependências de crates:** opcional `bincode`/`postcard` ou formato binário próprio para cache em disco; `ash` apenas se o gate de ROV for aprovado no futuro.
- **Status & Gate de Decisão ROV (Concluído):**
  - Implementado `ShaderDiskCache` (`src/gpu/hw/disk_cache.rs`, formato binário `XNSC` versionado por `TRANSLATOR_VERSION`) com pré-aquecimento de shaders e PSOs no startup (`XENON_SHADER_CACHE_DIR`), índices imediatos (`source_select == 1`) + primitive restart (`VGT_MULTI_PRIM_IB_RESET_INDX` / `PA_SU_SC_MODE_CNTL` bit 21) em SW e WGPU, `memexport` (`eA`/`eM0..4`) via storage buffer `@group(2)` com writeback para `MemoryBus` e invalidação de páginas sujas, e resolve de profundidade isolado (`copy_src_select == 4`).
  - **Validação (3.000 frames, Metro Dash 17559 com `console_flash` e textos):** Pass 1 cold (`166,4 FPS`, `99,95%` hit) → Pass 2 warm (`173,0 FPS`, **`100,00%` cache hit**, `0` shaders/PSOs compilados em runtime, `12` disk hits, `9` PSOs pré-aquecidos, `0` traps, `0` validation errors, paridade `0,0676 LSB` vs `SoftwareBackend`).
  - **Decisão do Gate `ash`/Vulkan ROV:** **NÃO migrar para `ash`/Vulkan neste estágio.** O backend `wgpu` (`kHost` + `TextureCache` + aliased depth-to-color clear + `memexport`) atinge paridade sub-LSB (`0,0676 LSB`) com 173 FPS, zero erros de validação e total portabilidade (Vulkan/DX12/Metal). A abstração `GpuBackend` + `XenosShaderIr` permanece desacoplada para viabilizar um backend `ash`/ROV futuramente caso algum título comercial 3D exija aliasing EDRAM bit-exato não coberto por `kHost`.

---

## 5. Backlog Priorizado de Execução

Ordem recomendada preparando o terreno de forma segura antes e durante a migração da GPU (cada item de refactor mecânico deve ser validado isoladamente com `scripts/build_ref.ps1` + `cmp_diag.ps1` + `trapscan.ps1`):

| Prioridade | ID | Tarefa | Arquivos Alvo | Critério de Pronto |
|---|---|---|---|---|
| **P0** | P0.1 | Corrigir bypass de MMIO não-`u32`, overflow em `map_image` e spill cross-chunk em `MemoryBus` | `src/memory/bus.rs` | Testes cobrindo `write_u8/16/64`/`load_bytes` em `0x7FC8_xxxx` e acesso cruzando 64 KB. |
| **P0** | P0.2 | Corrigir mapeamento de handle `NetDll_socket` → ID do `HostNet` e `OfflineStorage` com perda de escrita | `src/kernel/xam/net.rs`, `src/host/offline.rs` | Teste de round-trip R/W em `OfflineStorage` e ciclo real de socket com mapa de IDs. |
| **P0** | P0.3 | Corrigir ramo morto `XamUserGetSigninInfo(0xFF)` e duplicação `0x020C`/`0x020E` | `src/kernel/xam/user.rs` | Testes cobrindo índice `0xFF` e índices `0..3`. |
| **P0** | P0.4 | Eliminar `unsafe` UB em `display.rs` (L725/L822), byte NUL literal em `xex.rs:127`, `unsafe` em `decrypt_image_payload` (L409–414) e panics de bounds em `pe.rs`/`xex.rs` | `src/gpu/display.rs`, `src/loader/xex.rs`, `src/loader/pe.rs` | 0 `unsafe` em `loader/`; testes de headers truncados e >1024 exports. |
| **P0** | P0.5 | Proteger `#[link(name = "kernel32")]` com `#[cfg(windows)]` ou remover FFI duplicada de `kernel/input.rs` (fechando leak de `LoadLibraryA`) | `src/kernel/input.rs`, `src/host/real.rs` | Uma única implementação XInput com `Drop` (`FreeLibrary`) e compile limpo fora de Windows. |
| **P1** | P1.1 | Expor API `EmulatorSession`/`Machine` em `src/lib.rs`, injetar `DiagConfig` (removendo `OnceLock` global dos hot paths e `std::process::exit(86)` da lib) e criar `DisplaySink` headless | `src/lib.rs`, `src/main.rs`, `src/app/`, `src/diag/` | Testes em `tests/` executam micro-programa PPC + GPU sem I/O externo. |
| **P1** | P1.2 | Unificar VFS em `VirtualFileSystem`, remover `vfs_files`/`vfs_handles` redundantes, conectar `HostStorage`, remover montagem automática de `console_flash` no `new()` e unificar fonte de tempo (`timebase` vs `HostTime`) | `src/kernel/dispatcher.rs`, `src/kernel/vfs.rs`, `src/kernel/xboxkrnl/nt.rs`, `src/kernel/xam/{misc,content}.rs` | Nenhuma clonagem 9× de arquivos; nenhum `std::fs::read("../extracted_xui/...")` no kernel. |
| **P1** | P1.3 | Remover caminhos absolutos/hardcoded (`texture.rs:443`, `gen_exports.rs`, `boot.rs` `default.xex`/CB_A) e quarentenar `app/legacy.rs` + UI Blades/XUI | `src/gpu/texture.rs`, `src/app/{boot,legacy,xui}.rs`, `tools/src/bin/gen_exports.rs` | Nenhum caminho de máquina pessoal no código; boot isolado para testes. |
| **P1** | P1.4 | Criar `tests/` de integração (incluindo migração de `test_vblank_cb`, `test_xur_extract`, `test_xzp_offsets`), corrigir `stfs.rs::test_stfs_dump` e `vfs.rs`, adicionar `rustfmt.toml`, `clippy.toml` e zerar os 194 warnings do Clippy | `tests/`, `src/loader/`, `Cargo.toml` | `cargo test --workspace`, `cargo clippy -- -D warnings` e `cargo fmt --check` verdes. |
| **P2** | P2.1 | Decompor arquivos monolíticos (`nt.rs`, `xam/misc.rs`, `objects.rs`, `xex.rs`, `real.rs`, `frame_loop.rs`), restringir `pub` para `pub(crate)` e remover glob re-exports de `host/mod.rs` | `src/kernel/`, `src/loader/`, `src/host/`, `src/app/` | `cmp_diag.ps1` e `trapscan.ps1` idênticos à baseline. |
| **P2** | P2.2 | Unificar helpers/ops duplicados entre `altivec.rs` e `ops/vmx.rs`, eliminar dispatch duplicado em `interpreter.rs`, remover `Vec` em `d3d_pack::pack` e loops de `ppc_mask32`/`64`; ampliar cobertura PPC/VMX | `src/cpu/` | Testes cobrindo `int`, `branch`, `loadstore`, `float`, `system`, `altivec`, `vmx`. |
| **P2** | P2.3 | Higiene de workspace: remover `"tools"` de `default-members`, consolidar `xenon-cli` + `tools/src/lib.rs`, limpar scripts duplicados (corrigindo `RODAR_EMULADOR.bat`), remover `ms-compress`, remover artefatos soltos da raiz e introduzir `tracing` + `README.md` na raiz | `Cargo.toml`, `tools/`, `scripts/`, `runner/` | `cargo build --release` compila apenas o emulador; logs controláveis por nível. |
| **P3** | P3.1 | **Migração GPU — Fases 0 → 4** (Seção 4.4): `GpuBackend` + cache SW → `wgpu` swapchain → tradutor `ucode.rs`→IR→WGSL → `TextureCache` (BCn/UI) + `RenderTargetCache`/resolve → PSO cache e `memexport` | `src/gpu/`, `src/ui/` | Metro Dash rodando com shaders compilados em GPU host e paridade validada contra `SoftwareBackend`. |
