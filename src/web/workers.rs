//! Web Workers (M72). Each worker is another instance of this crate's wasm
//! (its own memory; nothing is shared, so no special headers are needed),
//! started from `worker.js`, which loads the same `pkg/rustcraft.js`.
//!
//! Generator workers: a request (`world::offload::GenRequest`) goes in as a
//! transferred `ArrayBuffer`, the chunk's save encoding comes back the same
//! way. `JsGenerators` is the page-side pool; every `ChunkManager` that
//! generates shares it through a [`Handle`].

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use wasm_bindgen::{JsCast, prelude::*};
use web_sys::{MessageEvent, Worker, WorkerOptions, WorkerType};

use crate::world::{
    chunk::ChunkPos,
    offload::{GenPool, GenRequest, GeneratorWorker, MeshDone, MeshPool, MeshSubmit, MeshWorker},
};

/// How many generator workers: `min(3, hardwareConcurrency - 2)`, at least 1
/// (Kenzo's rule; the main thread and the server keep their own cores).
pub fn generator_count(cores: u32) -> usize {
    (cores.saturating_sub(2) as usize).clamp(1, 3)
}

/// How many requests each generator worker may hold at once: enough to keep
/// it busy while the answer to the last one travels.
const PER_WORKER: usize = 2;

#[derive(Default)]
struct Shared {
    /// (handle, position, bytes)
    finished: Vec<(u32, ChunkPos, Vec<u8>)>,
    /// Request id to (handle, position).
    asked: HashMap<u32, (u32, ChunkPos)>,
    /// Requests each worker holds.
    load: Vec<usize>,
    next_id: u32,
    next_handle: u32,
}

/// The page's generator workers.
pub struct JsGenerators {
    workers: Vec<Worker>,
    shared: Rc<RefCell<Shared>>,
    _listeners: Vec<Closure<dyn FnMut(MessageEvent)>>,
}

thread_local! {
    static POOL: RefCell<Option<Rc<RefCell<JsGenerators>>>> = const { RefCell::new(None) };
}

impl JsGenerators {
    fn start(count: usize) -> Result<Self, JsValue> {
        let shared = Rc::new(RefCell::new(Shared {
            load: vec![0; count],
            ..Shared::default()
        }));
        let (mut workers, mut listeners) = (Vec::new(), Vec::new());
        for index in 0..count {
            let options = WorkerOptions::new();
            options.set_type(WorkerType::Module);
            let worker = Worker::new_with_options("worker.js", &options)?;
            let state = shared.clone();
            let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
                let data = event.data();
                let id = js_sys::Reflect::get(&data, &"id".into())
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map(|v| v as u32);
                let bytes = js_sys::Reflect::get(&data, &"bytes".into())
                    .ok()
                    .map(|v| js_sys::Uint8Array::new(&v).to_vec());
                let (Some(id), Some(bytes)) = (id, bytes) else {
                    return; // the "ready" message
                };
                let mut shared = state.borrow_mut();
                shared.load[index] = shared.load[index].saturating_sub(1);
                if let Some((handle, pos)) = shared.asked.remove(&id) {
                    shared.finished.push((handle, pos, bytes));
                }
            });
            worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
            let init = js_sys::Object::new();
            js_sys::Reflect::set(&init, &"type".into(), &"init".into())?;
            js_sys::Reflect::set(&init, &"kind".into(), &"generator".into())?;
            worker.post_message(&init)?;
            workers.push(worker);
            listeners.push(on_message);
        }
        Ok(Self {
            workers,
            shared,
            _listeners: listeners,
        })
    }

    fn submit(&mut self, handle: u32, req: GenRequest) {
        let mut shared = self.shared.borrow_mut();
        let Some(worker) = (0..self.workers.len()).min_by_key(|&i| shared.load[i]) else {
            return;
        };
        let id = shared.next_id;
        shared.next_id = shared.next_id.wrapping_add(1);
        shared.asked.insert(id, (handle, req.pos));
        shared.load[worker] += 1;
        let bytes = js_sys::Uint8Array::from(req.to_bytes().as_slice());
        let message = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&message, &"id".into(), &id.into());
        let _ = js_sys::Reflect::set(&message, &"bytes".into(), &bytes);
        let transfer = js_sys::Array::of1(&bytes.buffer());
        let _ = self.workers[worker].post_message_with_transfer(&message, &transfer);
    }
}

/// One `ChunkManager`'s view of the shared pool.
pub struct Handle {
    id: u32,
    pool: Rc<RefCell<JsGenerators>>,
}

// SAFETY: the browser build runs the game on one thread (the page's main
// thread, or a worker for the server); a `Handle` never leaves it.
unsafe impl Send for Handle {}

impl GenPool for Handle {
    fn submit(&mut self, req: GenRequest) {
        self.pool.borrow_mut().submit(self.id, req);
    }

    fn poll(&mut self, out: &mut Vec<(ChunkPos, Vec<u8>)>) {
        let pool = self.pool.borrow();
        let mut shared = pool.shared.borrow_mut();
        let mut i = 0;
        while i < shared.finished.len() {
            if shared.finished[i].0 == self.id {
                let (_, pos, bytes) = shared.finished.swap_remove(i);
                out.push((pos, bytes));
            } else {
                i += 1;
            }
        }
    }

    fn capacity(&self) -> usize {
        self.pool.borrow().workers.len() * PER_WORKER
    }
}

/// A handle on the page's generator workers, starting them the first time;
/// `None` when workers can't start or `?single-thread` is in the URL.
pub fn generators() -> Option<Box<dyn GenPool>> {
    if super::query_string().contains("single-thread") {
        return None;
    }
    POOL.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            let count = generator_count(super::hardware_concurrency());
            match JsGenerators::start(count) {
                Ok(pool) => {
                    log::info!("{count} generator workers started");
                    *cell = Some(Rc::new(RefCell::new(pool)));
                }
                Err(err) => {
                    log::warn!("no generator workers ({err:?}); generating on the main thread");
                    return None;
                }
            }
        }
        let pool = cell.clone()?;
        let id = {
            let p = pool.borrow();
            let mut shared = p.shared.borrow_mut();
            shared.next_handle += 1;
            shared.next_handle
        };
        Some(Box::new(Handle { id, pool }) as Box<dyn GenPool>)
    })
}

/// How many mesher workers: half the cores, 2 to 4 (Kenzo's range).
pub fn mesher_count(cores: u32) -> usize {
    (cores as usize / 2).clamp(2, 4)
}

#[derive(Default)]
struct MeshShared {
    finished: Vec<MeshDone>,
    /// Request id to (position, edit revision).
    asked: HashMap<u32, (ChunkPos, u32)>,
    /// Jobs each worker holds.
    load: Vec<usize>,
    next_id: u32,
    /// The last generation number handed out (the pool's own count, so one
    /// manager's tables never look like another's).
    generation: u32,
    /// Generations the workers hold: a hash of the table's bytes and how
    /// many handles use it (managers with the same models share one).
    held: HashMap<u32, (u64, usize)>,
    /// Jobs sent and answers received, for the tests.
    submitted: u32,
    received: u32,
}

/// The page's mesher workers (M76).
pub struct JsMeshers {
    workers: Vec<Worker>,
    shared: Rc<RefCell<MeshShared>>,
    _listeners: Vec<Closure<dyn FnMut(MessageEvent)>>,
}

thread_local! {
    static MESHERS: RefCell<Option<Rc<RefCell<JsMeshers>>>> = const { RefCell::new(None) };
}

impl JsMeshers {
    fn start(count: usize) -> Result<Self, JsValue> {
        let shared = Rc::new(RefCell::new(MeshShared {
            load: vec![0; count],
            ..MeshShared::default()
        }));
        let (mut workers, mut listeners) = (Vec::new(), Vec::new());
        for index in 0..count {
            let options = WorkerOptions::new();
            options.set_type(WorkerType::Module);
            let worker = Worker::new_with_options("worker.js", &options)?;
            let state = shared.clone();
            let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
                let data = event.data();
                let id = js_sys::Reflect::get(&data, &"id".into())
                    .ok()
                    .and_then(|v| v.as_f64())
                    .map(|v| v as u32);
                let Some(id) = id else {
                    return; // the "ready" message
                };
                let bytes = js_sys::Reflect::get(&data, &"bytes".into())
                    .ok()
                    .filter(|v| !v.is_undefined())
                    .map(|v| js_sys::Uint8Array::new(&v).to_vec());
                if let Some(why) = js_sys::Reflect::get(&data, &"error".into())
                    .ok()
                    .and_then(|v| v.as_string())
                {
                    log::warn!("mesher worker {index}: job {id} failed: {why}");
                }
                let mut shared = state.borrow_mut();
                shared.load[index] = shared.load[index].saturating_sub(1);
                shared.received += 1;
                let Some((pos, revision)) = shared.asked.remove(&id) else {
                    return;
                };
                // The answer is [mesh length u32][mesh][light]; a failed job
                // comes back empty, which the manager treats as unreadable.
                let (mesh, light) = bytes
                    .as_deref()
                    .and_then(|b| {
                        let (len, rest) = b.split_first_chunk::<4>()?;
                        let len = u32::from_le_bytes(*len) as usize;
                        let (mesh, light) = rest.split_at_checked(len)?;
                        Some((mesh.to_vec(), light.to_vec()))
                    })
                    .unwrap_or_default();
                shared.finished.push(MeshDone {
                    pos,
                    revision,
                    mesh,
                    light,
                });
            });
            worker.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
            let init = js_sys::Object::new();
            js_sys::Reflect::set(&init, &"type".into(), &"init".into())?;
            js_sys::Reflect::set(&init, &"kind".into(), &"mesher".into())?;
            worker.post_message(&init)?;
            workers.push(worker);
            listeners.push(on_message);
        }
        Ok(Self {
            workers,
            shared,
            _listeners: listeners,
        })
    }

    /// A handle's new block models (replacing its `old` generation, 0 for
    /// none); returns the generation to submit with. Identical tables are
    /// sent once, and a generation nobody uses is dropped.
    fn set_models(&mut self, old: u32, bytes: &[u8]) -> u32 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        let hash = hasher.finish();
        let existing = {
            let shared = self.shared.borrow();
            shared
                .held
                .iter()
                .find(|(g, (h, _))| *h == hash && **g != old)
                .map(|(g, _)| *g)
        };
        let generation = match existing {
            Some(generation) => generation,
            None => {
                let mut shared = self.shared.borrow_mut();
                shared.generation += 1;
                shared.generation
            }
        };
        {
            let mut shared = self.shared.borrow_mut();
            shared.held.entry(generation).or_insert((hash, 0)).1 += 1;
            if let Some(entry) = shared.held.get_mut(&old) {
                entry.1 -= 1;
                if entry.1 == 0 {
                    shared.held.remove(&old);
                    drop(shared);
                    for worker in &self.workers {
                        let message = js_sys::Object::new();
                        let _ =
                            js_sys::Reflect::set(&message, &"type".into(), &"models-drop".into());
                        let _ = js_sys::Reflect::set(&message, &"generation".into(), &old.into());
                        let _ = worker.post_message(&message);
                    }
                }
            }
        }
        if existing.is_some() {
            return generation;
        }
        for worker in &self.workers {
            let array = js_sys::Uint8Array::from(bytes);
            let message = js_sys::Object::new();
            let _ = js_sys::Reflect::set(&message, &"type".into(), &"models".into());
            let _ = js_sys::Reflect::set(&message, &"generation".into(), &generation.into());
            let _ = js_sys::Reflect::set(&message, &"bytes".into(), &array);
            let transfer = js_sys::Array::of1(&array.buffer());
            let _ = worker.post_message_with_transfer(&message, &transfer);
        }
        generation
    }

    fn submit(&mut self, generation: u32, job: MeshSubmit) {
        let mut shared = self.shared.borrow_mut();
        let Some(worker) = (0..self.workers.len()).min_by_key(|&i| shared.load[i]) else {
            return;
        };
        let id = shared.next_id;
        shared.next_id = shared.next_id.wrapping_add(1);
        shared.asked.insert(id, (job.pos, job.revision));
        shared.load[worker] += 1;
        shared.submitted += 1;
        let bytes = js_sys::Uint8Array::from(job.area.as_slice());
        let message = js_sys::Object::new();
        let _ = js_sys::Reflect::set(&message, &"type".into(), &"mesh".into());
        let _ = js_sys::Reflect::set(&message, &"id".into(), &id.into());
        let _ = js_sys::Reflect::set(&message, &"generation".into(), &generation.into());
        let _ = js_sys::Reflect::set(&message, &"draws".into(), &job.draws.into());
        let _ = js_sys::Reflect::set(&message, &"bytes".into(), &bytes);
        let transfer = js_sys::Array::of1(&bytes.buffer());
        let _ = self.workers[worker].post_message_with_transfer(&message, &transfer);
    }
}

/// A `ChunkManager`'s view of the shared mesher pool.
pub struct MeshHandle {
    pool: Rc<RefCell<JsMeshers>>,
    /// The generation of the models this manager last sent.
    generation: u32,
}

// SAFETY: the browser build runs the game on one thread per wasm instance;
// a handle never leaves it.
unsafe impl Send for MeshHandle {}

impl MeshPool for MeshHandle {
    fn set_models(&mut self, _generation: u32, models: std::sync::Arc<Vec<u8>>) {
        let old = self.generation;
        self.generation = self.pool.borrow_mut().set_models(old, &models);
    }

    fn submit(&mut self, job: MeshSubmit) {
        self.pool.borrow_mut().submit(self.generation, job);
    }

    fn poll(&mut self, out: &mut Vec<MeshDone>) {
        let pool = self.pool.borrow();
        out.append(&mut pool.shared.borrow_mut().finished);
    }

    fn capacity(&self) -> usize {
        self.pool.borrow().workers.len() * PER_WORKER
    }
}

/// A handle on the page's mesher workers, starting them the first time;
/// `None` when workers can't start or `?single-thread` is in the URL.
pub fn meshers() -> Option<Box<dyn MeshPool>> {
    let query = super::query_string();
    if query.contains("single-thread") || query.contains("no-meshers") {
        return None;
    }
    MESHERS.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.is_none() {
            let count = mesher_count(super::hardware_concurrency());
            match JsMeshers::start(count) {
                Ok(pool) => {
                    log::info!("{count} mesher workers started");
                    *cell = Some(Rc::new(RefCell::new(pool)));
                }
                Err(err) => {
                    log::warn!("no mesher workers ({err:?}); meshing on the main thread");
                    return None;
                }
            }
        }
        let pool = cell.clone()?;
        Some(Box::new(MeshHandle {
            pool,
            generation: 0,
        }) as Box<dyn MeshPool>)
    })
}

/// [workers, jobs sent, answers received] of the page's mesher pool (tests,
/// console); empty before it starts.
#[wasm_bindgen]
pub fn mesher_stats() -> Vec<u32> {
    MESHERS.with(|cell| {
        cell.borrow().as_ref().map_or_else(Vec::new, |pool| {
            let pool = pool.borrow();
            let shared = pool.shared.borrow();
            vec![pool.workers.len() as u32, shared.submitted, shared.received]
        })
    })
}

thread_local! {
    static MESHER: RefCell<MeshWorker> = RefCell::new(MeshWorker::default());
}

/// Mesher worker side: the block models of a generation.
#[wasm_bindgen]
pub fn mesher_models(generation: u32, bytes: &[u8]) -> bool {
    MESHER.with(|m| m.borrow_mut().set_models(generation, bytes))
}

/// Mesher worker side: the models of a generation are no longer used.
#[wasm_bindgen]
pub fn mesher_drop_models(generation: u32) {
    MESHER.with(|m| m.borrow_mut().drop_models(generation));
}

/// Mesher worker side: one job. The answer is the mesh's length (u32), the
/// mesh, then the light; the reason is thrown if it can't be done.
#[wasm_bindgen]
pub fn mesher_job(generation: u32, draws: bool, area: &[u8]) -> Result<Vec<u8>, JsValue> {
    let (mesh, light) = MESHER
        .with(|m| m.borrow().handle(generation, draws, area))
        .map_err(|why| JsValue::from_str(&why))?;
    let mut out = Vec::with_capacity(4 + mesh.len() + light.len());
    out.extend_from_slice(&(mesh.len() as u32).to_le_bytes());
    out.extend_from_slice(&mesh);
    out.extend_from_slice(&light);
    Ok(out)
}

thread_local! {
    static GENERATOR: RefCell<GeneratorWorker> = RefCell::new(GeneratorWorker::default());
}

/// Worker side: one generation request in, the chunk's bytes out.
#[wasm_bindgen]
pub fn worker_generate(request: &[u8]) -> Option<Vec<u8>> {
    GENERATOR.with(|g| g.borrow_mut().handle(request))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_counts_follow_the_rule() {
        assert_eq!(generator_count(1), 1);
        assert_eq!(generator_count(2), 1);
        assert_eq!(generator_count(4), 2);
        assert_eq!(generator_count(5), 3);
        assert_eq!(generator_count(16), 3);
    }
}
