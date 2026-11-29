//! Streams chunks in and out around the player, generating and meshing them
//! on worker threads.
//!
//! Each frame `update` collects finished work, unloads far chunks and hands
//! out new jobs nearest-first. The main thread never waits on a worker.
//!
//! Mesh jobs also compute the chunk's light (see `light`). Block edits
//! remesh the chunks whose blocks or faces changed right away on the main
//! thread, so the change shows the same frame; other chunks within light
//! range are relit in the background. A mesh job that was already running
//! for an edited chunk is discarded when it returns.
//!
//! With a region store, workers load saved chunks instead of generating
//! them, and `save` writes the chunks changed since the last save.

use std::{collections::HashMap, sync::Arc, time::Duration};

use crate::platform::{task::JoinHandle, time::Instant};

use glam::IVec3;

use crossbeam_channel::{Receiver, Sender, TryRecvError};
use log::error;

use crate::config::{self, CHUNK_SIZE};

use super::{
    World,
    block::BlockState,
    block_entity::BlockEntity,
    chunk::{Chunk, ChunkPos, LocalPos},
    fast_hash::{FastMap, FastSet},
    light::{ChunkLight, light_chunk},
    mesh::{BlockModels, ChunkArea, Mesh, mesh_chunk},
    save::{RegionStore, SaveError},
    worldgen::{end::End, flat, nether::Nether, terrain::Terrain},
};

/// Where new chunks come from.
pub enum ChunkSource {
    Terrain(Box<Terrain>),
    Nether(Box<Nether>),
    End(Box<End>),
    Flat,
    /// Fixed chunks (the block gallery); anywhere else is empty.
    Fixed(HashMap<ChunkPos, Chunk>),
    /// Chunks a server sends (a client's world): nothing is generated,
    /// saved or dropped unless the server says.
    Remote,
}

impl ChunkSource {
    fn generate(&self, pos: ChunkPos) -> Chunk {
        match self {
            ChunkSource::Terrain(terrain) => terrain.generate(pos),
            ChunkSource::Nether(nether) => nether.generate(pos),
            ChunkSource::End(end) => end.generate(pos),
            ChunkSource::Flat => flat::flat_chunk(pos),
            ChunkSource::Fixed(chunks) => {
                chunks.get(&pos).cloned().unwrap_or_else(|| Chunk::new(pos))
            }
            ChunkSource::Remote => Chunk::new(pos),
        }
    }

    /// What a generator worker needs to make this source's chunks, if they
    /// can be made elsewhere (not a gallery's fixed chunks or a client's).
    pub fn gen_spec(&self) -> Option<(super::offload::GenKind, u64)> {
        use super::offload::GenKind;
        match self {
            ChunkSource::Terrain(t) => Some((GenKind::Terrain, t.seed())),
            ChunkSource::Nether(n) => Some((GenKind::Nether, n.world_seed())),
            ChunkSource::End(e) => Some((GenKind::End, e.world_seed())),
            ChunkSource::Flat => Some((GenKind::Flat, 0)),
            ChunkSource::Fixed(_) | ChunkSource::Remote => None,
        }
    }

    pub fn seed(&self) -> Option<u64> {
        match self {
            ChunkSource::Terrain(terrain) => Some(terrain.seed()),
            ChunkSource::Nether(nether) => Some(nether.world_seed()),
            ChunkSource::End(end) => Some(end.world_seed()),
            _ => None,
        }
    }

    /// The saved chunk if there is one, else a newly generated one.
    fn load_or_generate(&self, store: Option<&RegionStore>, pos: ChunkPos) -> Chunk {
        match store.map(|store| store.load(pos)) {
            Some(Ok(Some(mut chunk))) => {
                // A chunk saved before M34 gets the new depth under it.
                if chunk.shallow
                    && let ChunkSource::Terrain(terrain) = self
                {
                    terrain.deepen(&mut chunk);
                }
                chunk
            }
            Some(Err(err)) => {
                error!("can't load chunk {pos:?}, generating it instead: {err}");
                self.generate(pos)
            }
            Some(Ok(None)) | None => self.generate(pos),
        }
    }
}

enum Job {
    Generate(ChunkPos),
    /// The chunk's edit revision when the job was sent, the models to mesh
    /// with (they change when the resource packs do) and whether to mesh
    /// at all (a server only lights).
    Mesh(ChunkPos, ChunkArea, u32, Arc<BlockModels>, bool),
}

enum Done {
    Generated(Box<Chunk>),
    Meshed(ChunkPos, Mesh, ChunkLight, u32),
}

/// What changed this frame, for the renderer.
#[derive(Default)]
pub struct Changes {
    pub meshes: Vec<(ChunkPos, Mesh)>,
    pub unloaded: Vec<ChunkPos>,
    /// Chunks that entered the world (generated, loaded or brought back).
    pub loaded: Vec<ChunkPos>,
}

pub struct ChunkManager {
    world: World,
    source: Arc<ChunkSource>,
    store: Option<Arc<RegionStore>>,
    models: Arc<BlockModels>,
    /// `None` only while shutting down.
    jobs: Option<Sender<Job>>,
    done: Receiver<Done>,
    workers: Vec<JoinHandle<()>>,
    /// Set when no worker thread could start.
    inline: Option<Inline>,
    /// Where new chunks are generated instead (the browser's generator
    /// workers); saved chunks are still read here.
    pool: Option<Box<dyn super::offload::GenPool>>,
    /// Single thread mode in the browser: lighting and meshing go to mesher
    /// workers (M76), and the generation of the models they hold.
    mesh_pool: Option<Box<dyn super::offload::MeshPool>>,
    mesh_generation: u32,
    /// Chunks whose mesher-worker answer was unreadable: not in flight any
    /// more, so `update` meshes them again.
    remesh_lost: Vec<ChunkPos>,
    /// Chunks the pool was asked for and hasn't answered.
    pooled: usize,
    generating: FastSet<ChunkPos>,
    meshing: FastSet<ChunkPos>,
    meshed: FastSet<ChunkPos>,
    /// Chunks within this distance (in chunks, per axis) are meshed and drawn.
    radius: i32,
    /// Biome blend radius for meshing, in columns.
    blend: i32,
    /// Smooth Lighting, and Fast graphics' solid leaves.
    smooth: bool,
    fast_leaves: bool,
    /// Offsets within `radius + 1`, nearest first.
    offsets: Vec<(i32, i32)>,
    max_in_flight: usize,
    /// Bumped on every edit so stale mesh jobs can be recognized.
    revisions: FastMap<ChunkPos, u32>,
    /// Chunks changed since they were last saved (every changed chunk when
    /// there's no store). They're kept in memory when unloaded, since
    /// loading or regenerating them would lose the changes.
    unsaved: FastSet<ChunkPos>,
    unloaded_edits: FastMap<ChunkPos, Arc<Chunk>>,
    /// Chunks `/forceload` keeps loaded.
    forced: std::collections::HashSet<ChunkPos>,
    /// Meshes rebuilt by edits, handed out by the next `update`.
    remeshed: Vec<(ChunkPos, Mesh)>,
    /// Drawn chunks whose light changed, waiting for a background remesh.
    relight: FastSet<ChunkPos>,
    /// When each drawn chunk was last sent to be meshed, so a chunk whose
    /// blocks keep changing (flowing water) isn't remeshed every tick.
    last_mesh: FastMap<ChunkPos, Instant>,
    /// Light of every drawn chunk.
    lights: FastMap<ChunkPos, ChunkLight>,
    /// Time the workers spent, for `--perf-test`.
    stats: Arc<WorkStats>,
    /// Chunks `load_now` brought in, reported by the next `update`.
    loaded_now: Vec<ChunkPos>,
    /// Chunks are meshed for drawing; a server's are only lit.
    draws: bool,
    /// A server's record of what changed since it last told its clients:
    /// block edits (and whether they were a player's, to remesh at once),
    /// and chunks whose block entities changed, to send again.
    edits: Option<Vec<(IVec3, BlockState, bool)>>,
    rewritten: FastSet<ChunkPos>,
    /// Chunks the server dropped, reported by the next `update`.
    forgotten: Vec<ChunkPos>,
}

/// Offsets within `radius + 1` chunks (one ring more is generated so the
/// border can be meshed), nearest first.
fn offsets(radius: i32) -> Vec<(i32, i32)> {
    let reach = radius + 1;
    let mut offsets: Vec<(i32, i32)> = (-reach..=reach)
        .flat_map(|dz| (-reach..=reach).map(move |dx| (dx, dz)))
        .collect();
    offsets.sort_by_key(|&(dx, dz)| dx * dx + dz * dz);
    offsets
}

/// The chunk holding block `at` and its position there, if `at` is inside
/// the world's height.
/// A count of jobs and their total time.
#[derive(Debug, Default)]
pub struct JobTimes {
    count: std::sync::atomic::AtomicU64,
    nanos: std::sync::atomic::AtomicU64,
}

impl JobTimes {
    fn record(&self, took: std::time::Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        self.count.fetch_add(1, Relaxed);
        self.nanos.fetch_add(took.as_nanos() as u64, Relaxed);
    }

    /// Jobs done and their average time in milliseconds.
    pub fn summary(&self) -> (u64, f64) {
        use std::sync::atomic::Ordering::Relaxed;
        let count = self.count.load(Relaxed);
        let nanos = self.nanos.load(Relaxed);
        let average = if count == 0 {
            0.0
        } else {
            nanos as f64 / count as f64 / 1e6
        };
        (count, average)
    }
}

/// Time the chunk workers spent, by kind of job.
#[derive(Debug, Default)]
pub struct WorkStats {
    pub generated: JobTimes,
    pub meshed: JobTimes,
}

fn local_pos(at: IVec3) -> Option<(ChunkPos, LocalPos)> {
    if !super::chunk::in_height(at.y) {
        return None;
    }
    let size = CHUNK_SIZE as i32;
    let local = [at.x.rem_euclid(size), at.y, at.z.rem_euclid(size)].map(|v| v as i16);
    Some((ChunkPos::of_block(at.x, at.z), local))
}

/// The least time between two background remeshes of one drawn chunk.
const REMESH_EVERY: Duration = Duration::from_millis(500);

/// Farthest a light change reaches (a level-15 source fades out after 14 blocks).
const LIGHT_REACH: i32 = 14;

/// Finished jobs collected per frame, so a burst can't stall one frame.
const MAX_RESULTS_PER_FRAME: usize = 64;

impl ChunkManager {
    /// The Nether's generator, in the Nether.
    pub fn nether(&self) -> Option<&Nether> {
        match &*self.source {
            ChunkSource::Nether(nether) => Some(nether),
            _ => None,
        }
    }

    /// The End's generator, in the End.
    pub fn end(&self) -> Option<&End> {
        match &*self.source {
            ChunkSource::End(end) => Some(end),
            _ => None,
        }
    }

    /// The generator, for a generated world.
    pub fn terrain(&self) -> Option<&crate::world::worldgen::terrain::Terrain> {
        match &*self.source {
            ChunkSource::Terrain(terrain) => Some(terrain),
            _ => None,
        }
    }

    /// Starts `workers` threads. Chunks are generated one ring beyond
    /// `radius` so border chunks can be meshed against their neighbors.
    pub fn new(source: ChunkSource, models: Arc<BlockModels>, radius: i32, workers: usize) -> Self {
        Self::start(source, None, models, radius, workers)
    }

    /// Like `new`, but saved chunks come from `store`, and `save` writes there.
    pub fn with_store(
        source: ChunkSource,
        store: RegionStore,
        models: Arc<BlockModels>,
        radius: i32,
        workers: usize,
    ) -> Self {
        Self::start(source, Some(store), models, radius, workers)
    }

    fn start(
        source: ChunkSource,
        store: Option<RegionStore>,
        models: Arc<BlockModels>,
        radius: i32,
        workers: usize,
    ) -> Self {
        let source = Arc::new(source);
        let store = store.map(Arc::new);
        let (job_tx, job_rx) = crossbeam_channel::unbounded::<Job>();
        let (done_tx, done_rx) = crossbeam_channel::unbounded();
        let stats = Arc::new(WorkStats::default());
        let workers = (0..workers.max(1))
            .filter_map(|i| {
                #[cfg(test)]
                if tests::NO_THREADS.with(|f| f.get()) {
                    return None;
                }
                let (jobs, done, source, store) = (
                    job_rx.clone(),
                    done_tx.clone(),
                    source.clone(),
                    store.clone(),
                );
                let stats = stats.clone();
                crate::platform::task::spawn(format!("chunk-worker-{i}"), move || {
                    for job in jobs {
                        let result = run_job(job, &source, store.as_deref(), &stats);
                        if done.send(result).is_err() {
                            break;
                        }
                    }
                })
                .ok()
            })
            .collect::<Vec<_>>();
        // No threads (the browser build before its workers): the jobs run
        // on the calling thread, a little each `update` ("single thread mode").
        let inline = workers.is_empty().then(|| Inline {
            jobs: job_rx.clone(),
            done: done_tx.clone(),
        });

        let offsets = offsets(radius);
        let mut manager = Self {
            world: World::default(),
            source,
            store,
            models,
            jobs: Some(job_tx),
            done: done_rx,
            max_in_flight: if inline.is_some() {
                INLINE_IN_FLIGHT
            } else {
                workers.len() * 2
            },
            workers,
            inline,
            pool: None,
            mesh_pool: None,
            mesh_generation: 1,
            remesh_lost: Vec::new(),
            pooled: 0,
            generating: FastSet::default(),
            meshing: FastSet::default(),
            meshed: FastSet::default(),
            radius,
            blend: config::BIOME_BLEND,
            smooth: true,
            fast_leaves: false,
            offsets,
            revisions: FastMap::default(),
            unsaved: FastSet::default(),
            unloaded_edits: FastMap::default(),
            forced: std::collections::HashSet::new(),
            remeshed: Vec::new(),
            relight: FastSet::default(),
            last_mesh: FastMap::default(),
            lights: FastMap::default(),
            stats,
            loaded_now: Vec::new(),
            draws: true,
            edits: None,
            rewritten: FastSet::default(),
            forgotten: Vec::new(),
        };
        // No threads here: the browser's generator workers take the generating.
        // A client's chunks come from the server (which owns the pool, in its
        // own worker on the web), so it asks for none.
        if manager.inline.is_some()
            && !matches!(*manager.source, ChunkSource::Remote)
            && let Some(pool) = crate::platform::task::gen_pool()
        {
            manager.set_gen_pool(pool);
        }
        // Lighting and meshing too, where the browser has workers for it: a
        // manager that draws (a server only lights, in its own worker).
        if manager.inline.is_some()
            && manager.draws
            && let Some(pool) = crate::platform::task::mesh_pool()
        {
            manager.set_mesh_pool(pool);
        }
        manager
    }

    /// How long the worker threads have spent generating and meshing.
    pub fn work_stats(&self) -> &WorkStats {
        &self.stats
    }

    pub fn world(&self) -> &World {
        &self.world
    }

    pub fn seed(&self) -> Option<u64> {
        self.source.seed()
    }

    fn in_flight(&self) -> usize {
        self.generating.len() + self.meshing.len()
    }

    /// Whether every chunk within the draw radius of `center` is loaded
    /// and meshed with nothing left to do (for `--shot`).
    pub fn settled(&self, center: ChunkPos) -> bool {
        self.in_flight() == 0
            && self.remeshed.is_empty()
            && self.relight.is_empty()
            && self
                .offsets
                .iter()
                .filter(|(dx, dz)| dx.abs().max(dz.abs()) <= self.radius)
                .all(|&(dx, dz)| self.meshed.contains(&center.offset(dx, dz)))
    }

    /// Chebyshev distance in chunks.
    fn distance(a: ChunkPos, b: ChunkPos) -> i32 {
        (a.x - b.x).abs().max((a.z - b.z).abs())
    }

    /// Collects finished work, unloads far chunks and queues new jobs around `center`.
    pub fn update(&mut self, center: ChunkPos) -> Changes {
        self.update_around(&[center])
    }

    /// `update` around several centers at once (a server's players): a
    /// chunk is kept while it's near any of them.
    /// Keeps these chunks loaded wherever the players are (`/forceload`).
    pub fn set_forced(&mut self, chunks: impl IntoIterator<Item = ChunkPos>) {
        self.forced = chunks.into_iter().collect();
    }

    pub fn update_around(&mut self, centers: &[ChunkPos]) -> Changes {
        let forced = self.forced.clone();
        let near = |pos: ChunkPos| {
            if forced.contains(&pos) {
                return 0;
            }
            centers
                .iter()
                .map(|&center| Self::distance(pos, center))
                .min()
                .unwrap_or(i32::MAX)
        };
        for pos in std::mem::take(&mut self.remesh_lost) {
            self.meshing.remove(&pos);
        }
        let mut changes = Changes {
            meshes: std::mem::take(&mut self.remeshed),
            unloaded: std::mem::take(&mut self.forgotten),
            loaded: std::mem::take(&mut self.loaded_now),
        };
        let remote = matches!(*self.source, ChunkSource::Remote);
        self.run_inline();

        for _ in 0..MAX_RESULTS_PER_FRAME {
            match self.done.try_recv() {
                Ok(Done::Generated(chunk)) => {
                    self.generating.remove(&chunk.pos);
                    // A chunk loaded on the spot (`load_now`) may beat its job.
                    if self.world.get(chunk.pos).is_none() && near(chunk.pos) <= self.radius + 1 {
                        changes.loaded.push(chunk.pos);
                        self.world.insert(*chunk);
                    }
                }
                Ok(Done::Meshed(pos, mesh, light, revision)) => {
                    self.meshing.remove(&pos);
                    // An edit since the job started makes it stale; it's requeued.
                    if self.world.get(pos).is_some() && revision == self.revision(pos) {
                        self.meshed.insert(pos);
                        self.relight.remove(&pos);
                        self.lights.insert(pos, light);
                        changes.meshes.push((pos, mesh));
                    }
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }

        // Keep one extra ring loaded so walking back and forth across a
        // border doesn't regenerate chunks.
        let keep = self.radius + 2;
        let far: Vec<ChunkPos> = self
            .world
            .positions()
            .filter(|&pos| !remote && near(pos) > keep)
            .collect();
        for pos in far {
            if let Some(chunk) = self.world.remove(pos)
                && self.unsaved.contains(&pos)
            {
                self.unloaded_edits.insert(pos, chunk);
            }
            if self.meshed.remove(&pos) {
                changes.unloaded.push(pos);
            }
            self.relight.remove(&pos);
            self.lights.remove(&pos);
        }
        // Meshes outside the draw radius go too (their chunk stays loaded).
        let hidden: Vec<ChunkPos> = self
            .meshed
            .iter()
            .copied()
            .filter(|&pos| near(pos) > self.radius)
            .collect();
        for pos in hidden {
            self.meshed.remove(&pos);
            self.relight.remove(&pos);
            self.lights.remove(&pos);
            changes.unloaded.push(pos);
        }

        let Some(jobs) = self.jobs.clone() else {
            return changes;
        };
        // Forced chunks load whatever else is going on.
        if !remote {
            for pos in self.forced.clone() {
                if self.world.get(pos).is_none() {
                    if let Some(chunk) = self.unloaded_edits.remove(&pos) {
                        changes.loaded.push(pos);
                        self.world.insert_shared(chunk);
                    } else if self.generating.insert(pos) {
                        let _ = jobs.send(Job::Generate(pos));
                    }
                }
            }
        }
        // The nearest first, taking each player's ring in turn.
        let offsets = self.offsets.clone();
        let jobs_for = offsets
            .iter()
            .flat_map(|&(dx, dz)| centers.iter().map(move |&center| (center, dx, dz)));
        for (center, dx, dz) in jobs_for {
            if self.in_flight() >= self.max_in_flight {
                break;
            }
            let pos = center.offset(dx, dz);
            if self.world.get(pos).is_none() {
                if remote {
                    // The server sends it when it's ready.
                } else if let Some(chunk) = self.unloaded_edits.remove(&pos) {
                    changes.loaded.push(pos);
                    self.world.insert_shared(chunk);
                } else if self.generating.insert(pos) {
                    let _ = jobs.send(Job::Generate(pos));
                }
            } else if dx.abs().max(dz.abs()) <= self.radius
                && (!self.meshed.contains(&pos) || self.relight.contains(&pos))
                && !self.meshing.contains(&pos)
                && !self.too_soon_to_remesh(pos)
                && self.neighbors_loaded(pos)
                && let Some(mut area) = self.world.area(pos)
            {
                if self.last_mesh.len() > 4096 {
                    self.last_mesh.clear();
                }
                self.last_mesh.insert(pos, Instant::now());
                area.blend = self.blend;
                area.smooth = self.smooth;
                area.fast_leaves = self.fast_leaves;
                self.meshing.insert(pos);
                let _ = jobs.send(Job::Mesh(
                    pos,
                    area,
                    self.revision(pos),
                    self.models.clone(),
                    self.draws,
                ));
            }
        }
        changes
    }

    /// Whether a drawn chunk was meshed so recently that a change the world
    /// made on its own (fluids, fire) can wait: at most one such remesh
    /// every `REMESH_EVERY`.
    fn too_soon_to_remesh(&self, pos: ChunkPos) -> bool {
        self.meshed.contains(&pos)
            && self
                .last_mesh
                .get(&pos)
                .is_some_and(|at| at.elapsed() < REMESH_EVERY)
    }

    /// Meshes with new block models from now on (after the resource packs
    /// change), remeshing every drawn chunk in the background. Old meshes
    /// stay up until their replacements arrive.
    pub fn set_models(&mut self, models: Arc<BlockModels>) {
        self.models = models;
        self.mesh_generation += 1;
        self.send_models();
        for &pos in &self.meshed {
            *self.revisions.entry(pos).or_default() += 1;
            self.relight.insert(pos);
        }
    }

    fn revision(&self, pos: ChunkPos) -> u32 {
        self.revisions.get(&pos).copied().unwrap_or(0)
    }

    /// Changes the biome blend radius, remeshing every drawn chunk in the
    /// background if it changed.
    pub fn set_blend(&mut self, blend: i32) {
        if blend != self.blend {
            self.blend = blend;
            for &pos in &self.meshed {
                *self.revisions.entry(pos).or_default() += 1;
                self.relight.insert(pos);
            }
        }
    }

    /// Changes Smooth Lighting and whether leaves are solid, remeshing
    /// every drawn chunk if either changed.
    pub fn set_look(&mut self, smooth: bool, fast_leaves: bool) {
        if (smooth, fast_leaves) != (self.smooth, self.fast_leaves) {
            (self.smooth, self.fast_leaves) = (smooth, fast_leaves);
            for &pos in &self.meshed {
                *self.revisions.entry(pos).or_default() += 1;
                self.relight.insert(pos);
            }
        }
    }

    pub fn models(&self) -> &Arc<BlockModels> {
        &self.models
    }

    pub fn blend(&self) -> i32 {
        self.blend
    }

    /// Loads (or generates) the chunk at `pos` right away on this thread,
    /// for places that need it this tick: where a portal leads.
    pub fn load_now(&mut self, pos: ChunkPos) {
        if self.world.get(pos).is_some() {
            return;
        }
        if let Some(chunk) = self.unloaded_edits.remove(&pos) {
            self.world.insert_shared(chunk);
        } else {
            let chunk = self.source.load_or_generate(self.store.as_deref(), pos);
            self.world.insert(chunk);
        }
        self.loaded_now.push(pos);
    }

    /// Drops every chunk, keeping the changed ones in memory until they're
    /// saved: for a dimension the player has left.
    pub fn unload_all(&mut self) {
        let loaded: Vec<ChunkPos> = self.world.positions().collect();
        for pos in loaded {
            if let Some(chunk) = self.world.remove(pos)
                && self.unsaved.contains(&pos)
            {
                self.unloaded_edits.insert(pos, chunk);
            }
        }
        self.meshed.clear();
        self.relight.clear();
        self.lights.clear();
        self.remeshed.clear();
        self.loaded_now.clear();
    }

    /// Whether the chunks within `reach` of `center` are loaded and drawn.
    pub fn ready_around(&self, center: ChunkPos, reach: i32) -> bool {
        (-reach..=reach)
            .all(|dz| (-reach..=reach).all(|dx| self.meshed.contains(&center.offset(dx, dz))))
    }

    /// Chunks drawn in each direction.
    pub fn radius(&self) -> i32 {
        self.radius
    }

    /// Changes the render distance; chunks beyond it are dropped by the
    /// next `update` and new ones loaded.
    pub fn set_radius(&mut self, radius: i32) {
        self.radius = radius;
        self.offsets = offsets(radius);
    }

    /// (sky, block) light at a world position, if its chunk is drawn.
    pub fn light_at(&self, x: i32, y: i32, z: i32) -> Option<(u8, u8)> {
        let size = CHUNK_SIZE as i32;
        let light = self.lights.get(&ChunkPos::of_block(x, z))?;
        Some(light.get(x.rem_euclid(size), y, z.rem_euclid(size)))
    }

    /// Applies block edits in loaded chunks (others are skipped). Each
    /// touched chunk, plus the neighbor across any border an edit sits on,
    /// is remeshed now; chunks only within light range are relit soon after.
    pub fn set_blocks(&mut self, edits: &[(IVec3, BlockState)]) {
        self.apply_edits(edits, true);
    }

    /// Like `set_blocks`, but the touched chunks are remeshed on the worker
    /// threads too, a frame or two later: for changes the world makes on
    /// its own (flowing fluids, fire), which can touch many chunks a tick.
    pub fn set_blocks_later(&mut self, edits: &[(IVec3, BlockState)]) {
        self.apply_edits(edits, false);
    }

    /// Sets the biome of block columns `(x, z)` in loaded chunks (`/fillbiome`)
    /// and remeshes them for the new tint; returns how many changed. A
    /// client keeps the biomes its chunks arrived with until they reload.
    pub fn set_biomes(&mut self, columns: &[((i32, i32), crate::world::biome::Biome)]) -> usize {
        let size = CHUNK_SIZE as i32;
        let mut changed = 0;
        let mut touched: FastSet<ChunkPos> = FastSet::default();
        for &((x, z), biome) in columns {
            let pos = ChunkPos::of_block(x, z);
            let Some(chunk) = self.world.get_mut(pos) else {
                continue;
            };
            let (lx, lz) = (x.rem_euclid(size) as usize, z.rem_euclid(size) as usize);
            if chunk.biome(lx, lz) != biome {
                chunk.set_biome(lx, lz, biome);
                changed += 1;
                touched.insert(pos);
            }
        }
        let mut remesh = Vec::new();
        for pos in touched {
            if !matches!(*self.source, ChunkSource::Remote) {
                self.unsaved.insert(pos);
            }
            if let Some(chunk) = self.world.get(pos) {
                let at = IVec3::new(pos.x * size, 0, pos.z * size);
                remesh.push((at, chunk.get(0, 0, 0)));
            }
        }
        self.apply_edits(&remesh, true);
        changed
    }

    fn apply_edits(&mut self, edits: &[(IVec3, BlockState)], remesh_now: bool) {
        let size = CHUNK_SIZE as i32;
        let mut touched = FastSet::default();
        let mut lit = FastSet::default();
        for &(at, block) in edits {
            if !crate::world::chunk::in_height(at.y) {
                continue;
            }
            let pos = ChunkPos::of_block(at.x, at.z);
            let Some(chunk) = self.world.get_mut(pos) else {
                continue;
            };
            let (x, z) = (at.x.rem_euclid(size), at.z.rem_euclid(size));
            chunk.set(x as usize, at.y, z as usize, block);
            if !matches!(*self.source, ChunkSource::Remote) {
                self.unsaved.insert(pos);
            }
            if let Some(log) = self.edits.as_mut() {
                log.push((at, block, remesh_now));
            }
            touched.insert(pos);
            let low = ChunkPos::of_block(at.x - LIGHT_REACH, at.z - LIGHT_REACH);
            let high = ChunkPos::of_block(at.x + LIGHT_REACH, at.z + LIGHT_REACH);
            for cz in low.z..=high.z {
                for cx in low.x..=high.x {
                    lit.insert(ChunkPos::new(cx, cz));
                }
            }
            for (edge, dx, dz) in [
                (x == 0, -1, 0),
                (x == size - 1, 1, 0),
                (z == 0, 0, -1),
                (z == size - 1, 0, 1),
            ] {
                if edge {
                    touched.insert(pos.offset(dx, dz));
                }
            }
        }
        for &pos in &touched {
            *self.revisions.entry(pos).or_default() += 1;
            if !remesh_now {
                if self.meshed.contains(&pos) {
                    self.relight.insert(pos);
                }
                continue;
            }
            // Chunks not drawn yet get meshed by `update` as usual.
            if self.meshed.contains(&pos)
                && let Some(mut area) = self.world.area(pos)
            {
                area.blend = self.blend;
                area.smooth = self.smooth;
                area.fast_leaves = self.fast_leaves;
                let light = light_chunk(&self.models, &area);
                if self.draws {
                    self.remeshed
                        .push((pos, mesh_chunk(&self.models, &area, &light)));
                }
                self.lights.insert(pos, light);
                self.relight.remove(&pos);
            }
        }
        for pos in lit.difference(&touched) {
            *self.revisions.entry(*pos).or_default() += 1;
            if self.meshed.contains(pos) {
                self.relight.insert(*pos);
            }
        }
    }

    /// Takes the blocks of loaded chunk `pos` waiting to be joined to their
    /// neighbors (`Chunk::post_process`); the chunk is saved without them.
    pub fn take_post_process(&mut self, pos: ChunkPos) -> Vec<LocalPos> {
        let Some(chunk) = self.world.get_mut(pos) else {
            return Vec::new();
        };
        let list = std::mem::take(&mut chunk.post_process);
        if !list.is_empty() {
            self.unsaved.insert(pos);
        }
        list
    }

    /// Makes this a server's chunks: lit but never meshed, with every edit
    /// recorded for `take_edits`.
    pub fn serve(&mut self) {
        self.draws = false;
        self.edits = Some(Vec::new());
    }

    /// Whether this is a server's (`serve`).
    pub fn serves(&self) -> bool {
        self.edits.is_some()
    }

    /// A server's edits since the last call, and the chunks whose block
    /// entities changed.
    pub fn take_edits(&mut self) -> (Vec<(IVec3, BlockState, bool)>, Vec<ChunkPos>) {
        let edits = self.edits.as_mut().map(std::mem::take).unwrap_or_default();
        let rewritten = self.rewritten.drain().collect();
        (edits, rewritten)
    }

    /// A chunk from the server, new or sent again (a client's world); it's
    /// meshed once its neighbors are here, or remeshed soon.
    pub fn receive(&mut self, chunk: Arc<Chunk>) {
        let pos = chunk.pos;
        let fresh = self.world.get(pos).is_none();
        self.world.insert_shared(chunk);
        *self.revisions.entry(pos).or_default() += 1;
        if fresh {
            self.loaded_now.push(pos);
        } else if self.meshed.contains(&pos) {
            self.relight.insert(pos);
        }
    }

    /// Drops a chunk the server took out of view.
    pub fn forget(&mut self, pos: ChunkPos) {
        self.world.remove(pos);
        self.relight.remove(&pos);
        self.lights.remove(&pos);
        if self.meshed.remove(&pos) {
            self.forgotten.push(pos);
        }
    }

    /// Whether the chunk at `pos` and the eight around it are loaded.
    pub fn loaded_around(&self, pos: ChunkPos) -> bool {
        (-1..=1).all(|dz| (-1..=1).all(|dx| self.world.get(pos.offset(dx, dz)).is_some()))
    }

    /// The block entity at `at`, if its chunk is loaded and it has one.
    pub fn block_entity(&self, at: IVec3) -> Option<&BlockEntity> {
        let (pos, local) = local_pos(at)?;
        self.world.get(pos)?.block_entity(local)
    }

    /// The block entity at `at` for changing; its chunk will be saved.
    pub fn block_entity_mut(&mut self, at: IVec3) -> Option<&mut BlockEntity> {
        let (pos, local) = local_pos(at)?;
        let chunk = self.world.get_mut(pos)?;
        chunk.block_entity(local)?;
        self.unsaved.insert(pos);
        if self.edits.is_some() {
            self.rewritten.insert(pos);
        }
        chunk.block_entity_mut(local)
    }

    /// Puts or removes the block entity at `at` in a loaded chunk, returning
    /// the one there before.
    pub fn set_block_entity(
        &mut self,
        at: IVec3,
        entity: Option<BlockEntity>,
    ) -> Option<BlockEntity> {
        let (pos, local) = local_pos(at)?;
        let chunk = self.world.get_mut(pos)?;
        self.unsaved.insert(pos);
        if self.edits.is_some() {
            self.rewritten.insert(pos);
        }
        chunk.set_block_entity(local, entity)
    }

    /// Writes every chunk changed since the last save to the store, and
    /// returns how many there were. Without a store this does nothing.
    pub fn save(&mut self) -> Result<usize, SaveError> {
        let Some(store) = &self.store else {
            return Ok(0);
        };
        let chunks: Vec<&Chunk> = self
            .unsaved
            .iter()
            .filter_map(|pos| {
                let chunk = self.world.get(*pos).or(self.unloaded_edits.get(pos))?;
                Some(&**chunk)
            })
            .collect();
        let count = chunks.len();
        store.save(chunks)?;
        // Saved chunks that aren't loaded will be read back from the store.
        for pos in self.unsaved.drain() {
            self.unloaded_edits.remove(&pos);
        }
        Ok(count)
    }

    /// Generates new chunks in `pool` (generator workers) instead of on
    /// this thread; meshing and everything else stays as it was. Only for a
    /// manager with no worker threads of its own (single thread mode); the
    /// browser's worker pool starts it.
    pub fn set_gen_pool(&mut self, pool: Box<dyn super::offload::GenPool>) {
        if self.inline.is_some() && self.source.gen_spec().is_some() {
            self.max_in_flight = INLINE_IN_FLIGHT.max(pool.capacity() * 2);
            self.pool = Some(pool);
        }
    }

    /// Lights and meshes chunks in `pool` (mesher workers) instead of on
    /// this thread. Only for a manager with no worker threads of its own.
    pub fn set_mesh_pool(&mut self, pool: Box<dyn super::offload::MeshPool>) {
        if self.inline.is_some() {
            self.max_in_flight = self.max_in_flight.max(pool.capacity() * 2);
            self.mesh_pool = Some(pool);
            self.send_models();
        }
    }

    /// Gives the mesher workers the current block models.
    fn send_models(&mut self) {
        if let Some(pool) = &mut self.mesh_pool {
            pool.set_models(self.mesh_generation, Arc::new(self.models.to_bytes()));
        }
    }

    /// Single thread mode: runs queued jobs until the budget is spent (at
    /// least one, so work always advances), and collects what the generator
    /// pool has finished.
    fn run_inline(&mut self) {
        let Some(inline) = &self.inline else {
            return;
        };
        let started = crate::platform::time::Instant::now();
        while let Ok(job) = inline.jobs.try_recv() {
            let result = match (&mut self.pool, job) {
                (Some(pool), Job::Generate(pos)) => {
                    // A saved chunk is read here; a new one goes to a worker.
                    match self.store.as_deref().map(|s| s.load(pos)) {
                        Some(Ok(Some(_))) | Some(Err(_)) => run_job(
                            Job::Generate(pos),
                            &self.source,
                            self.store.as_deref(),
                            &self.stats,
                        ),
                        _ => {
                            if let Some((kind, seed)) = self.source.gen_spec() {
                                pool.submit(super::offload::GenRequest { kind, seed, pos });
                                self.pooled += 1;
                            }
                            continue;
                        }
                    }
                }
                (_, Job::Mesh(pos, area, revision, _, draws)) if self.mesh_pool.is_some() => {
                    if let Some(pool) = &mut self.mesh_pool {
                        pool.submit(super::offload::MeshSubmit {
                            pos,
                            revision,
                            generation: self.mesh_generation,
                            draws,
                            area: area.to_bytes(),
                        });
                        self.pooled += 1;
                    }
                    if started.elapsed() >= INLINE_BUDGET {
                        break;
                    }
                    continue;
                }
                (_, job) => run_job(job, &self.source, self.store.as_deref(), &self.stats),
            };
            if inline.done.send(result).is_err() {
                break;
            }
            if started.elapsed() >= INLINE_BUDGET {
                break;
            }
        }
        if let Some(pool) = &mut self.mesh_pool {
            let mut finished = Vec::new();
            pool.poll(&mut finished);
            for done in finished {
                self.pooled = self.pooled.saturating_sub(1);
                let (Some(mesh), Some(light)) = (
                    super::mesh::Mesh::from_bytes(&done.mesh),
                    super::light::ChunkLight::from_bytes(&done.light),
                ) else {
                    error!("a mesher worker's chunk {:?} is unreadable", done.pos);
                    // Mesh it again later: it is no longer in flight.
                    self.remesh_lost.push(done.pos);
                    continue;
                };
                if inline
                    .done
                    .send(Done::Meshed(done.pos, mesh, light, done.revision))
                    .is_err()
                {
                    break;
                }
            }
        }
        if let Some(pool) = &mut self.pool {
            let mut finished = Vec::new();
            pool.poll(&mut finished);
            for (pos, bytes) in finished {
                self.pooled = self.pooled.saturating_sub(1);
                let chunk = match super::offload::decode(&bytes) {
                    Ok(chunk) => chunk,
                    Err(err) => {
                        error!(
                            "a generator worker's chunk {pos:?} is unreadable ({err}); generating it here"
                        );
                        self.source.generate(pos)
                    }
                };
                if inline.done.send(Done::Generated(Box::new(chunk))).is_err() {
                    break;
                }
            }
        }
    }

    fn neighbors_loaded(&self, pos: ChunkPos) -> bool {
        (-1..=1).all(|dz| (-1..=1).all(|dx| self.world.get(pos.offset(dx, dz)).is_some()))
    }
}

/// What single thread mode needs to run jobs itself.
struct Inline {
    jobs: Receiver<Job>,
    done: Sender<Done>,
}

/// Single thread mode: how long one `update` may spend on jobs (a starting
/// value, measured in M73), and how many may be queued.
const INLINE_BUDGET: Duration = Duration::from_millis(4);
const INLINE_IN_FLIGHT: usize = 8;

/// Generates or meshes one chunk.
fn run_job(job: Job, source: &ChunkSource, store: Option<&RegionStore>, stats: &WorkStats) -> Done {
    let started = Instant::now();
    match job {
        Job::Generate(pos) => {
            let chunk = source.load_or_generate(store, pos);
            stats.generated.record(started.elapsed());
            Done::Generated(Box::new(chunk))
        }
        Job::Mesh(pos, area, revision, models, draws) => {
            let light = light_chunk(&models, &area);
            let mesh = if draws {
                mesh_chunk(&models, &area, &light)
            } else {
                Mesh::default()
            };
            stats.meshed.record(started.elapsed());
            Done::Meshed(pos, mesh, light, revision)
        }
    }
}

impl Drop for ChunkManager {
    fn drop(&mut self) {
        // Closing the job channel ends each worker's loop.
        self.jobs = None;
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::blocks;
    use crate::world::{biome::BiomeColors, save::TempDir};
    use std::{
        collections::HashSet,
        time::{Duration, Instant},
    };

    thread_local! {
        /// Makes the next managers start without threads (single thread mode).
        pub(super) static NO_THREADS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn single_thread_mode_loads_and_meshes_the_same_chunks_without_workers() {
        NO_THREADS.with(|f| f.set(true));
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 2, 3);
        NO_THREADS.with(|f| f.set(false));
        assert!(manager.workers.is_empty() && manager.inline.is_some());
        let center = ChunkPos::new(0, 0);
        run_until(&mut manager, center, |m, _| m.settled(center));
        assert!(manager.world().get(center).is_some());
        assert!(manager.settled(center));
    }

    /// A mesher pool that runs the worker's code on the spot (what the
    /// browser's mesher workers do on other threads).
    #[derive(Default)]
    struct LocalMeshers {
        worker: super::super::offload::MeshWorker,
        finished: Vec<super::super::offload::MeshDone>,
        models_sent: usize,
    }

    impl super::super::offload::MeshPool for LocalMeshers {
        fn set_models(&mut self, generation: u32, models: Arc<Vec<u8>>) {
            assert!(self.worker.set_models(generation, &models));
            self.models_sent += 1;
        }

        fn submit(&mut self, job: super::super::offload::MeshSubmit) {
            let (mesh, light) = self
                .worker
                .handle(job.generation, job.draws, &job.area)
                .expect("a job");
            self.finished.push(super::super::offload::MeshDone {
                pos: job.pos,
                revision: job.revision,
                mesh,
                light,
            });
        }

        fn poll(&mut self, out: &mut Vec<super::super::offload::MeshDone>) {
            out.append(&mut self.finished);
        }

        fn capacity(&self) -> usize {
            2
        }
    }

    /// Single thread mode with mesher workers draws exactly what it draws
    /// without them, and new block models reach the workers.
    #[test]
    fn a_mesher_pool_gives_the_same_meshes_as_meshing_inline() {
        let run = |pool: bool| {
            NO_THREADS.with(|f| f.set(true));
            let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 2, 3);
            NO_THREADS.with(|f| f.set(false));
            if pool {
                manager.set_mesh_pool(Box::new(LocalMeshers::default()));
            }
            let center = ChunkPos::new(0, 0);
            let mut meshes = std::collections::BTreeMap::new();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !(manager.settled(center) && manager.in_flight() == 0) {
                assert!(Instant::now() < deadline, "chunks never finished loading");
                for (pos, mesh) in manager.update(center).meshes {
                    meshes.insert((pos.x, pos.z), mesh.to_bytes());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if pool {
                manager.set_models(models());
                let after = manager.mesh_generation;
                assert!(after > 1, "set_models counts a new generation");
            }
            meshes
        };
        let (inline, pooled) = (run(false), run(true));
        assert!(!inline.is_empty());
        assert_eq!(inline, pooled);
    }

    fn models() -> Arc<BlockModels> {
        let registry = crate::world::block::registry();
        Arc::new(BlockModels::new(
            registry,
            |_| Some([0.0; 4]),
            [0.0; 4],
            BiomeColors::uniform(),
        ))
    }

    /// Calls `update` until `done` says so, collecting every change.
    fn run_until(
        manager: &mut ChunkManager,
        center: ChunkPos,
        done: impl Fn(&ChunkManager, &[ChunkPos]) -> bool,
    ) -> (Vec<ChunkPos>, Vec<ChunkPos>) {
        let (mut meshed, mut unloaded) = (Vec::new(), Vec::new());
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(manager, &meshed) {
            assert!(Instant::now() < deadline, "chunks never finished loading");
            let changes = manager.update(center);
            meshed.extend(changes.meshes.into_iter().map(|(pos, _)| pos));
            unloaded.extend(changes.unloaded);
            std::thread::sleep(Duration::from_millis(1));
        }
        (meshed, unloaded)
    }

    #[test]
    fn chunks_load_around_every_center_and_stay_while_any_is_near() {
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 1, 2);
        manager.serve();
        let (a, b) = (ChunkPos::new(0, 0), ChunkPos::new(40, -40));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !(manager.world().get(a).is_some()
            && manager.world().get(b.offset(1, 1)).is_some()
            && manager.in_flight() == 0)
        {
            assert!(Instant::now() < deadline, "never loaded");
            manager.update_around(&[a, b]);
            std::thread::sleep(Duration::from_millis(1));
        }
        // With only one center left, the other's chunks go.
        manager.update_around(&[a]);
        assert!(manager.world().get(a).is_some());
        assert!(manager.world().get(b).is_none());
    }

    #[test]
    fn a_servers_chunks_are_lit_not_meshed_and_its_edits_are_recorded() {
        let mut server = ChunkManager::new(ChunkSource::Flat, models(), 1, 2);
        server.serve();
        let center = ChunkPos::new(0, 0);
        let (meshed, _) = run_until(&mut server, center, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        assert_eq!(meshed.len(), 9);
        assert!(server.light_at(0, 64, 0).is_some(), "lit");
        let changes = server.update(center);
        assert!(changes.meshes.iter().all(|(_, mesh)| mesh.is_empty()));
        let stone = BlockState::of(blocks::STONE);
        server.set_blocks(&[(IVec3::new(1, 64, 1), stone)]);
        server.set_blocks_later(&[(IVec3::new(2, 64, 2), stone)]);
        assert!(
            server.update(center).meshes.is_empty(),
            "no mesh for an edit"
        );
        let (edits, rewritten) = server.take_edits();
        assert_eq!(
            edits,
            [
                (IVec3::new(1, 64, 1), stone, true),
                (IVec3::new(2, 64, 2), stone, false)
            ]
        );
        assert!(rewritten.is_empty());
        assert!(server.take_edits().0.is_empty(), "taken once");
    }

    #[test]
    fn a_clients_chunks_come_from_the_server_and_go_when_it_says() {
        let mut source = ChunkManager::new(ChunkSource::Flat, models(), 1, 2);
        let center = ChunkPos::new(0, 0);
        run_until(&mut source, center, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        let mut client = ChunkManager::new(ChunkSource::Remote, models(), 1, 2);
        // Nothing is generated: it waits for chunks.
        for _ in 0..20 {
            assert!(client.update(center).meshes.is_empty());
        }
        for dz in -2..=2 {
            for dx in -2..=2 {
                if let Some(chunk) = source.world().get(center.offset(dx, dz)) {
                    client.receive(chunk.clone());
                }
            }
        }
        let (meshed, _) = run_until(&mut client, center, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        assert_eq!(meshed.len(), 9, "meshed where all neighbors arrived");
        // Edits from the server remesh; far chunks stay until forgotten.
        client.set_blocks(&[(IVec3::new(1, 64, 1), BlockState::of(blocks::STONE))]);
        assert_eq!(client.update(center).meshes.len(), 1);
        client.forget(center);
        assert_eq!(client.update(center).unloaded, [center]);
        assert!(client.world().get(center).is_none());
        client.update(ChunkPos::new(40, 40));
        assert!(
            client.world().get(center.offset(1, 1)).is_some(),
            "not dropped for distance"
        );
        assert!(client.unsaved.is_empty(), "a client keeps nothing to save");
    }

    #[test]
    fn loads_and_meshes_everything_within_the_radius_once() {
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 2, 3);
        let center = ChunkPos::new(10, -4);
        let (meshed, _) = run_until(&mut manager, center, |m, meshed| {
            meshed.len() >= 25 && m.in_flight() == 0
        });
        let unique: HashSet<_> = meshed.iter().copied().collect();
        assert_eq!(meshed.len(), 25, "a chunk was meshed twice");
        assert!(
            unique
                .iter()
                .all(|&pos| ChunkManager::distance(pos, center) <= 2)
        );
        // Generated one ring further than meshed, for neighbor culling.
        assert_eq!(manager.world().len(), 49);
    }

    #[test]
    fn new_models_remesh_every_drawn_chunk_with_them() {
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 1, 2);
        let center = ChunkPos::new(0, 0);
        run_until(&mut manager, center, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        let marked = Arc::new(BlockModels::new(
            crate::world::block::registry(),
            |_| Some([0.25; 4]),
            [0.25; 4],
            BiomeColors::uniform(),
        ));
        manager.set_models(marked);
        let mut remeshed = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while remeshed.len() < 9 || manager.in_flight() > 0 {
            assert!(Instant::now() < deadline, "chunks were never remeshed");
            for (pos, mesh) in manager.update(center).meshes {
                assert!(
                    mesh.vertices
                        .iter()
                        .all(|v| v.uv[0] == 0.25 || v.uv[0] == 0.0),
                    "meshed with the old models"
                );
                assert!(mesh.vertices.iter().any(|v| v.uv[0] == 0.25));
                remeshed.push(pos);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let unique: HashSet<_> = remeshed.iter().copied().collect();
        assert_eq!((remeshed.len(), unique.len()), (9, 9));
    }

    #[test]
    fn nearest_chunks_are_meshed_first() {
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 4, 1);
        let center = ChunkPos::new(0, 0);
        let (meshed, _) = run_until(&mut manager, center, |_, meshed| meshed.len() >= 81);
        let first_ring: Vec<i32> = meshed[..9]
            .iter()
            .map(|&p| ChunkManager::distance(p, center))
            .collect();
        assert!(first_ring.iter().all(|&d| d <= 1), "{first_ring:?}");
        assert_eq!(ChunkManager::distance(*meshed.last().unwrap(), center), 4);
    }

    #[test]
    fn moving_away_unloads_old_chunks() {
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 1, 2);
        run_until(&mut manager, ChunkPos::new(0, 0), |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        let far = ChunkPos::new(20, 0);
        let (_, unloaded) = run_until(&mut manager, far, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        assert_eq!(unloaded.len(), 9, "every old mesh is removed once");
        assert!(
            manager
                .world()
                .positions()
                .all(|pos| ChunkManager::distance(pos, far) <= 3)
        );
    }

    #[test]
    fn generated_terrain_streams_in() {
        let source = ChunkSource::Terrain(Box::new(Terrain::new(42)));
        let mut manager = ChunkManager::new(source, models(), 2, 4);
        let (meshed, _) = run_until(&mut manager, ChunkPos::new(0, 0), |_, meshed| {
            meshed.len() >= 25
        });
        assert_eq!(meshed.len(), 25);
        assert_eq!(manager.seed(), Some(42));
    }

    /// Loads a 3×3 flat area around the origin (radius 1) and drains it.
    fn loaded_flat() -> ChunkManager {
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 1, 2);
        run_until(&mut manager, ChunkPos::new(0, 0), |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        manager
    }

    const STONE: BlockState = BlockState::of(blocks::STONE);
    const TORCH: BlockState = BlockState::of(blocks::TORCH);

    #[test]
    fn edits_remesh_the_chunk_and_border_neighbors() {
        let mut manager = loaded_flat();
        manager.set_blocks(&[(IVec3::new(5, 70, 5), STONE)]);
        assert_eq!(manager.world().block(5, 70, 5), Some(STONE));
        let changes = manager.update(ChunkPos::new(0, 0));
        let remeshed: Vec<ChunkPos> = changes.meshes.iter().map(|(pos, _)| *pos).collect();
        assert_eq!(remeshed, [ChunkPos::new(0, 0)]);
        // Let the background relight of the neighbors finish.
        run_until(&mut manager, ChunkPos::new(0, 0), |m, _| {
            m.in_flight() == 0 && m.relight.is_empty()
        });

        // A corner block touches both neighbors across its edges.
        manager.set_blocks(&[(IVec3::new(0, 70, 15), STONE)]);
        let changes = manager.update(ChunkPos::new(0, 0));
        let remeshed: HashSet<ChunkPos> = changes.meshes.iter().map(|(pos, _)| *pos).collect();
        let expected = [(0, 0), (-1, 0), (0, 1)].map(|(x, z)| ChunkPos::new(x, z));
        assert_eq!(remeshed, expected.into_iter().collect());
    }

    #[test]
    fn edits_made_later_are_remeshed_in_the_background() {
        let mut manager = loaded_flat();
        manager.set_blocks_later(&[(IVec3::new(5, 70, 5), STONE)]);
        assert_eq!(manager.world().block(5, 70, 5), Some(STONE));
        assert!(manager.remeshed.is_empty(), "nothing meshed on this thread");
        let (meshed, _) = run_until(&mut manager, ChunkPos::new(0, 0), |m, meshed| {
            !meshed.is_empty() && m.in_flight() == 0 && m.relight.is_empty()
        });
        assert!(meshed.contains(&ChunkPos::new(0, 0)));
    }

    #[test]
    fn edits_outside_loaded_chunks_or_the_world_are_ignored() {
        let mut manager = loaded_flat();
        manager.set_blocks(&[
            (IVec3::new(500, 70, 0), STONE),
            (IVec3::new(0, crate::config::MAX_Y, 0), STONE),
            (IVec3::new(0, crate::config::MIN_Y - 1, 0), STONE),
        ]);
        assert!(manager.update(ChunkPos::new(0, 0)).meshes.is_empty());
    }

    #[test]
    fn edited_chunks_survive_unloading() {
        let mut manager = loaded_flat();
        manager.set_blocks(&[(IVec3::new(3, 70, 3), STONE)]);
        let far = ChunkPos::new(30, 0);
        run_until(&mut manager, far, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        assert!(manager.world().get(ChunkPos::new(0, 0)).is_none());
        run_until(&mut manager, ChunkPos::new(0, 0), |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        assert_eq!(manager.world().block(3, 70, 3), Some(STONE));
        // Unedited chunks are regenerated, not kept.
        assert!(manager.unloaded_edits.is_empty());
    }

    fn flat_with_store(dir: &std::path::Path) -> ChunkManager {
        let store = RegionStore::new(dir);
        let mut manager = ChunkManager::with_store(ChunkSource::Flat, store, models(), 1, 2);
        run_until(&mut manager, ChunkPos::new(0, 0), |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        manager
    }

    #[test]
    fn saved_edits_load_in_a_new_manager() {
        let dir = TempDir::new("manager-save");
        let mut manager = flat_with_store(dir.path());
        manager.set_blocks(&[
            (IVec3::new(3, 70, 3), STONE),
            (IVec3::new(17, 70, -1), TORCH),
        ]);
        assert_eq!(manager.save().unwrap(), 2);
        assert_eq!(manager.save().unwrap(), 0, "nothing changed since");
        drop(manager);

        // As after quitting and relaunching.
        let manager = flat_with_store(dir.path());
        assert_eq!(manager.world().block(3, 70, 3), Some(STONE));
        assert_eq!(manager.world().block(17, 70, -1), Some(TORCH));
        assert_eq!(manager.world().block(4, 70, 3), Some(BlockState::AIR));
    }

    #[test]
    fn saved_chunks_leave_memory_and_come_back_from_the_store() {
        let dir = TempDir::new("manager-unload");
        let mut manager = flat_with_store(dir.path());
        manager.set_blocks(&[(IVec3::new(3, 70, 3), STONE)]);
        let (home, far) = (ChunkPos::new(0, 0), ChunkPos::new(30, 0));
        run_until(&mut manager, far, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        assert!(
            manager.unloaded_edits.contains_key(&home),
            "unsaved, so kept"
        );
        assert_eq!(manager.save().unwrap(), 1);
        assert!(manager.unloaded_edits.is_empty());
        run_until(&mut manager, home, |m, meshed| {
            meshed.len() >= 9 && m.in_flight() == 0
        });
        assert_eq!(manager.world().block(3, 70, 3), Some(STONE));
    }

    #[test]
    fn without_a_store_saving_does_nothing() {
        let mut manager = loaded_flat();
        manager.set_blocks(&[(IVec3::new(3, 70, 3), STONE)]);
        assert_eq!(manager.save().unwrap(), 0);
        assert!(manager.unsaved.contains(&ChunkPos::new(0, 0)));
    }

    #[test]
    fn mesh_jobs_started_before_an_edit_are_discarded() {
        let mut manager = ChunkManager::new(ChunkSource::Flat, models(), 1, 1);
        let center = ChunkPos::new(0, 0);
        // Load everything but stop before the center is meshed.
        let deadline = Instant::now() + Duration::from_secs(20);
        while !manager.meshing.contains(&center) {
            assert!(Instant::now() < deadline);
            manager.update(center);
            std::thread::sleep(Duration::from_millis(1));
        }
        manager.set_blocks(&[(IVec3::new(4, 70, 4), STONE)]);
        let mut delivered = Vec::new();
        while !(manager.meshed.contains(&center) && manager.in_flight() == 0) {
            assert!(Instant::now() < deadline);
            let changes = manager.update(center);
            delivered.extend(changes.meshes.into_iter().filter(|(pos, _)| *pos == center));
            std::thread::sleep(Duration::from_millis(1));
        }
        // Only the requeued job's mesh, with the new block, reached the renderer.
        let area = manager.world().area(center).unwrap();
        let fresh = mesh_chunk(&manager.models, &area, &light_chunk(&manager.models, &area));
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].1, fresh);
    }

    /// M5 "done when": a sealed cave crossing a chunk border is dark, a torch
    /// placed in it lights the far side of the border, and breaking the torch
    /// makes it dark again.
    #[test]
    fn torches_light_caves_across_chunk_borders_and_breaking_them_undoes_it() {
        let mut chunks = HashMap::new();
        for cz in -2..=2 {
            for cx in -2..=2 {
                let pos = ChunkPos::new(cx, cz);
                let mut chunk = Chunk::new(pos);
                for y in 0..64 {
                    for z in 0..16 {
                        for x in 0..16 {
                            chunk.set(x, y, z, STONE);
                        }
                    }
                }
                chunks.insert(pos, chunk);
            }
        }
        // Tunnel at y 30 from x 8 to 23, crossing the border at x 16.
        for x in 8..24 {
            let chunk = chunks.get_mut(&ChunkPos::of_block(x, 5)).unwrap();
            chunk.set(x.rem_euclid(16) as usize, 30, 5, BlockState::AIR);
        }
        let mut manager = ChunkManager::new(ChunkSource::Fixed(chunks), models(), 1, 2);
        let center = ChunkPos::new(0, 0);
        let settle = |manager: &mut ChunkManager| {
            run_until(manager, center, |m, _| {
                m.meshed.len() >= 9 && m.in_flight() == 0 && m.relight.is_empty()
            });
        };
        settle(&mut manager);
        assert_eq!(
            manager.light_at(17, 30, 5),
            Some((0, 0)),
            "cave starts dark"
        );
        assert_eq!(manager.light_at(5, 70, 5), Some((15, 0)), "open sky");

        manager.set_blocks(&[(IVec3::new(14, 30, 5), TORCH)]);
        // The torch's own chunk relights at once.
        assert_eq!(manager.light_at(15, 30, 5), Some((0, 13)));
        settle(&mut manager);
        assert_eq!(manager.light_at(17, 30, 5), Some((0, 11)));
        assert_eq!(manager.light_at(23, 30, 5), Some((0, 5)));

        manager.set_blocks(&[(IVec3::new(14, 30, 5), BlockState::AIR)]);
        settle(&mut manager);
        for x in 8..24 {
            assert_eq!(manager.light_at(x, 30, 5), Some((0, 0)), "x = {x}");
        }
    }

    /// M3 "no stalls" check: fly in a straight line at fly speed with the real
    /// render distance and terrain, and measure the main thread's time in
    /// `update` and whether chunks near the camera are ever missing.
    /// Slow, so run it by hand: `cargo test --release -- --ignored flight`.
    #[test]
    #[ignore]
    fn flight_at_fly_speed_never_stalls() {
        use crate::config::{FLY_SPEED, RENDER_DISTANCE};
        let workers = crate::platform::task::available_parallelism()
            .map_or(2, |n| n.get().saturating_sub(1))
            .max(1);
        let source = ChunkSource::Terrain(Box::new(Terrain::new(42)));
        let mut manager = ChunkManager::new(source, models(), RENDER_DISTANCE, workers);
        let mut meshed: HashSet<ChunkPos> = HashSet::new();
        // Let the spawn area load first, as the game does behind the sky.
        let start = ChunkPos::new(0, 0);
        run_until(&mut manager, start, |m, _| {
            m.meshed.len() >= 361 && m.in_flight() == 0
        });
        meshed.extend(manager.meshed.iter().copied());

        let started = Instant::now();
        let (mut worst_update, mut worst_missing, mut frames) = (Duration::ZERO, 0, 0);
        while started.elapsed() < Duration::from_secs(20) {
            let x = (started.elapsed().as_secs_f32() * FLY_SPEED) as i32;
            let center = ChunkPos::of_block(x, 0);
            let t = Instant::now();
            let changes = manager.update(center);
            worst_update = worst_update.max(t.elapsed());
            meshed.extend(changes.meshes.iter().map(|(pos, _)| *pos));
            for pos in changes.unloaded {
                meshed.remove(&pos);
            }
            // Chunks within 4 of the camera must always be there.
            let missing = (-4..=4)
                .flat_map(|dz| (-4..=4).map(move |dx| center.offset(dx, dz)))
                .filter(|pos| !meshed.contains(pos))
                .count();
            worst_missing = worst_missing.max(missing);
            frames += 1;
            std::thread::sleep(Duration::from_micros(16_600));
        }
        eprintln!(
            "{workers} workers, {frames} frames: worst update {worst_update:?}, worst missing nearby chunks {worst_missing}"
        );
        assert_eq!(worst_missing, 0);
        assert!(
            worst_update < Duration::from_millis(4),
            "update took {worst_update:?}"
        );
    }
    #[test]
    fn time_meshing() {
        use crate::world::worldgen::terrain::Terrain;
        let terrain = Terrain::new(20_111_118);
        let mut world = World::default();
        for z in -3..=3 {
            for x in -3..=3 {
                world.insert(terrain.generate(ChunkPos::new(x, z)));
            }
        }
        let models = models();
        let areas: Vec<_> = (-2..=2)
            .flat_map(|z| (-2..=2).map(move |x| ChunkPos::new(x, z)))
            .map(|p| world.area(p).unwrap())
            .collect();
        for _ in 0..2 {
            for a in &areas {
                let l = light_chunk(&models, a);
                std::hint::black_box(mesh_chunk(&models, a, &l));
            }
        }
        let rounds = 8;
        let (mut tl, mut tm) = (Duration::ZERO, Duration::ZERO);
        let mut verts = 0;
        for _ in 0..rounds {
            for a in &areas {
                let t = Instant::now();
                let l = light_chunk(&models, a);
                tl += t.elapsed();
                let t = Instant::now();
                let m = mesh_chunk(&models, a, &l);
                tm += t.elapsed();
                verts += m.vertices.len();
                std::hint::black_box(m);
            }
        }
        let n = (rounds * areas.len()) as u32;
        eprintln!(
            "light {:?}, mesh {:?} per chunk, {} vertices",
            tl / n,
            tm / n,
            verts / n as usize
        );
    }
}
