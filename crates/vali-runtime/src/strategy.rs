//! The memory-strategy contract (ADR 0003), split into capability traits
//! that grow as strategies need them. Each trait's hooks have empty defaults
//! where that is meaningful, so a strategy implements only what it uses, and
//! an empty hook compiles to nothing.

use std::fmt::Debug;
use std::ptr::NonNull;

use vali_abi::StrategyLayout;

use crate::page::{HeapConfig, OutOfMemory};

/// Where an object is allocated. Pairs and flonums have spaces of their own,
/// so a collector can find them without a header (ADR 0002 #8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Space {
    /// Pairs.
    Pair,
    /// Flonums.
    Flonum,
    /// Everything else. Objects over `LARGE_OBJECT_BYTES` are allocated on
    /// their own.
    General,
    /// Pairs that are constants of a module the heap frees (`Cx::load_transient`),
    /// on pages of their own that are frozen as the pool's are (ADR 0020):
    /// counted and freed like any pair, and read-only. A strategy that never
    /// frees may allocate them as pairs.
    Literal,
}

/// Allocation, which every strategy provides.
///
/// # Safety
///
/// `allocate` must return memory that is 8-byte aligned, at least `words`
/// words long, not otherwise in use, and valid until the heap is dropped or
/// the strategy reclaims the object.
pub unsafe trait Allocate: Sized + Send + Sync + 'static {
    /// Whether pairs and flonums carry a header under this strategy.
    const LAYOUT: StrategyLayout;
    /// The state of one isolate's heap: its pages, allocation buffers and
    /// pending work. One thread at a time uses it (ADR 0008).
    type Heap: Send + Debug;

    /// A fresh heap.
    fn new_heap(config: &HeapConfig) -> Self::Heap;

    /// Uninitialised memory for an object of `words` words in `space`.
    fn allocate(
        heap: &mut Self::Heap,
        space: Space,
        words: usize,
    ) -> Result<NonNull<u64>, OutOfMemory>;

    /// How many bytes the heap has taken from the system.
    fn bytes_used(heap: &Self::Heap) -> usize;

    /// Charges `bytes` the runtime holds outside the heap, such as the
    /// table entry of a symbol, against the heap's memory limit (ADR 0023);
    /// later pages count them too. A heap with no limit accepts any.
    fn charge_external(_heap: &mut Self::Heap, _bytes: usize) -> Result<(), OutOfMemory> {
        Ok(())
    }

    /// Gives back `bytes` charged with `charge_external`.
    fn release_external(_heap: &mut Self::Heap, _bytes: usize) {}

    /// A frozen page for the pool's pairs of `words` words each, laid out
    /// as the strategy lays out a pair page (ADR 0020): its header's
    /// `frozen` field set, and under side counts the side table preset to
    /// sticky counts. The page belongs to the heap, which charges it to its
    /// limit and frees it when dropped, and it is in none of the heap's
    /// lists. Returns the address of the page's first pair and the address
    /// its pairs end at.
    fn pool_pair_page(heap: &mut Self::Heap, words: usize) -> Result<(usize, usize), OutOfMemory>;

    /// A frozen page for the pool's other objects, from the same source:
    /// the first address an object may start at, and where the page ends.
    fn pool_page(heap: &mut Self::Heap) -> Result<(usize, usize), OutOfMemory>;

    /// Memory for one large pool object of `bytes` bytes, 8-byte aligned.
    fn pool_large(heap: &mut Self::Heap, bytes: usize) -> Result<NonNull<u64>, OutOfMemory>;
}

/// References the runtime holds on objects outside the heap, such as an
/// isolate's root slots for Rust handles (ADR 0003). A counting strategy counts
/// them; the defaults do nothing.
pub trait References: Allocate {
    /// The runtime now holds one more reference to `v`, a heap object.
    #[inline(always)]
    fn retain(_heap: &mut Self::Heap, _v: crate::Value) {}

    /// The runtime has dropped one reference to `v`, a heap object.
    #[inline(always)]
    fn release(_heap: &mut Self::Heap, _v: crate::Value) {}

    /// A hash of the heap object `v` for `eq?` and `eqv?` tables, the same
    /// for as long as `v` lives.
    ///
    /// The default is derived from the address, which holds because no
    /// strategy moves objects (ADR 0003). A strategy that moves them must
    /// override this to return a hash stored in the object (a lazily added
    /// field, or a side table), or the tables built on it break.
    #[inline(always)]
    fn identity_hash(v: crate::Value) -> u64 {
        v.address() >> 3
    }

    /// The runtime holds `bytes` bytes outside the heap that live and die
    /// with an object it is about to allocate, as a module's code does: a
    /// counting strategy counts them as allocated, so epochs come as often
    /// as they would if the heap held them.
    #[inline(always)]
    fn charge(_heap: &mut Self::Heap, _bytes: usize) {}

    /// `v`, an object of the pool (ADR 0020), was just built with its
    /// header, if it has one, written. The strategy makes it a constant that
    /// is never counted, moved or freed: counting sets a headered object's
    /// count to its maximum, so it is sticky.
    #[inline(always)]
    fn freeze(_v: crate::Value) {}

    /// `v` was just allocated, its fields not yet written.
    #[inline(always)]
    fn allocated(_heap: &mut Self::Heap, _v: crate::Value) {}

    /// `new`, any value, was stored into a field of an object just
    /// allocated.
    #[inline(always)]
    fn init(_heap: &mut Self::Heap, _new: crate::Value) {}

    /// `new` was stored over `old` in a field of an object or a variable's
    /// cell: the store hook (ADR 0003). Either may be any value.
    #[inline(always)]
    fn write(_heap: &mut Self::Heap, _old: crate::Value, _new: crate::Value) {}

    /// Whether the strategy counts exactly `n` references to `v`, a heap
    /// object. A strategy that counts nothing never says so.
    ///
    /// Under precise counting a count of one means that only one reference
    /// exists, so a procedure whose caller passed that one can reuse `v`'s
    /// memory, since nothing can tell. Deferred counting leaves out live
    /// frames, so there the caller must know that no frame but its own
    /// holds `v`; it does count what the frames of a continuation hold.
    ///
    /// Every other reference that can still reach `v` must be counted, or
    /// make this false. A weak reference, once there are any (ADR 0025), is
    /// neither by itself: a weak table's key would change under it.
    #[inline(always)]
    fn has_count(_v: crate::Value, _n: usize) -> bool {
        false
    }

    // Epochs, for counting strategies: the runtime runs them, scanning the
    // stack and walking what it frees.

    /// Whether the strategy counts references, so the runtime runs epochs
    /// and keeps every frame slot a valid value.
    const COUNTS: bool = false;

    /// Whether the strategy counts references from frame slots too: the VM
    /// counts each slot store in and the value it replaces out, the
    /// ownership pass places `move` and `drop` in each function as it loads
    /// (`vali_bytecode::ownership`), so a returning frame counts out only
    /// its closure, and an epoch scans no stack. Implies `COUNTS`.
    const PRECISE: bool = false;

    /// Whether an epoch is due at the next safepoint.
    #[inline(always)]
    fn epoch_due(_heap: &Self::Heap) -> bool {
        false
    }

    /// The zero-count table, taken: objects whose count reached zero.
    fn take_zct(_heap: &mut Self::Heap) -> Vec<crate::Value> {
        Vec::new()
    }

    /// Whether `v` waits in the zero-count table.
    fn in_zct(_heap: &Self::Heap, _v: crate::Value) -> bool {
        false
    }

    /// `v`, taken from the zero-count table, no longer waits there. Returns
    /// whether nothing refers to it, so it is to be freed.
    fn leave_zct(_heap: &mut Self::Heap, _v: crate::Value) -> bool {
        false
    }

    /// Counts `v` down as a reference from an object being freed goes.
    /// Returns whether it is to be freed now: nothing refers to it, and it
    /// does not wait in the zero-count table.
    fn release_child(_heap: &mut Self::Heap, _v: crate::Value) -> bool {
        false
    }

    /// Frees `v`, of `words` words.
    ///
    /// # Safety
    ///
    /// Nothing may refer to `v`, and nothing may use it afterwards.
    unsafe fn free(_heap: &mut Self::Heap, _v: crate::Value, _words: usize) {}

    /// Frees cycles of garbage if a collection is due, or if `force`,
    /// calling `finalize` with each object as it frees it.
    ///
    /// # Safety
    ///
    /// Called in an epoch, with the stack's references counted in and the
    /// zero-count table emptied, so every count is exact. `describe` must
    /// describe the runtime's objects.
    unsafe fn collect_cycles(
        _heap: &mut Self::Heap,
        _describe: crate::cycles::Describe,
        _finalize: &mut dyn FnMut(crate::Value),
        _force: bool,
    ) {
    }

    /// An epoch has finished.
    fn epoch_done(_heap: &mut Self::Heap) {}
}

/// A memory strategy: every capability trait together.
pub trait Strategy: Allocate + References {
    /// The strategy's name, as `vali build -m` spells it.
    const NAME: &'static str;
}
