//! Monocode: the textures effects copy the frame into. Each effect borrows a
//! pair for as long as the frame still needs its pixels, so effects of
//! different sizes no longer replace each other's textures every frame.
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// Pairs no recent frame drew with are dropped, and made again when the effect
/// returns.
pub const SCRATCH_IDLE: Duration = Duration::from_secs(2);
/// Sizes of reusable pairs are rounded up to this many pixels.
const BUCKET: u64 = 64;
/// Unused pairs kept at once. A live resize makes a size per frame.
const MAX_SPARE: usize = 8;
/// A pair is reused for a smaller region only within this factor of its area,
/// so a small effect does not keep a window-sized texture alive.
const MAX_WASTE: u64 = 8;
/// Below this many pixels, waste does not matter.
const SMALL_AREA: u64 = 256 * 256;

/// Which pairs fit a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScratchUse {
    /// The shaders read only the pixels copied in, so a larger pair serves.
    Copy,
    /// A Gaussian blur clamps at the texture's edges, so they must be the
    /// region's own; the blur also writes to it.
    Blur,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScratchLease(u64);

struct ScratchPair<T> {
    id: u64,
    width: u64,
    height: u64,
    first: T,
    second: T,
    usage: ScratchUse,
    used: Instant,
    /// The frame that drew with it last.
    frame: u64,
    leased: bool,
}

impl<T> ScratchPair<T> {
    fn area(&self) -> u64 {
        self.width * self.height
    }

    fn serves(&self, usage: ScratchUse, width: u64, height: u64) -> bool {
        !self.leased
            && self.usage == usage
            && match usage {
                ScratchUse::Copy => {
                    // A clipped strip can be a single pixel tall. Its own
                    // rounded bucket must always qualify, even at 5K width.
                    let bucket_area =
                        width.next_multiple_of(BUCKET) * height.next_multiple_of(BUCKET);
                    self.width >= width
                        && self.height >= height
                        && self.area()
                            <= (width * height * MAX_WASTE)
                                .max(SMALL_AREA)
                                .max(bucket_area)
                }
                ScratchUse::Blur => self.width == width && self.height == height,
            }
    }
}

/// `T` is a texture; tests count something lighter.
pub struct ScratchPool<T> {
    pairs: Vec<ScratchPair<T>>,
    next_id: u64,
    frame: u64,
    created: u64,
}

impl<T> Default for ScratchPool<T> {
    fn default() -> Self {
        Self {
            pairs: Vec::new(),
            next_id: 0,
            frame: 0,
            created: 0,
        }
    }
}

impl<T> ScratchPool<T> {
    /// Borrow two textures of at least `width` by `height` pixels, calling
    /// `make` with the size to allocate if no spare pair serves.
    pub fn acquire(
        &mut self,
        usage: ScratchUse,
        width: u64,
        height: u64,
        make: impl Fn(u64, u64) -> T,
    ) -> ScratchLease {
        let now = Instant::now();
        let frame = self.frame;
        let spare = self
            .pairs
            .iter_mut()
            .filter(|pair| pair.serves(usage, width, height))
            .min_by_key(|pair| pair.area());
        if let Some(pair) = spare {
            pair.leased = true;
            pair.used = now;
            pair.frame = frame;
            return ScratchLease(pair.id);
        }

        self.make_room();
        let (width, height) = match usage {
            ScratchUse::Copy => (
                width.next_multiple_of(BUCKET),
                height.next_multiple_of(BUCKET),
            ),
            ScratchUse::Blur => (width, height),
        };
        let id = self.next_id;
        self.next_id += 1;
        self.created += 2;
        self.pairs.push(ScratchPair {
            id,
            width,
            height,
            first: make(width, height),
            second: make(width, height),
            usage,
            used: now,
            frame,
            leased: true,
        });
        ScratchLease(id)
    }

    /// Drop the least recently used spare once there are many, but none this
    /// frame drew with: the next one will want it again. Encoded commands hold
    /// their own references until the GPU finishes.
    fn make_room(&mut self) {
        if self.pairs.iter().filter(|pair| !pair.leased).count() < MAX_SPARE {
            return;
        }
        let oldest = self
            .pairs
            .iter()
            .enumerate()
            .filter(|(_, pair)| !pair.leased && pair.frame != self.frame)
            .min_by_key(|(_, pair)| pair.used)
            .map(|(index, _)| index);
        if let Some(index) = oldest {
            self.pairs.swap_remove(index);
        }
    }

    /// The pair a lease borrows.
    pub fn textures(&self, lease: ScratchLease) -> (&T, &T) {
        let pair = self
            .pairs
            .iter()
            .find(|pair| pair.id == lease.0)
            .expect("a leased scratch pair is never dropped");
        (&pair.first, &pair.second)
    }

    /// The frame has encoded its last use of the pair's pixels.
    pub fn release(&mut self, lease: ScratchLease) {
        if let Some(pair) = self.pairs.iter_mut().find(|pair| pair.id == lease.0) {
            pair.leased = false;
        }
    }

    /// Nothing from earlier frames borrows a pair any more, not even an effect
    /// whose end marker was clipped away.
    pub fn begin_frame(&mut self) {
        self.frame += 1;
        for pair in &mut self.pairs {
            pair.leased = false;
        }
    }

    /// Drop pairs unused for [`SCRATCH_IDLE`].
    pub fn release_idle(&mut self, now: Instant) {
        self.pairs
            .retain(|pair| now.saturating_duration_since(pair.used) < SCRATCH_IDLE);
    }

    /// Bytes the pairs take at 4 bytes a pixel.
    pub fn bytes(&self) -> u64 {
        self.pairs.iter().map(|pair| pair.area() * 4 * 2).sum()
    }

    /// Textures made so far.
    pub fn created(&self) -> u64 {
        self.created
    }
}

/// Tracks one renderer's share of a shared atomic byte counter so multiple
/// windows sum accurately instead of overwriting each other.
pub struct ScratchAccount {
    total: &'static AtomicU64,
    share: u64,
}

impl ScratchAccount {
    pub const fn new(total: &'static AtomicU64) -> Self {
        Self { total, share: 0 }
    }

    pub fn set(&mut self, bytes: u64) {
        if bytes >= self.share {
            self.total.fetch_add(bytes - self.share, Ordering::Relaxed);
        } else {
            self.total.fetch_sub(self.share - bytes, Ordering::Relaxed);
        }
        self.share = bytes;
    }

    pub fn bytes(&self) -> u64 {
        self.share
    }
}

impl Drop for ScratchAccount {
    fn drop(&mut self) {
        self.total.fetch_sub(self.share, Ordering::Relaxed);
    }
}
