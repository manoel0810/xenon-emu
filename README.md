# xenon-emu

![Rust](https://img.shields.io/badge/Rust-2024-000000?style=flat-square&logo=rust&logoColor=white)
![Status](https://img.shields.io/badge/status-em%20desenvolvimento-orange?style=flat-square)

Emulador experimental de Xbox 360 escrito em Rust. O objetivo é rodar a dashboard original do console (`dash.xex`, build 17559) executando o próprio código dela, e não uma recriação da interface.

> [!WARNING]
> Projeto em desenvolvimento, sem suporte a jogos. Este repositório não inclui firmware, chaves do seu console nem arquivos da dashboard.

## Estado atual

A dashboard inicializa, passa da tela de carregamento e chega ao hub Metro, com os blocos, o painel central e a coluna lateral desenhados.

| Componente | Abordagem | Situação |
|---|---|---|
| CPU (PowerPC + VMX128) | Interpretador | Executa a dashboard até o hub |
| GPU (Xenos) | Comandos PM4, shaders e EDRAM emulados, com rasterização por software | Desenha o hub; é o principal gargalo de desempenho |
| Kernel e XAM | Reimplementação em alto nível (HLE) | Parcial; ainda há funções sem tratamento |
| Entrada | Teclado e controle XInput | Implementada; navegação na dashboard ainda não validada |
| Rede | Sockets e DNS do PC, desligados por padrão | Experimental |
| Áudio | Interface XAudio | Ainda sem saída de som |

**Próximos passos:** textos do hub, funções do kernel e do XAM que faltam e desempenho do rasterizador.

## Requisitos

- Windows (o suporte a controle usa XInput, e os scripts são em PowerShell)
- [Rust](https://rustup.rs/) estável e recente
- Arquivos extraídos do seu próprio console

Coloque os arquivos na pasta **acima** do repositório:

```text
pasta-de-trabalho/
├── xenon-emu/                      este repositório
├── Corona 16mb/
│   └── CB_A_enc.bin                primeiro estágio do bootloader, extraído da NAND
├── default.xex                     executável usado no teste do carregador XEX
├── SystemUpdate_17559_USB/
│   └── $SystemUpdate/
│       └── dash.xex                dashboard 17559
└── console_flash/                  opcional: fontes e recursos do xam.xex
```

Sem a pasta `console_flash`, parte da interface não é desenhada. Para gerar os recursos a partir do seu `xam.xex`, rode na pasta de trabalho, depois de compilar:

```powershell
.\xenon-emu\target\release\extract_xam_resources.exe console_flash\xam.xex console_flash
```

## Compilar e executar

Na pasta do repositório:

```powershell
cargo build --release
```

Depois, na pasta de trabalho:

```powershell
$env:XENON_SLICE = '250000'
.\xenon-emu\target\release\xenon-emu.exe
```

O valor de `XENON_SLICE` importa: com o padrão (25000), a dashboard demora muito mais para sair da tela de carregamento.

Também existe o script `runner\run_real.ps1`, que compila e executa com acesso ao sistema de arquivos e à **rede real** do PC. Ele encerra qualquer processo com `xenon` no nome antes de iniciar. Detalhes em [runner/README.md](runner/README.md).

## Controles

| Xbox 360 | Teclado |
|---|---|
| Direcional / analógico esquerdo | WASD ou setas |
| A | Espaço ou Enter |
| B | Esc ou Backspace |
| X / Y | X / Y |
| LB / RB | Q / E |
| LT / RT | Z / V |
| Start | F1 ou Home |
| Back | F2 ou Delete |
| Fechar o emulador | Shift + Esc |

## Opções

As opções são variáveis de ambiente. As principais:

| Variável | Efeito |
|---|---|
| `XENON_SLICE=<n>` | Instruções por thread a cada frame (padrão: 25000) |
| `XENON_SKIP_BOOTANIM=1` | Pula a animação de inicialização |
| `XENON_HEADLESS=1` | Executa sem janela |
| `XENON_MAX_FRAMES=<n>` | Encerra após `n` frames |
| `XENON_RASTER=0` | Desliga a rasterização |
| `XENON_FLASH_DIR=<pasta>` | Pasta dos arquivos da flash (padrão: `console_flash`) |
| `XENON_HOST=real` | Usa o sistema de arquivos e o relógio do PC |
| `XENON_NET_ONLINE=1` | Permite acesso à rede real |

As opções de diagnóstico estão em [`src/diag/mod.rs`](src/diag/mod.rs).

## Estrutura

```text
src/
├── app/      inicialização, laço de frames e threads
├── cpu/      interpretador PowerPC, AltiVec e VMX128
├── gpu/      comandos PM4, shaders, texturas, EDRAM e rasterizador
├── kernel/   xboxkrnl, XAM, escalonador e sistema de arquivos virtual
├── loader/   formatos XEX, PE, STFS, XZP, XUR e XUS
├── memory/   memória e barramento
├── host/     integração com o PC: arquivos, rede, entrada e áudio
└── diag/     logs e ferramentas de diagnóstico
tools/        utilitários de extração e análise
docs/         decisões técnicas e histórico do desenvolvimento
```

## Testes

```powershell
cargo test --release
```

O teste `test_stfs_dump` depende de um arquivo de atualização do console (`$SystemUpdate/su20076000_00000000`, na pasta de trabalho) e falha sem ele.

## Créditos

O [Xenia Canary](https://github.com/xenia-canary/xenia-canary) (BSD 3-Clause, Copyright © 2015 Ben Vanik) é a principal referência técnica do projeto, e partes do código foram portadas dele para Rust. A lista está em [docs/THIRD_PARTY.md](docs/THIRD_PARTY.md).

## Aviso legal

Projeto independente, para estudo e preservação, sem vínculo com a Microsoft. Xbox e Xbox 360 são marcas da Microsoft. Use apenas arquivos obtidos do seu próprio console.
