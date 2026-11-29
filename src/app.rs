//! winit event loop: owns the window, renderer and UI, and the game being played.

use crate::platform::time::Instant;
use std::{sync::Arc, time::Duration};

use anyhow::Result;
use glam::{DVec3, Vec3};
use log::{error, info, warn};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition},
    error::ExternalError,
    event::{
        DeviceEvent, DeviceId, ElementState, KeyEvent, MouseButton, MouseScrollDelta, StartCause,
        WindowEvent,
    },
    event_loop::{ActiveEventLoop, ControlFlow},
    keyboard::{KeyCode, PhysicalKey},
    window::{CursorGrabMode, Window, WindowId},
};

use crate::{
    assets,
    audio::{Audio, Listener},
    bench::{self, Bench, FrameTimes},
    bindings::{Action, Input},
    client::Client,
    config,
    entity::mobs::MobRegistry,
    figure::{self, Figure, PlayerMeshes},
    game::{BenchKind, Container, Game, chunk_workers, environment::environment},
    inventory::item,
    inventory::{
        crafting::Recipes,
        player::HOTBAR_SLOTS,
        slots::SlotRef,
        stack::{ItemStack, Items},
    },
    level::{self, WorldDir},
    look::Look,
    options::Options,
    pack::{Resources, model::ItemModels},
    player::{
        mode::GameMode,
        stats::{DamageSource, MAX_AIR},
    },
    render::{
        Renderer,
        atlas::Atlas,
        camera::Camera,
        crack,
        entities::{
            EffectUvs, Shadow, add_cart_blocks, add_crystal_beams, add_dragon_fireballs,
            add_effects, add_eyes, add_falling_blocks, add_fireballs, add_gateway_beams, add_orbs,
            add_particles, add_primed_tnt, add_shadows, item_mesh,
        },
        held::HeldCache,
        icons::ItemIcons,
        models::{DYE_COLORS, add_arrow, add_minecart, add_mob, add_mob_model},
    },
    server::Server,
    server_host::ServerHost,
    shots,
    ui::{
        DebugStats, DebugUi, Hud,
        creative::CreativeTab,
        gui::{SlotView, SurvivalHud},
        menu::{Menu, MenuAction},
        pause::{PauseAction, PauseMenu},
        screens::{BenchView, Screen, ScreenAction, ScreenView},
        stack::{Layer, ScreenStack},
    },
    world::{
        biome::Biome,
        block,
        chunk::ChunkPos,
        manager::{ChunkManager, ChunkSource},
        mesh::{BlockModels, Mesh},
        shape::Cuboid,
        worldgen::{end::End, gallery, nether::Nether, terrain::Terrain},
    },
};

/// A world to start in directly, skipping the main menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorldKind {
    /// The saved world in folder `name` under the saves folder, created
    /// with `seed` (random if `None`) and `mode` if it doesn't exist yet.
    Saved {
        name: String,
        seed: Option<u64>,
        mode: GameMode,
    },
    /// A new world in a folder named after `name` (with `-` added if that
    /// is taken), with a random seed (`--creative` alone).
    New { name: String, mode: GameMode },
    /// Generated terrain from a seed (the default).
    Generated { seed: u64 },
    /// Endless flat grass plain (`--flat`).
    Flat,
    /// Every block and variant on display (`--gallery`).
    Gallery,
    /// The Nether of a seed, starting there (`--nether`).
    Nether { seed: u64 },
    /// The End of a seed, starting there with the dragon circling
    /// (`--end`).
    End { seed: u64 },
}

/// Mobs farther than this from the camera aren't drawn (1.0.0's
/// `isInRangeToRenderDist` for a mob about a block across).
const MOB_DRAW_DISTANCE: f64 = 64.0;
/// Name tags show for players this near (vanilla's 64 blocks).
const NAME_TAG_DISTANCE: f32 = 64.0;
/// How long joining a LAN world waits for the host to answer.
const JOIN_TIMEOUT: Duration = Duration::from_secs(5);
/// Wait before retrying after the surface skipped a frame, instead of spinning.
const SKIPPED_FRAME_RETRY: Duration = Duration::from_millis(50);

/// Distant terrain as the window keeps it (M69): the manager for the open
/// world and the seed it was made for, the block colors of the current look
/// and the tiles last asked of the server.
#[derive(Default)]
struct LodView {
    manager: Option<(u64, crate::lod::manager::LodManager)>,
    colors: Option<Arc<crate::lod::colors::ColorTable>>,
    asked: Vec<crate::lod::data::TileKey>,
    /// The manager's `changes` and the water state last shown.
    seen: u64,
    underwater: bool,
}

pub struct App {
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    debug_ui: Option<DebugUi>,
    /// `None` starts at the main menu.
    world_kind: Option<WorldKind>,
    items: Option<Items>,
    models: Option<Arc<BlockModels>>,
    mob_defs: Option<Arc<MobRegistry>>,
    icons: Option<Arc<ItemIcons>>,
    /// Exactly one of `menu` and `game` is set once the window is up.
    menu: Option<Menu>,
    game: Option<Game>,
    /// An inventory screen open over the game.
    screen: Option<Screen>,
    /// The advancements screen (L), with the tab it shows.
    advancements: Option<usize>,
    /// The player's settings, from `options.ron`.
    options: Options,
    /// The sound engine, and the resource layers its sounds come from.
    audio: Option<Audio>,
    /// The browser's window waiting for its GPU (`init` resumes with it).
    waiting_window: Option<Arc<Window>>,
    res: Option<Resources>,
    /// The pause menu, open over a stopped game.
    pause: Option<PauseMenu>,
    /// Start the game again once the world is saved (Mods: Restart now).
    relaunch: bool,
    /// Atlas rects of the mining crack's stages.
    crack_uvs: Vec<[f32; 4]>,
    effect_uvs: EffectUvs,
    /// The block and item atlas, for playing its animations.
    atlas: Option<Atlas>,
    /// Distant terrain (M69): the manager for the open world, the seed it
    /// was made for, and the block colors of the current look.
    lod: LodView,
    /// Display transforms and sprites of the item models.
    item_models: Option<Arc<ItemModels>>,
    /// Geometry of items in hand, built from the atlas.
    held: HeldCache,
    /// Whether the skin has slim arms.
    skin_slim: bool,
    /// The view worlds start in.
    start_view: crate::game::view::ViewMode,
    /// The resource packs the look was built with, highest first.
    applied_packs: Vec<String>,
    /// The extra packs and style that last loaded, to go back to if the
    /// next choice doesn't.
    good_packs: (Vec<String>, crate::render::visuals::Style),
    /// `--pack` was given: this run's packs aren't the saved ones.
    packs_override: bool,
    /// The "starting" marker, until the first frame is drawn.
    start_marker: Option<std::path::PathBuf>,
    /// What the title screen says about packs turned off at startup.
    start_notice: Option<String>,
    /// Shift is held (Shift+F12 cycles the style).
    shift_down: bool,
    /// The Measure button's benchmark runs, sending ("style/off", fps).
    measure: Option<crossbeam_channel::Receiver<(String, f32)>>,
    /// A look being built with these packs on a background thread.
    /// Splashes and waterfall foam, Trailer look only.
    splashes: crate::game::splashes::Splashes,
    /// The particle extras (M64): pool, sprite pictures and the tick they
    /// last ran, and each mob's hurt flash a tick ago.
    fx: crate::extras::fx::Fx,
    fx_uvs: crate::extras::fx::FxUvs,
    fx_tick: Option<u64>,
    fx_hurt: std::collections::HashMap<u64, u32>,
    /// The sound extras (M65): footsteps, ambient beds, physics snapshots.
    live: crate::extras::live::Live,
    sound_on: crate::extras::live::SoundOn,
    pending_look: Option<(Vec<String>, crossbeam_channel::Receiver<Result<Look>>)>,
    /// The style last seen in the options, to ask for its packs when the
    /// player picks one that is missing them (M74).
    #[cfg(not(target_arch = "wasm32"))]
    style_seen: Option<crate::render::visuals::Style>,
    /// When texture animations started.
    animation_start: Instant,
    /// Every block and item, for the creative inventory.
    catalog: Vec<(ItemStack, SlotView, String)>,
    /// The creative inventory's tab buttons.
    tab_views: Vec<crate::ui::creative::TabView>,
    /// Every crafting recipe, for the recipe book.
    book_recipes: Arc<Vec<crate::inventory::book::BookRecipe>>,
    /// The icons on the recipe book's category tabs.
    book_tab_icons: Vec<SlotView>,
    /// The recipe the book shows the missing ingredients of in the grid.
    book_ghost: Option<usize>,
    /// The tab the creative inventory opens on: the last one used.
    creative_tab: CreativeTab,
    /// A key press just opened a screen (or moved to a box), so the
    /// character it types is dropped (vanilla's `ignoreTextInput`).
    swallow_text: bool,
    /// An input-method commit now would be for the key that opened a screen.
    ime_commit_dropped: bool,
    /// Whether the window's input method is on.
    ime_on: bool,
    /// The screens open over the game; the one place that decides whether
    /// the camera has the mouse.
    stack: ScreenStack,
    last_frame: Instant,
    /// The window is fully hidden; don't draw until it's visible again.
    occluded: bool,
    /// The last frame was skipped by the surface; retry after a short wait.
    frame_skipped: bool,
    /// First fatal error; the event loop exits and `main` returns it.
    error: Option<anyhow::Error>,
    /// `--bench`: the flight being timed.
    bench: Option<Bench>,
    /// `--shot`: the scene being captured.
    shot: Option<ShotRun>,
    /// `--size`: the window's size in pixels.
    window_size: Option<(u32, u32)>,
    /// Hide GUI (F1) is on.
    hide_gui: bool,
    /// List Players (Tab) is held.
    tab_held: bool,
    /// F3 is held, and a combo (F3+F4, F3+N) used it, so letting go won't
    /// toggle the debug screen.
    f3_held: bool,
    f3_used: bool,
    /// Whether the debug screen was showing when F3 went down.
    f3_was_visible: bool,
    /// F3+F4's mode switcher: the mode chosen.
    mode_switcher: Option<usize>,
    /// The command block editor, open while the server says one is being edited.
    command_block: Option<crate::ui::command_block::CommandBlockEditor>,
    /// The spectator menu is open, on its players (0) or teams (1) page.
    spectator_menu: bool,
    spectator_page: u8,
    /// The client's mods (key presses, HUD text, brightness).
    client_mods: crate::mods::client::ClientMods,
    /// The chat lines and the box (M38).
    chat: crate::ui::chat::Chat,
    /// The world being played, served in this process, and this client's
    /// link to it; `game` is the client's copy of the world.
    server: Option<ServerHost>,
    link: Option<Client>,
    /// This player's skin as a PNG, sent to the server on joining.
    skin_png: Vec<u8>,
    /// Other players' skins by name, with slim arms or not, in the order of
    /// their texture slots.
    guest_skins: Vec<(String, bool)>,
    guest_skin_images: Vec<image::RgbaImage>,
    /// `--name`, `--join` and `--lan`.
    name_override: Option<String>,
    join: Option<String>,
    lan_at_start: Option<u16>,
}

/// Every pack in `resourcepacks/`: (file name, description). The built-in
/// packs join the Trailer look's list with the styles of M62.
fn available_packs() -> Vec<(String, String)> {
    crate::pack::list(&crate::pack::packs_dir())
        .into_iter()
        .map(|pack| (pack.id.clone(), pack.info.description.clone()))
        .collect()
}

/// F12's switch: Shaders on or off for whatever style is on, named on the
/// HUD ("Realistic, Shaders on").
fn toggle_look(
    options: &mut Options,
    player: Option<&mut crate::game::PlayerState>,
) -> crate::render::visuals::LookKind {
    let on = !options.visuals.shaders();
    options.visuals.set_shaders(on);
    if let Some(player) = player {
        player.show(crate::render::visuals::style_message(
            options.visuals.style,
            on,
        ));
    }
    options.visuals.look
}

/// Shift+F12: the next style (Vanilla, Barebones, Realistic, round), the
/// Shaders setting kept, named on the HUD.
fn cycle_style(
    options: &mut Options,
    player: Option<&mut crate::game::PlayerState>,
) -> crate::render::visuals::Style {
    let style = options.visuals.style.next();
    options.set_style(style);
    if let Some(player) = player {
        player.show(crate::render::visuals::style_message(
            style,
            options.visuals.shaders(),
        ));
    }
    style
}

/// "Barebones, shaders off" or "Realistic + Shaders (Medium)", for F3.
fn visuals_label(visuals: &crate::render::visuals::Visuals) -> String {
    if visuals.shaders() {
        format!(
            "{} + Shaders ({})",
            visuals.style.name(),
            visuals.quality.name()
        )
    } else {
        format!("{}, shaders off", visuals.style.name())
    }
}

/// The "N fps average" of a `--bench` run's report.
pub fn parse_average_fps(report: &str) -> Option<f32> {
    let at = report.find(" fps average")?;
    report[..at]
        .rsplit(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?
        .parse()
        .ok()
}

/// How far `--shot` has got with its scene.
pub struct ShotRun {
    shot: &'static shots::Shot,
    out: std::path::PathBuf,
    /// Staged, and frames drawn since.
    staged: Option<u32>,
    captured: bool,
}

/// The `--shot` that captures the Texture Viewer, not a world.
const TEXTURE_VIEWER_SHOT: &str = "texture-viewer";
/// The Mods screen shot (M66): also a menu screen, not a world.
const MODS_SHOT: &str = "mods-screen";

/// Frames drawn after staging a scene before capturing it, so remeshed
/// chunks and the UI catch up.
const SHOT_SETTLE_FRAMES: u32 = 10;

impl App {
    pub fn new(world_kind: Option<WorldKind>) -> Self {
        Self {
            window: None,
            renderer: None,
            debug_ui: None,
            world_kind,
            items: None,
            models: None,
            mob_defs: None,
            icons: None,
            menu: None,
            game: None,
            screen: None,
            advancements: None,
            options: {
                let mut options = Options::load(&Options::path());
                options.set_up_packs(&available_packs());
                options
            },
            audio: None,
            waiting_window: None,
            res: None,
            pause: None,
            relaunch: false,
            hide_gui: false,
            tab_held: false,
            f3_held: false,
            f3_used: false,
            f3_was_visible: false,
            mode_switcher: None,
            command_block: None,
            spectator_menu: false,
            spectator_page: 0,
            client_mods: crate::mods::client::ClientMods::start(),
            chat: Default::default(),
            server: None,
            link: None,
            skin_png: Vec::new(),
            guest_skins: Vec::new(),
            guest_skin_images: Vec::new(),
            name_override: None,
            join: None,
            lan_at_start: None,
            crack_uvs: Vec::new(),
            effect_uvs: EffectUvs::default(),
            atlas: None,
            item_models: None,
            held: HeldCache::default(),
            skin_slim: false,
            start_view: Default::default(),
            applied_packs: Vec::new(),
            good_packs: (Vec::new(), crate::render::visuals::Style::default()),
            packs_override: false,
            start_marker: None,
            start_notice: None,
            shift_down: false,
            measure: None,
            splashes: Default::default(),
            fx: Default::default(),
            fx_uvs: Default::default(),
            fx_tick: None,
            fx_hurt: Default::default(),
            live: Default::default(),
            sound_on: Default::default(),
            pending_look: None,
            #[cfg(not(target_arch = "wasm32"))]
            style_seen: None,
            lod: LodView::default(),
            animation_start: Instant::now(),
            catalog: Vec::new(),
            tab_views: Vec::new(),
            book_recipes: Arc::new(Vec::new()),
            book_tab_icons: Vec::new(),
            book_ghost: None,
            creative_tab: CreativeTab::Items(0),
            swallow_text: false,
            ime_commit_dropped: false,
            ime_on: true,
            stack: ScreenStack::default(),
            last_frame: Instant::now(),
            occluded: false,
            frame_skipped: false,
            error: None,
            bench: None,
            shot: None,
            window_size: None,
        }
    }

    /// Captures `shot` to `out` instead of playing.
    pub fn with_shot(mut self, shot: &'static shots::Shot, out: std::path::PathBuf) -> Self {
        // Every scene is seen at the standard render distance.
        self.options.render_distance = config::RENDER_DISTANCE;
        // The distant terrain scene shows it at the default distance.
        if shot.name == "m69-distant-terrain" && self.options.distant.distance.is_none() {
            self.options.distant.distance = Some(crate::lod::DEFAULT_DISTANCE);
        }
        if shot.name == TEXTURE_VIEWER_SHOT || shot.name == MODS_SHOT {
            // A menu screen: no world.
        } else if self.world_kind.is_none() || shot.world.is_some() {
            self.world_kind = Some(shot.world.clone().unwrap_or(WorldKind::Flat));
        }
        self.shot = Some(ShotRun {
            shot,
            out,
            staged: None,
            captured: false,
        });
        self
    }

    /// Draws with this look and quality this run (`--visuals`, `--quality`),
    /// with the look's own resource packs.
    pub fn with_graphics(
        mut self,
        style: Option<crate::render::visuals::Style>,
        shaders: Option<bool>,
        quality: Option<crate::render::visuals::Quality>,
    ) -> Self {
        if let Some(style) = style {
            self.options.set_style(style);
        }
        if let Some(on) = shaders {
            self.options.visuals.set_shaders(on);
        }
        if let Some(quality) = quality {
            self.options.visuals.quality = quality;
        }
        self
    }

    /// Opens the window at this size in pixels (`--size`).
    pub fn with_size(mut self, size: Option<(u32, u32)>) -> Self {
        self.window_size = size;
        self
    }

    /// Uses these resource packs this time, without saving them as chosen.
    pub fn with_packs(mut self, packs: Vec<String>) -> Self {
        self.packs_override = true;
        self.options.resource_packs = packs;
        self
    }

    pub fn with_bench(mut self, bench: Option<Bench>) -> Self {
        if let Some(distance) = bench.as_ref().and_then(|bench| bench.distance) {
            self.options.render_distance = distance;
        }
        self.options.extras.force = bench.as_ref().and_then(|b| b.extras);
        // RUSTCRAFT_DISTANT=<chunks>|off, RUSTCRAFT_DISTANT_QUALITY=low|medium|high:
        // Distant Terrain for this run only (measuring aids, like
        // RUSTCRAFT_RENDER_SCALE).
        if let Ok(text) = crate::platform::env::var("RUSTCRAFT_DISTANT") {
            self.options.distant.distance = match text.trim() {
                "off" => Some(0),
                n => n.parse().ok(),
            };
        }
        if let Ok(text) = crate::platform::env::var("RUSTCRAFT_DISTANT_QUALITY") {
            self.options.distant.quality = match text.trim().to_lowercase().as_str() {
                "low" => crate::lod::Quality::Low,
                "high" => crate::lod::Quality::High,
                _ => crate::lod::Quality::Medium,
            };
        }
        self.bench = bench;
        self
    }

    /// Starts worlds in the given view (`--view`).
    /// `--name`, `--join` and `--lan`.
    pub fn with_lan(
        mut self,
        name: Option<String>,
        join: Option<String>,
        lan: Option<u16>,
    ) -> Self {
        self.name_override = name;
        self.join = join;
        self.lan_at_start = lan;
        self
    }

    pub fn with_view(mut self, view: crate::game::view::ViewMode) -> Self {
        self.start_view = view;
        self
    }

    pub fn into_result(self) -> Result<()> {
        self.error.map_or(Ok(()), Err)
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, err: anyhow::Error) {
        error!("{err:#}");
        self.error.get_or_insert(err);
        event_loop.exit();
    }

    /// Opens the window (a canvas in the browser).
    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> Result<Arc<Window>> {
        // The bench draws a full 1080p screen's worth.
        let (width, height) = match self.bench {
            Some(_) => bench::WINDOW_SIZE,
            None => (config::WINDOW_WIDTH, config::WINDOW_HEIGHT),
        };
        let attrs = Window::default_attributes().with_title(config::WINDOW_TITLE);
        let native = self.bench.as_ref().is_some_and(|b| b.native);
        // The bench's 1080p is 1080p pixels on every screen: a logical
        // 1920×1080 window on a scale-2 display is 3840×2160 pixels, which
        // macOS clamps to the screen (2940×1678 on a MacBook Air), so M4
        // "1080p" rows measured another resolution and Auto's Render Scale.
        // In the browser the page's CSS sizes the canvas (100% of the
        // viewport, the drawing buffer at CSS size × devicePixelRatio, which
        // winit follows with a ResizeObserver): asking winit for a size would
        // write a fixed inline style that overrides the CSS and pins the
        // canvas to it whatever the window does.
        let attrs = if crate::platform::WEB {
            attrs
        } else {
            match self.window_size {
                Some((w, h)) => attrs.with_inner_size(winit::dpi::PhysicalSize::new(w, h)),
                None if self.bench.is_some() => {
                    attrs.with_inner_size(winit::dpi::PhysicalSize::new(width, height))
                }
                None => attrs.with_inner_size(LogicalSize::new(width, height)),
            }
        };
        // `--perf-test --native` flies full screen at the display's size.
        let attrs = if native {
            attrs.with_fullscreen(Some(winit::window::Fullscreen::Borderless(None)))
        } else {
            attrs
        };
        let attrs = crate::platform::window::attributes(attrs);
        let window = Arc::new(event_loop.create_window(attrs)?);
        info!(
            "window {}x{} pixels, scale factor {}",
            window.inner_size().width,
            window.inner_size().height,
            window.scale_factor()
        );
        Ok(window)
    }

    fn init(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        let window = match self.waiting_window.take() {
            Some(window) => window,
            None => self.create_window(event_loop)?,
        };
        // The browser's GPU arrives asynchronously: come back when it has.
        let gpu = match crate::platform::window::acquire(&window) {
            crate::platform::window::Acquire::Ready(gpu) => gpu,
            crate::platform::window::Acquire::Pending => {
                self.waiting_window = Some(window);
                return Ok(());
            }
            crate::platform::window::Acquire::Failed(err) => {
                anyhow::bail!("no usable GPU in this browser: {err}")
            }
        };
        let assets = assets::dir();
        let blocks = block::registry();
        info!(
            "loaded {} blocks and {} items",
            blocks.iter().count(),
            item::registry().len()
        );
        let mob_defs = Arc::new(MobRegistry::load(&assets.join("data/mobs.ron"))?);
        // A start that never drew a frame leaves its marker: the next one
        // goes without extra packs. The bench and shots don't count.
        let tracked = self.bench.is_none() && self.shot.is_none();
        let unfinished = tracked && crate::startup::begin(&crate::startup::marker_path());
        if tracked {
            self.start_marker = Some(crate::startup::marker_path());
        }
        let mode = if crate::platform::env::args().any(|arg| arg == "--safe-mode") {
            crate::startup::Mode::Safe
        } else if unfinished {
            crate::startup::Mode::UnfinishedStart
        } else {
            crate::startup::Mode::Normal
        };
        // The GPU's own texture limit, for egui and for every upload.
        let limit = match &gpu {
            Some(gpu) => {
                crate::startup::set_gpu_limit(gpu.texture_limit());
                crate::startup::gpu_limit()
            }
            None => crate::startup::probe_gpu_limit(),
        };
        let (ctx, first_textures) = crate::startup::egui_context(limit);
        let builtin = crate::pack::builtin_dir();
        let started = crate::startup::start(
            &assets,
            (&crate::pack::packs_dir(), &builtin),
            &mut self.options,
            &mob_defs,
            &ctx,
            mode,
            (!self.packs_override && tracked)
                .then(Options::path)
                .as_deref(),
        )?;
        if let Some(notice) = &started.notice {
            warn!("{notice}");
        }
        self.start_notice = started.notice;
        self.applied_packs = self.options.active_packs(&builtin);
        self.good_packs = (
            self.options.resource_packs.clone(),
            self.options.visuals.style,
        );
        let look = started.look;
        let mut renderer = Renderer::new(
            window.clone(),
            gpu,
            &look.atlas,
            &look.sky,
            &look.mob_textures,
        )?;
        // The bench measures how fast frames can go.
        // The bench measures how fast frames can go, except a native one
        // (vsync as in the options, or `--vsync`).
        let vsync = match &self.bench {
            Some(b) => b.vsync.unwrap_or(b.native && self.options.vsync),
            None => self.options.vsync && self.shot.is_none(),
        };
        renderer.set_vsync(vsync);
        if let Some(bench) = self.bench.as_mut() {
            bench.refresh_hz = window
                .current_monitor()
                .and_then(|m| m.refresh_rate_millihertz())
                .map(|mhz| mhz as f32 / 1000.0);
        }
        renderer.set_offscreen_fallback(self.bench.is_some() || self.shot.is_some());
        renderer.set_visuals(self.options.visuals.frame());
        {
            let report = renderer.display_report(&window);
            info!("{report}");
            if self.bench.is_some() {
                println!("{report}");
            }
        }
        renderer.set_clouds(self.options.clouds != crate::options::Clouds::Off);
        crate::ui::gui::set_gui_scale(self.options.gui_scale);
        crate::ui::glint::set_glint(self.options.glint_speed, self.options.glint_strength);
        self.debug_ui = Some(DebugUi::new(
            &window,
            ctx,
            first_textures,
            started.gui,
            &look.res,
        )?);
        let recipes = Recipes::load(&assets.join("data/recipes.ron"))?;
        let items = Items::new().with_recipes(Arc::new(recipes));
        self.book_recipes = Arc::new(crate::inventory::book::all(&items.recipes, &items));
        self.items = Some(items);
        self.mob_defs = Some(mob_defs);
        self.install_look(look);
        if let Some(address) = self.join.clone() {
            self.renderer = Some(renderer);
            self.window = Some(window.clone());
            if let Err(err) = self.join_world(&address) {
                return Err(err.context(format!("joining {address}")));
            }
            self.stack.set_in_world(true, false);
            window.request_redraw();
            return Ok(());
        }
        match self.world_kind.clone() {
            Some(kind) => {
                use crate::platform::server_worker::{WorldSpec, requested};
                let spec = match &kind {
                    WorldKind::Saved { name, seed, mode } if requested() => Some(WorldSpec {
                        name: name.clone(),
                        seed: *seed,
                        mode: *mode,
                        cheats: false,
                        generated: false,
                        flight: None,
                    }),
                    WorldKind::New { name, mode } if requested() => Some(WorldSpec {
                        name: name.clone(),
                        seed: None,
                        mode: *mode,
                        cheats: false,
                        generated: false,
                        flight: None,
                    }),
                    // The perf test's plain Overworld flight (the other
                    // flights place things in the world: a local server).
                    WorldKind::Generated { seed }
                        if requested()
                            && self.bench.as_ref().is_some_and(|b| {
                                b.dimension == crate::world::dimension::Dimension::Overworld
                                    && !b.underwater
                                    && !b.storm
                            }) =>
                    {
                        self.bench.as_ref().map(|b| WorldSpec {
                            name: "bench".to_owned(),
                            seed: Some(*seed),
                            mode: GameMode::Creative,
                            cheats: false,
                            generated: true,
                            flight: Some(crate::platform::server_worker::Flight {
                                speed: bench::SPEED,
                                height: b.height(),
                            }),
                        })
                    }
                    _ => None,
                };
                if let Some(spec) = spec {
                    self.play_remote(spec)?;
                } else {
                    let world = self.start_game(kind)?;
                    self.play(world);
                }
                if let (Some(port), Some(server)) = (self.lan_at_start, self.server.as_mut()) {
                    let mode = server.mode();
                    match server.open_to_lan(port, mode, false) {
                        Ok(port) => println!("open to LAN on port {port}"),
                        Err(err) => error!("can't open to LAN: {err}"),
                    }
                }
                // A click puts the mouse in the window.
                self.stack.set_in_world(true, false);
            }
            None => {
                let mut menu = Menu::new(level::saves_dir());
                menu.error = self.start_notice.take();
                if crate::platform::env::args().any(|arg| arg == "--texture-viewer")
                    || self
                        .shot
                        .as_ref()
                        .is_some_and(|run| run.shot.name == TEXTURE_VIEWER_SHOT)
                {
                    menu.open_texture_viewer();
                }
                if self
                    .shot
                    .as_ref()
                    .is_some_and(|run| run.shot.name == MODS_SHOT)
                {
                    menu.open_mods();
                }
                self.menu = Some(menu);
            }
        }
        self.renderer = Some(renderer);
        window.request_redraw();
        self.window = Some(window);
        self.apply_fullscreen();
        Ok(())
    }

    fn start_game(&self, kind: WorldKind) -> Result<Game> {
        let mobs = self.mob_defs.clone().expect("loaded in init");
        let mut game = self.start_world(kind)?.with_mobs(mobs);
        if let Some(run) = &self.shot {
            let shot = run.shot;
            game.set_time_and_mode(
                shot.time.unwrap_or(game.time()),
                shot.mode.unwrap_or(game.player.mode),
            );
            if let Some((feet, yaw, pitch)) = shot.view {
                game.teleport(DVec3::from_array(feet), yaw, pitch);
            }
        }
        Ok(game)
    }

    /// Plays `world`: it's served in this process, with this window as its
    /// one client, which shows its own copy of the world.
    fn play(&mut self, world: Game) {
        let (items, models, mobs) = (
            self.items.clone().expect("loaded in init"),
            self.models.clone().expect("loaded in init"),
            self.mob_defs.clone().expect("loaded in init"),
        );
        let mut server = Server::new(world);
        let (server_end, client_end) = crate::net::transport::local_pair();
        server.connect(Box::new(server_end));
        let name = self.player_name();
        let mut link = Client::join(Box::new(client_end), &name, self.player_settings());
        link.send(crate::net::protocol::ClientMsg::Skin {
            png: self.skin_png.clone(),
            slim: self.skin_slim,
        });
        let mut game = Game::new_client(
            items,
            models,
            mobs,
            self.options.render_distance,
            chunk_workers(),
        );
        game.apply_options(&self.options);
        game.set_view_mode(self.start_view);
        // The welcome, the dimension and the player arrive before the first
        // frame.
        server.advance(0.0);
        link.receive(&mut game);
        self.server = Some(ServerHost::new(server));
        self.link = Some(link);
        self.game = Some(game);
    }

    /// Plays a world whose server runs in a Web Worker (the browser build
    /// with `?server-worker`): this window is only its client, like a LAN
    /// guest, and the welcome arrives when the worker has the world ready.
    fn play_remote(&mut self, spec: crate::platform::server_worker::WorldSpec) -> Result<()> {
        let (items, models, mobs) = (
            self.items.clone().expect("loaded in init"),
            self.models.clone().expect("loaded in init"),
            self.mob_defs.clone().expect("loaded in init"),
        );
        let (conn, remote) = crate::platform::server_worker::spawn(&spec)?;
        let name = self.player_name();
        let mut link = Client::join(conn, &name, self.player_settings());
        link.send(crate::net::protocol::ClientMsg::Skin {
            png: self.skin_png.clone(),
            slim: self.skin_slim,
        });
        let mut game = Game::new_client(
            items,
            models,
            mobs,
            self.options.render_distance,
            chunk_workers(),
        );
        game.apply_options(&self.options);
        game.set_view_mode(self.start_view);
        info!("playing {:?} from a server worker", spec.name);
        self.server = Some(ServerHost::remote(remote));
        self.link = Some(link);
        self.game = Some(game);
        Ok(())
    }

    /// Joins the world open to LAN at `address` (host:port): this window is
    /// only a client, with no world of its own.
    fn join_world(&mut self, address: &str) -> Result<()> {
        use std::net::ToSocketAddrs;
        let (items, models, mobs) = (
            self.items.clone().expect("loaded in init"),
            self.models.clone().expect("loaded in init"),
            self.mob_defs.clone().expect("loaded in init"),
        );
        let target = address
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| anyhow::anyhow!("no address for {address}"))?;
        let stream = std::net::TcpStream::connect_timeout(&target, JOIN_TIMEOUT)?;
        let conn = crate::net::transport::Tcp::new(stream)?;
        let name = self.player_name();
        let mut link = Client::join(Box::new(conn), &name, self.player_settings());
        link.send(crate::net::protocol::ClientMsg::Skin {
            png: self.skin_png.clone(),
            slim: self.skin_slim,
        });
        let mut game = Game::new_client(
            items,
            models,
            mobs,
            self.options.render_distance,
            chunk_workers(),
        );
        game.apply_options(&self.options);
        game.set_view_mode(self.start_view);
        info!("joining {target} as {name}");
        self.server = None;
        self.link = Some(link);
        self.game = Some(game);
        self.menu = None;
        Ok(())
    }

    /// Opens the world being played to LAN (Open to LAN's Start LAN World),
    /// saying so as vanilla does, and goes back to the game.
    fn open_to_lan(&mut self, mode: GameMode, cheats: bool, port: u16) {
        let Some(server) = self.server.as_mut() else {
            return;
        };
        let text = match server.open_to_lan(port, mode, cheats) {
            Ok(port) => format!("Local game hosted on port {port}"),
            Err(err) => {
                error!("can't open to LAN: {err}");
                format!("Couldn't open to LAN: {err}")
            }
        };
        server.tell_host(text);
        self.resume();
    }

    /// This run's player name: `--name`, or Options' Player Name.
    fn player_name(&self) -> String {
        self.name_override
            .clone()
            .unwrap_or_else(|| self.options.player_name.clone())
    }

    /// The options the server plays this player by.
    fn player_settings(&self) -> crate::net::protocol::PlayerSettings {
        let o = &self.options;
        crate::net::protocol::PlayerSettings {
            view_distance: o.render_distance,
            auto_jump: o.auto_jump,
            toggle_sneak: o.toggle_sneak,
            toggle_sprint: o.toggle_sprint,
            left_handed: o.main_hand == crate::options::MainHand::Left,
            skin_layers: [
                o.skin.hat,
                o.skin.jacket,
                o.skin.right_sleeve,
                o.skin.left_sleeve,
                o.skin.right_pants,
                o.skin.left_pants,
            ],
            particles: o.particles,
        }
    }

    /// Sends the server `msg` (when playing through one).
    fn tell_server(&mut self, msg: crate::net::protocol::ClientMsg) {
        if let Some(link) = self.link.as_mut() {
            link.send(msg);
        }
    }

    /// A bound key's action: the view, the hotbar and movement happen here
    /// at once (the server hears of them too); everything else is the
    /// server's to do. A world played without a server (tests) does it all
    /// itself.
    fn act(&mut self, action: Action, pressed: bool, repeat: bool, grabbed: bool) {
        let Some(game) = self.game.as_mut() else {
            return;
        };
        if self.link.is_none() {
            return game.on_action(action, pressed, repeat, grabbed);
        }
        let local = matches!(
            action,
            Action::Forward
                | Action::Back
                | Action::Left
                | Action::Right
                | Action::Jump
                | Action::Sneak
                | Action::Sprint
        ) || action.hotbar_slot().is_some();
        if action == Action::Perspective {
            return game.on_action(action, pressed, repeat, grabbed);
        }
        if action == Action::PlayerList {
            self.tab_held = pressed;
            return;
        }
        // A spectator's number keys pick from the spectator menu.
        if let Some(slot) = action.hotbar_slot()
            && game.player.mode.is_spectator()
        {
            if pressed && !repeat && grabbed {
                if self.spectator_menu {
                    self.spectator_menu = false;
                    let own = game.player.name.clone();
                    if self.spectator_page == 1 {
                        let teams: Vec<String> = game
                            .board_view
                            .teams
                            .iter()
                            .map(|(n, _)| n.clone())
                            .collect();
                        if let Some(team) = teams.get(slot) {
                            self.tell_server(
                                crate::net::protocol::ClientMsg::SpectatorTeleportTeam(
                                    team.clone(),
                                ),
                            );
                        }
                        return;
                    }
                    let names: Vec<String> = self
                        .link
                        .as_ref()
                        .map(|l| l.players.iter().filter(|n| **n != own).cloned().collect())
                        .unwrap_or_default();
                    if let Some(name) = names.get(slot) {
                        self.tell_server(crate::net::protocol::ClientMsg::SpectatorTeleport(
                            name.clone(),
                        ));
                    }
                } else {
                    self.spectator_page = 0;
                    self.spectator_menu = true;
                }
            }
            return;
        }
        if local {
            game.on_action(action, pressed, repeat, grabbed);
        }
        self.tell_server(crate::net::protocol::ClientMsg::Action {
            action,
            pressed,
            repeat,
            grabbed,
        });
    }

    fn start_world(&self, kind: WorldKind) -> Result<Game> {
        let (items, models) = (
            self.items.clone().expect("loaded in init"),
            self.models.clone().expect("loaded in init"),
        );
        let ground = config::SEA_LEVEL as f64 + 1.0;
        let (source, spawn, yaw, pitch) = match kind {
            WorldKind::Saved { name, seed, mode } => {
                let saves = level::saves_dir();
                let dir = WorldDir::new(saves.join(&name));
                return if dir.exists() {
                    Game::open(dir, items, models)
                } else {
                    let seed = seed.unwrap_or_else(level::random_seed);
                    Game::create(&saves, &name, seed, mode, items, models)
                };
            }
            WorldKind::New { name, mode } => {
                let seed = level::random_seed();
                return Game::create(&level::saves_dir(), &name, seed, mode, items, models);
            }
            // The test worlds below aren't saved.
            WorldKind::Generated { seed } => {
                info!("world seed {seed}");
                let terrain = Terrain::new(seed);
                let (x, y, z) = terrain.spawn_point();
                let spawn = DVec3::new(x as f64 + 0.5, y as f64, z as f64 + 0.5);
                (ChunkSource::Terrain(Box::new(terrain)), spawn, 0.0, 0.0)
            }
            // On the floor nearest the origin.
            WorldKind::Nether { seed } => {
                let nether = Nether::new(seed);
                let spawn = (0..64)
                    .flat_map(|r| [(r, 0), (0, r), (-r, 0), (0, -r)])
                    .find_map(|(x, z)| {
                        let y = nether.standing_height(x, z)?;
                        Some(DVec3::new(x as f64 + 0.5, y as f64, z as f64 + 0.5))
                    })
                    .unwrap_or(DVec3::new(0.5, 64.0, 0.5));
                let chunks = ChunkManager::new(
                    ChunkSource::Nether(Box::new(nether)),
                    models,
                    config::RENDER_DISTANCE,
                    chunk_workers(),
                );
                let game = Game::new(chunks, items, spawn, spawn, 0.0, 0.0);
                return Ok(game.starting_in(crate::world::dimension::Dimension::Nether));
            }
            // On the island, a little way from its middle.
            WorldKind::End { seed } => {
                let end = End::new(seed);
                let top = end
                    .top(24, 6)
                    .unwrap_or(crate::world::worldgen::end::SURFACE_Y);
                let spawn = DVec3::new(24.5, top as f64 + 1.0, 6.5);
                let chunks = ChunkManager::new(
                    ChunkSource::End(Box::new(end)),
                    models,
                    config::RENDER_DISTANCE,
                    chunk_workers(),
                );
                let mut game = Game::new(chunks, items, spawn, spawn, 0.0, 0.0)
                    .starting_in(crate::world::dimension::Dimension::End);
                game.player.camera.yaw = -std::f32::consts::FRAC_PI_2;
                return Ok(game);
            }
            // On the grass at the origin.
            WorldKind::Flat => (ChunkSource::Flat, DVec3::new(0.5, ground, 0.5), 0.0, 0.0),
            // In front of the first gallery row, looking south along it.
            WorldKind::Gallery => (
                ChunkSource::Fixed(
                    gallery::gallery_chunks(items.blocks)
                        .into_iter()
                        .map(|chunk| (chunk.pos, chunk))
                        .collect(),
                ),
                DVec3::new(22.5, ground, -4.0),
                std::f32::consts::PI,
                -0.3,
            ),
        };
        let chunks = ChunkManager::new(source, models, config::RENDER_DISTANCE, chunk_workers());
        Ok(Game::new(chunks, items, spawn, spawn, yaw, pitch))
    }

    /// macOS sometimes stops pinning a locked cursor, and the hidden cursor
    /// then wanders out of the window. If it drifts away from the middle,
    /// put it back.
    fn recenter_cursor(&self, position: PhysicalPosition<f64>) {
        // A browser pins a locked pointer itself and has no cursor to move.
        if crate::platform::WEB {
            return;
        }
        let Some(window) = &self.window else {
            return;
        };
        let size = window.inner_size();
        let center = PhysicalPosition::new(size.width as f64 / 2.0, size.height as f64 / 2.0);
        if (position.x - center.x).abs() < center.x / 2.0
            && (position.y - center.y).abs() < center.y / 2.0
        {
            return;
        }
        // Moving the cursor unlocks it on macOS, so lock it again.
        if let Err(err) = window
            .set_cursor_position(center)
            .and_then(|()| lock_cursor(window))
        {
            warn!("recentering the cursor failed: {err}");
        }
    }

    /// Makes the window match the screen stack: the cursor is locked and
    /// hidden for mouse look when no screen is open, and free otherwise
    /// (centered, like Minecraft does when a screen opens).
    fn apply_grab(&mut self) {
        let Some(grab) = self.stack.pending() else {
            return;
        };
        if let Some(window) = &self.window {
            let result = if grab {
                lock_cursor(window)
            } else {
                window.set_cursor_grab(CursorGrabMode::None)
            };
            if let Err(err) = result {
                warn!("cursor grab failed: {err}");
                // Wait for the next click rather than failing every frame.
                self.stack.set_engaged(false);
                return;
            }
            window.set_cursor_visible(!grab);
            if !grab {
                Self::center_cursor(window, self.debug_ui.as_mut());
            }
        }
        self.stack.confirm(grab);
        if !grab && let Some(game) = self.game.as_mut() {
            game.release_input();
            self.tell_server(crate::net::protocol::ClientMsg::ReleaseInput);
        }
    }

    /// Puts the free cursor in the middle of the window, where egui's idea
    /// of the pointer is moved too (a locked cursor leaves it stale).
    fn center_cursor(window: &Window, debug_ui: Option<&mut DebugUi>) {
        let size = window.inner_size();
        let center = PhysicalPosition::new(size.width as f64 / 2.0, size.height as f64 / 2.0);
        if let Err(err) = window.set_cursor_position(center) {
            log::debug!("centering the cursor failed: {err}");
        }
        if let Some(debug_ui) = debug_ui {
            let scale = window.scale_factor() as f32;
            debug_ui.point_at(egui::pos2(center.x as f32 / scale, center.y as f32 / scale));
        }
    }

    /// A mouse button press or release in the window. A click with no
    /// screen open takes the mouse back after a pause or leaving the
    /// window; otherwise it reaches the player only while the camera has
    /// the mouse.
    fn on_mouse_button(&mut self, button: MouseButton, pressed: bool) {
        if let Some(screen) = options_screen(&mut self.pause, &mut self.menu) {
            if pressed && screen.waiting().is_some() {
                screen.bind(&mut self.options.keys, Some(Input::Mouse(button)));
                return self.options_changed();
            }
            if !pressed {
                screen.mouse_released();
            }
        }
        if pressed && button == MouseButton::Left && self.playing() && self.stack.click_in() {
            return self.apply_grab();
        }
        if self.stack.reaches_game() {
            self.on_input(Input::Mouse(button), pressed, false);
        }
    }

    fn on_scroll(&mut self, delta: MouseScrollDelta) {
        if self.stack.reaches_game()
            && let Some(game) = self.game.as_mut()
        {
            game.on_scroll(delta);
            let slot = game.player.inventory.selected;
            self.tell_server(crate::net::protocol::ClientMsg::SelectSlot(slot));
        }
    }

    /// Raw mouse motion: it turns the camera only while the camera has the
    /// mouse.
    fn on_mouse_motion(&mut self, dx: f64, dy: f64) {
        if self.stack.reaches_game()
            && let Some(game) = self.game.as_mut()
        {
            game.look(dx, dy);
        }
    }

    /// A `--shot` scene's inventory screen, opened once and kept with the
    /// pointer on the slot the scene names.
    fn show_staged_screen(&mut self) {
        use crate::game::ShotScreen;
        let world = self
            .server
            .as_ref()
            .and_then(|s| s.local())
            .map(|s| &s.game)
            .or(self.game.as_ref());
        let Some(staged) = world.and_then(Game::shot_ui) else {
            return;
        };
        if let ShotScreen::Chat(typed) = staged.screen {
            if !self.chat.is_open() {
                self.open_chat(typed);
            }
            return;
        }
        if staged.screen == ShotScreen::KeyBinds {
            // A conflict (Sneak on W, in red) and Jump waiting for a key.
            if self.pause.is_none() {
                use crate::ui::options::{OptionsScreen, Page};
                let mut screen = OptionsScreen::new(Page::KeyBinds);
                screen.wait_for(Action::Jump);
                self.options
                    .keys
                    .set(Action::Sneak, Some(Input::Key(KeyCode::KeyW)));
                self.pause = Some(PauseMenu {
                    options: Some(screen),
                    ..PauseMenu::default()
                });
                self.stack.push(Layer::Pause);
                self.apply_grab();
            }
            return;
        }
        if self.screen.is_none() {
            if let ShotScreen::Creative(tab) = staged.screen {
                self.creative_tab = CreativeTab::Items(tab);
            }
            self.open_screen();
        }
        let (Some(window), Some(screen), Some(hover)) =
            (self.window.clone(), self.screen, staged.hover)
        else {
            return;
        };
        let ppp = window.scale_factor() as f32;
        let size = window.inner_size();
        let full = egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(size.width as f32 / ppp, size.height as f32 / ppp),
        );
        let open = self
            .game
            .as_ref()
            .is_some_and(|g| g.player.recipe_book.open);
        let shift = match screen {
            Screen::Inventory | Screen::Crafting => crate::ui::recipe_book::shift(open, full),
            _ => 0.0,
        };
        if let Some(at) = crate::ui::screens::slot_point(&screen, full, ppp, shift, hover)
            && let Some(debug_ui) = self.debug_ui.as_mut()
        {
            debug_ui.point_at(at);
        }
    }

    /// A text box has the keyboard: the anvil's name box, the creative
    /// inventory's search box on its Search tab, or a menu's text box.
    fn types_into_a_box(&self) -> bool {
        if self
            .debug_ui
            .as_ref()
            .is_some_and(|ui| ui.context().text_edit_focused())
        {
            return true;
        }
        let book_search = matches!(self.screen, Some(Screen::Inventory | Screen::Crafting))
            && self
                .game
                .as_ref()
                .is_some_and(|g| g.player.recipe_book.open)
            && self
                .debug_ui
                .as_ref()
                .is_some_and(|ui| crate::ui::recipe_book::search_focused(ui.context()));
        book_search
            || matches!(
                self.screen,
                Some(Screen::Anvil)
                    | Some(Screen::Creative {
                        tab: CreativeTab::Search,
                        ..
                    })
            )
    }

    fn open_advancements(&mut self) {
        self.advancements = Some(0);
        self.stack.push(Layer::Advancements);
        self.apply_grab();
    }

    fn close_advancements(&mut self) {
        self.advancements = None;
        self.stack.remove(Layer::Advancements);
        self.apply_grab();
    }

    /// Shows an inventory or container screen.
    fn show_container(&mut self, screen: Screen) {
        if matches!(screen, Screen::Inventory | Screen::Crafting)
            && let Some(debug_ui) = self.debug_ui.as_ref()
        {
            crate::ui::recipe_book::reset(debug_ui.context());
        }
        self.screen = Some(screen);
        self.stack.push(Layer::Container);
        self.apply_grab();
    }

    fn hide_container(&mut self) {
        self.book_ghost = None;
        // The creative inventory opens on the tab it was left on.
        if let Some(Screen::Creative { tab, .. }) = self.screen {
            self.creative_tab = tab;
        }
        self.screen = None;
        self.stack.remove(Layer::Container);
        self.apply_grab();
    }

    fn on_key(&mut self, event: &KeyEvent) {
        let PhysicalKey::Code(key) = event.physical_key else {
            return;
        };
        let pressed = event.state == ElementState::Pressed;
        if self.input_drops_text(Input::Key(key), pressed, event.repeat) {
            // egui queued the character with the key press, before the
            // screen existed.
            if let Some(debug_ui) = self.debug_ui.as_mut() {
                debug_ui.drop_queued_text();
            }
        }
    }

    /// Plays a key press or release and says whether it opened a screen
    /// or moved to a text box, in which case the character typed by the
    /// same key press is not for the box (vanilla `ignoreTextInput`). The
    /// one place that decides this, so no screen needs its own rule.
    fn input_drops_text(&mut self, input: Input, pressed: bool, repeat: bool) -> bool {
        let depth = self.stack.depth();
        self.swallow_text = false;
        self.on_input(input, pressed, repeat);
        let dropped = pressed && !repeat && (self.stack.depth() > depth || self.swallow_text);
        self.swallow_text = false;
        // An input-method commit for this press arrives after it; the
        // next key event (the release) ends the wait.
        self.ime_commit_dropped = dropped;
        dropped
    }

    /// Turns the window's input method on only while a text box has the
    /// keyboard, so no commit arrives for a key that isn't typing.
    fn update_ime(&mut self) {
        let want = self.types_into_a_box() || self.chat.is_open() || self.command_block.is_some();
        if want != self.ime_on {
            self.ime_on = want;
            if let Some(window) = &self.window {
                window.set_ime_allowed(want);
            }
        }
    }

    /// A key press or release, or a mouse button's while the camera has
    /// the mouse. Escape is always the menu key, as in vanilla; everything
    /// else goes through the key bindings.
    fn on_input(&mut self, input: Input, pressed: bool, repeat: bool) {
        let actions: Vec<Action> = self.options.keys.actions(input).collect();
        let is = |action| actions.contains(&action);
        let escape = input == Input::Key(KeyCode::Escape);
        let press = pressed && !repeat;
        if self.f3_combo(input, pressed, repeat) {
            return;
        }
        if self.spectator_menu
            && press
            && matches!(input, Input::Key(KeyCode::ArrowLeft | KeyCode::ArrowRight))
        {
            self.spectator_page = 1 - self.spectator_page;
            return;
        }
        if escape && press && (self.spectator_menu || self.mode_switcher.is_some()) {
            self.spectator_menu = false;
            self.mode_switcher = None;
            return;
        }
        // The Key Binds screen is waiting for a key: this is it, or Escape
        // to unbind.
        if press
            && let Some(screen) = options_screen(&mut self.pause, &mut self.menu)
            && screen.waiting().is_some()
        {
            screen.bind(&mut self.options.keys, (!escape).then_some(input));
            return self.options_changed();
        }
        // A mod's key, while playing with no screen open.
        if press && self.playing() && self.stack.grabbed() && !self.chat.is_open() {
            for id in actions.iter().filter_map(|a| a.mod_key_id()) {
                self.client_mods.key_pressed(id);
            }
        }
        let sleeping = self.game.as_ref().is_some_and(Game::is_sleeping);
        let rolling = self
            .game
            .as_ref()
            .is_some_and(|g| g.credits_ticks().is_some());
        if escape
            && press
            && let Some(menu) = self.menu.as_mut()
        {
            menu.back();
        } else if self.advancements.is_some() && press && (escape || is(Action::Advancements)) {
            self.close_advancements();
        } else if self.advancements.is_some() {
            // Nothing else works while it is open.
        } else if is(Action::Advancements)
            && press
            && self.playing()
            && self.stack.is_empty()
            && !rolling
        {
            self.open_advancements();
        } else if escape && press && rolling {
            // Skipping the poem and credits goes home.
            if self.link.is_some() {
                self.tell_server(crate::net::protocol::ClientMsg::FinishCredits);
            } else if let Some(game) = self.game.as_mut() {
                game.finish_credits();
            }
        } else if rolling {
            // Nothing else works while they roll.
        } else if self.chat.is_open() {
            // The chat box has the keyboard; Escape closes it.
            if escape && press {
                self.close_chat();
            }
        } else if self.command_block.is_some() {
            // The command block editor has the keyboard (it handles Escape).
        } else if (is(Action::Chat) || is(Action::Command))
            && press
            && self.link.is_some()
            && self.playing()
            && self.stack.is_empty()
        {
            self.open_chat(if is(Action::Command) { "/" } else { "" });
        } else if escape && pressed && sleeping {
            self.on_screen_action(ScreenAction::LeaveBed);
        } else if escape && pressed && self.screen.is_some() {
            self.close_screen();
        } else if escape && press && self.pause.is_some() {
            if self.pause.as_mut().and_then(PauseMenu::back) == Some(PauseAction::Resume) {
                self.resume();
            }
        } else if escape && press && self.game.is_some() {
            self.pause_game();
        } else if is(Action::Chat)
            && press
            && let Some(Screen::Creative { tab, scroll }) = self.screen.as_mut()
            && *tab != CreativeTab::Search
        {
            // The chat key opens Search on the other tabs (the "t" itself
            // is dropped).
            (*tab, *scroll) = (CreativeTab::Search, 0.0);
            self.swallow_text = true;
            if let Some(debug_ui) = self.debug_ui.as_ref() {
                crate::ui::creative::reset_search(debug_ui.context());
            }
        } else if self.types_into_a_box() && !is(Action::DebugOverlay) {
            // The anvil's name box or the creative search box has the
            // keyboard (E and the digits are letters).
        } else if is(Action::Screenshot) && press {
            self.take_screenshot();
        } else if is(Action::Fullscreen) && press {
            self.options.fullscreen = !self.options.fullscreen;
            self.options_changed();
        } else if is(Action::CycleStyle) && press {
            self.cycle_style();
        } else if is(Action::ToggleVisuals) && press {
            if self.shift_down {
                self.cycle_style();
            } else {
                self.toggle_visuals();
            }
        } else if is(Action::HideGui) && press && self.game.is_some() {
            self.hide_gui = !self.hide_gui;
        } else if is(Action::Inventory)
            && press
            && self.game.is_some()
            && self.pause.is_none()
            && !sleeping
        {
            if self.screen.is_some() {
                self.close_screen();
            } else {
                self.open_screen();
            }
        } else if is(Action::DebugOverlay) && press {
            if let Some(debug_ui) = self.debug_ui.as_mut() {
                debug_ui.toggle();
            }
        } else if self.pause.is_none()
            && let Some(game) = self.game.as_mut()
        {
            let _ = game;
            let grabbed = self.stack.reaches_game();
            for action in actions {
                self.act(action, pressed, repeat, grabbed);
            }
        }
    }

    /// F3 with F4 (the game-mode switcher: F4 steps, letting go of F3
    /// applies) or N (spectator and back). Returns whether `input` was part
    /// of one; the server decides if the player may.
    fn f3_combo(&mut self, input: Input, pressed: bool, repeat: bool) -> bool {
        let Input::Key(key) = input else {
            return false;
        };
        let playing = self.playing() && self.stack.is_empty() && self.game.is_some();
        match key {
            KeyCode::F3 if pressed && !repeat => {
                self.f3_held = true;
                self.f3_used = false;
                self.f3_was_visible = self.debug_ui.as_ref().is_some_and(|d| d.is_visible());
                false
            }
            KeyCode::F3 if !pressed => {
                self.f3_held = false;
                if let Some(chosen) = self.mode_switcher.take() {
                    let mode = crate::player::mode::GameMode::ALL[chosen];
                    if self.game.as_ref().is_some_and(|g| g.player.mode != mode) {
                        self.tell_server(crate::net::protocol::ClientMsg::Chat(format!(
                            "/gamemode {}",
                            mode.id()
                        )));
                    }
                }
                if self.f3_used {
                    // The combo took the key; the screen stays as it was.
                    self.f3_used = false;
                    let was = self.f3_was_visible;
                    if let Some(debug_ui) = self.debug_ui.as_mut() {
                        debug_ui.set_visible(was);
                    }
                    return true;
                }
                false
            }
            KeyCode::F4 if self.f3_held && pressed && !repeat && playing => {
                self.f3_used = true;
                let current = self.game.as_ref().map_or(0, |g| {
                    crate::player::mode::GameMode::ALL
                        .iter()
                        .position(|m| *m == g.player.mode)
                        .unwrap_or(0)
                });
                self.mode_switcher = Some(match self.mode_switcher {
                    Some(chosen) => (chosen + 1) % 4,
                    None => (current + 1) % 4,
                });
                true
            }
            KeyCode::KeyN if self.f3_held && pressed && !repeat && playing => {
                self.f3_used = true;
                let to = self.game.as_ref().map(|g| {
                    if g.player.mode.is_spectator() {
                        let back = g.player.previous_mode;
                        if back.is_spectator() {
                            crate::player::mode::GameMode::Creative
                        } else {
                            back
                        }
                    } else {
                        crate::player::mode::GameMode::Spectator
                    }
                });
                if let Some(mode) = to {
                    self.tell_server(crate::net::protocol::ClientMsg::Chat(format!(
                        "/gamemode {}",
                        mode.id()
                    )));
                }
                true
            }
            _ => false,
        }
    }

    /// Opens the pause menu over a world being played (not over a screen,
    /// the death screen or a bed), freeing the mouse. The game stops.
    fn pause_game(&mut self) {
        // The bench keeps flying when the window loses focus, and a scene
        // being captured never pauses.
        if self.bench.is_none() && self.shot.is_none() && self.playing() && self.stack.is_empty() {
            self.pause = Some(PauseMenu {
                can_open_lan: self.server.as_ref().is_some_and(|s| s.lan_port().is_none()),
                world_cheats: self.server.as_ref().is_some_and(|s| s.cheats()),
                ..PauseMenu::default()
            });
            self.stack.push(Layer::Pause);
            self.apply_grab();
        }
    }

    fn resume(&mut self) {
        self.pause = None;
        self.stack.remove(Layer::Pause);
        self.apply_grab();
    }

    /// Puts what the server said in chat, and Tab's completions.
    fn take_chat(&mut self) {
        let Some(link) = self.link.as_mut() else {
            return;
        };
        for (text, command) in std::mem::take(&mut link.chat) {
            match link.chat_events.remove(&text) {
                Some((click, hover)) => self.chat.push_with(text, command, click, hover),
                None => self.chat.push(text, command),
            }
        }
        if let Some(options) = link.completions.take() {
            match self.command_block.as_mut() {
                Some(editor) => editor.completions(options),
                None => self.chat.completions(options),
            }
        }
    }

    /// Opens chat with `start` typed ("/" for the command key).
    fn open_chat(&mut self, start: &str) {
        self.chat.open(start);
        self.stack.push(Layer::Chat);
        self.apply_grab();
    }

    fn close_chat(&mut self) {
        self.chat.close();
        self.stack.remove(Layer::Chat);
        self.apply_grab();
    }

    /// What the chat box asked for this frame.
    fn on_chat(&mut self, action: Option<crate::ui::chat::ChatAction>) {
        use crate::{net::protocol::ClientMsg, ui::chat::ChatAction};
        let mut texture_viewer = false;
        match action {
            // `/textures` opens the Texture Viewer here, on this client.
            Some(ChatAction::Send(text)) if text.trim() == "/textures" => texture_viewer = true,
            Some(ChatAction::Send(text)) => self.tell_server(ClientMsg::Chat(text)),
            Some(ChatAction::Complete(line)) => self.tell_server(ClientMsg::Complete(line)),
            Some(ChatAction::Click(action, value)) => match action.as_str() {
                "run_command" => {
                    let line = if value.starts_with('/') {
                        value
                    } else {
                        format!("/{value}")
                    };
                    self.tell_server(ClientMsg::Chat(line));
                }
                "suggest_command" => self.chat.suggest(&value),
                "open_url" if value.starts_with("https://") || value.starts_with("http://") => {
                    let _ = std::process::Command::new("open").arg(&value).spawn();
                }
                "copy_to_clipboard" => {
                    if let Some(debug_ui) = self.debug_ui.as_ref() {
                        debug_ui.context().copy_text(value);
                    }
                }
                _ => {}
            },
            None => {}
        }
        // Enter closed it.
        if !self.chat.is_open() && self.stack.contains(Layer::Chat) {
            self.close_chat();
        }
        if texture_viewer {
            self.pause_game();
            if let Some(pause) = self.pause.as_mut() {
                pause.viewer = Some(Box::default());
            }
        }
    }

    /// Makes textures of the skins other players sent.
    fn take_guest_skins(&mut self) {
        let Some(link) = self.link.as_mut() else {
            return;
        };
        if link.skins.is_empty() {
            return;
        }
        for (name, png, slim) in std::mem::take(&mut link.skins) {
            match image::load_from_memory(&png) {
                Ok(image) => {
                    let image = crate::render::player::prepare_skin(image.into_rgba8());
                    match self.guest_skins.iter().position(|(n, _)| *n == name) {
                        Some(i) => {
                            self.guest_skins[i].1 = slim;
                            self.guest_skin_images[i] = image;
                        }
                        None => {
                            self.guest_skins.push((name, slim));
                            self.guest_skin_images.push(image);
                        }
                    }
                }
                Err(err) => warn!("{name}'s skin: {err}"),
            }
        }
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_guest_skins(&self.guest_skin_images);
        }
    }

    /// The server sent this player away or went away: back to the title,
    /// saying why.
    fn leave_world(&mut self, reason: String) {
        warn!("left the world: {reason}");
        self.quit_to_title();
        if let Some(menu) = self.menu.as_mut() {
            menu.error = Some(reason);
        }
    }

    /// Saves the world and goes back to the title screen.
    fn quit_to_title(&mut self) {
        self.tell_server(crate::net::protocol::ClientMsg::Disconnect);
        if let Some(mut server) = self.server.take()
            && let Err(err) = server.close()
        {
            error!("saving on quitting to the title failed: {err:#}");
        }
        self.link = None;
        self.game = None;
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.clear_world();
        }
        self.pause = None;
        self.screen = None;
        self.advancements = None;
        self.menu = Some(Menu::new(level::saves_dir()));
        self.stack.set_in_world(false, false);
        self.apply_grab();
    }

    /// Distant terrain (M69): makes, updates or drops the manager and hands
    /// its meshes to the renderer.
    fn update_lod(
        options: &Options,
        view: &mut LodView,
        link: Option<&mut crate::client::Client>,
        in_process: bool,
        game: &mut Game,
        renderer: &mut Renderer,
        loaded: &[ChunkPos],
    ) {
        use crate::world::dimension::Dimension;
        let style = options.visuals.style;
        let vanilla = style == crate::render::visuals::Style::Vanilla;
        let distance = options.distant.effective(vanilla);
        let seed = link.as_ref().and_then(|l| l.seed);
        let wanted = distance > 0
            && game.dimension() == Dimension::Overworld
            && seed.is_some()
            && view.colors.is_some();
        if !wanted {
            if let Some((_, mut lod)) = view.manager.take() {
                lod.flush();
                lod.clear();
            }
            renderer.lod_clear();
            game.lod_view = None;
            return;
        }
        let (seed, colors) = (seed.unwrap_or(0), view.colors.clone());
        let settings = options.distant.settings(distance);
        if view.manager.as_ref().is_some_and(|(s, _)| *s != seed) {
            view.manager = None;
            renderer.lod_clear();
        }
        if view.manager.is_none() {
            // The built-in server keeps the world's tiles; a client of its own
            // caches only what a LAN server sent.
            let dir = game
                .world_dir_for_packs
                .clone()
                .unwrap_or_else(|| crate::platform::env::temp_dir().join("rustcraft-unsaved"))
                .join("lod-cache");
            let store = crate::lod::store::LodStore::open(&dir, crate::lod::CLIENT_CACHE_CAP)
                .map(|s| if in_process { s.memory_only() } else { s });
            match (store, colors) {
                (Ok(store), Some(colors)) => {
                    info!(
                        "distant terrain: {distance} chunks, {} threads, in {}",
                        settings.worker_count(),
                        dir.display()
                    );
                    view.manager = Some((
                        seed,
                        crate::lod::manager::LodManager::new(settings, colors, store),
                    ));
                }
                (Err(err), _) => warn!("distant terrain: can't open {}: {err}", dir.display()),
                _ => {}
            }
        }
        let Some((_, lod)) = view.manager.as_mut() else {
            return;
        };
        if lod.settings() != settings {
            lod.set_settings(settings);
        }
        for pos in loaded {
            if let Some(chunk) = game.chunks.world().get(*pos) {
                lod.observe(chunk.clone());
            }
        }
        let p = game.player.camera.position;
        let radius = game.chunks.radius();
        let frame = lod.update(
            (p.x, p.z),
            ChunkPos::of_block(p.x.floor() as i32, p.z.floor() as i32),
            radius,
        );
        renderer.lod_apply(frame);
        let mut link = link;
        if let Some(link) = link.as_deref_mut() {
            for bytes in std::mem::take(&mut link.lod_tiles) {
                if let Some(tile) = crate::lod::data::Tile::decode(&bytes) {
                    lod.insert_tile(tile);
                }
            }
        }
        let underwater = game.eye_in().is_some();
        let changes = lod.changes();
        if changes != view.seen || underwater != view.underwater {
            view.seen = changes;
            view.underwater = underwater;
            if underwater {
                renderer.lod_show(None, []);
            } else {
                renderer.lod_show(
                    Some((radius * crate::config::CHUNK_SIZE as i32) as f32),
                    lod.visible(),
                );
            }
            if let Some(link) = link {
                let want = lod.outstanding((p.x, p.z));
                if want != view.asked {
                    view.asked = want.clone();
                    link.send(crate::net::protocol::ClientMsg::LodRequest(want));
                }
            }
        }
        if underwater {
            game.lod_view = None;
        } else {
            game.lod_view = Some((distance * crate::config::CHUNK_SIZE as i32) as f32);
        }
    }

    /// Keeps a newly built look's models, icons and atlas.
    fn install_look(&mut self, look: Look) {
        if let Some(items) = &self.items {
            self.catalog = crate::ui::creative::catalog(items, &look.icons);
            self.tab_views = crate::ui::creative::tab_views(items, &look.icons, &self.catalog);
            use crate::inventory::items as ids;
            self.book_tab_icons = [
                ids::COMPASS,
                ids::IRON_SWORD,
                ids::BRICK,
                ids::LAVA_BUCKET,
                ids::REDSTONE,
            ]
            .map(|id| SlotView::of(&ItemStack::new(id, 1), &look.icons, items))
            .to_vec();
        }
        let mut png = Vec::new();
        if let Err(err) = look
            .skin()
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        {
            warn!("can't encode the skin: {err}");
        }
        self.skin_png = png;
        crate::cem::install(look.cem);
        self.icons = Some(Arc::new(look.icons));
        self.models = Some(look.models);
        self.lod.colors = Some(look.lod_colors.clone());
        self.crack_uvs = look.crack_uvs;
        self.effect_uvs = look.effect_uvs;
        self.fx_uvs = look.fx_uvs.clone();
        self.atlas = Some(look.atlas);
        self.item_models = Some(look.item_models);
        self.skin_slim = look.skin_slim;
        self.held.clear();
        match self.audio.as_mut() {
            Some(audio) => audio.reload(&look.res),
            // Browsers start audio only after a click or key press;
            // `update_audio` makes it then.
            None if !crate::platform::window::user_gesture() => {}
            None => self.audio = Some(Audio::new(&look.res)),
        }
        self.res = Some(look.res);
    }

    /// Plays the sounds the game and menus queued, and keeps the music going.
    fn update_audio(&mut self, dt: f32) {
        if self.audio.is_none() && crate::platform::window::user_gesture() {
            self.audio = self.res.as_ref().map(Audio::new);
        }
        let (Some(audio), Some(res)) = (self.audio.as_mut(), self.res.as_ref()) else {
            return;
        };
        let (listener, music) = match &self.game {
            Some(game) => {
                let forward = game.player.camera.forward();
                let right = glam::DVec3::new(-f64::from(forward.z), 0.0, f64::from(forward.x))
                    .normalize_or_zero();
                (
                    Listener {
                        position: game.player.camera.position.as_dvec3(),
                        right,
                    },
                    game.music_event(),
                )
            }
            None => (
                Listener {
                    position: glam::DVec3::ZERO,
                    right: glam::DVec3::X,
                },
                Some("music.menu"),
            ),
        };
        // The sound extras (M65): vanilla's steps give way to ours, sounds
        // are shaped by their surroundings, and ambient beds follow the place.
        crate::audio::set_mute_steps(self.live.footsteps_ready(self.sound_on));
        let underwater = self
            .game
            .as_ref()
            .is_some_and(|g| g.eye_in() == Some(crate::world::block::Fluid::Water));
        audio.set_physics(self.sound_on.physics, self.live.snapshot(), underwater);
        audio.update(res, &listener, self.options.volume, &self.options.volumes);
        audio.update_music(res, music, dt, self.options.volumes.music);
        let beds: &[crate::extras::ambient::Bed] = if self.sound_on.ambient && self.game.is_some() {
            self.live.beds()
        } else {
            &[]
        };
        audio.update_ambient(beds, self.options.volumes.ambient, dt);
    }

    /// Rebuilds the look with the selected resource packs on a background
    /// thread; the old textures stay on screen until it's ready, then
    /// `poll_pending_look` swaps it in everywhere. On failure the old look
    /// stays.
    fn apply_resource_packs(&mut self) {
        let Some(mobs) = self.mob_defs.clone() else {
            return;
        };
        let packs = self.options.active_packs(&crate::pack::builtin_dir());
        info!("applying resource packs {packs:?}");
        // Asked for again before it's ready: the newer request wins.
        self.applied_packs = packs.clone();
        let (send, receive) = crossbeam_channel::bounded(1);
        let wanted = packs.clone();
        crate::platform::task::spawn("resource packs", move || {
            // A pack that panics must not take the game down: it comes
            // back as an error and the old look stays.
            let built = crate::startup::build_look(
                &assets::dir(),
                (&crate::pack::packs_dir(), &crate::pack::builtin_dir()),
                &wanted,
                &mobs,
            );
            let _ = send.send(built.map_err(|reason| anyhow::anyhow!(reason)));
        })
        .map_err(|err| error!("can't start loading resource packs: {err}"))
        .ok();
        self.pending_look = Some((packs, receive));
    }

    /// Downloads that finished in the background rebuild the look; a style
    /// chosen without its packs asks to download them (M74).
    #[cfg(not(target_arch = "wasm32"))]
    fn poll_game_files(&mut self) {
        if crate::setup::game_files::take_reload() {
            self.apply_resource_packs();
        }
        let style = self.options.visuals.style;
        if self
            .style_seen
            .replace(style)
            .is_some_and(|seen| seen != style)
        {
            crate::setup::game_files::style_chosen(style);
        }
    }

    /// Swaps in the look `apply_resource_packs` was building, once it's
    /// ready.
    fn poll_pending_look(&mut self) {
        let Some((packs, receive)) = self.pending_look.as_ref() else {
            return;
        };
        let look = match receive.try_recv() {
            Ok(look) => look,
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.pending_look = None;
                return;
            }
        };
        let packs = packs.clone();
        self.pending_look = None;
        if packs != self.applied_packs {
            // A newer list is on its way.
            return;
        }
        let look = match look {
            Ok(look) => look,
            Err(err) => return self.pack_failed(format!("{err:#}")),
        };
        // The GUI images first: if they fail, nothing has changed yet.
        if let Some(debug_ui) = self.debug_ui.as_mut()
            && let Err(err) = debug_ui.set_textures(look.atlas.image(), look.figure(), &look.res)
        {
            return self.pack_failed(format!("the GUI images: {err:#}"));
        }
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_textures(&look.atlas, &look.sky, &look.mob_textures);
        }
        // It loaded: now the choice is saved.
        self.good_packs = (
            self.options.resource_packs.clone(),
            self.options.visuals.style,
        );
        self.save_options();
        if let Some(game) = self.game.as_mut() {
            game.chunks.set_models(look.models.clone());
        }
        self.animation_start = Instant::now();
        self.install_look(look);
    }

    /// The packs just chosen didn't load: the old look stays, the choice is
    /// undone and not saved, and Resource Packs says why.
    fn pack_failed(&mut self, reason: String) {
        error!("can't apply resource packs: {reason}");
        let (packs, style) = self.good_packs.clone();
        let chosen = self.options.resource_packs.join(", ");
        self.options.set_style(style);
        self.options.resource_packs = packs;
        self.options.store_packs();
        let builtin = crate::pack::builtin_dir();
        self.applied_packs = self.options.active_packs(&builtin);
        let message = format!("Resource pack {chosen} failed to load and was not used: {reason}");
        if let Some(pause) = self.pause.as_mut() {
            pause.packs = Some(
                crate::ui::packs::PackScreen::new(
                    crate::pack::packs_dir(),
                    &self.options.resource_packs,
                )
                .with_builtin(builtin, &self.options.resource_packs)
                .for_look(self.options.visuals.style.name())
                .with_error(message),
            );
        } else if let Some(menu) = self.menu.as_mut() {
            menu.show_pack_error(&self.options, message);
        }
    }

    /// For the start-up tests.
    #[cfg(test)]
    pub(crate) fn set_mob_defs_for_test(&mut self, mobs: Arc<MobRegistry>) {
        self.mob_defs = Some(mobs);
    }

    #[cfg(test)]
    pub(crate) fn options_for_test(&mut self) -> &mut Options {
        &mut self.options
    }

    #[cfg(test)]
    pub(crate) fn applied_packs_for_test(&self) -> Vec<String> {
        self.applied_packs.clone()
    }

    #[cfg(test)]
    pub(crate) fn apply_resource_packs_for_test(&mut self) {
        self.apply_resource_packs();
    }

    /// Polls the pack switch; true while it is still being built.
    #[cfg(test)]
    pub(crate) fn poll_pending_for_test(&mut self) -> bool {
        self.poll_pending_look();
        self.pending_look.is_some()
    }

    /// Plays texture animations up to now.
    fn animate_textures(&mut self) {
        let (Some(atlas), Some(renderer)) = (self.atlas.as_mut(), self.renderer.as_ref()) else {
            return;
        };
        // `--shot` scenes stand still: textures keep their first frame,
        // so a scene renders the same every run.
        let ticks = match self.shot {
            Some(_) => 0.0,
            None => self.animation_start.elapsed().as_secs_f64() * config::TICKS_PER_SECOND as f64,
        };
        let changed = atlas.animate(ticks as u64);
        if !changed.is_empty() {
            renderer.update_atlas(&changed);
        }
    }

    /// Splashes and waterfall foam (Trailer look, if the Splashes setting
    /// is on): made from what this client sees, once per game tick.
    fn tick_splashes(
        options: &Options,
        splashes: &mut crate::game::splashes::Splashes,
        game: &Game,
    ) {
        use crate::game::splashes::Body;
        let on = options.visuals.look == crate::render::visuals::LookKind::Trailer
            && options
                .visuals
                .enabled(crate::render::visuals::Effect::Splashes);
        if !on {
            splashes.clear();
            return;
        }
        let water = |feet: glam::DVec3| {
            let cell = (feet + glam::DVec3::Y * 0.2).floor().as_ivec3();
            game.chunks
                .world()
                .block(cell.x, cell.y, cell.z)
                .is_some_and(|b| b.is(crate::world::blocks::WATER))
        };
        let mut bodies = vec![Body {
            id: u64::MAX,
            feet: game.player.body_state().position(),
            velocity: game.player.body_state().velocity,
            in_water: game.player.body_state().liquid == Some(crate::world::block::Fluid::Water),
        }];
        bodies.extend(game.mobs.iter().map(|mob| Body {
            id: mob.id,
            feet: mob.feet(),
            velocity: mob.body.velocity,
            in_water: water(mob.feet()),
        }));
        let world = game.chunks.world();
        let collider = crate::player::collision::WorldCollider {
            world,
            blocks: game.items().blocks,
        };
        splashes.tick(
            game.time(),
            game.player.camera.position.as_dvec3(),
            &bodies,
            &|x, y, z| world.block(x, y, z),
            &collider,
        );
    }

    /// The particle extras, once per game tick: made from what this client
    /// sees (the world around the camera, the bodies in view, mobs just
    /// hurt), for the extras that are on in this style.
    fn tick_fx(
        options: &Options,
        fx: &mut crate::extras::fx::Fx,
        last_tick: &mut Option<u64>,
        hurt: &mut std::collections::HashMap<u64, u32>,
        game: &Game,
    ) {
        use crate::extras::{
            Extra,
            fx::{Enabled, Input, Sky},
        };
        let tick = game.time();
        if *last_tick == Some(tick) {
            return;
        }
        *last_tick = Some(tick);
        let style = options.visuals.style;
        let t = &options.extras;
        let on = Enabled {
            visual: t.enabled(style, Extra::VisualParticles),
            dust: t.enabled(style, Extra::CaveDust),
            rain: t.enabled(style, Extra::RainParticles),
            bubbles: t.enabled(style, Extra::BubblePop),
            wakes: t.enabled(style, Extra::Wakes),
        };
        if on == Enabled::default() {
            fx.clear();
            return;
        }
        let world = FxWorld(game);
        let (bodies, hits) = crate::extras::bodies_and_hits(game, hurt);
        let sky = match game.weather {
            crate::game::weather::Weather::Clear => Sky::Clear,
            crate::game::weather::Weather::Rain => Sky::Rain,
            crate::game::weather::Weather::Thunder => Sky::Thunder,
        };
        fx.tick(
            &world,
            &Input {
                tick,
                camera: game.player.camera.position.as_dvec3(),
                sky,
                bodies: &bodies,
                hits: &hits,
            },
            on,
        );
        if tick.is_multiple_of(200) && !fx.particles().is_empty() {
            log::debug!(
                "extras: {} particles ({} rain, {} wake, {} bubble, {} visual)",
                fx.particles().len(),
                fx.count(crate::extras::fx::Kind::Rain),
                fx.count(crate::extras::fx::Kind::Wake),
                fx.count(crate::extras::fx::Kind::Bubble),
                fx.count(crate::extras::fx::Kind::Visual),
            );
        }
        // A popped bubble makes a small pop, at Make Bubbles Pop's default
        // 10% volume (at most a few a tick).
        for (n, at) in fx.pops.iter().take(3).enumerate() {
            crate::audio::play_at(
                "block.bubble_column.bubble_pop",
                *at,
                0.1,
                0.9 + 0.1 * n as f32,
            );
        }
    }

    /// F12: Shaders on or off for the style that's on, and says so.
    fn toggle_visuals(&mut self) {
        let player = self.game.as_mut().map(|game| &mut game.player);
        let look = toggle_look(&mut self.options, player);
        info!(
            "shaders: {}",
            look == crate::render::visuals::LookKind::Trailer
        );
        self.options_changed();
    }

    /// The Measure button: a 20-second benchmark of every style with shaders
    /// off and on (at the current quality), one run of the game each, in a
    /// fixed test world. The numbers fill in Video Settings as they come.
    fn start_measure(&mut self) {
        self.options.visuals.measure_requested = false;
        if self.measure.is_some() {
            return;
        }
        self.options.visuals.measuring = true;
        let (send, receive) = crossbeam_channel::unbounded();
        self.measure = Some(receive);
        let quality = self.options.visuals.quality;
        crate::platform::task::spawn("measure", move || {
            let Ok(exe) = crate::platform::env::current_exe() else {
                return;
            };
            for style in crate::render::visuals::Style::BY_SPEED {
                for on in [false, true] {
                    let output = std::process::Command::new(&exe)
                        .args(["--bench", "20", "--seed", "12345", "--style", style.key()])
                        .args(["--shaders", if on { "on" } else { "off" }])
                        .args(["--quality", quality.name()])
                        .output();
                    let Ok(output) = output else { continue };
                    let text = String::from_utf8_lossy(&output.stdout).into_owned();
                    if let Some(fps) = parse_average_fps(&text) {
                        let key = format!("{}/{}", style.key(), if on { "on" } else { "off" });
                        let _ = send.send((key, fps));
                    }
                }
            }
        })
        .map_err(|err| error!("can't start measuring: {err}"))
        .ok();
    }

    /// Takes the numbers `start_measure` has so far, and saves them.
    fn poll_measure(&mut self) {
        if self.options.visuals.measure_requested {
            self.start_measure();
        }
        let Some(receive) = self.measure.as_ref() else {
            return;
        };
        let mut changed = false;
        loop {
            match receive.try_recv() {
                Ok((key, fps)) => {
                    self.options.visuals.measured.insert(key, fps);
                    changed = true;
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.measure = None;
                    self.options.visuals.measuring = false;
                    changed = true;
                    break;
                }
            }
        }
        if changed && self.bench.is_none() && self.shot.is_none() {
            let _ = self.options.save(&Options::path());
        }
    }

    /// Shift+F12: the next style; textures reload in the background.
    fn cycle_style(&mut self) {
        let player = self.game.as_mut().map(|game| &mut game.player);
        let style = cycle_style(&mut self.options, player);
        info!("style: {}", style.name());
        self.options_changed();
    }

    /// F2: saves the next frame in `screenshots/` beside the saves, named
    /// for when it was taken like vanilla's (in UTC).
    fn take_screenshot(&mut self) {
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let name = format!(
            "{}.png",
            screenshot_stamp(crate::platform::time::SystemTime::now())
        );
        let dir = level::saves_dir().with_file_name("screenshots");
        renderer.capture_next_frame(dir.join(&name));
        info!("saving screenshot {name}");
        if let Some(game) = self.game.as_mut() {
            game.player.show(format!("Saved screenshot as {name}"));
        }
    }

    /// Fullscreen (F11 or Video Settings), borderless on the window's
    /// screen. `--bench` and `--shot` keep their window.
    fn apply_fullscreen(&self) {
        let Some(window) = &self.window else {
            return;
        };
        let native = self.bench.as_ref().is_some_and(|b| b.native);
        let wanted =
            native || (self.options.fullscreen && self.bench.is_none() && self.shot.is_none());
        if wanted != window.fullscreen().is_some() {
            window.set_fullscreen(wanted.then_some(winit::window::Fullscreen::Borderless(None)));
        }
    }

    /// When Max Framerate lets the next frame start, if it holds frames
    /// back (never for `--bench` and `--shot`).
    fn next_frame_at(&self) -> Option<Instant> {
        let limit = self.options.max_framerate;
        if limit >= crate::options::UNLIMITED_FRAMERATE
            || self.bench.is_some()
            || self.shot.is_some()
        {
            return None;
        }
        Some(self.last_frame + Duration::from_secs_f64(1.0 / f64::from(limit)))
    }

    /// Applies settings changed on the Options screen and saves them.
    fn options_changed(&mut self) {
        self.options.store_packs();
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_vsync(self.options.vsync);
            renderer.set_clouds(self.options.clouds != crate::options::Clouds::Off);
        }
        crate::ui::gui::set_gui_scale(self.options.gui_scale);
        crate::ui::glint::set_glint(self.options.glint_speed, self.options.glint_strength);
        self.apply_fullscreen();
        if self.options.active_packs(&crate::pack::builtin_dir()) != self.applied_packs {
            self.apply_resource_packs();
        }
        if let Some(game) = self.game.as_mut() {
            game.apply_options(&self.options);
        }
        let settings = self.player_settings();
        self.tell_server(crate::net::protocol::ClientMsg::Settings(settings));
        // A pack choice is saved once it has loaded (`poll_pending_look`).
        if self.pending_look.is_some() {
            return;
        }
        self.save_options();
    }

    /// Saves options.ron. `--bench` and `--shot` runs leave the player's
    /// settings alone.
    fn save_options(&self) {
        if self.bench.is_some() || self.shot.is_some() {
            return;
        }
        let path = Options::path();
        if let Err(err) = self.options.save(&path) {
            error!("{err:#}");
        }
    }

    /// In a world and alive.
    fn playing(&self) -> bool {
        self.game
            .as_ref()
            .is_some_and(|game| !game.player.stats.is_dead())
    }

    /// Opens the inventory (or creative item list) and frees the mouse.
    fn open_screen(&mut self) {
        let Some(game) = self
            .game
            .as_ref()
            .filter(|game| !game.player.stats.is_dead())
        else {
            return;
        };
        let screen = if game.player.mode.has_every_item() {
            Screen::Creative {
                tab: self.creative_tab,
                scroll: 0.0,
            }
        } else {
            Screen::Inventory
        };
        if self.link.is_some() {
            self.tell_server(crate::net::protocol::ClientMsg::OpenInventory);
        } else if let Some(game) = self.game.as_mut() {
            game.open_inventory();
        }
        if matches!(screen, Screen::Creative { .. })
            && let Some(debug_ui) = self.debug_ui.as_ref()
        {
            crate::ui::creative::reset_search(debug_ui.context());
        }
        self.show_container(screen);
    }

    /// Closes the screen, throwing out whatever was held on the mouse or
    /// left in a crafting grid (1.0.0).
    fn close_screen(&mut self) {
        if self.link.is_some() {
            self.tell_server(crate::net::protocol::ClientMsg::CloseScreen);
            // Closed here at once, so the screen doesn't come back before
            // the server's next word.
            if let Some(game) = self.game.as_mut() {
                game.player.container = None;
            }
        } else if let Some(game) = self.game.as_mut() {
            game.close_container();
        }
        self.hide_container();
    }

    /// Shows the screen for a container the game opened (a right-clicked
    /// crafting table, chest or furnace).
    fn show_opened_container(&mut self) {
        if self.screen.is_some() {
            return;
        }
        let Some(container) = self
            .game
            .as_ref()
            .and_then(|game| game.player.container.as_ref())
        else {
            return;
        };
        let screen = match container {
            Container::Crafting { size: 2, .. } => Screen::Inventory,
            Container::Crafting { .. } => Screen::Crafting,
            Container::Chest(_) => Screen::Chest,
            Container::Furnace(_) => Screen::Furnace,
            Container::Brewing(_) => Screen::Brewing,
            Container::Dispenser(_, dropper) => Screen::Dispenser { dropper: *dropper },
            Container::Hopper(_) => Screen::Hopper,
            Container::Merchant(_) => Screen::Merchant,
            Container::Bench(bench) => match bench.kind {
                BenchKind::Enchanting => Screen::Enchanting,
                BenchKind::Anvil => Screen::Anvil,
                BenchKind::Grindstone => Screen::Grindstone,
                BenchKind::Smithing => Screen::Smithing,
                BenchKind::Stonecutter => Screen::Stonecutter,
            },
            Container::Boat(_) => Screen::Chest,
            Container::Cart(index) => match self.game.as_ref().and_then(|g| g.carts.get(*index)) {
                Some(cart) if cart.kind == crate::entity::minecart::CartKind::Hopper => {
                    Screen::Hopper
                }
                _ => Screen::Chest,
            },
        };
        self.show_container(screen);
    }

    fn on_screen_action(&mut self, action: ScreenAction) {
        use crate::ui::recipe_book::BookAction;
        match &action {
            ScreenAction::AdvTab(tab) => return self.advancements = Some(*tab),
            ScreenAction::Pause(PauseAction::Resume) => return self.resume(),
            ScreenAction::Pause(PauseAction::SaveAndQuit) => return self.quit_to_title(),
            ScreenAction::Pause(PauseAction::Restart) => {
                // Saves the world, then `redraw` starts the game again.
                self.relaunch = true;
                return self.quit_to_title();
            }
            ScreenAction::Pause(PauseAction::OpenToLan { mode, cheats, port }) => {
                return self.open_to_lan(*mode, *cheats, port.unwrap_or(0));
            }
            ScreenAction::Book(BookAction::Ghost(index)) => return self.book_ghost = Some(*index),
            ScreenAction::Book(BookAction::Open(_) | BookAction::Place { .. }) => {
                self.book_ghost = None;
            }
            _ => {}
        }
        if self.link.is_some() {
            self.tell_server(crate::net::protocol::ClientMsg::Screen(action));
        } else if let Some(game) = self.game.as_mut() {
            game.apply_screen_action(action, &self.book_recipes.clone());
        }
    }

    /// Opens or creates the world chosen in the menu, or quits.
    fn on_menu_action(&mut self, event_loop: &ActiveEventLoop, action: MenuAction) {
        let (items, models) = (
            self.items.clone().expect("loaded in init"),
            self.models.clone().expect("loaded in init"),
        );
        let mobs = self.mob_defs.clone().expect("loaded in init");
        let game = match action {
            MenuAction::Quit => return event_loop.exit(),
            MenuAction::Restart => {
                self.save_options();
                crate::mods::route::relaunch();
                return event_loop.exit();
            }
            MenuAction::Join(address) => {
                if let Err(err) = self.join_world(&address) {
                    error!("joining {address}: {err:#}");
                    if let Some(menu) = self.menu.as_mut() {
                        menu.error = Some(format!("Couldn't connect to {address}: {err}"));
                    }
                } else {
                    self.stack.set_in_world(true, true);
                    self.apply_grab();
                }
                return;
            }
            MenuAction::Open(dir) if crate::platform::server_worker::requested() => {
                let name = dir
                    .path()
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let spec = crate::platform::server_worker::WorldSpec {
                    name,
                    seed: None,
                    mode: GameMode::default(),
                    cheats: false,
                    generated: false,
                    flight: None,
                };
                return self.start_remote_from_menu(spec);
            }
            MenuAction::Create {
                name,
                seed,
                mode,
                cheats,
            } if crate::platform::server_worker::requested() => {
                let spec = crate::platform::server_worker::WorldSpec {
                    name,
                    seed: Some(seed),
                    mode,
                    cheats,
                    generated: false,
                    flight: None,
                };
                return self.start_remote_from_menu(spec);
            }
            MenuAction::Open(dir) => Game::open(dir, items, models),
            MenuAction::Create {
                name,
                seed,
                mode,
                cheats,
            } => Game::create(&level::saves_dir(), &name, seed, mode, items, models).map(
                |mut game| {
                    game.cheats = cheats;
                    game
                },
            ),
        }
        .map(|game| game.with_mobs(mobs));
        match game {
            Ok(world) => {
                self.play(world);
                self.menu = None;
                self.stack.set_in_world(true, true);
                self.apply_grab();
            }
            Err(err) => {
                error!("{err:#}");
                if let Some(menu) = self.menu.as_mut() {
                    menu.error = Some(format!("Couldn't open the world: {err:#}"));
                }
            }
        }
    }

    fn start_remote_from_menu(&mut self, spec: crate::platform::server_worker::WorldSpec) {
        match self.play_remote(spec) {
            Ok(()) => {
                self.menu = None;
                self.stack.set_in_world(true, true);
                self.apply_grab();
            }
            Err(err) => {
                error!("{err:#}");
                if let Some(menu) = self.menu.as_mut() {
                    menu.error = Some(format!("Couldn't start the server worker: {err:#}"));
                }
            }
        }
    }

    /// A file dropped on the window (M66): on a menu screen the Mods
    /// screen opens and asks where it goes; in a world, only from the
    /// pause menu.
    fn on_dropped_file(&mut self, path: std::path::PathBuf) {
        if let Some(menu) = self.menu.as_mut() {
            menu.dropped(path);
        } else if let Some(pause) = self.pause.as_mut() {
            let mods = pause
                .mods
                .get_or_insert_with(crate::ui::mods::ModsScreen::new);
            mods.dropped(path);
            pause.options = None;
            pause.packs = None;
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        if self.relaunch && self.menu.is_some() {
            self.save_options();
            crate::mods::route::relaunch();
            return event_loop.exit();
        }
        let now = Instant::now();
        let dt = (now - self.last_frame).as_secs_f32();
        self.last_frame = now;
        if let Some(renderer) = &self.renderer {
            let (w, h) = renderer.surface_size();
            crate::platform::window::publish_surface(w, h);
        }
        if let Some(game) = &self.game {
            crate::platform::window::publish_camera(
                game.player.camera.yaw,
                game.player.camera.pitch,
            );
        }
        self.client_mods.advance(dt);
        self.poll_pending_look();
        #[cfg(not(target_arch = "wasm32"))]
        self.poll_game_files();
        self.poll_measure();
        self.animate_textures();
        self.update_audio(dt);
        self.take_guest_skins();
        self.take_chat();
        if self.game.is_none() {
            return self.redraw_menu(event_loop, now);
        }
        self.show_opened_container();
        self.show_staged_screen();
        // Lying in bed frees the mouse for the Leave Bed button; dying
        // closes any screen and frees it for the Respawn button.
        let sleeping = self.game.as_ref().is_some_and(Game::is_sleeping);
        self.stack.set(Layer::Bed, sleeping);
        if !self.playing() {
            self.screen = None;
            self.stack.remove(Layer::Container);
        }
        self.stack.set(Layer::Death, !self.playing());
        self.apply_grab();
        let (Some(window), Some(renderer), Some(debug_ui), Some(game)) = (
            &self.window,
            self.renderer.as_mut(),
            self.debug_ui.as_mut(),
            self.game.as_mut(),
        ) else {
            return;
        };
        // The bench flies the world's player; this client follows.
        if let (Some(bench), Some(server)) = (
            &self.bench,
            self.server.as_mut().and_then(|s| s.local_mut()),
        ) {
            let world = &mut server.game;
            if let Some(start) = bench.start().filter(|_| world.time() == 0) {
                world.teleport(glam::DVec3::from_array(start), 0.0, -0.35);
            }
            world.glide(bench::SPEED * dt as f64, bench.height());
            if bench.storm {
                bench::stage_storm(world);
            }
            // This client looks where the flight does.
            game.player.camera.yaw = world.player.camera.yaw;
            game.player.camera.pitch = world.player.camera.pitch;
        }
        // A flight run by a server worker: this client looks where it does.
        if self.bench.is_some() && self.server.as_ref().is_some_and(|s| s.local().is_none()) {
            game.player.camera.yaw = 0.0;
            game.player.camera.pitch = -0.35;
        }
        // The pause menu stops the game; the camera still follows it. A
        // scene being captured stands still.
        // A world open to LAN keeps going for its guests.
        let shared = self.server.as_ref().is_some_and(|s| s.lan_port().is_some());
        let frozen = (self.pause.is_some() && !shared) || self.shot.is_some();
        let step = if frozen { 0.0 } else { dt };
        match (self.link.as_mut(), self.server.as_mut()) {
            (Some(link), Some(server)) => {
                link.advance(game, step);
                server.advance(step);
                link.receive(game);
            }
            // A guest in someone else's world doesn't stop for its menu.
            (Some(link), None) => {
                link.advance(game, dt);
                link.receive(game);
            }
            _ => game.advance(step),
        }
        if let Some(reason) = self.link.as_ref().and_then(|link| link.gone.clone()) {
            return self.leave_world(reason);
        }
        // `/stop` saves and goes back to the title screen.
        if self.server.as_ref().is_some_and(|s| s.stopping()) {
            return self.quit_to_title();
        }
        // Another dimension's chunks replace this one's.
        if game.take_dimension_change() {
            renderer.clear_world();
        }
        let ticked = Instant::now();

        let p = game.player.camera.position;
        let (x, z) = (p.x.floor() as i32, p.z.floor() as i32);
        let changes = game.chunks.update(ChunkPos::of_block(x, z));
        game.on_chunks_loaded(&changes.loaded);
        for (pos, mesh) in changes.meshes {
            renderer.queue_chunk(pos, mesh);
        }
        for pos in changes.unloaded {
            renderer.remove_chunk(pos);
        }
        renderer.flush_uploads(ChunkPos::of_block(x, z));
        Self::update_lod(
            &self.options,
            &mut self.lod,
            self.link.as_mut(),
            self.server.is_some(),
            game,
            renderer,
            &changes.loaded,
        );
        let uploaded = Instant::now();
        Self::tick_splashes(&self.options, &mut self.splashes, game);
        crate::extras::set_player_animations(self.options.extras.enabled(
            self.options.visuals.style,
            crate::extras::Extra::PlayerAnimations,
        ));
        {
            let style = self.options.visuals.style;
            let t = &self.options.extras;
            use crate::extras::Extra;
            self.sound_on = crate::extras::live::SoundOn {
                footsteps: t.enabled(style, Extra::FootstepsByMaterial),
                physics: t.enabled(style, Extra::SoundPhysics),
                ambient: t.enabled(style, Extra::AmbientSounds),
            };
            self.live.tick(game, self.sound_on);
        }
        Self::tick_fx(
            &self.options,
            &mut self.fx,
            &mut self.fx_tick,
            &mut self.fx_hurt,
            game,
        );
        let center = ChunkPos::of_block(x, z);
        // A scene with distant terrain waits for its tiles too.
        let lod_settled = self.lod.manager.as_ref().is_none_or(|(_, m)| m.settled());
        if self.shot.is_some()
            && !lod_settled
            && let Some((_, m)) = &self.lod.manager
        {
            log::debug!("waiting for distant terrain: {}", m.progress());
        }
        let mut capturing = false;
        if let Some(run) = self.shot.as_mut() {
            match run.staged {
                None if game.chunks.settled(center) && lod_settled => {
                    match self.server.as_mut().and_then(|s| s.local_mut()) {
                        Some(server) => (run.shot.stage)(&mut server.game),
                        None => (run.shot.stage)(game),
                    }
                    run.staged = Some(0);
                    if run.shot.name == "m39-fullbright" {
                        self.client_mods.key_pressed("fullbright:toggle");
                    }
                }
                Some(frames)
                    if frames >= SHOT_SETTLE_FRAMES
                        && game.chunks.settled(center)
                        && lod_settled =>
                {
                    // Where the light is along the view, for checking the
                    // Trailer look's sun against the levels (M55 Step 0).
                    let eye = game.player.camera.position;
                    let forward = game.player.camera.forward();
                    let samples: Vec<String> = [2.0, 5.0, 10.0, 20.0, 40.0]
                        .iter()
                        .map(|d| {
                            let at = (eye + forward * *d).floor().as_ivec3();
                            match game.chunks.light_at(at.x, at.y, at.z) {
                                Some((sky, block)) => {
                                    format!("{d} blocks: sky {sky} block {block}")
                                }
                                None => format!("{d} blocks: not loaded"),
                            }
                        })
                        .collect();
                    info!("light along the view: {}", samples.join("; "));
                    renderer.capture_next_frame(run.out.clone());
                    capturing = true;
                }
                Some(frames) => run.staged = Some(frames + 1),
                None => {}
            }
            if run.shot.overlay && !debug_ui.is_visible() {
                debug_ui.toggle();
            }
        }
        let shapes = crate::world::shape::shapes();
        renderer.set_outline(game.player.target.and_then(|hit| {
            let block = game
                .chunks
                .world()
                .block(hit.block.x, hit.block.y, hit.block.z)?;
            Some((hit.block, shapes.outline(block).to_vec()))
        }));
        let crack = game.mining_progress().and_then(|(cell, progress)| {
            let uv = *self.crack_uvs.get(crack::stage(progress))?;
            let block = game.chunks.world().block(cell.x, cell.y, cell.z)?;
            // Over the block's outline (a slab's half, a door's slab).
            let bounds = Cuboid::bounds(shapes.outline(block)).unwrap_or(Cuboid::FULL);
            let cell = cell.as_vec3();
            Some(crack::crack_mesh(
                cell + Vec3::from(bounds.min),
                cell + Vec3::from(bounds.max),
                uv,
            ))
        });
        renderer.set_crack(crack.as_ref());
        if let Some(icons) = &self.icons {
            let chunks = &game.chunks;
            let light_at = |p: DVec3| {
                let p = p.floor().as_ivec3();
                chunks.light_at(p.x, p.y, p.z).unwrap_or((15, 0))
            };
            let view_camera = game.view_camera();
            let mut mesh = item_mesh(
                &game.entities,
                icons,
                &view_camera,
                game.tick_alpha(),
                light_at,
            );
            if let Some(models) = &self.models {
                add_falling_blocks(
                    &mut mesh,
                    &game.falling,
                    models,
                    game.tick_alpha(),
                    light_at,
                );
                add_cart_blocks(&mut mesh, &game.carts, models, game.tick_alpha(), light_at);
                add_primed_tnt(&mut mesh, &game.primed, models, game.tick_alpha(), light_at);
                add_fireballs(
                    &mut mesh,
                    &game.fireballs,
                    icons,
                    &view_camera,
                    game.tick_alpha(),
                );
                add_eyes(
                    &mut mesh,
                    &game.eyes,
                    icons,
                    &view_camera,
                    game.tick_alpha(),
                );
                add_dragon_fireballs(
                    &mut mesh,
                    &game.dragon_fireballs,
                    &self.effect_uvs,
                    &view_camera,
                    game.tick_alpha(),
                );
                crate::render::entities::add_shulker_bullets(
                    &mut mesh,
                    &game.bullets,
                    &self.effect_uvs,
                    &view_camera,
                    game.tick_alpha(),
                );
                add_crystal_beams(
                    &mut mesh,
                    &game.crystals,
                    &self.effect_uvs,
                    &view_camera,
                    game.tick_alpha(),
                );
                add_gateway_beams(&mut mesh, &game.gateways(), &self.effect_uvs, &view_camera);
                crate::render::entities::add_bobbers(
                    &mut mesh,
                    &game.bobbers,
                    &self.effect_uvs,
                    &view_camera,
                    game.tick_alpha(),
                    light_at,
                );
                if let Some(dragon) = &game.dragon {
                    crate::render::entities::add_death_beams(
                        &mut mesh,
                        dragon,
                        &self.effect_uvs,
                        &view_camera,
                        game.tick_alpha(),
                    );
                }
                add_particles(
                    &mut mesh,
                    &game.particles,
                    models,
                    &view_camera,
                    game.tick_alpha(),
                    light_at,
                );
                crate::render::entities::add_fx(
                    &mut mesh,
                    self.fx.particles(),
                    &self.fx_uvs,
                    &view_camera,
                    game.tick_alpha(),
                    light_at,
                );
                add_particles(
                    &mut mesh,
                    self.splashes.particles(),
                    models,
                    &view_camera,
                    game.tick_alpha(),
                    light_at,
                );
                add_effects(
                    &mut mesh,
                    &game.effects,
                    &self.effect_uvs,
                    &view_camera,
                    game.tick_alpha(),
                    light_at,
                );
                add_orbs(
                    &mut mesh,
                    &game.orbs,
                    &self.effect_uvs,
                    &view_camera,
                    game.tick_alpha(),
                    light_at,
                );
            }
            // The player: the hand in first person, the model in third.
            let player = match (&self.atlas, &self.item_models) {
                (Some(atlas), Some(item_models)) => {
                    let fig = Figure {
                        icons,
                        item_models,
                        atlas: atlas.image(),
                        slim: self.skin_slim,
                    };
                    let (feet, _) = game.player_body();
                    let body_light = light_at(feet.as_dvec3() + DVec3::Y);
                    let hand_light = light_at(game.player.camera.position.as_dvec3());
                    figure::build(game, &mut self.held, &fig, body_light, hand_light)
                }
                _ => PlayerMeshes::default(),
            };
            mesh.append(&player.items);
            // Everyone else in sight, each in their own skin (or the
            // default one until theirs arrives).
            let mut guests: Vec<(Option<usize>, Mesh)> = Vec::new();
            let mut guest_armor = Mesh::default();
            let mut guest_elytra = Mesh::default();
            if let (Some(atlas), Some(item_models)) = (&self.atlas, &self.item_models) {
                let alpha = game.tick_alpha();
                for view in game.remote_players.iter().filter(|v| {
                    !matches!(&game.player.spectating,
                        Some(crate::game::modes::Spectated::Player(n)) if *n == v.name)
                }) {
                    let skin = self.guest_skins.iter().position(|(n, _)| *n == view.name);
                    let fig = Figure {
                        icons,
                        item_models,
                        atlas: atlas.image(),
                        slim: skin.is_some_and(|i| self.guest_skins[i].1),
                    };
                    let feet = view.prev_feet.lerp(view.feet, alpha);
                    let light = light_at(feet + DVec3::Y);
                    let mut m = PlayerMeshes::default();
                    figure::add_body(
                        &mut m,
                        &view.wearer,
                        &mut self.held,
                        &fig,
                        &view.pose,
                        feet.as_vec3(),
                        view.yaw,
                        light,
                    );
                    mesh.append(&m.items);
                    guest_armor.append(&m.armor);
                    guest_elytra.append(&m.elytra);
                    if !view.invisible {
                        guests.push((skin, m.body));
                    }
                }
            }
            if let (Some(atlas), Some(item_models)) = (&self.atlas, &self.item_models) {
                let fig = Figure {
                    icons,
                    item_models,
                    atlas: atlas.image(),
                    slim: self.skin_slim,
                };
                let eye = game.player.camera.position.as_dvec3();
                figure::add_mob_items(
                    &mut mesh,
                    game,
                    &mut self.held,
                    &fig,
                    game.tick_alpha() as f32,
                    |mob| mob.eye().distance_squared(eye) < MOB_DRAW_DISTANCE * MOB_DRAW_DISTANCE,
                    light_at,
                );
            }
            if self.options.entity_shadows
                && let Some(models) = &self.models
            {
                let alpha = game.tick_alpha();
                let eye = game.player.camera.position.as_dvec3();
                let mut shadows: Vec<Shadow> = game
                    .mobs
                    .iter()
                    .filter(|mob| mob.eye().distance_squared(eye) < 256.0)
                    .map(|mob| Shadow {
                        feet: mob.pose(alpha as f32).0,
                        radius: 0.05 + 0.75 * mob.size().0,
                        strength: 1.0,
                    })
                    .chain(game.entities.iter().map(|item| Shadow {
                        feet: item.center_between_ticks(alpha) - DVec3::Y * 0.125,
                        radius: 0.15,
                        strength: 0.75,
                    }))
                    .collect();
                if game.view_mode() != crate::game::view::ViewMode::First {
                    shadows.push(Shadow {
                        feet: game.player_body().0.as_dvec3(),
                        radius: 0.5,
                        strength: 1.0,
                    });
                }
                let world = chunks.world();
                add_shadows(
                    &mut mesh,
                    &shadows,
                    self.effect_uvs.shadow,
                    eye,
                    |cell| {
                        world
                            .block(cell.x, cell.y, cell.z)
                            .is_some_and(|b| !b.is_air() && models.get(b).opaque_cube)
                    },
                    |cell| chunks.light_at(cell.x, cell.y, cell.z).unwrap_or((15, 0)),
                );
            }
            crate::render::entities::add_border(
                &mut mesh,
                &game.border,
                game.time(),
                self.effect_uvs.shadow,
                game.player.camera.position.as_dvec3(),
            );
            renderer.set_entities(&mesh);
            // A spectator has no hand, and a hidden GUI hides it too.
            if self.hide_gui || game.player.mode.is_spectator() {
                renderer.set_hand(None, None);
            } else {
                renderer.set_hand(Some(&player.hand_arm), Some(&player.hand_item));
            }
            let alpha = game.tick_alpha() as f32;
            let mut meshes: Vec<(usize, Mesh)> = Vec::new();
            let eye = game.player.camera.position.as_dvec3();
            let near = |mob: &&crate::entity::mob::Mob| {
                mob.eye().distance_squared(eye) < MOB_DRAW_DISTANCE * MOB_DRAW_DISTANCE
            };
            let defs = game.mob_defs();
            let mesh_for = |meshes: &mut Vec<(usize, Mesh)>, slot: usize| -> usize {
                match meshes.iter().position(|(s, _)| *s == slot) {
                    Some(index) => index,
                    None => {
                        meshes.push((slot, Mesh::default()));
                        meshes.len() - 1
                    }
                }
            };
            // A spectator sees through the eyes of the mob they spectate,
            // so its own body isn't drawn around them.
            let spectated = match &game.player.spectating {
                Some(crate::game::modes::Spectated::Mob(id)) => Some(*id),
                _ => None,
            };
            crate::cem::begin_frame(game.time(), alpha, game.player.camera.position.as_dvec3());
            for mob in game
                .mobs
                .iter()
                .filter(near)
                .filter(|m| Some(m.id) != spectated)
            {
                let def = defs.get(mob.kind);
                let light = light_at(mob.eye());
                let slot = defs.texture_slot(mob.kind, mob.data.variant);
                let index = mesh_for(&mut meshes, slot);
                add_mob(&mut meshes[index].1, mob, def, alpha, light);
                for (i, layer) in def.layers.iter().enumerate() {
                    if (layer.wool && mob.data.sheared)
                        || (layer.saddle && !mob.data.saddled)
                        || layer.only_variant.is_some_and(|v| v != mob.data.variant)
                        || layer.only_marking.is_some_and(|m| m != mob.data.markings)
                        || layer.only_armor.is_some_and(|a| a != mob.data.armor)
                    {
                        continue;
                    }
                    let tint = if layer.dyed {
                        DYE_COLORS[usize::from(mob.data.color) % 16]
                    } else {
                        [1.0; 3]
                    };
                    let light = if layer.glow { (15, 15) } else { light };
                    let index = mesh_for(&mut meshes, defs.layer_slot(mob.kind, i));
                    add_mob_model(
                        &mut meshes[index].1,
                        mob,
                        def,
                        &layer.model,
                        alpha,
                        light,
                        tint,
                    );
                }
            }
            // The arrow texture follows the mob textures.
            let mut arrows = Mesh::default();
            for arrow in &game.arrows {
                add_arrow(&mut arrows, arrow, alpha, light_at(arrow.position));
            }
            let mob_kinds = game.mob_defs().texture_count();
            meshes.push((mob_kinds, arrows));
            // The minecart texture follows the arrow's, then the dragon's and
            // the crystal's, and the skin them.
            let mut carts = Mesh::default();
            for cart in &game.carts {
                add_minecart(
                    &mut carts,
                    cart,
                    alpha,
                    light_at(cart.position + DVec3::Y * 0.5),
                );
            }
            meshes.push((mob_kinds + 1, carts));
            // Boats, a mesh for each wood's boat and chest boat.
            let mut boats: Vec<Mesh> = (0..crate::look::BOAT_TEXTURES)
                .map(|_| Mesh::default())
                .collect();
            for boat in game.boats_here() {
                crate::render::boat::add_boat(
                    &mut boats[crate::look::boat_texture(boat.kind)],
                    boat,
                    alpha,
                    light_at(boat.position + DVec3::Y * 0.5),
                );
            }
            for (i, mesh) in boats.into_iter().enumerate() {
                meshes.push((mob_kinds + crate::look::EXTRA_BOATS + i, mesh));
            }
            // The dragon and the crystals, in the End.
            let mut dragon = Mesh::default();
            let mut crystals = Mesh::default();
            if game.dimension() == crate::world::dimension::Dimension::End {
                if let Some(d) = &game.dragon {
                    crate::render::dragon::add_dragon(&mut dragon, d, alpha, light_at(d.position));
                }
                for crystal in &game.crystals {
                    let light = light_at(crystal.center());
                    crate::render::dragon::add_crystal(&mut crystals, crystal, alpha, light);
                }
            }
            meshes.push((mob_kinds + 2, dragon));
            meshes.push((mob_kinds + 3, crystals));
            let mut elytra = player.elytra.clone();
            elytra.append(&guest_elytra);
            meshes.push((mob_kinds + 4, elytra));
            let mut armor = player.armor.clone();
            armor.append(&guest_armor);
            meshes.push((mob_kinds + crate::look::EXTRA_ARMOR, armor));
            for (skin, body) in guests {
                let slot = match skin {
                    Some(i) => renderer.guest_skin_slot(i),
                    None => mob_kinds + crate::look::EXTRA_SKIN,
                };
                meshes.push((slot, body));
            }
            // Invisible players aren't drawn, but their armor is (modern).
            let invisible = game
                .player
                .stats
                .effects
                .has(crate::player::effects::Effect::Invisibility);
            meshes.push((
                mob_kinds + crate::look::EXTRA_SKIN,
                if invisible {
                    Default::default()
                } else {
                    player.body
                },
            ));
            renderer.set_mobs(&meshes);
        }

        let chunks = &game.chunks;
        let stats = DebugStats {
            chunks_drawn: renderer.chunks_drawn(),
            chunks_loaded: chunks.world().len(),
            biome: chunks.world().biome_at_block(x, p.y.floor() as i32, z),
            seed: chunks.seed(),
            climate: chunks.terrain().map(|t| t.climate(x, z)),
            light: chunks.light_at(x, p.y.floor() as i32, z),
            mode: game.player.mode,
            time: game.time(),
            dimension: game.dimension(),
            look: visuals_label(&self.options.visuals),
            gpu: match self.options.visuals.look {
                crate::render::visuals::LookKind::Trailer => {
                    let profiler = renderer.profiler();
                    crate::ui::GpuTimes::from_averages(
                        &profiler.as_ref().map(|p| p.averages()).unwrap_or_default(),
                        profiler.as_ref().map_or(0.0, |p| p.span_average()),
                    )
                }
                crate::render::visuals::LookKind::Vanilla => Default::default(),
            },
        };
        // Other players' names, where their heads are on screen.
        let view_proj = game.view_camera().view_proj(renderer.aspect());
        let alpha = game.tick_alpha();
        let eye = game.player.camera.position.as_dvec3();
        let name_tags = game
            .remote_players
            .iter()
            .filter(|view| !view.invisible)
            .filter(|view| !game.board_view.hidden_tags.contains(&view.name))
            .filter_map(|view| {
                let head = view.prev_feet.lerp(view.feet, alpha) + DVec3::Y * 2.3;
                let distance = head.distance(eye) as f32;
                if distance > NAME_TAG_DISTANCE {
                    return None;
                }
                let clip = view_proj * head.as_vec3().extend(1.0);
                let dressed = game
                    .board_view
                    .dressed
                    .iter()
                    .find(|(n, _)| *n == view.name)
                    .map_or_else(|| view.name.clone(), |(_, d)| d.clone());
                let below = game
                    .board_view
                    .below_name
                    .as_ref()
                    .and_then(|(label, scores)| {
                        let (_, v) = scores.iter().find(|(n, _)| *n == view.name)?;
                        Some(format!("{v} {label}"))
                    });
                (clip.w > 0.0).then(|| crate::ui::NameTag {
                    name: dressed,
                    below,
                    at: egui::pos2((clip.x / clip.w + 1.0) / 2.0, (1.0 - clip.y / clip.w) / 2.0),
                    distance,
                })
            })
            .collect();
        let player_list = self
            .link
            .as_ref()
            .filter(|_| self.tab_held && !self.hide_gui)
            .map(|link| {
                link.players
                    .iter()
                    .map(|name| {
                        let dressed = game
                            .board_view
                            .dressed
                            .iter()
                            .find(|(n, _)| n == name)
                            .map_or_else(|| name.clone(), |(_, d)| d.clone());
                        let score = game
                            .board_view
                            .list
                            .iter()
                            .find(|(n, _)| n == name)
                            .map(|(_, s)| s.clone())
                            .unwrap_or_default();
                        (dressed, score)
                    })
                    .collect()
            });
        let hud = Hud {
            board: game.board_view.clone(),
            title_alpha: game.player.title.alpha(game.tick_alpha() as f32),
            title: game.player.title.clone(),
            hidden: self.hide_gui,
            bars: game.player.mode.shows_hotbar(),
            switcher: self.mode_switcher,
            spectator_menu: (self.spectator_menu && game.player.mode.is_spectator()).then(|| {
                if self.spectator_page == 1 {
                    (
                        "Teleport to Team".to_owned(),
                        game.board_view
                            .teams
                            .iter()
                            .map(|(n, _)| n.clone())
                            .collect(),
                    )
                } else {
                    let own = &game.player.name;
                    (
                        "Teleport to Player".to_owned(),
                        self.link
                            .as_ref()
                            .map(|l| l.players.iter().filter(|n| *n != own).cloned().collect())
                            .unwrap_or_default(),
                    )
                }
            }),
            name_tags,
            player_list,
            crosshair: self.stack.grabbed(),
            attack: self.stack.grabbed().then(|| game.attack_indicator()),
            hotbar: (0..HOTBAR_SLOTS)
                .map(|i| {
                    let stack = game.player.inventory.slot(i)?;
                    let icons = self.icons.as_ref()?;
                    let drawn = (i == game.player.inventory.selected)
                        .then(|| game.bow_ticks())
                        .flatten();
                    Some(match drawn {
                        Some(ticks) => {
                            SlotView::with_icon(stack, icons.icon_drawn(stack, ticks), game.items())
                        }
                        None => SlotView::of(stack, icons, game.items()),
                    })
                })
                .collect(),
            offhand: game
                .player
                .inventory
                .slot(crate::inventory::player::OFFHAND)
                .and_then(|stack| Some(SlotView::of(stack, self.icons.as_ref()?, game.items()))),
            selected: game.player.inventory.selected,
            survival: (game.player.mode.is_vulnerable() && !game.player.stats.is_dead()).then(
                || SurvivalHud {
                    health: game.player.stats.health.ceil() as i32,
                    food: game.player.stats.food,
                    air: (game.player.stats.air < MAX_AIR).then_some(game.player.stats.air),
                    level: game.player.stats.experience.level,
                    progress: game.player.stats.experience.progress,
                },
            ),
            death: game.player.stats.is_dead().then(|| {
                let source = game.player.stats.last_source.unwrap_or(DamageSource::Mob);
                format!("Player {}", source.death_message())
            }),
            sleep: game.sleep_fade(),
            message: game
                .player
                .message
                .as_ref()
                .map(|(text, left)| (text.clone(), crate::game::overlay::alpha(*left as f32))),
            mod_lines: self.client_mods.lines(),
            portal: game.portal_swirl(),
            underwater: game.underwater_overlay(self.client_mods.min_light()),
            loading: game.is_arriving(),
            boss: game.dragon_bar(),
            credits: game.credits_ticks(),
            toasts: toast_views(game, self.icons.as_deref()),
            advancements: self
                .advancements
                .or(self
                    .server
                    .as_ref()
                    .and_then(|s| s.local())
                    .map_or(game.shot_advancements(), |s| s.game.shot_advancements()))
                .and_then(|tab| advancements_view(game, self.icons.as_deref(), tab)),
            effects: game
                .player
                .stats
                .effects
                .0
                .iter()
                .map(|active| crate::ui::EffectView {
                    index: crate::player::effects::Effect::ALL
                        .iter()
                        .position(|&e| e == active.effect)
                        .unwrap_or(0),
                    color: active.effect.color(),
                    timer: active.timer(),
                    blinked: active.duration < 200 && (active.duration / 5) % 2 == 1,
                })
                .collect(),
        };
        let view_of = |stack: &ItemStack| {
            let icons = self.icons.as_ref()?;
            Some(SlotView::of(stack, icons, game.items()))
        };
        let slot = |slot: SlotRef| {
            let stack = game.slot_stack(slot)?;
            Some((view_of(&stack)?, game.items().tooltip(&stack)))
        };
        let held = std::cell::RefCell::new(&mut self.held);
        let doll = |angles| match (&self.atlas, &self.item_models, self.icons.as_deref()) {
            (Some(atlas), Some(item_models), Some(icons)) => {
                let fig = Figure {
                    icons,
                    item_models,
                    atlas: atlas.image(),
                    slim: self.skin_slim,
                };
                crate::ui::doll::build(game, &mut held.borrow_mut(), &fig, angles)
            }
            _ => crate::ui::doll::Doll::default(),
        };
        // The recipe book's entries, built only while it is open.
        let (entries, ghost) = match (&self.screen, self.icons.as_deref()) {
            (Some(Screen::Inventory | Screen::Crafting), Some(icons))
                if game.player.recipe_book.open =>
            {
                let grid = game.crafting_grid().unwrap_or(&[]);
                let items = game.items();
                let entries: Vec<_> = self
                    .book_recipes
                    .iter()
                    .enumerate()
                    .map(|(index, recipe)| {
                        let stack = ItemStack::new(recipe.result.item, 1);
                        crate::ui::recipe_book::RecipeEntry {
                            index,
                            icon: SlotView::of(&stack, icons, items),
                            name: items.name(&stack),
                            craftable: recipe.craftable(&game.player.inventory, grid),
                            category: recipe.category,
                            fits_small: recipe.fits(2),
                        }
                    })
                    .collect();
                let ghost = self
                    .book_ghost
                    .and_then(|index| self.book_recipes.get(index))
                    .map(|recipe| crate::ui::recipe_book::Ghost {
                        cells: recipe
                            .placements(game.crafting_size().unwrap_or(2))
                            .into_iter()
                            .map(|(cell, ingredient)| {
                                let choices = ingredient
                                    .items()
                                    .iter()
                                    .map(|&id| SlotView::of(&ItemStack::new(id, 1), icons, items))
                                    .collect();
                                (cell, choices)
                            })
                            .collect(),
                    });
                (entries, ghost)
            }
            _ => (Vec::new(), None),
        };
        let book = matches!(self.screen, Some(Screen::Inventory | Screen::Crafting)).then(|| {
            crate::ui::recipe_book::BookView {
                settings: &game.player.recipe_book,
                entries: &entries,
                ghost: ghost.as_ref(),
                tab_icons: &self.book_tab_icons,
            }
        });
        let view = ScreenView {
            slot: &slot,
            furnace: game.furnace_progress(),
            brewing: game.brewing_progress(),
            cursor: game.player.cursor.as_ref().and_then(view_of),
            catalog: &self.catalog,
            tabs: &self.tab_views,
            bench: bench_view(game, self.icons.as_deref()),
            merchant: merchant_view(game, self.icons.as_deref()),
            doll: Some(&doll),
            book,
        };
        let screen = self.screen.as_mut().map(|screen| (screen, &view));
        let options_before = self.options.clone();
        let chat_settings = self.options.chat;
        let mut difficulty = game.difficulty;
        let pause = self
            .pause
            .as_mut()
            .map(|menu| (menu, &mut self.options, &mut difficulty));
        let chat = (!self.hide_gui).then_some((&mut self.chat, &chat_settings));
        let egui_started = Instant::now();
        let (ui, actions, chat_action, editor_action) = debug_ui.frame(
            window,
            &game.player.camera,
            &stats,
            &hud,
            screen,
            pause,
            chat,
            self.command_block.as_mut(),
        );
        let egui_time = egui_started.elapsed();
        game.difficulty = difficulty;
        let mut environment = game.environment_with(self.client_mods.min_light());
        environment.brightness = self.options.brightness;
        environment.glint = crate::ui::glint::glint_scale().into();
        renderer.set_visuals(self.options.visuals.frame());
        let result = renderer.render(&game.view_camera(), &environment, ui);
        if capturing && let Some(run) = self.shot.as_mut() {
            run.captured = true;
        }
        let render_distance = game.chunks.radius();
        let place = format!(
            "ended at {:.0}, {} chunks loaded, {} drawn",
            game.player.camera.position,
            game.chunks.world().len(),
            renderer.chunks_drawn()
        );
        let offscreen = renderer.drew_offscreen();
        let cpu = renderer.cpu_split();
        self.finish_frame(event_loop, now, result);
        if let Some(bench) = self.bench.as_mut() {
            let was_warming_up = bench.warming_up();
            bench::note_frame(dt);
            let work = (ticked - now) + (uploaded - ticked) + uploaded.elapsed();
            if work > Duration::from_millis(30) {
                info!(
                    "slow redraw: game {:.1} ms, chunks {:.1} ms, draw {:.1} ms (egui {:.1}, {cpu:?})",
                    (ticked - now).as_secs_f64() * 1000.0,
                    (uploaded - ticked).as_secs_f64() * 1000.0,
                    uploaded.elapsed().as_secs_f64() * 1000.0,
                    egui_time.as_secs_f64() * 1000.0,
                );
            }
            bench.record(FrameTimes {
                frame: dt,
                game: ticked - now,
                chunks: uploaded - ticked,
                draw: uploaded.elapsed(),
                egui: egui_time,
                cpu,
                offscreen,
            });
            // GPU times count from the end of the warm-up.
            if was_warming_up
                && !bench.warming_up()
                && let Some(profiler) = self.renderer.as_mut().and_then(|r| r.profiler())
            {
                profiler.reset_totals();
            }
            if bench.done() {
                bench.gpu = self
                    .renderer
                    .as_mut()
                    .and_then(|r| r.profiler())
                    .map(|p| p.means());
                let report = format!("{}\n  {place}", bench.report(render_distance));
                info!("{report}");
                println!("{report}");
                if let Some(path) = bench.perf_report.clone() {
                    let work = self.game.as_ref().map(|game| {
                        // Generation is the server's work, meshing this
                        // client's.
                        let generated = self
                            .server
                            .as_ref()
                            .and_then(|s| s.local())
                            .map_or(game.chunks.work_stats(), |s| s.game.chunks.work_stats());
                        let stats = game.chunks.work_stats();
                        (generated.generated.summary(), stats.meshed.summary())
                    });
                    let (generated, meshed) = work.unwrap_or(((0, 0.0), (0, 0.0)));
                    let run = bench::RunStats {
                        generated,
                        meshed,
                        memory_mib: bench::resident_memory_mib(),
                    };
                    let about = format!("Measured on {}; {place}.", bench::machine());
                    if let Some(measures) = bench.perf_measures(run) {
                        let results = crate::perf::Results::new(bench, render_distance, measures);
                        // One of `--runs`' flights hands its numbers to the parent.
                        let json = bench
                            .run_out
                            .clone()
                            .unwrap_or_else(|| format!("docs/perf/{}.json", results.label).into());
                        match results.write(&json) {
                            Ok(()) => println!("wrote {}", json.display()),
                            Err(err) => error!("{err:#}"),
                        }
                    }
                    if bench.run_out.is_none() {
                        let text = bench.perf_markdown(render_distance, run, &about);
                        if let Err(err) =
                            crate::platform::fs::create_dir_all(path.parent().unwrap_or(&path))
                                .and_then(|_| crate::platform::fs::write(&path, &text))
                        {
                            error!("writing {}: {err}", path.display());
                        } else {
                            println!("wrote {}", path.display());
                        }
                    }
                }
                event_loop.exit();
            }
        }
        if self.shot.as_ref().is_some_and(|run| run.captured) {
            println!(
                "{}",
                self.shot
                    .as_ref()
                    .map_or(String::new(), |run| run.out.display().to_string())
            );
            event_loop.exit();
        }
        if self.options != options_before {
            self.options_changed();
        }
        for action in actions {
            self.on_screen_action(action);
        }
        self.on_chat(chat_action);
        self.on_editor(editor_action);
        self.sync_command_block();
    }

    /// A right-click on a command block opens its editor (the server put
    /// its data in the player's state); the server closing it closes ours.
    fn sync_command_block(&mut self) {
        let edit = self
            .game
            .as_ref()
            .and_then(|g| g.player.command_block_edit.clone());
        match (edit, self.command_block.is_some()) {
            (Some(edit), false) => {
                self.command_block = Some(crate::ui::command_block::CommandBlockEditor::new(edit));
                self.stack.push(Layer::CommandBlock);
                self.apply_grab();
            }
            (None, true) => {
                self.command_block = None;
                self.stack.remove(Layer::CommandBlock);
                self.apply_grab();
            }
            _ => {}
        }
    }

    /// What the command block editor asked for.
    fn on_editor(&mut self, action: Option<crate::ui::command_block::EditorAction>) {
        use crate::{net::protocol::ClientMsg, ui::command_block::EditorAction};
        match action {
            Some(EditorAction::Done(edit)) => {
                self.tell_server(ClientMsg::CommandBlock(Some(edit)));
                self.close_command_block();
            }
            Some(EditorAction::Cancel) => {
                self.tell_server(ClientMsg::CommandBlock(None));
                self.close_command_block();
            }
            Some(EditorAction::Complete(line)) => self.tell_server(ClientMsg::Complete(line)),
            None => {}
        }
    }

    fn close_command_block(&mut self) {
        self.command_block = None;
        if let Some(game) = self.game.as_mut() {
            game.player.command_block_edit = None;
        }
        self.stack.remove(Layer::CommandBlock);
        self.apply_grab();
    }

    /// The main menu over the sky.
    fn redraw_menu(&mut self, event_loop: &ActiveEventLoop, now: Instant) {
        let (Some(window), Some(renderer), Some(debug_ui), Some(menu)) = (
            &self.window,
            self.renderer.as_mut(),
            self.debug_ui.as_mut(),
            self.menu.as_mut(),
        ) else {
            return;
        };
        let options_before = self.options.clone();
        // The Texture Viewer shot: the pig, once the vanilla set has loaded
        // and a few frames have settled.
        let mut capturing = false;
        if let Some(run) = self
            .shot
            .as_mut()
            .filter(|run| run.shot.name == TEXTURE_VIEWER_SHOT)
            && let Some(viewer) = menu.viewer_mut()
        {
            match run.staged {
                None if viewer.loaded_in.is_some() => {
                    viewer.focus(crate::audit::Category::Mobs, "pig");
                    run.staged = Some(0);
                }
                Some(frames) if frames >= SHOT_SETTLE_FRAMES => {
                    renderer.capture_next_frame(run.out.clone());
                    capturing = true;
                }
                Some(frames) => run.staged = Some(frames + 1),
                None => {}
            }
        }
        if let Some(run) = self.shot.as_mut().filter(|run| run.shot.name == MODS_SHOT) {
            let frames = run.staged.unwrap_or(0);
            run.staged = Some(frames + 1);
            if frames >= SHOT_SETTLE_FRAMES {
                renderer.capture_next_frame(run.out.clone());
                capturing = true;
            }
        }
        let (ui, action) = debug_ui.menu_frame(window, menu, &mut self.options);
        // A noon sky behind the menu.
        let noon = environment(6000, 0.0, Biome::Plains, Vec3::NEG_Z, None);
        let result = renderer.render(&Camera::new(Vec3::ZERO, 0.0, 0.0), &noon, ui);
        if capturing && let Some(run) = self.shot.as_mut() {
            println!("{}", run.out.display());
            run.captured = true;
        }
        self.finish_frame(event_loop, now, result);
        if self.shot.as_ref().is_some_and(|run| run.captured) {
            event_loop.exit();
        }
        if self.options != options_before {
            self.options_changed();
        }
        if let Some(action) = action {
            self.on_menu_action(event_loop, action);
        }
    }

    fn finish_frame(&mut self, event_loop: &ActiveEventLoop, now: Instant, result: Result<bool>) {
        match result {
            Ok(presented) => {
                self.frame_skipped = !presented;
                if presented && let Some(marker) = self.start_marker.take() {
                    crate::startup::finish(&marker);
                }
                if presented && let Some(debug_ui) = self.debug_ui.as_mut() {
                    debug_ui.frame_presented(now);
                }
            }
            Err(err) => self.fail(event_loop, err),
        }
    }
}

impl ApplicationHandler for App {
    fn new_events(&mut self, _event_loop: &ActiveEventLoop, cause: StartCause) {
        if let StartCause::ResumeTimeReached { .. } = cause
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        if let Err(err) = self.init(event_loop) {
            self.fail(event_loop, err);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // The browser's GPU has arrived: finish starting up.
        if self.waiting_window.is_some() && self.window.is_none() {
            if let Err(err) = self.init(event_loop) {
                self.fail(event_loop, err);
            }
            if self.window.is_none() {
                return;
            }
        }
        let dropping = matches!(event, WindowEvent::Ime(_)) && self.ime_commit_dropped;
        if !dropping && let (Some(window), Some(debug_ui)) = (&self.window, self.debug_ui.as_mut())
        {
            debug_ui.on_window_event(window, &event);
        }
        if matches!(event, WindowEvent::KeyboardInput { .. }) {
            self.ime_commit_dropped = false;
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size);
                }
            }
            // Like 1.0.0, leaving the window pauses the game.
            WindowEvent::Focused(false) => {
                self.stack.set_engaged(false);
                self.pause_game();
                self.apply_grab();
            }
            WindowEvent::Occluded(occluded) => {
                // The bench draws off screen when hidden.
                self.occluded = occluded && self.bench.is_none();
                if !occluded && let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                self.on_mouse_button(button, state == ElementState::Pressed);
            }
            WindowEvent::MouseWheel { delta, .. } => self.on_scroll(delta),
            WindowEvent::CursorMoved { position, .. } if self.stack.reaches_game() => {
                self.recenter_cursor(position);
            }
            WindowEvent::DroppedFile(path) => self.on_dropped_file(path),
            WindowEvent::ModifiersChanged(modifiers) => {
                self.shift_down = modifiers.state().shift_key();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.on_key(&event);
                self.update_ime();
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            self.on_mouse_motion(dx, dy);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if crate::platform::window::take_save_request()
            && let Some(server) = self.server.as_mut()
            && let Err(err) = server.save()
        {
            error!("saving the world failed: {err:#}");
        }
        if crate::platform::window::take_lock_lost() {
            self.stack.set_engaged(false);
            self.pause_game();
            self.apply_grab();
        }
        if self.occluded {
            event_loop.set_control_flow(ControlFlow::Wait);
        } else if self.frame_skipped {
            // new_events requests the redraw when the wait ends.
            event_loop
                .set_control_flow(ControlFlow::WaitUntil(Instant::now() + SKIPPED_FRAME_RETRY));
        } else if let Some(at) = self.next_frame_at().filter(|&at| Instant::now() < at) {
            // new_events requests the redraw when the wait ends.
            event_loop.set_control_flow(ControlFlow::WaitUntil(at));
        } else if let Some(window) = &self.window {
            event_loop.set_control_flow(ControlFlow::Wait);
            window.request_redraw();
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(server) = self.server.as_mut()
            && let Err(err) = server.close()
        {
            error!("saving on quit failed: {err:#}");
        }
        // Drop the GPU surface before the window it points to.
        self.debug_ui = None;
        self.renderer = None;
        // Joins the chunk workers.
        self.game = None;
        self.link = None;
        self.server = None;
        self.window = None;
    }
}

/// Vanilla's screenshot name for a moment, `2026-10-25_16.25.42`.
fn screenshot_stamp(at: crate::platform::time::SystemTime) -> String {
    let secs = at
        .duration_since(crate::platform::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}_{:02}.{:02}.{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// The Options screen open in the pause menu or on the title screen.
fn options_screen<'a>(
    pause: &'a mut Option<PauseMenu>,
    menu: &'a mut Option<Menu>,
) -> Option<&'a mut crate::ui::options::OptionsScreen> {
    match pause {
        Some(pause) => pause.options.as_mut(),
        None => menu.as_mut()?.options_screen(),
    }
}

/// Every item, blocks first, for the creative inventory, with how it looks
/// and its name.
/// The trading screen's trades, if one is open.
fn merchant_view(
    game: &Game,
    icons: Option<&ItemIcons>,
) -> Option<crate::ui::screens::MerchantView> {
    use crate::{
        entity::villager::LEVEL_XP,
        ui::screens::{MerchantView, TradeView},
    };
    let villager = game.merchant()?;
    let icons = icons?;
    let items = game.items();
    let title = format!(
        "{} - {}",
        villager.profession.map_or("Villager", |p| p.name()),
        villager.level_name()
    );
    let level = usize::from(villager.level.clamp(1, 5));
    let progress = (level < 5).then(|| {
        let (from, to) = (LEVEL_XP[level - 1], LEVEL_XP[level]);
        (villager.xp.saturating_sub(from)) as f32 / (to - from) as f32
    });
    let trades = villager
        .trades
        .iter()
        .enumerate()
        .map(|(i, trade)| TradeView {
            buy: SlotView::of(&trade.buy, icons, items),
            buy_b: trade.buy_b.as_ref().map(|b| SlotView::of(b, icons, items)),
            sell: SlotView::of(&trade.sell, icons, items),
            name: items.tooltip(&trade.sell),
            uses_left: trade.max_uses.saturating_sub(trade.uses),
            affordable: game.can_trade(i),
        })
        .collect();
    Some(MerchantView {
        title,
        progress,
        trades,
    })
}

/// What the enchanting table, anvil or grindstone screen shows besides
/// its slots.
fn bench_view(game: &Game, icons: Option<&ItemIcons>) -> Option<BenchView> {
    use crate::{
        inventory::{anvil::Refusal, enchant::roman},
        ui::screens::{AnvilStatus, OfferView},
    };
    let bench = game.bench()?;
    let free = game.player.mode.has_every_item();
    let level = game.player.stats.experience.level;
    let filled = bench.slots.iter().any(Option::is_some);
    let has_result = game.slot_stack(SlotRef::Result).is_some();
    let mut view = BenchView {
        lapis: game.lapis_count(),
        level,
        free,
        name: bench.name.clone(),
        has_item: bench.slots.first().is_some_and(Option::is_some),
        blocked: filled && !has_result,
        ..Default::default()
    };
    match bench.kind {
        BenchKind::Enchanting => {
            let offers = game.enchant_offers();
            for (shown, offer) in view.offers.iter_mut().zip(offers) {
                *shown = offer.map(|offer| OfferView {
                    requires: offer.requires,
                    clue: offer
                        .clue
                        .map_or_else(String::new, |(e, l)| format!("{} {}", e.name(), roman(l))),
                });
            }
        }
        BenchKind::Anvil => {
            view.anvil = match game.anvil_outcome() {
                Some(Ok(made)) => AnvilStatus::Cost {
                    levels: made.cost,
                    affordable: free || level >= made.cost,
                },
                Some(Err(Refusal::TooExpensive)) => AnvilStatus::TooExpensive,
                _ => AnvilStatus::Nothing,
            };
        }
        BenchKind::Stonecutter => {
            if let Some(icons) = icons {
                let items = game.items();
                view.choice = bench.choice;
                view.cuts = game
                    .stonecutter_cuts()
                    .iter()
                    .map(|cut| {
                        let stack = cut.stack();
                        (SlotView::of(&stack, icons, items), items.tooltip(&stack))
                    })
                    .collect();
            }
        }
        BenchKind::Grindstone | BenchKind::Smithing => {}
    }
    Some(view)
}

/// Pins the cursor in place. macOS supports only Locked; other platforms may
/// only support Confined.
fn lock_cursor(window: &Window) -> Result<(), ExternalError> {
    window
        .set_cursor_grab(CursorGrabMode::Locked)
        .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined))
}

/// The icon of an item or block called `name`.
fn named_icon(name: &str, game: &Game, icons: &ItemIcons) -> Option<SlotView> {
    let id = crate::inventory::items::by_name(name)?;
    Some(SlotView::of(&ItemStack::new(id, 1), icons, game.items()))
}

/// The toasts on screen, sliding in and out at the edges.
fn toast_views(game: &Game, icons: Option<&ItemIcons>) -> Vec<crate::ui::ToastView> {
    let Some(icons) = icons else {
        return Vec::new();
    };
    let registry = crate::advancements::registry();
    let total = crate::game::advance::TOAST_TICKS as f32;
    game.toasts()
        .iter()
        .map(|toast| {
            let def = &registry.defs[toast.index];
            let age = total - toast.ticks as f32;
            let slide = (age / 8.0).min(toast.ticks as f32 / 8.0).clamp(0.0, 1.0);
            crate::ui::ToastView {
                header: def.frame.toast(),
                title: def.title.clone(),
                icon: named_icon(&def.icon, game, icons),
                frame: def.frame,
                slide,
            }
        })
        .collect()
}

/// The advancements screen's tabs and the tree of `tab`.
fn advancements_view(
    game: &Game,
    icons: Option<&ItemIcons>,
    tab: usize,
) -> Option<crate::ui::AdvView> {
    use crate::{
        advancements::Tab,
        ui::{AdvView, NodeView, TabView},
    };
    let icons = icons?;
    let registry = crate::advancements::registry();
    let progress = game.progress();
    let tabs = Tab::ALL
        .iter()
        .map(|&t| {
            let (done, total) = progress.tally(registry, t);
            TabView {
                title: t.title(),
                icon: named_icon(t.icon(), game, icons)
                    .or_else(|| named_icon("compass", game, icons)),
                done,
                total,
            }
        })
        .collect();
    let current = tab.min(Tab::ALL.len() - 1);
    let members: Vec<usize> = registry.in_tab(Tab::ALL[current]).collect();
    let nodes = members
        .iter()
        .map(|&i| {
            let def = &registry.defs[i];
            let place = registry.place(i);
            let parent = def
                .parent
                .as_ref()
                .and_then(|p| registry.index(p))
                .and_then(|p| members.iter().position(|&m| m == p));
            let locked = def.parent.as_ref().is_some_and(|p| !progress.is_done(p));
            NodeView {
                column: place.column,
                row: place.row,
                icon: named_icon(&def.icon, game, icons),
                frame: def.frame,
                title: def.title.clone(),
                description: def.description.clone(),
                done: progress.is_done(&def.id),
                locked,
                met: (progress.met(def), def.criteria.len()),
                parent,
            }
        })
        .collect();
    Some(AdvView {
        tabs,
        current,
        nodes,
    })
}

/// What the particle extras see of a game's world.
struct FxWorld<'a>(&'a Game);

impl crate::extras::fx::World for FxWorld<'_> {
    fn block(&self, x: i32, y: i32, z: i32) -> Option<crate::world::block::BlockState> {
        self.0.chunks.world().block(x, y, z)
    }
    fn light(&self, x: i32, y: i32, z: i32) -> (u8, u8) {
        self.0.chunks.light_at(x, y, z).unwrap_or((0, 0))
    }
    fn biome(&self, x: i32, y: i32, z: i32) -> Option<crate::world::biome::Biome> {
        self.0.chunks.world().biome_at_block(x, y, z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{advancements::Event, game::tests::flat_game, look::Look, player::mode::GameMode};

    #[test]
    fn f12_toggles_shaders_and_shift_f12_cycles_the_style_each_keeping_the_other() {
        use crate::bindings::{Action, Bindings, Input};
        use crate::render::visuals::{LookKind, Style};
        assert_eq!(
            Bindings::default().get(Action::ToggleVisuals),
            Some(Input::Key(winit::keyboard::KeyCode::F12))
        );
        // Shift+F12 is the same key with shift held; the style also has a
        // key of its own to bind.
        assert_eq!(Bindings::default().get(Action::CycleStyle), None);
        let mut game = flat_game(GameMode::Survival);
        let mut options = Options::default();
        assert_eq!(options.visuals.style, Style::Barebones);
        assert_eq!(options.visuals.look, LookKind::Trailer);
        // F12: shaders off, the style stays.
        assert_eq!(
            toggle_look(&mut options, Some(&mut game.player)),
            LookKind::Vanilla
        );
        assert_eq!(options.visuals.style, Style::Barebones);
        assert_eq!(
            game.player.message.as_ref().unwrap().0,
            "Barebones, Shaders off"
        );
        // Shift+F12: Realistic, Vanilla, Barebones, round; shaders stay off.
        assert_eq!(
            cycle_style(&mut options, Some(&mut game.player)),
            Style::Realistic
        );
        assert_eq!(
            game.player.message.as_ref().unwrap().0,
            "Realistic, Shaders off"
        );
        assert!(!options.visuals.shaders());
        assert_eq!(
            cycle_style(&mut options, Some(&mut game.player)),
            Style::Vanilla
        );
        assert_eq!(
            cycle_style(&mut options, Some(&mut game.player)),
            Style::Barebones
        );
        // F12 again: shaders on, whatever the style.
        toggle_look(&mut options, Some(&mut game.player));
        assert_eq!(
            game.player.message.as_ref().unwrap().0,
            "Barebones, Shaders on"
        );
        cycle_style(&mut options, Some(&mut game.player));
        assert!(
            options.visuals.shaders(),
            "the style change kept the shaders"
        );
        assert_eq!(
            game.player.message.as_ref().unwrap().0,
            "Realistic, Shaders on"
        );
    }

    fn icons() -> crate::render::icons::ItemIcons {
        let mobs =
            crate::entity::mobs::MobRegistry::load(&crate::assets::dir().join("data/mobs.ron"))
                .unwrap();
        Look::build(&crate::assets::dir(), Vec::new(), &mobs)
            .unwrap()
            .icons
    }

    #[test]
    fn the_advancements_screen_shows_every_tab_with_its_tree_and_what_is_done() {
        let icons = icons();
        let mut game = flat_game(GameMode::Survival);
        game.run_ticks(2);
        game.note(Event::Used("trade".into()));
        let story = advancements_view(&game, Some(&icons), 0).unwrap();
        assert_eq!(story.tabs.len(), 5);
        assert!(story.tabs.iter().all(|t| t.icon.is_some() && t.total >= 6));
        assert_eq!(story.tabs[0].done, 1, "the root");
        assert_eq!(story.tabs[3].done, 1, "trading, but not the root yet");
        assert!(story.nodes.iter().all(|n| n.icon.is_some()));
        // One root without a parent; every parent index points into the tab.
        assert_eq!(story.nodes.iter().filter(|n| n.parent.is_none()).count(), 1);
        assert!(
            story
                .nodes
                .iter()
                .filter_map(|n| n.parent)
                .all(|p| p < story.nodes.len())
        );
        // The root is done, what hangs off it open, what's under that locked.
        let by_title = |t: &str| story.nodes.iter().find(|n| n.title == t).unwrap();
        assert!(by_title("Minecraft").done);
        assert!(!by_title("Stone Age").done && !by_title("Stone Age").locked);
        assert!(by_title("Getting an Upgrade").locked);
        let adventure = advancements_view(&game, Some(&icons), 3).unwrap();
        let deal = adventure
            .nodes
            .iter()
            .find(|n| n.title == "What a Deal!")
            .unwrap();
        assert!(deal.done, "made even though its root hasn't been");
        // A tab out of range shows the last one.
        assert_eq!(
            advancements_view(&game, Some(&icons), 99).unwrap().current,
            4
        );
    }

    /// A game with the player in a world, the camera holding the mouse.
    fn app_in_a_world() -> App {
        let mut app = App::new(None);
        app.game = Some(flat_game(GameMode::Survival));
        app.stack.set_in_world(true, true);
        app.apply_grab();
        app
    }

    fn view_of(app: &App) -> (f32, f32, usize) {
        let game = app.game.as_ref().unwrap();
        (
            game.player.camera.yaw,
            game.player.camera.pitch,
            game.player.inventory.selected,
        )
    }

    /// Everything the mouse can do in a window: a click, a drag with the
    /// button held, wheel notches and trackpad scrolling.
    fn use_the_mouse(app: &mut App) {
        for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            app.on_mouse_button(button, true);
            for step in 0..5 {
                app.on_mouse_motion(40.0 + step as f64, -25.0);
            }
            app.on_mouse_button(button, false);
        }
        app.on_scroll(MouseScrollDelta::LineDelta(0.0, -3.0));
        app.on_scroll(MouseScrollDelta::PixelDelta(PhysicalPosition::new(
            0.0, -90.0,
        )));
    }

    #[test]
    fn screenshots_are_named_for_when_they_were_taken() {
        let at = crate::platform::time::UNIX_EPOCH + Duration::from_secs(1_793_028_342);
        assert_eq!(screenshot_stamp(at), "2026-10-26_15.25.42");
        assert_eq!(
            screenshot_stamp(crate::platform::time::UNIX_EPOCH),
            "1970-01-01_00.00.00"
        );
    }

    #[test]
    fn keys_do_what_they_are_bound_to() {
        use winit::keyboard::KeyCode;
        let mut app = app_in_a_world();
        app.options
            .keys
            .set(Action::Forward, Some(Input::Key(KeyCode::KeyI)));
        app.options
            .keys
            .set(Action::Hotbar5, Some(Input::Mouse(MouseButton::Back)));
        app.on_input(Input::Key(KeyCode::KeyW), true, false);
        assert!(
            !app.game.as_ref().unwrap().player.keys.forward,
            "W does nothing now"
        );
        app.on_input(Input::Key(KeyCode::KeyI), true, false);
        assert!(
            app.game.as_ref().unwrap().player.keys.forward,
            "I walks forward"
        );
        app.on_mouse_button(MouseButton::Back, true);
        assert_eq!(app.game.as_ref().unwrap().player.inventory.selected, 4);
        // An unbound action does nothing.
        app.options.keys.set(Action::Inventory, None);
        app.on_input(Input::Key(KeyCode::KeyE), true, false);
        assert!(app.screen.is_none());
        app.options.keys.reset_all();
        app.on_input(Input::Key(KeyCode::KeyE), true, false);
        assert!(app.screen.is_some(), "E opens the inventory again");
    }

    /// A creative app in a world, with a link to a server that isn't there
    /// (so the chat keys open chat).
    fn creative_app() -> App {
        let mut app = app_in_a_world();
        app.game = Some(flat_game(GameMode::Creative));
        let (_server_end, client_end) = crate::net::transport::local_pair();
        let settings = app.player_settings();
        app.link = Some(crate::client::Client::join(
            Box::new(client_end),
            "Kenzo",
            settings,
        ));
        app
    }

    /// What egui-winit hands egui for a key press that types `text`, run
    /// through the app's key pipeline: the bindings and the screen stack
    /// decide whether the text is dropped, as `on_key` does.
    fn press(app: &mut App, key: KeyCode, text: &str) -> Vec<egui::Event> {
        let mut events = vec![egui::Event::Text(text.to_owned())];
        if app.input_drops_text(Input::Key(key), true, false) {
            crate::ui::strip_text(&mut events);
        }
        app.input_drops_text(Input::Key(key), false, false);
        events
    }

    fn search_box(app: &App, events: &[egui::Event]) -> String {
        let mut text = String::new();
        crate::ui::creative::edit(&mut text, events);
        let _ = app;
        text
    }

    #[test]
    fn e_opens_the_creative_inventory_on_search_with_an_empty_box_then_types_an_e() {
        use winit::keyboard::KeyCode;
        let mut app = creative_app();
        app.creative_tab = CreativeTab::Search;
        let events = press(&mut app, KeyCode::KeyE, "e");
        assert!(matches!(
            app.screen,
            Some(Screen::Creative {
                tab: CreativeTab::Search,
                ..
            })
        ));
        assert_eq!(
            search_box(&app, &events),
            "",
            "the e that opened it is dropped"
        );
        // With the box focused, E types an e (and doesn't close the screen).
        let events = press(&mut app, KeyCode::KeyE, "e");
        assert!(app.screen.is_some());
        assert_eq!(search_box(&app, &events), "e");
        // Escape closes it, and it reopens on the tab it was left on.
        app.on_input(Input::Key(KeyCode::Escape), true, false);
        assert!(app.screen.is_none());
        press(&mut app, KeyCode::KeyE, "e");
        assert!(matches!(
            app.screen,
            Some(Screen::Creative {
                tab: CreativeTab::Search,
                ..
            })
        ));
    }

    #[test]
    fn on_other_tabs_letters_do_their_jobs_and_t_alone_switches_to_search() {
        use winit::keyboard::KeyCode;
        let mut app = creative_app();
        app.creative_tab = CreativeTab::Items(2);
        press(&mut app, KeyCode::KeyE, "e");
        assert!(matches!(
            app.screen,
            Some(Screen::Creative {
                tab: CreativeTab::Items(2),
                ..
            })
        ));
        // Other letters change nothing.
        let events = press(&mut app, KeyCode::KeyX, "x");
        assert!(matches!(
            app.screen,
            Some(Screen::Creative {
                tab: CreativeTab::Items(2),
                ..
            })
        ));
        assert_eq!(
            search_box(&app, &events),
            "x",
            "egui text isn't the box's here"
        );
        // T goes to Search with nothing typed.
        let events = press(&mut app, KeyCode::KeyT, "t");
        assert!(matches!(
            app.screen,
            Some(Screen::Creative {
                tab: CreativeTab::Search,
                ..
            })
        ));
        assert_eq!(search_box(&app, &events), "");
        // Back on another tab, E closes the inventory.
        app.screen = Some(Screen::Creative {
            tab: CreativeTab::Items(0),
            scroll: 0.0,
        });
        press(&mut app, KeyCode::KeyE, "e");
        assert!(app.screen.is_none());
    }

    #[test]
    fn the_command_key_opens_chat_with_exactly_one_slash_and_t_with_nothing() {
        use winit::keyboard::KeyCode;
        let ctx = egui::Context::default();
        let settings = crate::ui::chat::ChatSettings::default();
        let typed = |app: &mut App, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                let _ = app.chat.show(ui.ctx(), &settings);
            });
            output.textures_delta.clear();
            app.chat.input().to_owned()
        };
        let mut app = creative_app();
        let events = press(&mut app, KeyCode::Slash, "/");
        assert!(app.chat.is_open());
        assert_eq!(typed(&mut app, events), "/");
        let mut app = creative_app();
        let events = press(&mut app, KeyCode::KeyT, "t");
        assert!(app.chat.is_open());
        assert_eq!(typed(&mut app, events), "");
        // Keys typed after it opened are the box's.
        let events = press(&mut app, KeyCode::KeyA, "a");
        assert_eq!(typed(&mut app, events), "a");
    }

    #[test]
    fn the_key_binds_screen_takes_the_next_key_or_button_and_escape_unbinds() {
        use crate::ui::options::{OptionsScreen, Page};
        use winit::keyboard::KeyCode;
        let mut app = app_in_a_world();
        app.pause_game();
        let pause = app.pause.as_mut().expect("paused");
        pause.options = Some(OptionsScreen::new(Page::KeyBinds));
        let screen = || OptionsScreen::new(Page::KeyBinds);
        let waiting = |app: &mut App, action| {
            app.pause.as_mut().unwrap().options = Some({
                let mut s = screen();
                s.wait_for(action);
                s
            });
        };
        waiting(&mut app, Action::Jump);
        app.on_input(Input::Key(KeyCode::KeyG), true, false);
        assert_eq!(
            app.options.keys.get(Action::Jump),
            Some(Input::Key(KeyCode::KeyG))
        );
        assert!(
            app.pause.is_some(),
            "the key didn't reach the game or menus"
        );
        waiting(&mut app, Action::Attack);
        app.on_mouse_button(MouseButton::Forward, true);
        assert_eq!(
            app.options.keys.get(Action::Attack),
            Some(Input::Mouse(MouseButton::Forward))
        );
        waiting(&mut app, Action::Drop);
        app.on_input(Input::Key(KeyCode::Escape), true, false);
        assert_eq!(app.options.keys.get(Action::Drop), None);
        assert!(app.pause.is_some(), "Escape only unbound the key");
    }

    #[test]
    fn the_mouse_turns_the_camera_when_no_screen_is_open() {
        let mut app = app_in_a_world();
        let before = view_of(&app);
        use_the_mouse(&mut app);
        let after = view_of(&app);
        assert_ne!(
            (before.0, before.1),
            (after.0, after.1),
            "the drag turned the view"
        );
        assert_ne!(before.2, after.2, "scrolling changed the hotbar slot");
    }

    #[test]
    fn opening_the_advancements_screen_and_clicking_dragging_and_scrolling_leaves_yaw_and_pitch_alone()
     {
        let mut app = app_in_a_world();
        app.open_advancements();
        assert!(!app.stack.grabbed(), "the cursor is released");
        let before = view_of(&app);
        use_the_mouse(&mut app);
        assert_eq!(view_of(&app), before);
        assert!(
            !app.stack.grabbed(),
            "a click in the screen didn't grab it again"
        );
        // Closing the last screen gives the mouse back to the camera.
        app.close_advancements();
        assert!(app.stack.grabbed());
        use_the_mouse(&mut app);
        assert_ne!(view_of(&app), before);
    }

    #[test]
    fn no_screen_lets_the_mouse_reach_the_player() {
        for layer in [
            Layer::Container,
            Layer::Advancements,
            Layer::Pause,
            Layer::Bed,
            Layer::Death,
            Layer::Chat,
            Layer::CommandBlock,
        ] {
            let mut app = app_in_a_world();
            app.stack.push(layer);
            app.apply_grab();
            let before = view_of(&app);
            use_the_mouse(&mut app);
            assert_eq!(view_of(&app), before, "{layer:?}");
            assert!(!app.stack.grabbed(), "{layer:?}");
        }
    }

    #[test]
    fn a_container_opened_over_another_screen_keeps_the_mouse_free_until_both_close() {
        let mut app = app_in_a_world();
        app.show_container(Screen::Chest);
        app.stack.push(Layer::Pause);
        app.apply_grab();
        app.hide_container();
        assert!(!app.stack.grabbed(), "the pause menu is still open");
        app.resume();
        assert!(app.stack.grabbed());
    }

    #[test]
    fn toasts_slide_in_stay_and_slide_out() {
        let icons = icons();
        let mut game = flat_game(GameMode::Survival);
        game.run_ticks(2);
        game.note(Event::Used("trade".into()));
        let first = toast_views(&game, Some(&icons));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].title, "What a Deal!");
        assert_eq!(first[0].header, "Advancement Made!");
        assert!(first[0].slide < 0.2, "just arriving");
        game.run_ticks(30);
        assert_eq!(toast_views(&game, Some(&icons))[0].slide, 1.0);
        game.run_ticks(65);
        let leaving = toast_views(&game, Some(&icons));
        assert!(leaving.is_empty() || leaving[0].slide < 1.0);
    }

    #[test]
    fn the_benchmarks_average_fps_is_read_from_its_report() {
        assert_eq!(
            parse_average_fps("3000 frames (0 off screen), 143 fps average, 1% low 61 fps"),
            Some(143.0)
        );
        assert_eq!(parse_average_fps("nothing here"), None);
    }
}
