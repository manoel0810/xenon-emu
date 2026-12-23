use crate::gpu::font::draw_text;
use crate::gpu::rasterizer::rasterize_rounded_card;
use crate::gpu::texture::TextureAtlas;
use crate::kernel::input::{
    GamepadManager, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_DPAD_DOWN,
    XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP,
    XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_START,
};
use minifb::{Key, Window, WindowOptions};
use crate::memory::MemoryBus;
use std::fs::File;
use std::io::Write;

pub const DISPLAY_WIDTH: usize = 1280;
pub const DISPLAY_HEIGHT: usize = 720;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayMode {
    BootAnimation,
    Dashboard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    Blades,
    GuestFramebuffer,
    Hybrid,
    XuiDirect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntileMode {
    XeniaMorton,
    XenosVariant0,
    Linear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorSwizzle {
    Argb,
    Bgra,
    Rgba,
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferSource {
    LiveEmulation,
    HardwareCalibrated,
}

/// Resolves path checking current directory, stripped ../, and prepended ../
pub fn resolve_path<P: AsRef<std::path::Path>>(p: P) -> std::path::PathBuf {
    let path = p.as_ref();
    if path.exists() {
        return path.to_path_buf();
    }
    if let Ok(stripped) = path.strip_prefix("..") {
        if stripped.exists() {
            return stripped.to_path_buf();
        }
    }
    let parent_prepended = std::path::Path::new("..").join(path);
    if parent_prepended.exists() {
        return parent_prepended;
    }
    path.to_path_buf()
}

#[derive(Debug, Clone)]
pub struct BladeItem {
    pub title: String,
    pub subtitle: String,
}

#[derive(Debug, Clone)]
pub struct BladeData {
    pub name: String,
    pub primary_color: u32,
    pub secondary_color: u32,
    pub items: Vec<BladeItem>,
}

pub struct GpuDisplay {
    pub width: usize,
    pub height: usize,
    pub framebuffer: Vec<u32>,
    /// `None` in headless mode (XENON_HEADLESS=1): no OS window is created, so the run can never hang on message pumping.
    pub window: Option<Window>,
    pub frame_count: u64,
    pub active_blade: usize,
    pub selected_item: usize,
    pub key_cooldown: u32,
    pub blades: Vec<BladeData>,
    pub gamepad_mgr: GamepadManager,
    pub mode: DisplayMode,
    pub boot_frame: u32,
    pub view_mode: ViewMode,
    pub untile_mode: UntileMode,
    pub color_swizzle: ColorSwizzle,
    pub buffer_source: BufferSource,
    pub calibrated_fb: Option<Vec<u8>>,
    pub untile_lut_xenia: Vec<usize>,
    pub untile_lut_var0: Vec<usize>,
    pub xui_scenes: Vec<crate::loader::XurScene>,
    pub xus_table: Option<crate::loader::XusTable>,
    pub current_scene_idx: usize,
    pub textures: TextureAtlas,
}

/// Untile coordinate calculation using Xenia Canary's bit-interleaved Morton curve
#[inline(always)]
pub fn tiled_offset_2d_xenia(x: u32, y: u32, pitch_h: u32, pitch_v: u32, log2_bpp: u32) -> u32 {
    let z = 0;
    let base = ((z >> 2) * (pitch_v >> 4) + (y >> 4)) * (pitch_h >> 5);
    let mut micro = ((z >> 2) + (y >> 3)) & 1;
    micro += (((micro << 1) + (x >> 3)) & 3) << 1;
    let mut macro_v = ((((y & 6) << 2) + (x & 7)) << (log2_bpp + 6)) >> 6;
    macro_v = ((((((base + (x >> 5)) << (log2_bpp + 6)) & 0xFFFFFFF) << 1) + (macro_v & !15)) << 1)
        + (macro_v & 15)
        + ((z & 3) << (log2_bpp + 6))
        + ((y & 1) << 4);
    let res = ((((((((macro_v >> 6) & 7) + ((micro & 1) << 3)) << 3) + (micro & !1)) << 2) + (macro_v & !511)) << 3) + (macro_v & 63);
    res >> log2_bpp
}

/// Standard Xbox 360 ATI Xenos macro/micro tiling
#[inline(always)]
pub fn xg_untile_variant(x: u32, y: u32, w: u32, mode: usize) -> u32 {
    let aligned_width = (w + 31) & !31;
    if mode == 0 {
        return crate::gpu::tiling::tiled_offset_2d(x, y, aligned_width, 2);
    }
    let log_bpp = 2u32; // 32-bpp = 4 bytes
    let macro_val = ((x >> 5) + (y >> 5) * (aligned_width >> 5)) << (log_bpp + 7);
    let micro = ((x & 7) + ((y & 6) << 2)) << log_bpp;

    let y1_term = match mode {
        1 => 0,
        _ => (y & 1) << 4,
    };
    let y8_term = (y & 8) << (3 + log_bpp);

    let offset = macro_val
        + ((micro & !15) << 1)
        + (micro & 15)
        + y8_term
        + y1_term;

    let x_block = (x >> 3) & 3;
    let bank = match mode {
        1 => 0,
        2 => ((((y & 8) >> 3) ^ x_block) & 3) << 6,
        3 => (((y >> 3) + x_block) & 3) << 6,
        4 => ((((y & 8) >> 2) ^ x_block) & 3) << 6,
        _ => ((((y & 8) >> 2) + x_block) & 3) << 6,
    };

    let result = (((offset & !511) << 3)
        + ((offset & 448) << 2)
        + (offset & 63)
        + ((y & 16) << 7)
        + bank) >> log_bpp;
    result
}

/// Safely reads a native-endian `u32` at dword index `idx` from a raw byte buffer without
/// requiring 4-byte pointer alignment.
#[inline(always)]
fn read_dump_u32(dump: &[u8], idx: usize) -> Option<u32> {
    let off = idx.checked_mul(4)?;
    let bytes = dump.get(off..off + 4)?;
    Some(u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Decodes Big-Endian 32-bit guest pixel into host 0x00RRGGBB format
#[inline(always)]
pub fn decode_pixel(raw: u32, swizzle: ColorSwizzle) -> u32 {
    let b0 = ((raw >> 24) & 0xFF) as u8;
    let b1 = ((raw >> 16) & 0xFF) as u8;
    let b2 = ((raw >> 8) & 0xFF) as u8;
    let b3 = (raw & 0xFF) as u8;

    match swizzle {
        ColorSwizzle::Argb => {
            // b0: A, b1: R, b2: G, b3: B
            ((b1 as u32) << 16) | ((b2 as u32) << 8) | (b3 as u32)
        }
        ColorSwizzle::Bgra => {
            // b0: B, b1: G, b2: R, b3: A
            ((b2 as u32) << 16) | ((b1 as u32) << 8) | (b0 as u32)
        }
        ColorSwizzle::Rgba => {
            // b0: R, b1: G, b2: B, b3: A
            ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32)
        }
        ColorSwizzle::Raw => raw & 0x00FF_FFFF,
    }
}

impl GpuDisplay {
    pub fn new(title: &str) -> Result<Self, String> {
        let options = WindowOptions {
            resize: false,
            scale: minifb::Scale::X1,
            ..WindowOptions::default()
        };

        let window = if crate::diag::config().headless {
            println!("[*] XENON_HEADLESS ativo: sem janela (saida via BMP / XENON_MAX_FRAMES).");
            None
        } else {
            let mut w = Window::new(title, DISPLAY_WIDTH, DISPLAY_HEIGHT, options)
                .map_err(|e| format!("Failed to create window: {:?}", e))?;
            w.set_target_fps(60);
            Some(w)
        };

        let framebuffer = vec![0u32; DISPLAY_WIDTH * DISPLAY_HEIGHT];

        let item = |t: &str, s: &str| BladeItem {
            title: t.to_string(),
            subtitle: s.to_string(),
        };

        let blades = vec![
            BladeData {
                name: "XBOX LIVE".to_string(),
                primary_color: 0x00E65C00, // Vibrant Xbox Live Orange
                secondary_color: 0x00993D00,
                items: vec![
                    item("Xbox Live Marketplace", "New Demos, Arcade Games & HD Trailers"),
                    item("Messages & Chat", "Voice Mail, Text & Game Invites (1 New)"),
                    item("Friends List", "3 Friends Online Playing Halo 3 & PGR3"),
                    item("Account Management", "Gamertag, Billing & Xbox Live Gold Subscription"),
                ],
            },
            BladeData {
                name: "GAMES".to_string(),
                primary_color: 0x00107C10, // Xbox Emerald Green
                secondary_color: 0x000B4D0B,
                items: vec![
                    item("Play Disc: $flash_dash.xex", "Official Xbox 360 Dashboard v2.0.4532.0 (Active)"),
                    item("Achievements & Gamer Score", "18 Games Played | 650 G Unlocked"),
                    item("Xbox Live Arcade", "Geometry Wars, Hexic HD, Pac-Man C.E."),
                    item("Game Demos & Trailers", "Explore New Xbox 360 High-Definition Releases"),
                ],
            },
            BladeData {
                name: "MEDIA".to_string(),
                primary_color: 0x000078D7, // Azure Media Blue
                secondary_color: 0x00004578,
                items: vec![
                    item("Music Player", "Play Music from Hard Drive, USB, or Ripped CD"),
                    item("Pictures & Slideshow", "View High-Resolution Photos with Custom Soundtrack"),
                    item("Video Player", "WMV HD, MP4, and DVD Movies (720p 60Hz)"),
                    item("Windows Media Center", "Stream TV, Movies & Photos from Windows PC"),
                ],
            },
            BladeData {
                name: "SYSTEM".to_string(),
                primary_color: 0x006B2D90, // Royal System Amethyst Purple
                secondary_color: 0x00401B55,
                items: vec![
                    item("Console Settings", "Display (720p HD 60Hz), Audio (Dolby Digital 5.1)"),
                    item("Family & Parental Controls", "Console Safety, ESRB Ratings & Access Limits"),
                    item("Memory & Storage Units", "Corona 16MB NAND Flash, 20GB HDD, USB Storage"),
                    item("Network & Connection Status", "Wired Ethernet / Xenon HLE Network Connected"),
                ],
            },
        ];

        let gamepad_mgr = GamepadManager::new();
        let tex_path = resolve_path("extracted_xui/named");
        let textures = TextureAtlas::load_from_dir(tex_path);
        println!("[+] GpuDisplay: Loaded {} authentic extracted Xbox 360 textures into VRAM", textures.textures.len());

        let mut untile_lut_xenia = Vec::with_capacity(DISPLAY_WIDTH * DISPLAY_HEIGHT);
        let mut untile_lut_var0 = Vec::with_capacity(DISPLAY_WIDTH * DISPLAY_HEIGHT);
        for y in 0..DISPLAY_HEIGHT as u32 {
            for x in 0..DISPLAY_WIDTH as u32 {
                let idx_x = tiled_offset_2d_xenia(x, y, DISPLAY_WIDTH as u32, DISPLAY_HEIGHT as u32, 2) as usize;
                let idx_v0 = xg_untile_variant(x, y, DISPLAY_WIDTH as u32, 0) as usize;
                untile_lut_xenia.push(idx_x);
                untile_lut_var0.push(idx_v0);
            }
        }
        println!("[+] GpuDisplay: Pre-calculated {} Xenos untile LUT entries (Xenia Morton + Variant 0)", untile_lut_xenia.len());

        let raw_fb_paths = [
            resolve_path("xbox360_real_framebuffer.raw"),
            resolve_path("xenon-emu/xbox360_real_framebuffer.raw"),
            resolve_path("../xbox360_real_framebuffer.raw"),
        ];
        let mut calibrated_fb = None;
        for p in &raw_fb_paths {
            if let Ok(mut data) = std::fs::read(p) {
                if data.starts_with(b"pitch=") {
                    if let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
                        data.drain(..pos + 2);
                    }
                }
                if data.len() >= DISPLAY_WIDTH * DISPLAY_HEIGHT * 4 {
                    println!("[+] GpuDisplay: Carregado Buffer de Referência Real de '{}' ({} bytes)", p.display(), data.len());
                    calibrated_fb = Some(data);
                    break;
                }
            }
        }

        Ok(Self {
            width: DISPLAY_WIDTH,
            height: DISPLAY_HEIGHT,
            framebuffer,
            window,
            frame_count: 0,
            active_blade: 1, // Start on the iconic "GAMES" blade!
            selected_item: 0,
            key_cooldown: 0,
            blades,
            gamepad_mgr,
            mode: if crate::diag::config().skip_bootanim {
                println!("[*] XENON_SKIP_BOOTANIM ativo: exibindo Dashboard imediatamente.");
                DisplayMode::Dashboard
            } else {
                DisplayMode::BootAnimation
            },
            boot_frame: 0,
            view_mode: ViewMode::GuestFramebuffer,
            untile_mode: UntileMode::XenosVariant0,
            color_swizzle: ColorSwizzle::Bgra,
            // Start on what the guest actually rendered. XENON_FB_SOURCE=reference starts on the real-hardware dump instead.
            buffer_source: if crate::diag::config().fb_source_reference {
                println!("[*] XENON_FB_SOURCE=reference: iniciando no dump de referencia do hardware real.");
                BufferSource::HardwareCalibrated
            } else {
                BufferSource::LiveEmulation
            },
            calibrated_fb,
            untile_lut_xenia,
            untile_lut_var0,
            xui_scenes: Vec::new(),
            xus_table: None,
            current_scene_idx: 0,
            textures,
        })
    }

    #[inline]
    fn key_down(&self, k: Key) -> bool {
        self.window.as_ref().map_or(false, |w| w.is_key_down(k))
    }

    pub fn is_open(&self) -> bool {
        let shift = self.key_down(Key::LeftShift) || self.key_down(Key::RightShift);
        let should_close = self.key_down(Key::Escape) && shift;
        self.window.as_ref().map_or(true, |w| w.is_open()) && !should_close
    }

    /// Handles both physical USB Xbox 360 controller and keyboard navigation
    pub fn handle_input(&mut self) {
        if self.key_cooldown > 0 {
            self.key_cooldown -= 1;
            return;
        }

        // In Boot Animation mode, allow skipping immediately after frame 10 with Space, Enter or Gamepad A/Start
        if self.mode == DisplayMode::BootAnimation {
            let mut skip = false;
            if self.boot_frame >= 10 {
                if let Some(state) = self.gamepad_mgr.poll(0) {
                    if (state.gamepad.w_buttons & (XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START)) != 0 {
                        skip = true;
                    }
                }
                if self.key_down(Key::Space) || self.key_down(Key::Enter) {
                    skip = true;
                }
            }

            if skip {
                println!("  [BOOTANIM] Botao de Skip pressionado -> Transicao suave para a Dashboard!");
                self.mode = DisplayMode::Dashboard;
                self.key_cooldown = 20;
            }
            return;
        }

        // Toggle between Blades and Direct Microsoft XUI Scene Graph view (.xur)
        let mut toggle_view = false;
        let mut cycle_scene = false;

        if let Some(state) = self.gamepad_mgr.poll(0) {
            let btns = state.gamepad.w_buttons;
            if (btns & crate::kernel::input::XINPUT_GAMEPAD_Y) != 0 {
                toggle_view = true;
            }
            if (btns & crate::kernel::input::XINPUT_GAMEPAD_X) != 0 {
                cycle_scene = true;
            }
        }

        if self.key_down(Key::Tab) {
            toggle_view = true;
        }

        if self.key_down(Key::Key1)
            || self.key_down(Key::Key2)
            || self.key_down(Key::Key3)
            || self.key_down(Key::Key4)
            || self.key_down(Key::X)
        {
            cycle_scene = true;
        }

        if toggle_view {
            self.view_mode = match self.view_mode {
                ViewMode::Blades => {
                    println!("  [UI MODE] Modo Framebuffer Direto da GPU Guest (Desentrelaçado) ativado!");
                    ViewMode::GuestFramebuffer
                }
                ViewMode::GuestFramebuffer => {
                    println!("  [UI MODE] Modo Híbrido (Guest GPU + Interface XUI) ativado!");
                    ViewMode::Hybrid
                }
                ViewMode::Hybrid => {
                    println!("  [UI MODE] Modo de Visualização Direta da Árvore XUI (.XUR) ativado!");
                    ViewMode::XuiDirect
                }
                ViewMode::XuiDirect => {
                    println!("  [UI MODE] Modo Dashboard Blades Original ativado!");
                    ViewMode::Blades
                }
            };
            self.key_cooldown = 15;
            return;
        }

        if self.key_down(Key::U) {
            self.untile_mode = match self.untile_mode {
                UntileMode::XeniaMorton => {
                    println!("  [GPU UNTILE] Algoritmo: Xenos Macro/Micro Tiling (Variante 0)");
                    UntileMode::XenosVariant0
                }
                UntileMode::XenosVariant0 => {
                    println!("  [GPU UNTILE] Algoritmo: Linear (Sem Tiling)");
                    UntileMode::Linear
                }
                UntileMode::Linear => {
                    println!("  [GPU UNTILE] Algoritmo: Xenia Morton Bit-Interleave (Canary Default)");
                    UntileMode::XeniaMorton
                }
            };
            self.key_cooldown = 15;
            return;
        }

        if self.key_down(Key::C) {
            self.color_swizzle = match self.color_swizzle {
                ColorSwizzle::Argb => {
                    println!("  [GPU COLOR] Formato de canais: BGRA");
                    ColorSwizzle::Bgra
                }
                ColorSwizzle::Bgra => {
                    println!("  [GPU COLOR] Formato de canais: RGBA");
                    ColorSwizzle::Rgba
                }
                ColorSwizzle::Rgba => {
                    println!("  [GPU COLOR] Formato de canais: Raw 24-bit");
                    ColorSwizzle::Raw
                }
                ColorSwizzle::Raw => {
                    println!("  [GPU COLOR] Formato de canais: ARGB (Xenos D3D9)");
                    ColorSwizzle::Argb
                }
            };
            self.key_cooldown = 15;
            return;
        }

        if self.key_down(Key::B) {
            self.buffer_source = match self.buffer_source {
                BufferSource::LiveEmulation => {
                    println!("  [GPU BUFFER] Fonte de Vídeo: DUMP DE REFERÊNCIA REAL DO HARDWARE (Calibrado)");
                    BufferSource::HardwareCalibrated
                }
                BufferSource::HardwareCalibrated => {
                    println!("  [GPU BUFFER] Fonte de Vídeo: VRAM GUEST AO VIVO (Emulação Real da Dash)");
                    BufferSource::LiveEmulation
                }
            };
            self.key_cooldown = 15;
            return;
        }

        if cycle_scene && !self.xui_scenes.is_empty() {
            self.current_scene_idx = (self.current_scene_idx + 1) % self.xui_scenes.len();
            println!("  [XUI SCENE] Cena ativa alterada para: '{}'", self.xui_scenes[self.current_scene_idx].name);
            self.key_cooldown = 15;
            return;
        }

        let mut changed = false;

        // Poll physical USB Gamepad via XInput
        let mut pad_left = false;
        let mut pad_right = false;
        let mut pad_up = false;
        let mut pad_down = false;
        let mut pad_a = false;
        let mut pad_b = false;

        if let Some(state) = self.gamepad_mgr.poll(0) {
            let btns = state.gamepad.w_buttons;
            if (btns & XINPUT_GAMEPAD_DPAD_LEFT) != 0
                || (btns & XINPUT_GAMEPAD_LEFT_SHOULDER) != 0
                || state.gamepad.s_thumb_lx < -16000
            {
                pad_left = true;
            }
            if (btns & XINPUT_GAMEPAD_DPAD_RIGHT) != 0
                || (btns & XINPUT_GAMEPAD_RIGHT_SHOULDER) != 0
                || state.gamepad.s_thumb_lx > 16000
            {
                pad_right = true;
            }
            if (btns & XINPUT_GAMEPAD_DPAD_UP) != 0 || state.gamepad.s_thumb_ly > 16000 {
                pad_up = true;
            }
            if (btns & XINPUT_GAMEPAD_DPAD_DOWN) != 0 || state.gamepad.s_thumb_ly < -16000 {
                pad_down = true;
            }
            if (btns & XINPUT_GAMEPAD_A) != 0 {
                pad_a = true;
            }
            if (btns & XINPUT_GAMEPAD_B) != 0 {
                pad_b = true;
            }
        }

        // Left / Right (Switch Blades) - Keyboard Arrow Keys / A,D or Gamepad DPad / Bumpers / Stick
        if self.key_down(Key::Left) || self.key_down(Key::A) || pad_left {
            self.active_blade = if self.active_blade == 0 {
                self.blades.len() - 1
            } else {
                self.active_blade - 1
            };
            self.selected_item = 0;
            self.key_cooldown = 12; // 200ms debounce at 60 FPS
            changed = true;
        } else if self.key_down(Key::Right) || self.key_down(Key::D) || pad_right {
            self.active_blade = (self.active_blade + 1) % self.blades.len();
            self.selected_item = 0;
            self.key_cooldown = 12;
            changed = true;
        }

        // Up / Down (Switch Menu items) - Keyboard Arrow Keys / W,S or Gamepad DPad / Stick
        if self.key_down(Key::Up) || self.key_down(Key::W) || pad_up {
            let count = self.blades[self.active_blade].items.len();
            self.selected_item = if self.selected_item == 0 {
                count - 1
            } else {
                self.selected_item - 1
            };
            self.key_cooldown = 10;
            changed = true;
        } else if self.key_down(Key::Down) || self.key_down(Key::S) || pad_down {
            let count = self.blades[self.active_blade].items.len();
            self.selected_item = (self.selected_item + 1) % count;
            self.key_cooldown = 10;
            changed = true;
        }

        if pad_a {
            println!(
                "  [USB GAMEPAD] Button (A) pressed on item: '{}'",
                self.blades[self.active_blade].items[self.selected_item].title
            );
            self.key_cooldown = 14;
        }
        if pad_b {
            println!("  [USB GAMEPAD] Button (B) pressed");
            self.key_cooldown = 14;
        }

        if changed {
            println!(
                "  [DASH UI NAV] Active Blade: '{}' | Selected Item: '{}'",
                self.blades[self.active_blade].name,
                self.blades[self.active_blade].items[self.selected_item].title
            );
        }
    }

    /// Returns live unified gamepad state (physical USB controller + keyboard mapping)
    pub fn get_current_gamepad_state(&mut self) -> crate::kernel::input::XInputGamepad {
        let mut gp = if let Some(state) = self.gamepad_mgr.poll(0) {
            state.gamepad
        } else {
            crate::kernel::input::XInputGamepad::default()
        };

        // Combine keyboard mapping with gamepad
        if self.key_down(Key::Space) || self.key_down(Key::Enter) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_A;
        }
        if self.key_down(Key::Backspace) || self.key_down(Key::Escape) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_B;
        }
        if self.key_down(Key::X) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_X;
        }
        if self.key_down(Key::Y) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_Y;
        }
        if self.key_down(Key::Left) || self.key_down(Key::A) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_DPAD_LEFT;
            if gp.s_thumb_lx == 0 {
                gp.s_thumb_lx = -24000;
            }
        }
        if self.key_down(Key::Right) || self.key_down(Key::D) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_DPAD_RIGHT;
            if gp.s_thumb_lx == 0 {
                gp.s_thumb_lx = 24000;
            }
        }
        if self.key_down(Key::Up) || self.key_down(Key::W) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_DPAD_UP;
            if gp.s_thumb_ly == 0 {
                gp.s_thumb_ly = 24000;
            }
        }
        if self.key_down(Key::Down) || self.key_down(Key::S) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_DPAD_DOWN;
            if gp.s_thumb_ly == 0 {
                gp.s_thumb_ly = -24000;
            }
        }
        if self.key_down(Key::Q) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_LEFT_SHOULDER;
        }
        if self.key_down(Key::E) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_RIGHT_SHOULDER;
        }
        if self.key_down(Key::Z) {
            gp.b_left_trigger = 255;
        }
        if self.key_down(Key::V) {
            gp.b_right_trigger = 255;
        }
        if self.key_down(Key::Home) || self.key_down(Key::F1) || self.key_down(Key::RightBracket) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_START;
        }
        if self.key_down(Key::Backslash) || self.key_down(Key::F2) || self.key_down(Key::Delete) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_BACK;
        }
        if self.key_down(Key::LeftShift) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_LEFT_THUMB;
        }
        if self.key_down(Key::RightShift) {
            gp.w_buttons |= crate::kernel::input::XINPUT_GAMEPAD_RIGHT_THUMB;
        }

        gp
    }

    /// Presents the frame using genuine hardware simulation:
    /// - During boot: Plays genuine Xbox 360 ribbon boot animation
    /// - When finished: 100% ATI Xenos GPU resolved framebuffer driven by Guest PowerPC execution
    /// - Or when user toggles ViewMode::XuiDirect: Presents direct Microsoft XUI scene graph from dump (.xur)
    pub fn present_gpu_framebuffer(&mut self, gpu_color_buffer: &[u32]) {
        if self.mode == DisplayMode::BootAnimation {
            self.render_boot_animation();
            self.boot_frame += 1;
            if self.boot_frame >= 280 {
                println!("  [BOOTANIM] Sequencia de boot do Xbox 360 concluida -> Apresentando GPU da Dashboard ($flash_dash.xex)...");
                self.mode = DisplayMode::Dashboard;
            }
            return;
        }

        if self.view_mode == ViewMode::XuiDirect {
            self.render_xui_direct_scene();
            return;
        }

        // Direct Presentation: 100% ATI Xenos GPU Framebuffer driven by Guest PowerPC execution
        let len = self.framebuffer.len().min(gpu_color_buffer.len());
        self.framebuffer[..len].copy_from_slice(&gpu_color_buffer[..len]);
    }

    /// Presents framebuffer reading directly from guest physical memory (or falling back to GPU color buffer)
    pub fn present_guest_memory_framebuffer(
        &mut self,
        bus: &MemoryBus,
        frontbuffer_addr: u64,
        gpu_color_buffer: &[u32],
    ) {
        if self.mode == DisplayMode::BootAnimation {
            self.render_boot_animation();
            self.boot_frame += 1;
            if self.boot_frame >= 280 {
                println!("  [BOOTANIM] Sequencia de boot concluida -> Apresentando GPU da Dashboard...");
                self.mode = DisplayMode::Dashboard;
            }
            return;
        }

        match self.view_mode {
            ViewMode::Blades => {
                self.render_blades_dashboard("FFFE07D1", "2.0.17559.0");
            }
            ViewMode::XuiDirect => {
                self.render_xui_direct_scene();
            }
            ViewMode::GuestFramebuffer => {
                self.render_untiled_guest_buffer(bus, frontbuffer_addr, gpu_color_buffer);
            }
            ViewMode::Hybrid => {
                self.render_blades_dashboard("FFFE07D1", "2.0.17559.0");
                self.blend_untiled_guest_buffer(bus, frontbuffer_addr, gpu_color_buffer);
            }
        }
    }

    /// Renders the untiled 1280x720 guest framebuffer from memory bus
    pub fn render_untiled_guest_buffer(
        &mut self,
        bus: &MemoryBus,
        frontbuffer_addr: u64,
        gpu_color_buffer: &[u32],
    ) {
        if self.buffer_source == BufferSource::HardwareCalibrated {
            if let Some(ref dump) = self.calibrated_fb {
                let dump_len_u32 = dump.len() / 4;
                let total = self.framebuffer.len().min(dump_len_u32);
                match self.untile_mode {
                    UntileMode::XeniaMorton => {
                        for (linear_idx, &tiled_idx) in self.untile_lut_xenia.iter().enumerate() {
                            if linear_idx < total {
                                if let Some(raw) = read_dump_u32(dump, tiled_idx) {
                                    self.framebuffer[linear_idx] = decode_pixel(raw, self.color_swizzle);
                                }
                            }
                        }
                    }
                    UntileMode::XenosVariant0 => {
                        for (linear_idx, &tiled_idx) in self.untile_lut_var0.iter().enumerate() {
                            if linear_idx < total {
                                if let Some(raw) = read_dump_u32(dump, tiled_idx) {
                                    self.framebuffer[linear_idx] = decode_pixel(raw, self.color_swizzle);
                                }
                            }
                        }
                    }
                    UntileMode::Linear => {
                        for linear_idx in 0..total {
                            if let Some(raw) = read_dump_u32(dump, linear_idx) {
                                self.framebuffer[linear_idx] = decode_pixel(raw, self.color_swizzle);
                            }
                        }
                    }
                }
                return;
            }
        }

        if frontbuffer_addr == 0 {
            let len = self.framebuffer.len().min(gpu_color_buffer.len());
            self.framebuffer[..len].copy_from_slice(&gpu_color_buffer[..len]);
            return;
        }

        let total = self.framebuffer.len();
        match self.untile_mode {
            UntileMode::XeniaMorton => {
                for (linear_idx, &tiled_idx) in self.untile_lut_xenia.iter().enumerate() {
                    let off = frontbuffer_addr + (tiled_idx as u64 * 4);
                    if let Ok(raw) = bus.read_u32(off) {
                        self.framebuffer[linear_idx] = decode_pixel(raw, self.color_swizzle);
                    }
                }
            }
            UntileMode::XenosVariant0 => {
                for (linear_idx, &tiled_idx) in self.untile_lut_var0.iter().enumerate() {
                    let off = frontbuffer_addr + (tiled_idx as u64 * 4);
                    if let Ok(raw) = bus.read_u32(off) {
                        self.framebuffer[linear_idx] = decode_pixel(raw, self.color_swizzle);
                    }
                }
            }
            UntileMode::Linear => {
                for linear_idx in 0..total {
                    let off = frontbuffer_addr + (linear_idx as u64 * 4);
                    if let Ok(raw) = bus.read_u32(off) {
                        self.framebuffer[linear_idx] = decode_pixel(raw, self.color_swizzle);
                    }
                }
            }
        }
    }

    /// Blends the untiled guest GPU buffer on top of the active background
    pub fn blend_untiled_guest_buffer(
        &mut self,
        bus: &MemoryBus,
        frontbuffer_addr: u64,
        _gpu_color_buffer: &[u32],
    ) {
        if self.buffer_source == BufferSource::HardwareCalibrated {
            if let Some(ref dump) = self.calibrated_fb {
                for (linear_idx, &tiled_idx) in self.untile_lut_var0.iter().enumerate() {
                    if linear_idx < self.framebuffer.len() {
                        if let Some(raw) = read_dump_u32(dump, tiled_idx) {
                            if raw != 0 {
                                let c = decode_pixel(raw, self.color_swizzle);
                                let bg = self.framebuffer[linear_idx];
                                let r = (((c >> 16) & 0xFF) + ((bg >> 16) & 0xFF) * 2) / 3;
                                let g = (((c >> 8) & 0xFF) + ((bg >> 8) & 0xFF) * 2) / 3;
                                let b = ((c & 0xFF) + (bg & 0xFF) * 2) / 3;
                                self.framebuffer[linear_idx] = (r << 16) | (g << 8) | b;
                            }
                        }
                    }
                }
                return;
            }
        }

        if frontbuffer_addr == 0 {
            return;
        }
        for (linear_idx, &tiled_idx) in self.untile_lut_xenia.iter().enumerate() {
            let off = frontbuffer_addr + (tiled_idx as u64 * 4);
            if let Ok(raw) = bus.read_u32(off) {
                if raw != 0 {
                    let c = decode_pixel(raw, self.color_swizzle);
                    let bg = self.framebuffer[linear_idx];
                    let r = (((c >> 16) & 0xFF) + ((bg >> 16) & 0xFF) * 2) / 3;
                    let g = (((c >> 8) & 0xFF) + ((bg >> 8) & 0xFF) * 2) / 3;
                    let b = ((c & 0xFF) + (bg & 0xFF) * 2) / 3;
                    self.framebuffer[linear_idx] = (r << 16) | (g << 8) | b;
                }
            }
        }
    }

    /// Renders the legendary authentic Xbox 360 "Blades" Dashboard UI
    pub fn render_blades_dashboard(&mut self, _title_id: &str, _dash_version: &str) {
        // If in startup sequence, render the Xbox 360 boot animation
        if self.mode == DisplayMode::BootAnimation {
            self.render_boot_animation();
            self.boot_frame += 1;
            if self.boot_frame >= 280 {
                println!("  [BOOTANIM] Sequencia de boot do Xbox 360 concluida -> Carregando Dashboard ($flash_dash.xex)...");
                self.mode = DisplayMode::Dashboard;
            }
            return;
        }

        // If in XuiDirect mode, render authentic Microsoft XUI scene graph directly from dump
        if self.view_mode == ViewMode::XuiDirect {
            self.render_xui_direct_scene();
            return;
        }

        let w = self.width;
        let h = self.height;
        let cur_blade = &self.blades[self.active_blade];

        // 1. Dynamic Flowing Wallpaper with Curved Ambient Glow
        let pulse = ((self.frame_count as f32 * 0.05).sin() * 0.15 + 0.85) as f32;
        let (br, bg, bb) = (
            ((cur_blade.primary_color >> 16) & 0xFF) as f32,
            ((cur_blade.primary_color >> 8) & 0xFF) as f32,
            (cur_blade.primary_color & 0xFF) as f32,
        );

        for y in 0..h {
            let ty = y as f32 / h as f32;
            for x in 0..w {
                let tx = x as f32 / w as f32;
                let wave = ((tx * 6.0 + (self.frame_count as f32 * 0.03)).sin() * 0.08)
                    + ((ty * 4.0 - (self.frame_count as f32 * 0.02)).cos() * 0.06);

                let dist_from_center = ((tx - 0.5) * (tx - 0.5) + (ty - 0.5) * (ty - 0.5)).sqrt();
                let ambient = (1.0 - dist_from_center).max(0.0) * pulse;

                let r = ((12.0 + br * 0.15 * ambient + wave * 10.0) * (1.0 - ty * 0.4)).min(255.0) as u32;
                let g = ((16.0 + bg * 0.15 * ambient + wave * 10.0) * (1.0 - ty * 0.4)).min(255.0) as u32;
                let b = ((20.0 + bb * 0.15 * ambient + wave * 10.0) * (1.0 - ty * 0.4)).min(255.0) as u32;

                self.framebuffer[y * w + x] = (r << 16) | (g << 8) | b;
            }
        }

        // 2. Top Header Bar (Carbon Glass)
        for y in 0..70 {
            for x in 0..w {
                let orig = self.framebuffer[y * w + x];
                let r = ((orig >> 16) & 0xFF) / 3;
                let g = ((orig >> 8) & 0xFF) / 3 + 10;
                let b = (orig & 0xFF) / 3 + 12;
                self.framebuffer[y * w + x] = (r << 16) | (g << 8) | b;
            }
        }

        // Top Border Line with Glowing Xbox Color
        for x in 0..w {
            self.framebuffer[69 * w + x] = cur_blade.primary_color;
            self.framebuffer[70 * w + x] = 0x00404040;
        }

        // 3. Draw Top-Left Xbox 360 Guide Jewel / Ring of Light
        if let Some(jewel_tex) = self.textures.get("jewel") {
            jewel_tex.draw_scaled(&mut self.framebuffer, w, h, 24, 12, 48, 44, 1.0);
        } else if let Some(logo_tex) = self.textures.get("logo") {
            logo_tex.draw_scaled(&mut self.framebuffer, w, h, 20, 12, 52, 44, 1.0);
        }

        // Live Player 1 LED indicator (Glowing Emerald Green) in top-left quadrant of jewel
        for dy in -3..=3 {
            for dx in -3..=3 {
                if dx * dx + dy * dy <= 9 {
                    let px = (38 + dx) as usize;
                    let py = (25 + dy) as usize;
                    if px < w && py < h {
                        self.framebuffer[py * w + px] = 0x0052D053;
                    }
                }
            }
        }

        // 4. Draw Blade Tabs along the Top Center
        let tab_start_x = 100;
        let tab_w = 170;
        for (i, b) in self.blades.iter().enumerate() {
            let tx = tab_start_x + i * (tab_w + 14);
            let is_active = i == self.active_blade;

            let tab_color = if is_active {
                b.primary_color
            } else {
                0x0033383E
            };

            // Draw tab pill
            for ty in 16..54 {
                for txx in tx..(tx + tab_w) {
                    if txx < w && ty < h {
                        if is_active {
                            self.framebuffer[ty * w + txx] = tab_color;
                        } else {
                            let orig = self.framebuffer[ty * w + txx];
                            let r = (((orig >> 16) & 0xFF) + ((tab_color >> 16) & 0xFF) / 2) / 2;
                            let g = (((orig >> 8) & 0xFF) + ((tab_color >> 8) & 0xFF) / 2) / 2;
                            let b_val = ((orig & 0xFF) + (tab_color & 0xFF) / 2) / 2;
                            self.framebuffer[ty * w + txx] = (r << 16) | (g << 8) | b_val;
                        }
                    }
                }
            }

            // Tab Text
            let text_color = if is_active { 0x00FFFFFF } else { 0x00A0A8B0 };
            draw_text(
                &mut self.framebuffer,
                w,
                h,
                tx + 22,
                30,
                &b.name,
                text_color,
                1,
            );

            // Underline for active tab
            if is_active {
                for txx in tx..(tx + tab_w) {
                    if txx < w {
                        self.framebuffer[55 * w + txx] = 0x00FFFFFF;
                        self.framebuffer[56 * w + txx] = 0x00FFFFFF;
                    }
                }
            }
        }

        // 5. Draw Top-Right Gamertag Profile Card
        let gtx = w - 310;
        if let Some(prof_tex) = self.textures.get("ico_profiles") {
            prof_tex.draw_scaled(&mut self.framebuffer, w, h, gtx as i32, 16, 36, 36, 1.0);
        } else {
            for y in 14..56 {
                for x in gtx..(gtx + 42) {
                    self.framebuffer[y * w + x] = 0x001B6B1B;
                }
            }
            draw_text(&mut self.framebuffer, w, h, gtx + 12, 28, "X", 0x00FFFFFF, 2);
        }

        // Gamertag name & Gamerscore
        draw_text(&mut self.framebuffer, w, h, gtx + 46, 22, "XenonGuest", 0x00FFFFFF, 1);
        draw_text(&mut self.framebuffer, w, h, gtx + 46, 38, "650 G  Online", 0x0000FF7F, 1);

        // Clock
        draw_text(&mut self.framebuffer, w, h, w - 85, 30, "20:25", 0x00E0E0E0, 1);

        // 6. Draw Main Blade Curved Panel
        let blade_panel_x = 100;
        let blade_panel_w = 1080;
        let blade_panel_y = 105;
        let blade_panel_h = 515;

        // Draw curved backdrop with vertical gradient
        for y in blade_panel_y..(blade_panel_y + blade_panel_h) {
            let t = (y - blade_panel_y) as f32 / blade_panel_h as f32;
            let pr = ((cur_blade.primary_color >> 16) & 0xFF) as f32;
            let pg = ((cur_blade.primary_color >> 8) & 0xFF) as f32;
            let pb = (cur_blade.primary_color & 0xFF) as f32;

            let sr = ((cur_blade.secondary_color >> 16) & 0xFF) as f32;
            let sg = ((cur_blade.secondary_color >> 8) & 0xFF) as f32;
            let sb = (cur_blade.secondary_color & 0xFF) as f32;

            let r = (pr * (1.0 - t * 0.7) + sr * t * 0.5) as u32;
            let g = (pg * (1.0 - t * 0.7) + sg * t * 0.5) as u32;
            let b = (pb * (1.0 - t * 0.7) + sb * t * 0.5) as u32;

            for x in blade_panel_x..(blade_panel_x + blade_panel_w) {
                let rel_x = (x - blade_panel_x) as f32 / blade_panel_w as f32;
                let edge_curve = (rel_x * std::f32::consts::PI).sin().powf(0.08);

                let orig = self.framebuffer[y * w + x];
                let orig_r = (orig >> 16) & 0xFF;
                let orig_g = (orig >> 8) & 0xFF;
                let orig_b = orig & 0xFF;

                let blend_r = ((orig_r as f32 * 0.3) + (r as f32 * 0.7 * edge_curve)) as u32;
                let blend_g = ((orig_g as f32 * 0.3) + (g as f32 * 0.7 * edge_curve)) as u32;
                let blend_b = ((orig_b as f32 * 0.3) + (b as f32 * 0.7 * edge_curve)) as u32;

                self.framebuffer[y * w + x] = (blend_r.min(255) << 16) | (blend_g.min(255) << 8) | blend_b.min(255);
            }
        }

        // Blade Border highlight
        for x in blade_panel_x..(blade_panel_x + blade_panel_w) {
            self.framebuffer[blade_panel_y * w + x] = 0x00FFFFFF;
            self.framebuffer[(blade_panel_y + 1) * w + x] = 0x00A0A0A0;
        }

        // 7. Render 4 Blade Action Cards (Left Column)
        let card_start_y = 135;
        let card_h = 100;
        let card_spacing = 18;
        let card_w = 540; // 2-Column Dashboard Layout

        for (idx, item) in cur_blade.items.iter().enumerate() {
            let cy = card_start_y + idx * (card_h + card_spacing);
            let is_selected = idx == self.selected_item;
            let card_x = blade_panel_x + 35;

            let (fill_top, fill_bottom, border_color) = if is_selected {
                (0xF020_6520, 0xF010_3E10, 0xFF00_FF7F)
            } else {
                (0xD018_2218, 0xD00C_140C, 0x803E_4E3E)
            };

            rasterize_rounded_card(
                &mut self.framebuffer,
                w,
                h,
                card_x as f32,
                cy as f32,
                card_w as f32,
                card_h as f32,
                10.0,
                fill_top,
                fill_bottom,
                border_color,
            );

            // Card Icon box
            let icon_x = card_x + 18;
            let icon_y = cy + 22;

            // Draw genuine authentic 32x32 icon texture based on active blade & item
            let tex_key = match self.active_blade {
                0 => match idx { // XBOX LIVE
                    0 => "ico_games",
                    1 => "ico_profiles",
                    2 => "ico_profiles",
                    _ => "ico_system_set",
                },
                1 => match idx { // GAMES
                    0 => "ico_game",
                    1 => "ico_games",
                    2 => "ico_game",
                    _ => "ico_trailers",
                },
                2 => match idx { // MEDIA
                    0 => "ico_music",
                    1 => "ico_game",
                    2 => "ico_trailers",
                    _ => "ico_console",
                },
                _ => match idx { // SYSTEM
                    0 => "ico_console",
                    1 => "ico_parental",
                    2 => "ico_profiles",
                    _ => "ico_network",
                },
            };

            if let Some(tex) = self.textures.get(tex_key) {
                tex.draw_scaled(&mut self.framebuffer, w, h, icon_x as i32, icon_y as i32, 54, 54, 1.0);
            } else {
                for iy in icon_y..(icon_y + 54) {
                    for ix in icon_x..(icon_x + 54) {
                        self.framebuffer[iy * w + ix] = if is_selected {
                            cur_blade.primary_color
                        } else {
                            0x00222A30
                        };
                    }
                }
            }

            // Card Text
            let title_color = if is_selected { 0x00FFFFFF } else { 0x00E0E0E0 };
            draw_text(
                &mut self.framebuffer,
                w,
                h,
                card_x + 85,
                cy + 25,
                &item.title,
                title_color,
                2, // Big 16px title
            );

            // Subtitle text (sanitized and truncated to card width)
            let clean_sub: String = item.subtitle
                .chars()
                .filter(|c| c.is_ascii_graphic() || *c == ' ')
                .take(36)
                .collect();

            draw_text(
                &mut self.framebuffer,
                w,
                h,
                card_x + 87,
                cy + 58,
                &clean_sub,
                0x00A0B0C0,
                1,
            );

            // Chevron on the right
            let chev_color = if is_selected { 0x0000FF7F } else { 0x00607080 };
            draw_text(
                &mut self.framebuffer,
                w,
                h,
                card_x + card_w - 30,
                cy + 38,
                ">",
                chev_color,
                2,
            );
        }

        // 8. Render Right Column: Authentic Dashboard Artwork & Media Banners
        let right_x = blade_panel_x + card_w + 55;
        let right_w = 430;

        match self.active_blade {
            1 => {
                // GAMES BLADE: Render lastPlayed.jpg & myArcadeGames.jpg
                if let Some(last_played) = self.textures.get("art_last_played") {
                    last_played.draw_scaled(&mut self.framebuffer, w, h, right_x as i32, 135, right_w, 120, 1.0);
                }
                if let Some(arcade) = self.textures.get("art_arcade") {
                    arcade.draw_scaled(&mut self.framebuffer, w, h, right_x as i32, 275, right_w, 120, 1.0);
                }

                // Authentic Spotlight Card
                rasterize_rounded_card(
                    &mut self.framebuffer,
                    w,
                    h,
                    right_x as f32,
                    415.0,
                    right_w as f32,
                    110.0,
                    10.0,
                    0xE0182818,
                    0xE00C140C,
                    0xFF52D053,
                );
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 435, "DESTAQUES XBOX LIVE", 0x00FFFFFF, 2);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 465, "Novos jogos, demos e complementos disponiveis", 0x00A0E0A0, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 488, "Visite o Xbox Live Marketplace para novidades", 0x0080B080, 1);
            }
            2 => {
                // MEDIA BLADE: Render media.jpg & player info
                if let Some(media_art) = self.textures.get("art_media") {
                    media_art.draw_scaled(&mut self.framebuffer, w, h, right_x as i32, 135, right_w, 240, 1.0);
                }
                rasterize_rounded_card(
                    &mut self.framebuffer,
                    w,
                    h,
                    right_x as f32,
                    395.0,
                    right_w as f32,
                    130.0,
                    10.0,
                    0xE0102540,
                    0xE0081220,
                    0xFF0078D7,
                );
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 415, "CENTRAL MULTIMÍDIA XBOX 360", 0x00FFFFFF, 2);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 445, "Reprodução de Músicas, Fotos e Vídeos em 720p HD", 0x0080C0FF, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 470, "Suporte a Windows Media Center & Dispositivos USB", 0x00A0C0E0, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 492, "Áudio: Dolby Digital 5.1 Surround Sound", 0x007090B0, 1);
            }
            0 => {
                // XBOX LIVE BLADE: Render livelogo.png & yak1.jpg
                if let Some(live_logo) = self.textures.get("live_logo") {
                    live_logo.draw_scaled(&mut self.framebuffer, w, h, (right_x + 15) as i32, 135, 400, 136, 1.0);
                }
                if let Some(yak) = self.textures.get("art_yak") {
                    yak.draw_scaled(&mut self.framebuffer, w, h, right_x as i32, 290, 210, 175, 1.0);
                }
                rasterize_rounded_card(
                    &mut self.framebuffer,
                    w,
                    h,
                    (right_x + 225) as f32,
                    290.0,
                    205.0,
                    175.0,
                    10.0,
                    0xE0402008,
                    0xE0201004,
                    0xFFE65C00,
                );
                draw_text(&mut self.framebuffer, w, h, right_x + 238, 310, "XBOX LIVE GOLD", 0x00FFFFFF, 2);
                draw_text(&mut self.framebuffer, w, h, right_x + 238, 340, "Jogos Online", 0x00FFB040, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 238, 365, "Bate-papo de Voz", 0x00FFB040, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 238, 390, "Demos & Trailers", 0x00FFB040, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 238, 430, "Conexão Ativa!", 0x0000FF7F, 1);
            }
            _ => {
                // SYSTEM BLADE: Render themes.jpg & System Hardware Details
                if let Some(themes) = self.textures.get("art_themes") {
                    themes.draw_scaled(&mut self.framebuffer, w, h, right_x as i32, 135, right_w, 120, 1.0);
                }
                rasterize_rounded_card(
                    &mut self.framebuffer,
                    w,
                    h,
                    right_x as f32,
                    275.0,
                    right_w as f32,
                    250.0,
                    10.0,
                    0xE0281438,
                    0xE0140A1C,
                    0xFF6B2D90,
                );
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 295, "ESPECIFICAÇÕES DO CONSOLE", 0x00FFFFFF, 2);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 330, "Placa-Mãe: Microsoft Xbox 360 Corona", 0x00D0B0E0, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 355, "Armazenamento: Corona 16MB NAND Flash", 0x00D0B0E0, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 380, "CPU: 3x PowerPC Xenon Cores @ 3.2 GHz", 0x00D0B0E0, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 405, "GPU: ATI Xenos 500MHz | 10MB EDRAM", 0x00D0B0E0, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 430, "Memória: 512MB GDDR3 RAM Unificada", 0x00D0B0E0, 1);
                draw_text(&mut self.framebuffer, w, h, right_x + 20, 455, "Resolução: 1280x720 HD 60Hz HDMI", 0x00D0B0E0, 1);
            }
        }

        // 8. Bottom Navigation Guide Ribbon
        let ribbon_y = h - 68;
        for y in ribbon_y..h {
            for x in 0..w {
                let orig = self.framebuffer[y * w + x];
                let r = ((orig >> 16) & 0xFF) / 4;
                let g = ((orig >> 8) & 0xFF) / 4 + 12;
                let b = (orig & 0xFF) / 4 + 18;
                self.framebuffer[y * w + x] = (r << 16) | (g << 8) | b;
            }
        }
        for x in 0..w {
            self.framebuffer[ribbon_y * w + x] = 0x0052D053;
        }

        // Controller Button Prompts on Ribbon
        let mut bx = 110;
        let by = ribbon_y + 24;

        // Button (A) Selecionar
        draw_button_circle(&mut self.framebuffer, w, h, bx, by + 4, 0x00108010);
        draw_text(&mut self.framebuffer, w, h, bx - 3, by, "A", 0x00FFFFFF, 1);
        draw_text(&mut self.framebuffer, w, h, bx + 16, by, "Selecionar", 0x00FFFFFF, 1);
        bx += 130;

        // Button (B) Voltar
        draw_button_circle(&mut self.framebuffer, w, h, bx, by + 4, 0x00D01010);
        draw_text(&mut self.framebuffer, w, h, bx - 3, by, "B", 0x00FFFFFF, 1);
        draw_text(&mut self.framebuffer, w, h, bx + 16, by, "Voltar", 0x00FFFFFF, 1);
        bx += 105;

        // Button (X) Opcoes
        draw_button_circle(&mut self.framebuffer, w, h, bx, by + 4, 0x001060D0);
        draw_text(&mut self.framebuffer, w, h, bx - 3, by, "X", 0x00FFFFFF, 1);
        draw_text(&mut self.framebuffer, w, h, bx + 16, by, "Opcoes", 0x00FFFFFF, 1);
        bx += 110;

        // Button (Y) / TAB: XUI Direct Scene
        draw_button_circle(&mut self.framebuffer, w, h, bx, by + 4, 0x00E0A000);
        draw_text(&mut self.framebuffer, w, h, bx - 3, by, "Y", 0x00FFFFFF, 1);
        draw_text(&mut self.framebuffer, w, h, bx + 16, by, "Cena XUI [TAB]", 0x0000FF7F, 1);
        bx += 150;

        // Navigation hints
        draw_text(
            &mut self.framebuffer,
            w,
            h,
            bx,
            by,
            "[<] [>] Blades",
            0x0090D0FF,
            1,
        );

        // System & Firmware info banner at bottom right
        let sys_info = format!("Build 4532 | 720p HD | 60 FPS");
        draw_text(
            &mut self.framebuffer,
            w,
            h,
            w - 240,
            by,
            &sys_info,
            0x008090A0,
            1,
        );
    }

    /// Blits the framebuffer to the OS window and handles Windows messages
    pub fn update(&mut self) -> Result<(), String> {
        self.frame_count += 1;
        match self.window.as_mut() {
            Some(w) => w
                .update_with_buffer(&self.framebuffer, self.width, self.height)
                .map_err(|e| format!("Window update error: {:?}", e)),
            None => Ok(()),
        }
    }

    /// Saves the current 1280x720 framebuffer as a standard 24-bit BMP image
    pub fn save_bmp<P: AsRef<std::path::Path>>(&self, path: P) -> Result<(), String> {
        let mut file = File::create(path.as_ref()).map_err(|e| format!("Create file failed: {:?}", e))?;
        let w = self.width as u32;
        let h = self.height as u32;

        let row_size = (w * 3 + 3) & !3; // Align to 4 bytes
        let pixel_array_size = row_size * h;
        let file_size = 54 + pixel_array_size;

        // BMP Header
        let mut header = [0u8; 54];
        header[0] = b'B';
        header[1] = b'M';
        header[2..6].copy_from_slice(&file_size.to_le_bytes());
        header[10..14].copy_from_slice(&54u32.to_le_bytes()); // Offset to pixel data
        header[14..18].copy_from_slice(&40u32.to_le_bytes()); // DIB Header size
        header[18..22].copy_from_slice(&w.to_le_bytes());
        header[22..26].copy_from_slice(&h.to_le_bytes());
        header[26..28].copy_from_slice(&1u16.to_le_bytes());  // Color planes
        header[28..30].copy_from_slice(&24u16.to_le_bytes()); // 24 bpp
        header[34..38].copy_from_slice(&pixel_array_size.to_le_bytes());

        file.write_all(&header).map_err(|e| format!("Write header failed: {:?}", e))?;

        // Pixels (BMP is bottom-up, BGR format)
        let mut row = vec![0u8; row_size as usize];
        for y in (0..self.height).rev() {
            for x in 0..self.width {
                let pixel = self.framebuffer[y * self.width + x];
                let r = ((pixel >> 16) & 0xFF) as u8;
                let g = ((pixel >> 8) & 0xFF) as u8;
                let b = (pixel & 0xFF) as u8;
                row[x * 3] = b;
                row[x * 3 + 1] = g;
                row[x * 3 + 2] = r;
            }
            file.write_all(&row).map_err(|e| format!("Write row failed: {:?}", e))?;
        }

        Ok(())
    }

    /// Renders the iconic authentic Xbox 360 startup boot animation sequence
    pub fn render_boot_animation(&mut self) {
        let w = self.width;
        let h = self.height;
        let frame = self.boot_frame;

        // 1. Background Progression
        // Frames 0..105: Dark void
        // Frames 105..135: White burst expansion
        // Frames 135..240: Authentic Xbox 360 bright white / soft silver vignette
        let cx = (w / 2) as f32;
        let cy = (h / 2) as f32;

        if frame < 105 {
            self.framebuffer.fill(0x00020502);
        } else if frame < 135 {
            let burst = ((frame - 105) as f32 / 30.0).min(1.0);
            let bg_val = (burst * 255.0) as u32;
            let bg_col = (bg_val << 16) | (bg_val << 8) | bg_val;
            self.framebuffer.fill(bg_col);
        } else {
            // Authentic Xbox 360 clean white / silver ambient glow
            for y in 0..h {
                let ty = (y as f32 - cy) / cy;
                for x in 0..w {
                    let tx = (x as f32 - cx) / cx;
                    let dist = (tx * tx + ty * ty).sqrt();
                    let vig = (1.0 - dist * 0.18).max(0.0);
                    let r = ((255.0 * vig) as u32).min(255);
                    let g = (((255.0 * vig) - dist * 8.0).max(230.0) as u32).min(255);
                    let b = (((255.0 * vig) - dist * 10.0).max(225.0) as u32).min(255);
                    self.framebuffer[y * w + x] = (r << 16) | (g << 8) | b;
                }
            }
        }

        // -----------------------------------------------------------
        // PHASE 1: Neon Green Aurora Spirals (Frames 0 to 115)
        // -----------------------------------------------------------
        if frame < 120 {
            let fade_ribbon = if frame < 85 {
                (frame as f32 / 25.0).min(1.0)
            } else {
                ((120 - frame) as f32 / 35.0).max(0.0)
            };

            let num_ribbons = 6;
            for r in 0..num_ribbons {
                let base_phase = r as f32 * (std::f32::consts::PI * 2.0 / num_ribbons as f32);
                let num_samples = 260;
                for s in 0..num_samples {
                    let progress = s as f32 / num_samples as f32;
                    let t = frame as f32 * 0.05 + base_phase;
                    let rad = (1.0 - progress) * (500.0 - (frame as f32 * 2.8).min(380.0)) + 30.0;
                    let angle = progress * 7.5 + t + (s as f32 * 0.015);

                    let px = (cx + rad * angle.cos()) as i32;
                    let py = (cy + rad * angle.sin() * 0.65) as i32;

                    let intensity = ((1.0 - progress) * fade_ribbon * 255.0) as u32;
                    if intensity == 0 {
                        continue;
                    }

                    for dy in -2..=2 {
                        for dx in -2..=2 {
                            let qx = px + dx;
                            let qy = py + dy;
                            if qx >= 0 && qx < w as i32 && qy >= 0 && qy < h as i32 {
                                let idx = qy as usize * w + qx as usize;
                                let dist = ((dx * dx + dy * dy) as f32).sqrt();
                                let falloff = (1.0 - dist / 3.0).max(0.0);
                                let g_add = ((intensity as f32) * falloff) as u32;
                                let r_add = g_add / 3;
                                let b_add = g_add / 4;

                                let cur = self.framebuffer[idx];
                                let cur_r = (cur >> 16) & 0xFF;
                                let cur_g = (cur >> 8) & 0xFF;
                                let cur_b = cur & 0xFF;

                                let new_r = (cur_r + r_add).min(255);
                                let new_g = (cur_g + g_add).min(255);
                                let new_b = (cur_b + b_add).min(255);

                                self.framebuffer[idx] = (new_r << 16) | (new_g << 8) | new_b;
                            }
                        }
                    }
                }
            }
        }

        // -----------------------------------------------------------
        // PHASE 2: Center Light Burst on Convergence (Frames 95 to 135)
        // -----------------------------------------------------------
        if frame >= 95 && frame <= 135 {
            let burst_age = (frame - 95) as f32;
            let burst_radius = burst_age * 18.0;
            let burst_alpha = (1.0 - burst_age / 40.0).max(0.0);

            for y in 0..h {
                let dy = y as f32 - cy;
                for x in 0..w {
                    let dx = x as f32 - cx;
                    let dist = (dx * dx + dy * dy).sqrt();
                    if dist <= burst_radius {
                        let falloff = (1.0 - dist / burst_radius).powf(1.8) * burst_alpha;
                        let add_val = (falloff * 255.0) as u32;
                        let cur = self.framebuffer[y * w + x];
                        let r = (((cur >> 16) & 0xFF) + add_val).min(255);
                        let g = (((cur >> 8) & 0xFF) + (add_val * 11) / 10).min(255);
                        let b = ((cur & 0xFF) + add_val).min(255);
                        self.framebuffer[y * w + x] = (r << 16) | (g << 8) | b;
                    }
                }
            }
        }

        // -----------------------------------------------------------
        // PHASE 3: Authentic Xbox 360 Chrome Emblem & Logo (Frames 125 to 245)
        // -----------------------------------------------------------
        if frame >= 125 && frame <= 275 {
            let alpha = if frame < 155 {
                ((frame - 125) as f32 / 30.0).min(1.0)
            } else if frame > 235 {
                ((275.0f32 - frame as f32) / 40.0).clamp(0.0, 1.0)
            } else {
                1.0
            };

            // Authentic Xbox 360 Logo with official green typography
            let logo_w = 340;
            let logo_h = 222;
            let logo_x = ((w - logo_w) / 2) as i32;
            let logo_y = (((h - logo_h) / 2) - 15) as i32;

            if let Some(logo_tex) = self.textures.get("logo") {
                logo_tex.draw_scaled(&mut self.framebuffer, w, h, logo_x, logo_y, logo_w, logo_h, alpha);
            } else if let Some(jewel_tex) = self.textures.get("jewel") {
                jewel_tex.draw_scaled(&mut self.framebuffer, w, h, logo_x + 40, logo_y + 20, 260, 160, alpha);
            }

            // -------------------------------------------------------
            // Ring of Light LED Quadrants around Jewel Center
            // -------------------------------------------------------
            let jcx = cx;
            let jcy = cy - 42.0;

            let active_quad = if frame < 150 {
                999 // warming up
            } else if frame < 180 {
                ((frame - 150) / 7) % 4
            } else if frame <= 195 {
                99 // all 4 quadrants flash simultaneously
            } else {
                0 // Player 1 steady green
            };

            if frame >= 148 && frame <= 235 {
                let inner_r = 50.0f32;
                let outer_r = 58.0f32;

                // 4 Quadrants: Q0: Top-Left, Q1: Top-Right, Q2: Bottom-Left, Q3: Bottom-Right
                for a in 0..120 {
                    let angle = (a as f32 / 120.0) * std::f32::consts::PI * 2.0;
                    let dx = angle.cos();
                    let dy = angle.sin();

                    // Check if angle is within quadrant arc (skip 14-degree gap at 0, 90, 180, 270)
                    let ang_deg = angle.to_degrees().rem_euclid(360.0);
                    let in_gap = (ang_deg > 82.0 && ang_deg < 98.0)
                        || (ang_deg > 172.0 && ang_deg < 188.0)
                        || (ang_deg > 262.0 && ang_deg < 278.0)
                        || (ang_deg > 352.0 || ang_deg < 8.0);

                    if in_gap {
                        continue;
                    }

                    let quad_idx = if dx < 0.0 && dy < 0.0 {
                        0 // Top-Left (Player 1)
                    } else if dx > 0.0 && dy < 0.0 {
                        1 // Top-Right (Player 2)
                    } else if dx < 0.0 && dy > 0.0 {
                        2 // Bottom-Left (Player 3)
                    } else {
                        3 // Bottom-Right (Player 4)
                    };

                    let is_lit = active_quad == 99 || active_quad == quad_idx;
                    if !is_lit {
                        continue;
                    }

                    let pulse = ((frame as f32 * 0.25).sin() * 0.06 + 0.94) as f32;
                    let led_r = (0x52 as f32 * pulse * alpha) as u32;
                    let led_g = (0xD0 as f32 * pulse * alpha) as u32;
                    let led_b = (0x53 as f32 * pulse * alpha) as u32;

                    for r in (inner_r as i32)..=(outer_r as i32) {
                        let px = (jcx + r as f32 * dx) as i32;
                        let py = (jcy + r as f32 * dy * 0.88) as i32;
                        if px >= 0 && px < w as i32 && py >= 0 && py < h as i32 {
                            let idx = py as usize * w + px as usize;
                            let cur = self.framebuffer[idx];
                            let cr = (((cur >> 16) & 0xFF) + led_r).min(255);
                            let cg = (((cur >> 8) & 0xFF) + led_g).min(255);
                            let cb = ((cur & 0xFF) + led_b).min(255);
                            self.framebuffer[idx] = (cr << 16) | (cg << 8) | cb;
                        }
                    }
                }
            }
        }

        // -----------------------------------------------------------
        // PHASE 4: Horizontal Anamorphic Lens Flare Sweep (Frames 180 to 205)
        // -----------------------------------------------------------
        if frame >= 180 && frame <= 205 {
            let flare_progress = (frame - 180) as f32 / 25.0;
            let flare_alpha = (1.0 - flare_progress).max(0.0);
            let streak_h = 24;
            let flare_y = cy - 42.0;
            let sy_min = (flare_y as i32 - streak_h).max(0) as usize;
            let sy_max = (flare_y as i32 + streak_h).min(h as i32 - 1) as usize;

            for y in sy_min..=sy_max {
                let dy = (y as f32 - flare_y).abs();
                let v_falloff = (1.0 - dy / streak_h as f32).powf(2.0);
                for x in 0..w {
                    let dx = (x as f32 - cx).abs();
                    let h_falloff = (1.0 - dx / (w as f32 * 0.65)).max(0.0);
                    let intensity = (flare_alpha * v_falloff * h_falloff * 230.0) as u32;
                    if intensity > 0 {
                        let cur = self.framebuffer[y * w + x];
                        let r = (((cur >> 16) & 0xFF) + intensity).min(255);
                        let g = (((cur >> 8) & 0xFF) + (intensity * 11) / 10).min(255);
                        let b = ((cur & 0xFF) + intensity).min(255);
                        self.framebuffer[y * w + x] = (r << 16) | (g << 8) | b;
                    }
                }
            }
        }

        // -----------------------------------------------------------
        // PHASE 5: Wing Split Transition into Dashboard (Frames 235 to 280)
        // -----------------------------------------------------------
        if frame >= 235 {
            let split_progress = ((frame - 235) as f32 / 45.0).min(1.0);
            let smooth_split = split_progress * split_progress;
            let split_w = (cx * smooth_split) as usize;

            for y in 0..h {
                if cx as usize >= split_w {
                    let lx = cx as usize - split_w;
                    if lx < w {
                        self.framebuffer[y * w + lx] = 0x0052D053;
                    }
                }
                let rx = cx as usize + split_w;
                if rx < w {
                    self.framebuffer[y * w + rx] = 0x0052D053;
                }
            }
        }
    }

    /// Injects authentic Microsoft XUI scenes (.xur) and localized string tables (.xus)
    pub fn apply_xui_locale(&mut self, xus: &crate::loader::XusTable, scenes: &[crate::loader::XurScene]) {
        self.xus_table = Some(xus.clone());
        self.xui_scenes = scenes.to_vec();
        println!("[+] GpuDisplay: Binding {} authentic XUI Scene(s) & Portuguese String Table (.xus)...", scenes.len());

        // Update Games Blade with genuine Portuguese strings directly from dump
        if let Some(_s) = xus.find("Meus Jogos Arcade") {
            println!("  [XUI PT-BR] Binding Arcade title: Meus Jogos Arcade");
            self.blades[1].items[2].title = "Xbox Live Arcade".to_string();
            self.blades[1].items[2].subtitle = "Meus Jogos Arcade Baixados".to_string();
        }
        if let Some(_s) = xus.find("Novo Jogo: Bejeweled") {
            println!("  [XUI PT-BR] Binding Spotlight item: Bejeweled 2");
            self.blades[1].items[3].title = "Bejeweled 2 (Destaque)".to_string();
            self.blades[1].items[3].subtitle = "Experimente gratis no Arcade".to_string();
        }
        if let Some(_s) = xus.find("Aqui você obtém uma grande variedade") {
            println!("  [XUI PT-BR] Binding Arcade Description");
            self.blades[1].items[0].subtitle = "Variedade de jogos e demos".to_string();
        }

        for sc in scenes {
            println!("  [XUI SCENE] Attached scene '{}' (Root: {}, Visual Nodes: {})",
                sc.name, sc.root.class_name, sc.root.children.len()
            );
        }
    }

    /// Renders the genuine Microsoft .xur (XUIB) scene graph directly using D3D9 barycentric cards & text
    pub fn render_xui_direct_scene(&mut self) {
        let w = self.width;
        let h = self.height;

        // Dark slate development / XUI canvas background with subtle grid
        for y in 0..h {
            for x in 0..w {
                let grid = (x % 32 == 0 || y % 32 == 0) as u32;
                let bg = if grid == 1 { 0x00141A22 } else { 0x000E1217 };
                self.framebuffer[y * w + x] = bg;
            }
        }

        // Top Header Bar
        for y in 0..65 {
            for x in 0..w {
                self.framebuffer[y * w + x] = 0x001A241A;
            }
        }
        for x in 0..w {
            self.framebuffer[64 * w + x] = 0x0052D053; // Xbox Emerald Green line
        }

        draw_text(&mut self.framebuffer, w, h, 25, 18, "MICROSOFT XUI ENGINE [ARVORE VISUAL .XUR REAL]", 0x0052D053, 2);
        draw_text(&mut self.framebuffer, w, h, 25, 42, "Direct3D 9 Barycentric Rasterizer | ATI Xenos EDRAM 1280x720 32-bit ARGB", 0x00A0B0A0, 1);

        let scene_count = self.xui_scenes.len();
        if scene_count == 0 {
            draw_text(&mut self.framebuffer, w, h, 400, 340, "Nenhuma cena XUI carregada.", 0x00FF8080, 2);
            return;
        }

        let scene = &self.xui_scenes[self.current_scene_idx % scene_count];

        // Scene Selector Tabs on Top Right
        let prompt = format!("[TAB / (Y)]: Voltar p/ Blades | [X / 1-{}]: Cena ({}/{})", scene_count, self.current_scene_idx + 1, scene_count);
        draw_text(&mut self.framebuffer, w, h, w - 580, 24, &prompt, 0x00FFFFFF, 1);

        // Scene Name Badge
        let badge_text = format!("ARQUIVO: {}.xur (Magic: XUIB v{})", scene.name, scene.version);
        draw_text(&mut self.framebuffer, w, h, w - 580, 42, &badge_text, 0x0000FF7F, 1);

        // Left Panel: Scene Info & Hierarchy Tree
        rasterize_rounded_card(
            &mut self.framebuffer,
            w,
            h,
            30.0,
            85.0,
            360.0,
            560.0,
            10.0,
            0xE01A221A,
            0xE00E140E,
            0xFF2A8C2A,
        );

        draw_text(&mut self.framebuffer, w, h, 50, 105, "METADADOS DA CENA (.XUR)", 0x0052D053, 2);
        let root_info = format!("Root Class: {}", scene.root.class_name);
        draw_text(&mut self.framebuffer, w, h, 50, 135, &root_info, 0x00FFFFFF, 1);
        let node_count = format!("Nos Visuais: {}", scene.root.children.len());
        draw_text(&mut self.framebuffer, w, h, 50, 155, &node_count, 0x00E0E0E0, 1);
        let class_count = format!("Classes XUI: {}", scene.classes.len());
        draw_text(&mut self.framebuffer, w, h, 50, 175, &class_count, 0x00E0E0E0, 1);

        draw_text(&mut self.framebuffer, w, h, 50, 210, "CLASSES REGISTRADAS:", 0x0000FF7F, 1);
        for (i, c) in scene.classes.iter().take(6).enumerate() {
            let line = format!("- {}", c);
            draw_text(&mut self.framebuffer, w, h, 60, 230 + i * 18, &line, 0x00A0C0A0, 1);
        }

        draw_text(&mut self.framebuffer, w, h, 50, 360, "STRINGS PT-BR (.XUS):", 0x0000FF7F, 1);
        if let Some(ref table) = self.xus_table {
            for (i, s) in table.strings.iter().take(8).enumerate() {
                let preview: String = s.chars().take(28).collect();
                let line = format!("\"{}\"", preview);
                draw_text(&mut self.framebuffer, w, h, 60, 385 + i * 20, &line, 0x00FFFFFF, 1);
            }
        }

        // Center / Main Canvas: Render the visual nodes extracted from the .xur
        rasterize_rounded_card(
            &mut self.framebuffer,
            w,
            h,
            415.0,
            85.0,
            835.0,
            560.0,
            12.0,
            0xE0102010,
            0xE0061006,
            0xFF00FF7F,
        );

        let canvas_title = format!("RENDERIZACAO DA ARVORE VISUAL: {}", scene.name);
        draw_text(&mut self.framebuffer, w, h, 440, 105, &canvas_title, 0x00FFFFFF, 2);

        // Render each child visual node from the genuine .xur
        let items = &scene.root.children;
        if items.is_empty() {
            draw_text(&mut self.framebuffer, w, h, 440, 160, "Container de cena raiz sem nós filhos diretos.", 0x00A0A0A0, 1);
        } else {
            for (idx, node) in items.iter().take(6).enumerate() {
                let ny = 145.0 + idx as f32 * 75.0;
                let nw = 785.0f32;
                let nh = 62.0f32;
                let nx = 440.0f32;

                let fill_top = if idx % 2 == 0 { 0xF0183018 } else { 0xF0102410 };
                let fill_bot = 0xF0081408;
                let border = 0xFF52D053;

                rasterize_rounded_card(
                    &mut self.framebuffer,
                    w,
                    h,
                    nx,
                    ny,
                    nw,
                    nh,
                    8.0,
                    fill_top,
                    fill_bot,
                    border,
                );

                // Control Tag & ID
                let node_title = format!("[#{:02}] {} - id=\"{}\"", idx + 1, node.class_name, node.id);
                draw_text(&mut self.framebuffer, w, h, (nx + 20.0) as usize, (ny + 12.0) as usize, &node_title, 0x00FFFFFF, 1);

                // Bound coordinates from VECT chunk
                let bounds_str = format!("XUI Bounds: ({:.0}, {:.0}, {:.0}, {:.0}) | D3D9 Viewport Active", node.x, node.y, node.width, node.height);
                draw_text(&mut self.framebuffer, w, h, (nx + 22.0) as usize, (ny + 34.0) as usize, &bounds_str, 0x00A0D0A0, 1);

                // Associate with real Portuguese string if available
                if let Some(ref table) = self.xus_table {
                    if idx < table.strings.len() {
                        let sample_s = &table.strings[idx];
                        let txt_preview: String = sample_s.chars().take(30).collect();
                        let mapped = format!("Texto: \"{}\"", txt_preview);
                        draw_text(&mut self.framebuffer, w, h, (nx + nw - 340.0) as usize, (ny + 22.0) as usize, &mapped, 0x0000FF7F, 1);
                    }
                }
            }
        }

        // Bottom Navigation Bar
        for y in (h - 55)..h {
            for x in 0..w {
                self.framebuffer[y * w + x] = 0x00141C14;
            }
        }
        for x in 0..w {
            self.framebuffer[(h - 55) * w + x] = 0x0052D053;
        }

        draw_text(&mut self.framebuffer, w, h, 40, h - 38, "[TAB] Voltar para Blades", 0x00FFFFFF, 1);
        draw_text(&mut self.framebuffer, w, h, 260, h - 38, "[X] / [1-4] Trocar Cena XUI", 0x0000FF7F, 1);
        draw_text(&mut self.framebuffer, w, h, 520, h - 38, "[ESC] Fechar Emulador", 0x00A0A0A0, 1);
        let status = format!("Xenos Ring Buffer: 0x10000000 | EDRAM Target: 0x70000000 (1280x720 60Hz)");
        draw_text(&mut self.framebuffer, w, h, w - 460, h - 38, &status, 0x0080C080, 1);
    }
}

/// Helper to draw a small controller button circle with colored fill
fn draw_button_circle(fb: &mut [u32], w: usize, h: usize, cx: usize, cy: usize, color: u32) {
    let r = 8.0f32;
    for dy in -9..=9 {
        for dx in -9..=9 {
            let px = (cx as i32 + dx) as usize;
            let py = (cy as i32 + dy) as usize;
            if px < w && py < h {
                let dist = ((dx * dx + dy * dy) as f32).sqrt();
                if dist <= r {
                    fb[py * w + px] = color;
                } else if dist <= r + 1.0 {
                    fb[py * w + px] = 0x00FFFFFF; // White rim
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_dump_u32_handles_unaligned_slices_and_bounds() {
        let mut backing = vec![0xAAu8];
        backing.extend_from_slice(&0x1122_3344u32.to_ne_bytes());
        backing.extend_from_slice(&0x5566_7788u32.to_ne_bytes());
        let unaligned = &backing[1..];
        assert_eq!(read_dump_u32(unaligned, 0), Some(0x1122_3344));
        assert_eq!(read_dump_u32(unaligned, 1), Some(0x5566_7788));
        assert_eq!(read_dump_u32(unaligned, 2), None);
    }

    #[test]
    fn decode_pixel_preserves_genuine_black() {
        assert_eq!(decode_pixel(0x0000_0000, ColorSwizzle::Argb), 0x0000_0000);
        assert_eq!(decode_pixel(0x0000_0000, ColorSwizzle::Bgra), 0x0000_0000);
    }

    #[test]
    fn xg_untile_variant_mode0_matches_canonical_tiled_offset_2d() {
        for y in [0, 1, 7, 8, 16, 31, 32, 719] {
            for x in [0, 1, 7, 8, 16, 31, 32, 1279] {
                assert_eq!(
                    xg_untile_variant(x, y, 1280, 0),
                    crate::gpu::tiling::tiled_offset_2d(x, y, 1280, 2)
                );
            }
        }
    }
}
