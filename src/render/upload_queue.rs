//! Chunk meshes waiting for the GPU (M76). Creating a chunk's buffers is a
//! synchronous call into the browser's GPU process, so a burst of finished
//! meshes in one frame (after a teleport, or when the mesher workers deliver a
//! batch) can stall the page for tens of milliseconds. The queue holds the
//! meshes and hands them over nearest first until a time budget for the frame
//! is spent (always at least one, so the queue always drains). Natively there
//! is no budget: everything is uploaded as it arrives.

use std::time::Duration;

use crate::{platform::time::Instant, world::chunk::ChunkPos, world::mesh::Mesh};

#[derive(Default)]
pub struct UploadQueue {
    pending: Vec<(ChunkPos, Mesh)>,
}

impl UploadQueue {
    /// Queues `mesh` for `pos`, replacing an older one still waiting.
    pub fn push(&mut self, pos: ChunkPos, mesh: Mesh) {
        match self.pending.iter_mut().find(|(p, _)| *p == pos) {
            Some(slot) => slot.1 = mesh,
            None => self.pending.push((pos, mesh)),
        }
    }

    /// Drops what waits for `pos` (its chunk was unloaded).
    pub fn forget(&mut self, pos: ChunkPos) {
        self.pending.retain(|(p, _)| *p != pos);
    }

    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Uploads waiting meshes, those nearest `center` first, until `budget`
    /// has gone by (at least one). `None` uploads them all. Returns how many.
    pub fn drain(
        &mut self,
        center: ChunkPos,
        budget: Option<Duration>,
        mut upload: impl FnMut(ChunkPos, &Mesh),
    ) -> usize {
        if self.pending.is_empty() {
            return 0;
        }
        let distance = |p: &ChunkPos| (p.x - center.x).abs().max((p.z - center.z).abs());
        // Farthest first, so the nearest pop off the end.
        self.pending
            .sort_by_key(|(p, _)| std::cmp::Reverse(distance(p)));
        let started = Instant::now();
        let mut uploaded = 0;
        while let Some((pos, mesh)) = self.pending.pop() {
            upload(pos, &mesh);
            uploaded += 1;
            if budget.is_some_and(|b| started.elapsed() >= b) {
                break;
            }
        }
        uploaded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: i32, z: i32) -> ChunkPos {
        ChunkPos::new(x, z)
    }

    #[test]
    fn no_budget_uploads_everything_nearest_first() {
        let mut queue = UploadQueue::default();
        for pos in [at(5, 0), at(1, 0), at(3, 3), at(0, 0)] {
            queue.push(pos, Mesh::default());
        }
        let mut order = Vec::new();
        let n = queue.drain(at(0, 0), None, |p, _| order.push(p));
        assert_eq!(n, 4);
        assert_eq!(order, [at(0, 0), at(1, 0), at(3, 3), at(5, 0)]);
        assert!(queue.is_empty());
    }

    #[test]
    fn a_spent_budget_still_uploads_one_and_keeps_the_rest_for_next_frame() {
        let mut queue = UploadQueue::default();
        for x in 0..5 {
            queue.push(at(x, 0), Mesh::default());
        }
        let mut order = Vec::new();
        let n = queue.drain(at(0, 0), Some(Duration::ZERO), |p, _| order.push(p));
        assert_eq!((n, order.as_slice()), (1, [at(0, 0)].as_slice()));
        assert_eq!(queue.len(), 4);
        // Next frame, from further along: the nearest to the new center first.
        let mut order = Vec::new();
        queue.drain(at(4, 0), Some(Duration::ZERO), |p, _| order.push(p));
        assert_eq!(order, [at(4, 0)]);
    }

    #[test]
    fn a_newer_mesh_replaces_the_waiting_one_and_unloading_forgets_it() {
        let mut queue = UploadQueue::default();
        let mut marked = Mesh::default();
        marked.indices.push(7);
        queue.push(at(1, 1), Mesh::default());
        queue.push(at(1, 1), marked);
        assert_eq!(queue.len(), 1);
        let mut seen = Vec::new();
        queue.drain(at(0, 0), None, |_, m| seen.push(m.indices.clone()));
        assert_eq!(seen, [vec![7]]);
        queue.push(at(2, 2), Mesh::default());
        queue.forget(at(2, 2));
        assert!(queue.is_empty());
    }
}
