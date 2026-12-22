//! A task: one thread of Scheme execution within an isolate (ADR 0008).
//!
//! An isolate runs its tasks concurrently but not in parallel; they share
//! its heap, its library instances and its symbols. What each needs for
//! itself is here: its stack, the continuation below the stack, the call
//! a Rust procedure left to be made, the `%catch`es in effect and the
//! dynamic state. [`Cx`](crate::Cx) holds the current task, and a table of
//! tasks whose runs paused (ADR 0026 #19 to #21), which resuming swaps in.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::code::ModuleId;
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
    /// The libraries this run registered whose bodies have not returned
    /// yet, each with the module loaded for it
    /// (`Cx::register_instantiating`).
    pub(crate) instantiating: Vec<(Box<str>, ModuleId)>,
    /// Which future's task this is, from 1, or 0 for a call's own: a
    /// continuation captured in a future's task runs only in it (ADR 0026
    /// #25).
    pub(crate) id: u64,
    /// Which of its call's tasks this one works for, so links to the
    /// libraries that one is instantiating (ADR 0027 #9): itself, or for a
    /// call made with `call_in`, the task whose bridge made it, which
    /// waits for it.
    pub(crate) works_for: u64,
    /// The flag its run has kept since it first paused, which its
    /// [`Paused`] sets when dropped: one for the run's whole life, so a
    /// call waiting for a library the run instantiates watches the one
    /// that is set, however often the run pauses (ADR 0026 #29).
    pub(crate) closed: Option<Arc<Closed>>,
    /// For a callback's task, the tasks of the runs it is nested in, the
    /// one whose bridge made it first: a continuation captured in one of
    /// them escapes to it (ADR 0004 #10). `None` for a call's own task and
    /// a future's.
    pub(crate) outer: Option<Arc<Outer>>,
    /// For a callback's task, the winders it started with, which are its
    /// bridge's run's: it leaves only its own extent, and `exit` unwinds
    /// only that far (ADR 0004 #10).
    pub(crate) base_winders: Option<crate::Handle>,
    /// What the callbacks of the bridge call running now, or that the run
    /// waits on, are nested in, once it made a callback's context: this
    /// run, at this call. It ends when the call does.
    pub(crate) linked_call: Option<Arc<Outer>>,
}

/// The runs a callback's run is nested in, as a list its callbacks share:
/// the run whose bridge made it, then the runs that one is nested in. Each
/// is named by its task, which its continuations name, and by the flag of
/// its pause, which an escape to it names, since a task's id is not
/// unique to one run: every host call's own is 0. Each also names the
/// bridge call the callback nested in it came from, by its count of them:
/// a callback may escape to the run only while the run waits on that call.
/// And each keeps how many `%catch`es the run had waiting at that call,
/// which a raise no catch of the callback's run takes escapes to.
pub(crate) struct Outer {
    pub(crate) task: u64,
    pub(crate) run: Arc<Closed>,
    pub(crate) call: u64,
    pub(crate) catches: usize,
    /// The runs further out: cut off once this one has gone on, since an
    /// escape can't pass it. Otherwise a callback that schedules the next, as
    /// a timer does, would keep every run before it.
    pub(crate) next: std::sync::Mutex<Option<Arc<Outer>>>,
}

/// Whether a run a callback's run is nested in can be reached from it.
pub(crate) enum Reach {
    /// It and every run between still wait on the bridge calls their
    /// callbacks came from.
    Live(Arc<Outer>),
    /// One of them has gone on from its bridge call.
    Returned,
    /// The callback's run is not nested in it.
    Absent,
}

impl Outer {
    fn next(&self) -> Option<Arc<Outer>> {
        self.next.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Forgets the runs further out, which no escape reaches through this
    /// one any more.
    pub(crate) fn cut(&self) {
        let next = self.next.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(next);
    }

    /// The innermost of them whose task is `task`, and whether every run
    /// out to it still waits on its bridge call: an escape to it passes
    /// through each.
    pub(crate) fn reach(this: &Option<Arc<Outer>>, task: u64) -> Reach {
        let mut live = true;
        let mut at = this.clone();
        while let Some(outer) = at {
            live &= outer.live();
            if outer.task == task {
                return if live {
                    Reach::Live(outer)
                } else {
                    Reach::Returned
                };
            }
            at = outer.next();
        }
        Reach::Absent
    }

    /// Whether a `%catch` of one of them takes a raise no catch of the
    /// callback's run takes: one of a run out to the first that has gone
    /// on from its bridge call.
    pub(crate) fn catch_reachable(this: &Option<Arc<Outer>>) -> bool {
        let mut at = this.clone();
        while let Some(outer) = at {
            if !outer.live() {
                return false;
            }
            if outer.catches > 0 {
                return true;
            }
            at = outer.next();
        }
        false
    }

    /// The innermost of them that is `run`, if one is.
    pub(crate) fn find_run(this: &Option<Arc<Outer>>, run: &Arc<Closed>) -> Option<Arc<Outer>> {
        let mut at = this.clone();
        while let Some(outer) = at {
            if Arc::ptr_eq(&outer.run, run) {
                return Some(outer);
            }
            at = outer.next();
        }
        None
    }

    /// Whether the run still waits on the bridge call: it has not gone on
    /// from it, nor been dropped, as a future that loses a race is.
    pub(crate) fn live(&self) -> bool {
        self.run.calls() == self.call && !self.run.load(Ordering::Acquire)
    }
}

/// A run interrupted while its bridge's future is polled inline: its task,
/// and the frame that called the bridge, which a collection scans as it
/// would a paused run's (ADR 0004 #10).
pub(crate) struct OuterRun {
    pub(crate) task: Task,
    pub(crate) fp: *mut u64,
    /// What of the frame to scan: `None` for the entry frame, which holds
    /// nothing live, `Some(None)` for a bytecode function's whole frame,
    /// `Some(Some(n))` for the first `n` slots of a tail-called bridge's.
    pub(crate) scan: Option<Option<usize>>,
}

// SAFETY: as `Pending`'s: the frame is in the task's own stack.
unsafe impl Send for OuterRun {}

/// The frame that called a synchronous bridge, and what of it a
/// collection scans if a call the bridge blocks on sets its run aside, as
/// `OuterRun::scan` says.
#[derive(Clone, Copy)]
pub(crate) struct BridgeFrame {
    pub(crate) fp: *mut u64,
    pub(crate) scan: Option<Option<usize>>,
}

// SAFETY: as `OuterRun`'s.
unsafe impl Send for BridgeFrame {}

/// The bit that marks a callback's task id, apart from futures'.
pub(crate) const CALLBACK_TASK: u64 = 1 << 62;

/// What a callback's run takes from the run whose bridge made it, as that
/// run was at the call (ADR 0004 #10): the runs it is nested in, with the
/// catches they have waiting, and the dynamic state, which it starts with.
pub(crate) struct Link {
    pub(crate) outer: Option<Arc<Outer>>,
    pub(crate) dynamic: [crate::Handle; 3],
}

/// A run that ends by escaping to a run it is nested in (ADR 0004 #10):
/// the target task, what it does there, and the dynamic state the escape
/// left, which that run takes on before it acts. Kept in the account of
/// the chain of calls it is in, so it goes with the call.
pub(crate) struct Escape {
    /// The flag of the target run's pause, and the bridge call it waits on.
    pub(crate) target: Arc<Closed>,
    pub(crate) call: u64,
    pub(crate) kind: EscapeKind,
    pub(crate) dynamic: [crate::Handle; 3],
    /// Ends the call of the callback that escaped once this goes, taken or
    /// not: held for its drop.
    #[allow(dead_code)]
    pub(crate) done: EscapeDone,
}

pub(crate) enum EscapeKind {
    /// Return `value` to the continuation `k`, as `%continue` does.
    Continue {
        k: crate::Handle,
        value: crate::Handle,
    },
    /// Raise to the target's innermost `%catch`, as `%raise` does.
    Raise(crate::Error),
    /// Call `thunk` in place of the bridge call, in the target's own
    /// dynamic state: how a continuation escapes, so that the target
    /// leaves its own extent itself, and only once it takes the escape.
    Call { thunk: crate::Handle },
}

/// Whether an escape has gone, and the waker of the call that left it,
/// which completes then.
pub(crate) struct EscapeWait {
    /// The flag of the target run's pause: once that is dropped, nothing
    /// takes the escape, which its account may still hold.
    target: Arc<Closed>,
    gone: AtomicBool,
    waker: std::sync::Mutex<Option<std::task::Waker>>,
}

impl EscapeWait {
    pub(crate) fn new(target: Arc<Closed>) -> EscapeWait {
        EscapeWait {
            target,
            gone: AtomicBool::new(false),
            waker: std::sync::Mutex::new(None),
        }
    }

    /// Whether the escape has gone, or its target was dropped; if not,
    /// `waker` is woken when either happens.
    pub(crate) fn gone(&self, waker: &std::task::Waker) -> bool {
        let gone = || self.gone.load(Ordering::Acquire) || self.target.load(Ordering::Acquire);
        if gone() {
            return true;
        }
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker.clone());
        self.target.wake_when_closed(waker);
        gone()
    }
}

/// An escape's hold on its [`EscapeWait`], which marks it gone when
/// dropped.
pub(crate) struct EscapeDone(pub(crate) Arc<EscapeWait>);

impl Drop for EscapeDone {
    fn drop(&mut self) {
        self.0.gone.store(true, Ordering::Release);
        let waker = self
            .0
            .waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(waker) = waker {
            waker.wake();
        }
    }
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
    /// For a run waiting on an async bridge's future, where its result goes
    /// (ADR 0026 #20); `None` for a run out of fuel.
    pub(crate) delivery: Option<Delivery>,
    /// For a run that paused before a call into Rust it could not afford
    /// (ADR 0026 #8), the call to make as it resumes.
    pub(crate) retry: Option<Retry>,
}

/// A call into Rust a paused run makes as it resumes, paying its cost then,
/// out of the fuel it resumes with, however much that is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Retry {
    /// An ordinary call from the frame at `fp`, as `call base, argc` makes.
    Call {
        base: usize,
        argc: usize,
        resume: u64,
    },
    /// A tail call: the frame at `fp` holds the procedure in slot 0 and its
    /// arguments after it.
    TailCall { argc: usize },
}

/// Where the result of an async bridge's call goes when the run resumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The host called the bridge: the result is the run's. `fp` is the
    /// entry frame.
    Entry,
    /// A tail call: the result is the return of the frame it replaced,
    /// which `fp` is, the bridge's closure in slot 0.
    Return,
    /// An ordinary call from the frame at `fp`: the result goes in its
    /// slot `base + 3`, and the run goes on at `pc`. With `catch`, the
    /// bridge was a `%catch`'s thunk, which returns then.
    Slot { base: usize, catch: bool },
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
            id: 0,
            works_for: 0,
            closed: None,
            outer: None,
            base_winders: None,
            linked_call: None,
        }
    }
}

/// What an async bridge's future resolves to: a conversion of its output,
/// run under the isolate's lock, which gives the call's result.
pub type Deliver =
    Box<dyn FnOnce(&mut dyn crate::bridge::Context) -> Result<Value, crate::Error> + Send>;

/// An async bridge's future, which a [`Call`](crate::Call) polls outside
/// the isolate's lock (ADR 0026 #13 and #14).
pub type Deferred = std::pin::Pin<Box<dyn std::future::Future<Output = Deliver> + Send>>;

/// The future a paused run waits on, and the bridge it came from, which
/// errors name.
pub(crate) struct Awaiting {
    /// The future, until it resolves.
    pub(crate) future: Option<Deferred>,
    pub(crate) bridge: Box<str>,
    /// What it resolved to, to deliver as the run resumes.
    pub(crate) answer: Option<Deliver>,
    /// Whether it was polled inline, as the bridge returned, so the poll
    /// that paused does not poll it again: it said `Pending`, and is woken
    /// when it can go on (ADR 0004 #10).
    pub(crate) polled: bool,
}

impl Paused {
    /// Polls the future the run waits on, if it waits on one, outside the
    /// isolate's lock: `Ready` once there is nothing to wait for.
    pub(crate) fn poll_awaiting(
        &mut self,
        task: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        let Some(awaiting) = &mut self.awaiting else {
            return std::task::Poll::Ready(());
        };
        if let Some(future) = &mut awaiting.future {
            let answer = std::task::ready!(future.as_mut().poll(task));
            awaiting.answer = Some(answer);
            awaiting.future = None;
        }
        std::task::Poll::Ready(())
    }

    /// The bridge whose future the run waits on, if it waits on one.
    pub(crate) fn bridge(&self) -> Option<&str> {
        self.awaiting.as_ref().map(|a| &*a.bridge)
    }

    /// Whether the run waits on a future that has not resolved.
    pub(crate) fn waiting(&self) -> bool {
        self.awaiting.as_ref().is_some_and(|a| a.future.is_some())
    }

    /// Whether the future was just polled inline, clearing the mark: the
    /// poll that paused the run leaves it to its waker.
    pub(crate) fn take_polled(&mut self) -> bool {
        self.awaiting
            .as_mut()
            .is_some_and(|a| std::mem::take(&mut a.polled))
    }

    /// Drops the future the run waits on, for a callback's escape the run
    /// goes on from instead of its answer (ADR 0004 #10).
    pub(crate) fn drop_awaited(&mut self) {
        if let Some(awaiting) = &mut self.awaiting {
            awaiting.future = None;
            awaiting.answer = Some(Box::new(|_| Ok(Value::UNSPECIFIED)));
        }
    }
}

/// A task whose run paused, in the isolate's table of them.
pub(crate) struct Parked {
    pub(crate) task: Task,
    /// Set when its [`Paused`] is dropped: the isolate tears the run down
    /// at its next entry (ADR 0026 #23).
    pub(crate) closed: Arc<Closed>,
}

/// An isolate's parked tasks, each in a slot its [`Paused`] names. Parking
/// one, taking it back and finding that none was dropped take the same time
/// however many there are, since each pause of a busy task does all three.
#[derive(Default)]
pub(crate) struct ParkedTasks {
    slots: Vec<Option<Parked>>,
    /// The empty slots.
    free: Vec<usize>,
    /// Set when the [`Paused`] of any of them is dropped.
    any_closed: Arc<AtomicBool>,
}

impl ParkedTasks {
    /// The flag for a run that pauses for the first time.
    pub(crate) fn new_closed(&self) -> Arc<Closed> {
        Arc::new(Closed {
            flag: AtomicBool::new(false),
            any: Arc::clone(&self.any_closed),
            wakers: std::sync::Mutex::default(),
            poller: std::sync::Mutex::new(None),
            escapable: AtomicBool::new(false),
            calls: AtomicU64::new(0),
        })
    }

    /// Parks `parked`, and returns its slot.
    pub(crate) fn insert(&mut self, parked: Parked) -> usize {
        match self.free.pop() {
            Some(slot) => {
                self.slots[slot] = Some(parked);
                slot
            }
            None => {
                self.slots.push(Some(parked));
                self.slots.len() - 1
            }
        }
    }

    /// Takes the task in `slot` out, if it is the one `closed` is of.
    pub(crate) fn take(&mut self, slot: usize, closed: &Arc<Closed>) -> Option<Parked> {
        let entry = self.slots.get_mut(slot)?;
        let parked = entry.take_if(|p| Arc::ptr_eq(&p.closed, closed))?;
        self.free.push(slot);
        Some(parked)
    }

    /// Whether the [`Paused`] of any was dropped since this was last asked,
    /// so that `take_closed` is to be called.
    pub(crate) fn any_closed(&self) -> bool {
        // Set after the task's own flag, so seeing it is seeing that.
        self.any_closed.swap(false, Ordering::AcqRel)
    }

    /// Takes out the next task, from the slot `from` on, whose [`Paused`]
    /// was dropped, and moves `from` past it. One at a time, so those not
    /// torn down yet still count as parked.
    pub(crate) fn take_closed(&mut self, from: &mut usize) -> Option<Parked> {
        while let Some(entry) = self.slots.get_mut(*from) {
            let slot = *from;
            *from += 1;
            if let Some(parked) = entry.take_if(|p| p.closed.load(Ordering::Acquire)) {
                self.free.push(slot);
                return Some(parked);
            }
        }
        None
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Parked> {
        self.slots.iter().flatten()
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Whether a paused run's [`Paused`] was dropped, and the wakers of the
/// calls waiting for the libraries it is instantiating, which wake to have
/// the run torn down (ADR 0026 #29).
pub(crate) struct Closed {
    flag: AtomicBool,
    /// Its isolate's `ParkedTasks::any_closed`.
    any: Arc<AtomicBool>,
    wakers: std::sync::Mutex<Vec<std::task::Waker>>,
    /// The waker of the poll that last found the run waiting on its
    /// bridge's future, which an escape to the run wakes, however the
    /// callback that escaped was driven: kept only once a callback made in
    /// the run could escape to it.
    poller: std::sync::Mutex<Option<std::task::Waker>>,
    escapable: AtomicBool,
    /// How many of the run's bridge calls that made a callback's context
    /// have ended.
    calls: AtomicU64,
}

impl Closed {
    /// How many of the run's linked bridge calls have ended.
    pub(crate) fn calls(&self) -> u64 {
        self.calls.load(Ordering::Acquire)
    }

    /// Notes that a linked bridge call ended: the callbacks it made can no
    /// longer escape to the run.
    pub(crate) fn end_call(&self) {
        self.calls.fetch_add(1, Ordering::AcqRel);
    }

    /// Notes that a callback made in the run could escape to it.
    pub(crate) fn may_be_escaped_to(&self) {
        self.escapable.store(true, Ordering::Release);
    }

    /// Notes `waker` as the one to wake when the run is escaped to, if a
    /// callback could escape to it.
    pub(crate) fn set_poller(&self, waker: &std::task::Waker) {
        if !self.escapable.load(Ordering::Acquire) {
            return;
        }
        let mut poller = self.poller.lock().unwrap_or_else(|e| e.into_inner());
        if !poller.as_ref().is_some_and(|w| w.will_wake(waker)) {
            *poller = Some(waker.clone());
        }
    }

    /// Wakes the poll that last found the run waiting, if one did.
    pub(crate) fn wake_poller(&self) {
        let poller = self
            .poller
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(waker) = poller {
            waker.wake();
        }
    }

    pub(crate) fn load(&self, order: Ordering) -> bool {
        self.flag.load(order)
    }

    /// Sets it, waking the calls waiting for it.
    pub(crate) fn close(&self) {
        self.flag.store(true, Ordering::Release);
        self.any.store(true, Ordering::Release);
        drop(self.poller.lock().unwrap_or_else(|e| e.into_inner()).take());
        let wakers = std::mem::take(&mut *self.wakers.lock().unwrap_or_else(|e| e.into_inner()));
        for waker in wakers {
            waker.wake();
        }
    }

    /// Wakes `waker` once it is set.
    pub(crate) fn wake_when_closed(&self, waker: &std::task::Waker) {
        let mut wakers = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        if !wakers.iter().any(|w| w.will_wake(waker)) {
            wakers.push(waker.clone());
        }
    }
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
    pub(crate) closed: Option<Arc<Closed>>,
    /// For a run paused at an async bridge, the future it waits on, until
    /// it resolves.
    pub(crate) awaiting: Option<Awaiting>,
}

impl Paused {
    /// Takes the run back to resume it, so dropping this does not discard
    /// it.
    pub(crate) fn claim(mut self) -> (usize, Arc<Closed>) {
        let closed = self.closed.take().expect("a paused run is claimed once");
        (self.slot, closed)
    }
}

impl Drop for Paused {
    fn drop(&mut self) {
        if let Some(closed) = &self.closed {
            closed.close();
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
    /// It paused, out of fuel or waiting on an async bridge's future.
    Paused(Paused),
}

/// A panic that poisoned an isolate ([`Cx::take_panic`](crate::Cx::take_panic)).
#[doc(hidden)]
pub struct Panic {
    /// The bridge or primitive that panicked, and what it said.
    pub(crate) what: String,
    pub(crate) payload: Box<dyn std::any::Any + Send>,
}

impl std::fmt::Debug for Panic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Panic").field("what", &self.what).finish()
    }
}
