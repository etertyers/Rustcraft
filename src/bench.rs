//! `--bench`: flies a fixed route over generated terrain with vsync off,
//! timing every frame and the main parts of it, then prints a report and
//! quits. Run it the same way before and after a change to compare, or
//! under Instruments to see where the time goes.
//!
//! `--perf-test` is the milestone performance gate (CLAUDE.md §7.2): the
//! same flight for 60 seconds at render distance 9, written up in
//! `docs/perf/m<N>.md` with chunk generation and meshing times and memory.

use std::time::Duration;

/// The world flown over, unless `--seed` picks another.
pub const SEED: u64 = 20_111_118;
/// How long the flight lasts, unless `--bench <seconds>` says otherwise.
pub const DEFAULT_SECONDS: f32 = 60.0;
/// Blocks a second: creative flying's sprint speed, which loads new chunks
/// as fast as play can.
pub const SPEED: f64 = 10.9;
/// Feet height for the flight, above most hills.
pub const HEIGHT: f64 = 100.0;
/// Feet height for `--underwater`: the eyes are 5–6 blocks under the sea
/// surface (Y 63).
pub const UNDERWATER_HEIGHT: f64 = 56.4;
/// Feet height for `--storm`: just over the sea.
pub const STORM_HEIGHT: f64 = 66.0;

impl Bench {
    /// Feet height for this dimension's flight: the Nether's caverns are
    /// between y 40 and 100; the outer End's islands lie between 55 and 75.
    pub fn height(&self) -> f64 {
        use crate::world::dimension::Dimension;
        match self.dimension {
            Dimension::Overworld if self.underwater => UNDERWATER_HEIGHT,
            Dimension::Overworld if self.storm => STORM_HEIGHT,
            Dimension::Overworld => HEIGHT,
            Dimension::Nether => 72.0,
            Dimension::End => 90.0,
        }
    }

    /// Where the flight starts, if not where the world puts the player:
    /// the End's begins 550 blocks out so the minute of flight crosses the
    /// outer islands and a city.
    pub fn start(&self) -> Option<[f64; 3]> {
        use crate::world::dimension::Dimension;
        match self.dimension {
            Dimension::End => Some([27.5, self.height(), -550.0]),
            Dimension::Overworld if self.underwater || self.storm => {
                Some([1248.5, self.height(), 1248.5])
            }
            _ => None,
        }
    }
}
/// The window's size: a 1080p screen.
pub const WINDOW_SIZE: (u32, u32) = (1920, 1080);
/// The milestone `--perf-test` writes up (`docs/perf/m<N>.md`).
pub const PERF_MILESTONE: u32 = 58;
/// `--perf-test`'s flight length and render distance.
pub const PERF_SECONDS: f32 = 60.0;
pub const PERF_DISTANCE: i32 = 9;
/// The gate: average and 1% low frame rates a milestone must keep.
pub const MIN_AVERAGE_FPS: f32 = 60.0;
pub const MIN_ONE_PERCENT_LOW_FPS: f32 = 40.0;

/// The first seconds load the world around the start; they're timed
/// separately.
const WARM_UP: f32 = 5.0;

/// Time spent in one frame.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct FrameTimes {
    /// Since the frame before, in seconds.
    pub frame: f32,
    /// Running game ticks.
    pub game: Duration,
    /// Taking finished chunks from the workers and uploading their meshes.
    pub chunks: Duration,
    /// Building entity meshes and the UI, and drawing.
    pub draw: Duration,
    /// Of `draw`: building the egui frame (M68).
    pub egui: Duration,
    /// Of `draw`: the renderer's own split (M68).
    pub cpu: crate::render::CpuSplit,
    /// Drawn off screen because the window had no frame to give (it was
    /// hidden or the screen locked).
    pub offscreen: bool,
}

#[derive(Debug)]
pub struct Bench {
    pub seconds: f32,
    /// Overrides the render distance in the options.
    pub distance: Option<i32>,
    /// `--perf-test`: where to write the report.
    pub perf_report: Option<std::path::PathBuf>,
    /// Which dimension's flight this is (M30): the Overworld's is the
    /// default; the Nether's and the End's fly where there is something to
    /// see.
    pub dimension: crate::world::dimension::Dimension,
    /// `--underwater` (M51): the Overworld flight runs 6 blocks under the
    /// surface of a deep ocean, so the water's fog and overlay are drawn.
    pub underwater: bool,
    /// `--storm` (M65): a thunderstorm over the ocean with three boats sailing
    /// and mobs being hit, so the extras are working while it's measured.
    pub storm: bool,
    /// `--native` (M68): full screen at the display's real resolution, with
    /// vsync as in the options (or `--vsync`), and the share of frames that
    /// missed the display's refresh is reported.
    pub native: bool,
    /// `--vsync on|off`: for this run only.
    pub vsync: Option<bool>,
    /// The display's refresh rate in Hz, as winit reports it (set at start).
    pub refresh_hz: Option<f32>,
    /// `--extras on|off`: every extra on or off for this run.
    pub extras: Option<bool>,
    /// `--runs <n>`: how many flights `--perf-test` makes (the report has the
    /// median of each measure).
    pub runs: u32,
    /// `--label <name>`: the name of docs/perf/<label>.json (default m<N>).
    pub label: Option<String>,
    /// `--row <name>`: which row of the baseline these results are for.
    pub row: String,
    /// `--perf-out <file>` (internal): one of `--runs`' flights writes its
    /// measures here instead of into docs/perf.
    pub run_out: Option<std::path::PathBuf>,
    /// The GPU profiler's mean ms per frame of each pass over the flight,
    /// and their sum (set at the end by the app).
    pub gpu: Option<(std::collections::BTreeMap<String, f64>, f64)>,
    elapsed: f32,
    warm_up: Vec<FrameTimes>,
    frames: Vec<FrameTimes>,
}

impl Bench {
    pub fn new(seconds: f32) -> Self {
        Self {
            seconds,
            distance: None,
            perf_report: None,
            dimension: Default::default(),
            underwater: false,
            storm: false,
            native: false,
            vsync: None,
            refresh_hz: None,
            extras: None,
            runs: 1,
            label: None,
            row: "vanilla".to_owned(),
            run_out: None,
            gpu: None,
            elapsed: 0.0,
            warm_up: Vec::new(),
            frames: Vec::new(),
        }
    }

    pub fn record(&mut self, times: FrameTimes) {
        self.elapsed += times.frame;
        if self.elapsed <= WARM_UP {
            self.warm_up.push(times);
        } else {
            self.frames.push(times);
        }
    }

    /// Still in the warm-up (GPU times are counted after it).
    pub fn warming_up(&self) -> bool {
        self.elapsed <= WARM_UP
    }

    pub fn done(&self) -> bool {
        self.elapsed >= self.seconds + WARM_UP
    }

    /// Frame rate, slow frames and where the time went, for the warm-up and
    /// the flight.
    pub fn report(&self, render_distance: i32) -> String {
        format!(
            "bench: render distance {render_distance}, {}×{}, {:.0} s at {SPEED} blocks/s\n  warm-up {}\n  flight  {}",
            WINDOW_SIZE.0,
            WINDOW_SIZE.1,
            self.seconds,
            summary(&self.warm_up),
            summary(&self.frames)
        )
    }
}

/// What the chunk workers did during a run, and the memory the game used.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunStats {
    /// Chunks generated (or loaded) and their average time in ms.
    pub generated: (u64, f64),
    /// Chunks lit and meshed and their average time in ms.
    pub meshed: (u64, f64),
    /// Resident memory at the end, in MiB.
    pub memory_mib: Option<f64>,
}

/// Flight numbers for the perf report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Flight {
    pub frames: usize,
    pub average_fps: f32,
    pub one_percent_low_fps: f32,
    pub worst_ms: f32,
    /// Frames over 33 ms and over 50 ms.
    pub over_33ms: usize,
    pub over_50ms: usize,
}

impl Bench {
    /// The flight's numbers (after the warm-up).
    pub fn flight(&self) -> Option<Flight> {
        if self.frames.is_empty() {
            return None;
        }
        let mut sorted: Vec<f32> = self.frames.iter().map(|f| f.frame).collect();
        sorted.sort_by(f32::total_cmp);
        let n = sorted.len();
        let total: f32 = sorted.iter().sum();
        Some(Flight {
            frames: n,
            average_fps: n as f32 / total,
            one_percent_low_fps: 1.0 / sorted[((n - 1) as f32 * 0.99).round() as usize],
            worst_ms: sorted[n - 1] * 1000.0,
            over_33ms: sorted.iter().filter(|&&dt| dt > 1.0 / 30.0).count(),
            over_50ms: sorted.iter().filter(|&&dt| dt > 0.05).count(),
        })
    }

    /// This flight's measures by name (see `perf::Result`), after the warm-up.
    pub fn perf_measures(&self, run: RunStats) -> Option<std::collections::BTreeMap<String, f64>> {
        let f = self.flight()?;
        let mut m = std::collections::BTreeMap::new();
        let mut put = |key: &str, value: f64| m.insert(key.to_owned(), value);
        put("average_fps", f.average_fps.into());
        put("one_percent_low_fps", f.one_percent_low_fps.into());
        put("worst_frame_ms", f.worst_ms.into());
        put("frames_over_33ms", f.over_33ms as f64);
        put("frames_over_50ms", f.over_50ms as f64);
        put("frames", f.frames as f64);
        put("chunks_generated", run.generated.0 as f64);
        put("chunk_generation_ms", run.generated.1);
        put("chunks_meshed", run.meshed.0 as f64);
        put("light_mesh_ms", run.meshed.1);
        if let Some(memory) = run.memory_mib {
            put("memory_mib", memory);
        }
        // Frames that missed the display's refresh: over 1.5 intervals.
        let refresh = f64::from(self.refresh_hz.unwrap_or(60.0));
        let missed = self
            .frames
            .iter()
            .filter(|t| f64::from(t.frame) > 1.5 / refresh)
            .count();
        put("refresh_hz", refresh);
        put(
            "missed_frame_pct",
            missed as f64 * 100.0 / self.frames.len().max(1) as f64,
        );
        // Where the CPU's frame went (M68), mean ms per frame.
        let n = self.frames.len().max(1) as f64;
        let mean = |part: fn(&FrameTimes) -> Duration| {
            self.frames
                .iter()
                .map(|t| part(t).as_secs_f64())
                .sum::<f64>()
                / n
                * 1000.0
        };
        put("cpu_game_ms", mean(|t| t.game));
        put("cpu_chunks_ms", mean(|t| t.chunks));
        put("cpu_draw_ms", mean(|t| t.draw));
        put("cpu_egui_ms", mean(|t| t.egui));
        put("cpu_acquire_ms", mean(|t| t.cpu.acquire));
        put("cpu_encode_ms", mean(|t| t.cpu.encode));
        put("cpu_submit_ms", mean(|t| t.cpu.submit));
        put("cpu_present_ms", mean(|t| t.cpu.present));
        if let Some((passes, total)) = &self.gpu {
            for (pass, ms) in passes {
                put(&format!("gpu_{pass}_ms"), *ms);
            }
            put("gpu_total_ms", *total);
        }
        Some(m)
    }

    /// The name of the results: `--label`, else `m<N>` and the dimension.
    pub fn perf_label(&self) -> String {
        self.label
            .clone()
            .unwrap_or_else(|| format!("m{PERF_MILESTONE}{}", self.dimension_suffix()))
    }

    /// The name of this run's dimension, as in `docs/perf/m<N>-<name>.md`.
    pub fn dimension_suffix(&self) -> &'static str {
        use crate::world::dimension::Dimension;
        match self.dimension {
            Dimension::Overworld if self.underwater => "-underwater",
            Dimension::Overworld if self.storm => "-storm",
            Dimension::Overworld => "",
            Dimension::Nether => "-nether",
            Dimension::End => "-end",
        }
    }

    /// The `--perf-test` write-up, in Markdown.
    pub fn perf_markdown(&self, render_distance: i32, run: RunStats, about: &str) -> String {
        let Some(f) = self.flight() else {
            return "No frames were recorded.\n".to_owned();
        };
        let pass =
            f.average_fps >= MIN_AVERAGE_FPS && f.one_percent_low_fps >= MIN_ONE_PERCENT_LOW_FPS;
        let flag = match self.dimension {
            crate::world::dimension::Dimension::Overworld if self.underwater => " --underwater",
            crate::world::dimension::Dimension::Overworld if self.storm => " --storm",
            crate::world::dimension::Dimension::Overworld => "",
            crate::world::dimension::Dimension::Nether => " --nether",
            crate::world::dimension::Dimension::End => " --end",
        };
        let memory = run
            .memory_mib
            .map_or("unknown".to_owned(), |m| format!("{m:.0} MiB"));
        format!(
            "# M{PERF_MILESTONE} performance\n\n\
             `cargo run --release -- --perf-test{flag}`: seed {SEED}, a {:.0} s flight north at \
             {SPEED} blocks/s and feet height {}, render distance {render_distance}, \
             {}×{}, vsync off, after {WARM_UP:.0} s of warm-up.\n\n{about}\n\n\
             | Measure | Value |\n|---|---|\n\
             | Average FPS | {:.0} |\n\
             | 1% low FPS | {:.0} |\n\
             | Worst frame | {:.1} ms |\n\
             | Frames over 33 ms / 50 ms | {} / {} (of {}) |\n\
             | Chunks generated or loaded | {} (avg {:.2} ms each, on worker threads) |\n\
             | Chunks lit and meshed | {} (avg {:.2} ms each, on worker threads) |\n\
             | Memory (resident) | {memory} |\n\n\
             Gate (average ≥ {MIN_AVERAGE_FPS:.0}, 1% low ≥ {MIN_ONE_PERCENT_LOW_FPS:.0}): **{}**\n",
            self.seconds,
            self.height(),
            WINDOW_SIZE.0,
            WINDOW_SIZE.1,
            f.average_fps,
            f.one_percent_low_fps,
            f.worst_ms,
            f.over_33ms,
            f.over_50ms,
            f.frames,
            run.generated.0,
            run.generated.1,
            run.meshed.0,
            run.meshed.1,
            if pass { "pass" } else { "FAIL" },
        )
    }
}

/// The browser build's "machine": the browser's own description.
#[cfg(target_arch = "wasm32")]
pub fn machine() -> String {
    let agent = web_sys::window()
        .map(|w| w.navigator())
        .and_then(|n| n.user_agent().ok())
        .unwrap_or_default();
    format!("web ({agent})")
}

/// The machine's model and chip, from `sysctl`.
#[cfg(not(target_arch = "wasm32"))]
pub fn machine() -> String {
    let read = |key: &str| {
        std::process::Command::new("sysctl")
            .args(["-n", key])
            .output()
            .ok()
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    };
    format!(
        "{} ({})",
        read("hw.model"),
        read("machdep.cpu.brand_string")
    )
}

/// The browser build's memory: the wasm heap's size in MiB.
#[cfg(target_arch = "wasm32")]
pub fn resident_memory_mib() -> Option<f64> {
    Some((core::arch::wasm32::memory_size::<0>() * 65536) as f64 / (1024.0 * 1024.0))
}

/// This process's resident memory in MiB, from `ps`.
#[cfg(not(target_arch = "wasm32"))]
pub fn resident_memory_mib() -> Option<f64> {
    let output = std::process::Command::new("ps")
        .args([
            "-o",
            "rss=",
            "-p",
            &crate::platform::env::process_id().to_string(),
        ])
        .output()
        .ok()?;
    let kib: f64 = String::from_utf8(output.stdout).ok()?.trim().parse().ok()?;
    Some(kib / 1024.0)
}

fn summary(frames: &[FrameTimes]) -> String {
    if frames.is_empty() {
        return "no frames".to_owned();
    }
    let mut sorted: Vec<f32> = frames.iter().map(|f| f.frame).collect();
    sorted.sort_by(f32::total_cmp);
    let total: f32 = sorted.iter().sum();
    let n = frames.len() as f32;
    let percentile = |p: f32| sorted[((n - 1.0) * p).round() as usize];
    let slow = sorted.iter().filter(|&&dt| dt > 1.0 / 30.0).count();
    let offscreen = frames.iter().filter(|f| f.offscreen).count();
    let mean_ms = |part: fn(&FrameTimes) -> Duration| {
        frames.iter().map(|f| part(f).as_secs_f32()).sum::<f32>() / n * 1000.0
    };
    let worst = frames
        .iter()
        .max_by(|a, b| a.frame.total_cmp(&b.frame))
        .expect("not empty");
    let ms = |d: Duration| d.as_secs_f32() * 1000.0;
    format!(
        "{} frames ({offscreen} off screen), {:.0} fps average, 1% low {:.0} fps, worst {:.1} ms \
         (game {:.1}, chunks {:.1}, draw {:.1}), {slow} over 33 ms; \
         per frame: game {:.2} ms, chunks {:.2} ms, draw {:.2} ms \
         (egui {:.2}, acquire {:.2}, encode {:.2}, submit {:.2}, present or GPU wait {:.2})",
        frames.len(),
        n / total,
        1.0 / percentile(0.99),
        worst.frame * 1000.0,
        ms(worst.game),
        ms(worst.chunks),
        ms(worst.draw),
        mean_ms(|f| f.game),
        mean_ms(|f| f.chunks),
        mean_ms(|f| f.draw),
        mean_ms(|f| f.egui),
        mean_ms(|f| f.cpu.acquire),
        mean_ms(|f| f.cpu.encode),
        mean_ms(|f| f.cpu.submit),
        mean_ms(|f| f.cpu.present),
    )
}

/// `--storm`: keeps the scene going once a game tick: thunder, three boats
/// sailing ahead of the flight on the sea, and chickens and skeletons that
/// are hit every half second, so every extra has work to do.
pub fn stage_storm(game: &mut crate::game::Game) {
    use crate::entity::boat::{Boat, BoatKind};
    use glam::DVec3;
    game.weather = crate::game::weather::Weather::Thunder;
    game.weather_ticks = 1_000_000;
    let at = game.player.body_state().position();
    let kind = BoatKind::of_item("oak_boat").unwrap_or(BoatKind {
        wood: 0,
        chest: false,
    });
    for i in 0..3u64 {
        let id = 7_000_000 + i;
        let pos = DVec3::new(
            at.x + (i as f64 - 1.0) * 7.0,
            62.2,
            at.z - 16.0 - i as f64 * 4.0,
        );
        match game.boats.iter_mut().find(|b| b.id == id) {
            Some(boat) => {
                boat.position = pos;
                boat.prev_position = pos;
                boat.velocity = DVec3::new(0.0, 0.0, -0.2);
            }
            None => {
                let mut boat = Boat::new(id, kind, pos, 0.0);
                boat.velocity = DVec3::new(0.0, 0.0, -0.2);
                game.boats.push(boat);
            }
        }
    }
    // Six mobs near the boats, hit every ten ticks.
    let near = game
        .mobs
        .iter()
        .filter(|m| m.feet().distance(at) < 60.0)
        .count();
    if near < 6 {
        for (i, name) in [
            "chicken", "skeleton", "chicken", "skeleton", "chicken", "chicken",
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(kind) = game.mob_defs().find(name) {
                let pos = DVec3::new(at.x - 9.0 + i as f64 * 3.0, 64.0, at.z - 22.0);
                let mob = game.new_mob(kind, pos, 0.0);
                game.add_mob(mob);
            }
        }
    }
    if game.time().is_multiple_of(10) {
        for mob in &mut game.mobs {
            mob.hurt_time = 10;
        }
    }
}

/// Browser build: says when the wasm heap grew during a slow frame (a
/// `memory.grow` of hundreds of MiB is one thing that stalls a page).
#[cfg(target_arch = "wasm32")]
pub fn note_frame(seconds: f32) {
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    static LAST: AtomicUsize = AtomicUsize::new(0);
    // Seconds of frames so far (the flight starts after `WARM_UP`).
    static ELAPSED: AtomicU32 = AtomicU32::new(0);
    let pages = core::arch::wasm32::memory_size::<0>();
    let before = LAST.swap(pages, Ordering::Relaxed);
    let at = f32::from_bits(ELAPSED.load(Ordering::Relaxed)) + seconds;
    ELAPSED.store(at.to_bits(), Ordering::Relaxed);
    if seconds > 0.04 {
        log::info!(
            "slow frame {:.1} ms at {at:.1} s; wasm memory {} MiB (was {} MiB)",
            seconds * 1000.0,
            pages * 64 / 1024,
            before * 64 / 1024
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn note_frame(_seconds: f32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_splits_off_the_warm_up_and_counts_slow_frames() {
        let mut bench = Bench::new(0.5);
        let frame = |seconds: f32| FrameTimes {
            frame: seconds,
            game: Duration::from_millis(1),
            ..FrameTimes::default()
        };
        // 5 s of warm-up at 8 fps, then 64 fps with one 62.5 ms hitch
        // (lengths a float adds up exactly).
        for _ in 0..40 {
            bench.record(frame(0.125));
        }
        assert!(!bench.done());
        for _ in 0..63 {
            bench.record(frame(1.0 / 64.0));
        }
        bench.record(frame(0.0625));
        assert!(bench.done());
        let report = bench.report(9);
        assert!(
            report.contains("warm-up 40 frames (0 off screen), 8 fps"),
            "{report}"
        );
        assert!(
            report.contains("flight  64 frames (0 off screen)"),
            "{report}"
        );
        assert!(
            report.contains("worst 62.5 ms (game 1.0, chunks 0.0, draw 0.0), 1 over 33 ms"),
            "{report}"
        );
        assert!(report.contains("game 1.00 ms"), "{report}");
    }
}
