//! A task: one thread of Scheme execution within an isolate (ADR 0008).
//!
//! An isolate runs its tasks concurrently but not in parallel; they share
//! its heap, its library instances and its symbols. What each needs for
//! itself is here: its stack, the continuation below the stack, the call
//! a Rust procedure left to be made, the `%catch`es in effect and the
//! dynamic state. [`Cx`](crate::Cx) holds the current task, and a table of
//! tasks whose runs paused (ADR 0026 #19 to #21), which resuming swaps in.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::stack::{Segment, View};
use crate::value::Value;
use crate::vm::Catch;

/// A task's own state, apart from its isolate's.
pub(crate) struct Task {
    /// The stack: a chain of segments, the current one last, created on
    /// first use.
    pub(crate) stack: Vec<View>,
    /// The continuation the outermost live frame returns into, when that
    /// frame's caller is sealed: the one whose own frames hold the caller.
    /// `#f` otherwise.
    pub(crate) below: Value,
    /// A segment kept after the stack shrinks, so a call that keeps
    /// crossing a segment boundary does not allocate each time.
    pub(crate) spare: Option<Segment>,
    /// Words allocated to the stack, the spare included.
    pub(crate) stack_words: usize,
    /// A tail call a Rust procedure asked for, made when it returns.
    pub(crate) tail_call: Option<(Value, Vec<Value>)>,
    /// The `%catch`es whose thunks are running, innermost last.
    pub(crate) catches: Vec<Catch>,
    /// The dynamic state (scheme base) keeps: `dynamic-wind`'s winders,
    /// the exception handlers and the parameterization, each a list. Every
    /// host call starts with them empty (`continuations`).
    pub(crate) dynamic: [Value; 3],
    /// Where the run stopped, while it is paused.
    pub(crate) pending: Option<Pending>,
    /// The libraries `eval` registered in this run whose bodies have not
    /// returned yet (`Cx::register_instantiating`).
    pub(crate) instantiating: Vec<Box<str>>,
}

/// Where a paused run stopped: the registers `interpret` keeps in locals,
/// between two instructions (ADR 0026 #19). The innermost frame's closure
/// gives the code and module to resume in.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pending {
    /// The innermost frame.
    pub(crate) fp: *mut u64,
    /// The next instruction of its function.
    pub(crate) pc: usize,
    /// The end of the segment the frame is in.
    pub(crate) limit: *mut u64,
    /// Under precise counting, how many slots the innermost frame has.
    pub(crate) frame_slots: usize,
    /// The run's entry frame, which a captured continuation may hold by
    /// now: its address tells the bottom frame's caller apart.
    pub(crate) top: *mut u64,
}

// SAFETY: the pointers point into the task's own stack, which moves between
// threads only whole, with the task (ADR 0008).
unsafe impl Send for Pending {}

impl Task {
    /// A task that has not run yet: no stack, empty dynamic state.
    pub(crate) fn new() -> Task {
        Task {
            stack: Vec::new(),
            below: Value::FALSE,
            spare: None,
            stack_words: 0,
            tail_call: None,
            catches: Vec::new(),
            dynamic: [Value::EMPTY_LIST; 3],
            pending: None,
            instantiating: Vec::new(),
        }
    }
}

/// A task whose run paused, in the isolate's table of them.
pub(crate) struct Parked {
    pub(crate) task: Task,
    /// Set when its [`Paused`] is dropped: the isolate tears the run down
    /// at its next entry (ADR 0026 #23).
    pub(crate) closed: Arc<AtomicBool>,
}

/// A run that paused because its fuel ran out, its task parked in the
/// isolate, which a [`Call`](crate::Call) holds: [`Cx::resume`](crate::Cx::resume) runs it on, and
/// dropping it discards the run, which the isolate tears down at its next
/// entry, running no `dynamic-wind` after-thunk (ADR 0026 #10 and #23).
///
/// Dropping it takes no lock and needs no isolate. Until the isolate tears
/// the run down, its stack counts against the stack limit and its values
/// stay live.
#[doc(hidden)]
#[must_use = "dropping a paused run discards it"]
pub struct Paused {
    pub(crate) slot: usize,
    /// `None` once the run is claimed back by `resume`.
    pub(crate) closed: Option<Arc<AtomicBool>>,
}

impl Paused {
    /// Takes the run back to resume it, so dropping this does not discard
    /// it.
    pub(crate) fn claim(mut self) -> (usize, Arc<AtomicBool>) {
        let closed = self.closed.take().expect("a paused run is claimed once");
        (self.slot, closed)
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Some(closed) = &self.closed {
            closed.store(true, Ordering::Release);
        }
    }
}

impl std::fmt::Debug for Paused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paused").field("slot", &self.slot).finish()
    }
}

/// How a run that may pause ended (`Cx::start`, `Cx::resume`).
#[doc(hidden)]
#[derive(Debug)]
#[must_use = "dropping a paused run discards it"]
pub enum Run {
    /// It returned this value.
    Returned(crate::Handle),
    /// It paused, out of fuel.
    Paused(Paused),
}
