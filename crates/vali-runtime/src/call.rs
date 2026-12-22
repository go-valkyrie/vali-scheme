//! Calls into Scheme, as futures (ADR 0026 #4 to #10).
//!
//! A [`Callable`] is a procedure prepared once, with the [`CallOptions`] its
//! calls start with, and a [`SchemeFn`] is one with Rust types for its
//! arguments and result. Calling either gives a [`Call`], a future that
//! runs the procedure when it is driven: awaited, spawned, or given to any
//! executor's `block_on`. A `Call` that runs out of fuel completes with
//! [`Stopped::OutOfFuel`], which hands the paused run back as a new `Call`
//! to refuel and drive again, or to drop. Dropping a `Call` in any state
//! discards its run (ADR 0026 #23).

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use crate::bridge::{Context as Scheme, FromScheme, IntoScheme};
use crate::handle::{Error, Handle};
use crate::runtime::{Runtime, Smol};
use crate::task::Paused;

/// How a call runs: one plain struct for every call (ADR 0026 #9).
///
/// ```
/// # use vali_runtime::CallOptions;
/// let options = CallOptions { fuel: Some(1_000_000), ..Default::default() };
/// # assert_eq!(options.poll_budget, None);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallOptions {
    /// The most fuel the call may use, or `None`, unlimited: procedures
    /// entered and backward jumps taken. Past it the call completes with
    /// [`Stopped::OutOfFuel`]. Only a metered isolate (`HeapConfig::metered`)
    /// supports it: on any other the call fails with [`Error::NotMetered`].
    pub fuel: Option<u64>,
    /// How much fuel a poll may spend before the call yields to its
    /// executor, or `None`, never: a precaution for code not trusted to
    /// await (ADR 0026 #12). It counts in an unmetered isolate too, for the
    /// call's own polls.
    pub poll_budget: Option<u64>,
    /// How much fuel a task may spend before another of the call's tasks
    /// runs, while the call has tasks `spawn` started, or `None`, the
    /// default of [`DEFAULT_SLICE`] (ADR 0027 #5). It counts in an
    /// unmetered isolate too; `Some(u64::MAX)` turns preemption off.
    pub slice: Option<u64>,
}

/// A task's slice when [`CallOptions::slice`] is `None`: about 20 µs.
pub const DEFAULT_SLICE: u64 = 1024;

/// Converts a returned value to a call's result, under the isolate's lock.
pub(crate) type Finish<'a> = &'a mut dyn FnMut(&mut dyn Scheme, &Handle) -> Result<(), Error>;

/// The strategy-erased side of an isolate that drives its calls.
pub(crate) trait Drive: Send + Sync {
    /// Whether the isolate counts fuel.
    fn metered(&self) -> bool;
    /// Polls `run`: takes the isolate's lock, or queues the waker, and runs
    /// it until it returns, fails or pauses. A value it returns goes to
    /// `finish` before the lock is released.
    fn poll_run(
        &self,
        run: &mut CallState,
        task: &mut Context<'_>,
        finish: Finish<'_>,
    ) -> Poll<Result<(), Stop>>;
    /// Drives a call to its end from a synchronous bridge running on this
    /// thread, under the isolate's lock: `poll` polls it, and is `true`
    /// once it is done. The first poll runs inline; if the call waits,
    /// `wait` runs the rest with the isolate handed over, or is `false` if
    /// the thread cannot block (ADR 0004 #10).
    fn block(
        &self,
        account: &Account,
        wait: &mut dyn FnMut(&mut dyn FnMut()) -> bool,
        poll: &mut dyn FnMut(&mut Context<'_>) -> bool,
    ) -> Result<(), Error>;
}

/// How a poll of a run that did not return ended.
pub(crate) enum Stop {
    /// It is parked, out of fuel.
    OutOfFuel,
    /// It failed, or could not start.
    Failed(Error),
}

/// Rust arguments, converted to handles under the isolate's lock.
type Convert = Box<dyn FnOnce(&mut dyn Scheme) -> Result<Vec<Handle>, Error> + Send>;

/// A call's arguments, as it was given them.
pub(crate) enum CallArgs {
    Handles(Vec<Handle>),
    Rust(Convert),
}

/// What a call has left to do: start, resume, or nothing.
pub(crate) enum Step {
    Start {
        procedure: Handle,
        args: CallArgs,
        /// The task of the call it works for (`Task::works_for`).
        task: u64,
        /// For a callback, what it takes from the run whose bridge made it
        /// (ADR 0004 #10).
        link: Option<Arc<crate::task::Link>>,
    },
    /// Nothing more: the run escaped to a run it is nested in, which drops
    /// this call with the bridge that made it. Driven elsewhere, it fails
    /// with [`Error::Escaped`] once the escape has gone, taken or not.
    Escaped(Option<Arc<crate::task::EscapeWait>>),
    Resume(Paused),
    /// Fail at the first poll: a call that could not be made.
    Fail(Error),
}

/// The account a chain of calls shares: a call the host makes, and those
/// made in its context with `call_in` (ADR 0026 #9 and #15). Its fuel and
/// poll budget are the root call's options, and what each call in the
/// chain spends counts against them.
pub(crate) struct Account {
    used: AtomicU64,
    /// The fuel limit, `u64::MAX` for none.
    fuel: AtomicU64,
    /// The poll budget, `u64::MAX` for none.
    poll_budget: AtomicU64,
    /// The slice, `u64::MAX` for none.
    slice: AtomicU64,
    /// Whether the slice was left to be the default.
    default_slice: AtomicBool,
    /// How many tasks `spawn` started in the chain have not ended.
    live: AtomicUsize,
    /// Set once the root call has completed or been dropped: the calls in
    /// its context fail with `CallClosed` from then on.
    closed: AtomicBool,
    /// Whether a call in the chain is waiting for fuel, and the wakers of
    /// those that are, woken as the root call is driven again.
    starving: AtomicBool,
    starved: Mutex<Vec<Waker>>,
    /// The fuel the chain had used when the root call's poll began: every
    /// run the poll drives measures the poll budget from it, so a poll
    /// spends one budget however many runs it drives (ADR 0026 #12).
    poll_start: AtomicU64,
    /// The thread polling the root call, as `isolate::thread_token`
    /// numbers it, or zero between polls: a run driven anywhere else
    /// measures the budget from its own start.
    polling: AtomicU64,
    /// The root call's waker, from its last poll: a call in the chain
    /// that waits for fuel wakes it, so the host learns of it however the
    /// waiting call is driven, and a spawned task that becomes ready, so
    /// the root runs it.
    root: Mutex<Option<Waker>>,
    /// Whether the root call stopped for fuel because a call in the chain
    /// waited for it: its next poll lets the waiting calls try again.
    handed: AtomicBool,
    /// Whether the root call's own run spent its last poll's budget: the
    /// spawned tasks go first in the next, so a budget smaller than a
    /// slice cannot keep them from running.
    spawned_first: AtomicBool,
    /// The tasks `spawn` started in the chain, by number, which the root
    /// call runs while its own run waits, and which closing the account
    /// cancels (ADR 0027 #1 and #3). One running is out of it.
    spawned: Mutex<BTreeMap<u64, crate::futures::Spawned>>,
    /// The numbers of those ready to run, each once, in the order they
    /// became ready.
    ready: Mutex<VecDeque<u64>>,
    /// The number the next task spawned gets.
    next_task: AtomicU64,
    /// The escapes callbacks in the chain ended with, each until the run
    /// it escapes to goes on from it (ADR 0004 #10), and how many there
    /// are, which a run's resumption checks without the lock. Dropped with
    /// the account, so with the call.
    escapes: Mutex<Vec<crate::task::Escape>>,
    escape_count: AtomicUsize,
}

impl Account {
    fn escapes(&self) -> MutexGuard<'_, Vec<crate::task::Escape>> {
        self.escapes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps `escape` for its target, and wakes the poll waiting on that
    /// run's bridge, however the callback was driven. Escapes to runs
    /// dropped since, or to bridge calls that have ended, go.
    pub(crate) fn leave_escape(&self, escape: crate::task::Escape) {
        let target = Arc::clone(&escape.target);
        let stale = {
            let mut escapes = self.escapes();
            let stale: Vec<_> = escapes
                .extract_if(.., |e| {
                    e.target.load(Ordering::Acquire) || e.call != e.target.calls()
                })
                .collect();
            escapes.push(escape);
            self.escape_count.store(escapes.len(), Ordering::Release);
            stale
        };
        drop(stale);
        target.wake_poller();
    }

    /// Whether a callback in the chain escaped to the run whose pause
    /// `run` flags, from the bridge call it waits on.
    pub(crate) fn escapes_to(&self, run: &Arc<crate::task::Closed>) -> bool {
        self.escape_count.load(Ordering::Acquire) > 0 && {
            let call = run.calls();
            self.escapes()
                .iter()
                .any(|e| Arc::ptr_eq(&e.target, run) && e.call == call)
        }
    }

    /// Whether a callback in the chain escaped to the run whose pause `run`
    /// flags, or to one of `outer`, the runs that one is nested in, from
    /// the bridge call it waits on.
    pub(crate) fn escapes_within(
        &self,
        run: Option<&Arc<crate::task::Closed>>,
        outer: &Option<Arc<crate::task::Outer>>,
    ) -> bool {
        if self.escape_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.escapes().iter().any(|e| {
            e.call == e.target.calls()
                && (run.is_some_and(|run| Arc::ptr_eq(&e.target, run))
                    || std::iter::successors(outer.as_deref(), |o| o.next.as_deref())
                        .any(|o| Arc::ptr_eq(&e.target, &o.run)))
        })
    }

    /// Takes the first escape to the run whose pause `run` flags from the
    /// bridge call it waits on, and drops the others to it: the run goes
    /// on from one.
    pub(crate) fn take_escape(
        &self,
        run: &Arc<crate::task::Closed>,
    ) -> Option<crate::task::Escape> {
        if self.escape_count.load(Ordering::Acquire) == 0 {
            return None;
        }
        let call = run.calls();
        let mut taken = {
            let mut escapes = self.escapes();
            let taken: Vec<_> = escapes
                .extract_if(.., |e| Arc::ptr_eq(&e.target, run))
                .collect();
            self.escape_count.store(escapes.len(), Ordering::Release);
            taken
        };
        let first = taken.iter().position(|e| e.call == call)?;
        Some(taken.swap_remove(first))
    }

    fn new(options: CallOptions) -> Arc<Account> {
        let account = Arc::new(Account {
            used: AtomicU64::new(0),
            fuel: AtomicU64::new(u64::MAX),
            poll_budget: AtomicU64::new(u64::MAX),
            slice: AtomicU64::new(DEFAULT_SLICE),
            default_slice: AtomicBool::new(true),
            live: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            starving: AtomicBool::new(false),
            starved: Mutex::new(Vec::new()),
            poll_start: AtomicU64::new(0),
            polling: AtomicU64::new(0),
            root: Mutex::new(None),
            handed: AtomicBool::new(false),
            spawned_first: AtomicBool::new(false),
            spawned: Mutex::new(BTreeMap::new()),
            ready: Mutex::new(VecDeque::new()),
            next_task: AtomicU64::new(0),
            escapes: Mutex::new(Vec::new()),
            escape_count: AtomicUsize::new(0),
        });
        account.set_options(options);
        account
    }

    pub(crate) fn options(&self) -> CallOptions {
        let some = |n: u64| (n != u64::MAX).then_some(n);
        CallOptions {
            fuel: some(self.fuel.load(Ordering::Relaxed)),
            poll_budget: some(self.poll_budget.load(Ordering::Relaxed)),
            slice: (!self.default_slice.load(Ordering::Relaxed)).then(|| self.slice_fuel()),
        }
    }

    fn set_options(&self, options: CallOptions) {
        let store =
            |to: &AtomicU64, n: Option<u64>| to.store(n.unwrap_or(u64::MAX), Ordering::Relaxed);
        store(&self.fuel, options.fuel);
        store(&self.poll_budget, options.poll_budget);
        self.slice
            .store(options.slice.unwrap_or(DEFAULT_SLICE), Ordering::Relaxed);
        self.default_slice
            .store(options.slice.is_none(), Ordering::Relaxed);
    }

    /// The fuel a task may spend before another runs: the slice, while the
    /// chain has spawned tasks that have not ended.
    pub(crate) fn slice(&self) -> Option<u64> {
        (self.live.load(Ordering::Acquire) > 0).then(|| self.slice.load(Ordering::Relaxed))
    }

    /// The slice, whether or not the chain has spawned tasks.
    pub(crate) fn slice_fuel(&self) -> u64 {
        self.slice.load(Ordering::Relaxed)
    }

    /// Counts tasks spawned, positive, or ended, negative.
    pub(crate) fn count_tasks(&self, by: isize) {
        if by >= 0 {
            self.live.fetch_add(by as usize, Ordering::AcqRel);
        } else {
            self.live.fetch_sub(by.unsigned_abs(), Ordering::AcqRel);
        }
    }

    /// The fuel the chain has used, metered or not.
    pub(crate) fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub(crate) fn spend(&self, fuel: u64) {
        self.used.fetch_add(fuel, Ordering::Relaxed);
    }

    fn add_fuel(&self, fuel: u64) {
        let _ = self
            .fuel
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |limit| {
                (limit != u64::MAX).then(|| limit.saturating_add(fuel).min(u64::MAX - 1))
            });
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Closes the account, and wakes the calls waiting on it, to fail.
    /// The tasks spawned in it are cancelled.
    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.feed();
        }
        let escapes = std::mem::take(&mut *self.escapes());
        self.escape_count.store(0, Ordering::Release);
        drop(escapes);
        let spawned = std::mem::take(&mut *self.spawned());
        self.count_tasks(-(spawned.len() as isize));
        for task in spawned.into_values() {
            task.cancel();
        }
    }

    /// The tasks spawned in the chain, but one running.
    pub(crate) fn spawned(&self) -> MutexGuard<'_, BTreeMap<u64, crate::futures::Spawned>> {
        self.spawned.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The numbers of the tasks ready to run.
    pub(crate) fn ready(&self) -> MutexGuard<'_, VecDeque<u64>> {
        self.ready.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A number for a task being spawned.
    pub(crate) fn next_task(&self) -> u64 {
        self.next_task.fetch_add(1, Ordering::Relaxed)
    }

    /// Wakes the root call, for it to be polled again.
    pub(crate) fn wake_root(&self) {
        let root = self.root.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(root) = root {
            root.wake();
        }
    }

    /// Notes that a call in the chain waits for fuel, to be woken by `feed`.
    pub(crate) fn starve(&self, waker: &Waker) {
        self.starved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(waker.clone());
        self.starving.store(true, Ordering::Release);
        self.wake_root();
    }

    /// Notes that the root call's poll begins on the thread `thread`,
    /// woken by `waker`: the poll budget starts over.
    pub(crate) fn begin_poll(&self, waker: &Waker, thread: u64) {
        self.poll_start.store(self.used(), Ordering::Relaxed);
        self.polling.store(thread, Ordering::Release);
        *self.root.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker.clone());
    }

    /// Whether the root call's poll, which the current thread is in, has
    /// spent its budget.
    pub(crate) fn poll_spent(&self) -> bool {
        self.options()
            .poll_budget
            .is_some_and(|budget| self.poll_left(budget, crate::isolate::thread_token()) == Some(0))
    }

    /// Notes that the root call's own run spent its poll's budget.
    pub(crate) fn root_spent_poll(&self) {
        self.spawned_first.store(true, Ordering::Release);
    }

    /// Whether the spawned tasks go first in this poll, once.
    pub(crate) fn take_spawned_first(&self) -> bool {
        self.spawned_first.swap(false, Ordering::AcqRel)
    }

    /// Starts the root call's poll budget over, for a poll of a bridge's
    /// callback that blocks the thread the root's poll runs on, which
    /// cannot yield (ADR 0004 #10).
    pub(crate) fn restart_poll(&self) {
        self.poll_start.store(self.used(), Ordering::Relaxed);
    }

    /// The waker of the root call's poll, if it has been polled.
    pub(crate) fn root_waker(&self) -> Option<Waker> {
        self.root.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Makes `waker` the root call's, returning the one it had.
    pub(crate) fn swap_root(&self, waker: Option<Waker>) -> Option<Waker> {
        std::mem::replace(
            &mut *self.root.lock().unwrap_or_else(|e| e.into_inner()),
            waker,
        )
    }

    /// Notes that the root call's poll has returned.
    pub(crate) fn end_poll(&self) {
        self.polling.store(0, Ordering::Release);
    }

    /// What is left of the root call's poll budget, `budget` in all, for
    /// a run driven on the thread `thread`: `None` if that is not inside
    /// the root's poll, so the run has a budget of its own.
    pub(crate) fn poll_left(&self, budget: u64, thread: u64) -> Option<u64> {
        if self.polling.load(Ordering::Acquire) != thread {
            return None;
        }
        let spent = self
            .used()
            .saturating_sub(self.poll_start.load(Ordering::Relaxed));
        Some(budget.saturating_sub(spent))
    }

    /// Whether the root call should stop for fuel now: a call in the chain
    /// waits for it, and the root has not stopped since. If it has, the
    /// host has driven it again, so the waiting calls try again.
    pub(crate) fn stop_for_starving(&self) -> bool {
        if !self.starving() {
            return false;
        }
        if self.handed.swap(false, Ordering::AcqRel) {
            self.feed();
            return false;
        }
        true
    }

    /// Notes that the root call stops for fuel, its own run's or that of a
    /// call in the chain: the host knows, so a call waiting for fuel now
    /// tries again when the root is next driven, without stopping it for
    /// the same shortage twice.
    fn hand_back(&self) {
        if self.starving() {
            self.handed.store(true, Ordering::Release);
        }
    }

    /// Whether a call in the chain waits for fuel.
    pub(crate) fn starving(&self) -> bool {
        self.starving.load(Ordering::Acquire)
    }

    /// Wakes the calls waiting for fuel: the root call is driven again,
    /// refuelled or not.
    pub(crate) fn feed(&self) {
        self.starving.store(false, Ordering::Release);
        let wakers = std::mem::take(&mut *self.starved.lock().unwrap_or_else(|e| e.into_inner()));
        for waker in wakers {
            waker.wake();
        }
    }
}

/// A value reached only through `&mut`, so `Sync` whatever it holds, as
/// the unstable `std::sync::Exclusive` is: a shared reference gives no way
/// to it. It keeps a `Call` `Sync`, and so `Stopped`, which a host's `?`
/// needs to turn into `anyhow::Error` or a `Box<dyn Error + Send + Sync>`,
/// though the step holds a bridge's future and the conversion of typed
/// arguments, which are only `Send`.
pub(crate) struct Exclusive<T>(T);

// SAFETY: `Exclusive` has no method taking `&self`, and its field is
// private, so a `&Exclusive<T>` shared between threads reaches nothing:
// `T` is only reached through `&mut Exclusive<T>`, which is unique.
unsafe impl<T> Sync for Exclusive<T> {}

impl<T> Exclusive<T> {
    pub(crate) fn new(value: T) -> Exclusive<T> {
        Exclusive(value)
    }

    pub(crate) fn get_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// A call's run and its account.
pub(crate) struct CallState {
    /// `None` once the call has completed, or while a poll runs it.
    step: Exclusive<Option<Step>>,
    pub(crate) account: Arc<Account>,
    /// Whether the call continues another's, made with `call_in`: out of
    /// fuel, it waits for the root call to be refuelled, instead of
    /// completing.
    pub(crate) nested: bool,
}

impl CallState {
    /// The step to run, which the poll owns while it runs.
    pub(crate) fn take(&mut self) -> Step {
        self.step
            .get_mut()
            .take()
            .expect("a call is polled after it completed")
    }

    /// The step to run, borrowed.
    pub(crate) fn step_mut(&mut self) -> Option<&mut Step> {
        self.step.get_mut().as_mut()
    }

    /// Marks the call as escaped: its run ended in an escape, which `wait`
    /// says is gone.
    pub(crate) fn escaped(&mut self, wait: Option<Arc<crate::task::EscapeWait>>) {
        *self.step.get_mut() = Some(Step::Escaped(wait));
    }

    /// Keeps the paused run for the next poll.
    pub(crate) fn park(&mut self, paused: Paused) {
        *self.step.get_mut() = Some(Step::Resume(paused));
    }
}

/// The call a bridge runs in, which calls the bridge makes into Scheme
/// continue with [`Callable::call_in`] and [`SchemeFn::call_in`]: they
/// charge its account, fuel and poll budget, so a callback cannot escape
/// the call's limit (ADR 0026 #15). A bridge gets it as a parameter, which
/// takes no argument.
///
/// Once the call has returned, failed or been dropped, the calls made in
/// its context fail with [`Error::CallClosed`]: never run without limit.
#[derive(Clone)]
pub struct CallContext {
    pub(crate) drive: Arc<dyn Drive>,
    pub(crate) account: Arc<Account>,
    /// The task the bridge runs in, which calls made in its context work
    /// for (`Task::works_for`).
    pub(crate) task: u64,
    /// What a callback made in this context takes from the bridge's run.
    pub(crate) link: Option<Arc<crate::task::Link>>,
}

impl fmt::Debug for CallContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallContext")
            .field("options", &self.account.options())
            .field("closed", &self.account.is_closed())
            .finish_non_exhaustive()
    }
}

impl CallContext {
    /// Whether the call has completed, so calls in its context fail.
    pub fn is_closed(&self) -> bool {
        self.account.is_closed()
    }

    /// The fuel the call has used so far, the calls made in its context
    /// included; `None` in an isolate that is not metered.
    pub fn fuel_used(&self) -> Option<u64> {
        self.drive.metered().then(|| self.account.used())
    }
}

/// The isolate a bridge runs in, as its [`Callable`] parameters capture it.
#[doc(hidden)]
#[derive(Clone)]
pub struct DriveRef(pub(crate) Arc<dyn Drive>);

impl fmt::Debug for DriveRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DriveRef")
    }
}

/// Whether two drives are one isolate's.
fn same_drive(a: &Arc<dyn Drive>, b: &Arc<dyn Drive>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// A Scheme procedure prepared to be called, with the options its calls
/// start with: `Clone`, and cheap to clone (ADR 0026 #5). Make one with
/// [`Isolate::callable`](crate::Isolate::callable) or
/// [`Isolate::callable_named`](crate::Isolate::callable_named).
pub struct Callable<R: Runtime = Smol> {
    drive: Arc<dyn Drive>,
    procedure: Handle,
    options: CallOptions,
    runtime: PhantomData<fn() -> R>,
}

impl<R: Runtime> Clone for Callable<R> {
    fn clone(&self) -> Callable<R> {
        Callable {
            drive: Arc::clone(&self.drive),
            procedure: self.procedure.clone(),
            options: self.options,
            runtime: PhantomData,
        }
    }
}

impl<R: Runtime> fmt::Debug for Callable<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Callable")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// The result of an untyped call: the value itself.
fn as_handle(_: &mut dyn Scheme, value: &Handle) -> Result<Handle, Error> {
    Ok(value.clone())
}

/// The result of a typed call, converted from the value.
fn converted<T: FromScheme>(cx: &mut dyn Scheme, value: &Handle) -> Result<T, Error> {
    let v = cx.handle_value(value)?;
    // SAFETY: the handle keeps the value valid.
    unsafe { T::from_scheme(cx, v) }.ok_or_else(|| {
        Error::scheme(format!(
            "the result: expected {}, got {}",
            T::EXPECTED,
            // SAFETY: as above.
            unsafe { cx.written(v) }
        ))
    })
}

impl<R: Runtime> Callable<R> {
    pub(crate) fn new(drive: Arc<dyn Drive>, procedure: Handle) -> Callable<R> {
        Callable {
            drive,
            procedure,
            options: CallOptions::default(),
            runtime: PhantomData,
        }
    }

    /// The procedure.
    pub fn procedure(&self) -> &Handle {
        &self.procedure
    }

    /// The options its calls start with.
    pub fn options(&self) -> CallOptions {
        self.options
    }

    /// Sets the options its calls start with.
    pub fn set_options(&mut self, options: CallOptions) {
        self.options = options;
    }

    /// A call of the procedure with `args`, handles of the same isolate,
    /// under the callable's options. Nothing runs until the call is
    /// driven, and any error comes from driving it.
    pub fn call(&self, args: impl IntoIterator<Item = Handle>) -> Call<R> {
        self.call_with(args, self.options)
    }

    /// A call of the procedure with `args`, under `options`.
    pub fn call_with(
        &self,
        args: impl IntoIterator<Item = Handle>,
        options: CallOptions,
    ) -> Call<R> {
        self.start(
            CallArgs::Handles(args.into_iter().collect()),
            options,
            as_handle,
        )
    }

    /// A call of the procedure with `args` in the context of the call a
    /// bridge runs in, charging its account (ADR 0026 #15): what an async
    /// bridge awaits to call back into Scheme. Out of fuel, it waits for
    /// that call to be refuelled, which the host sees as that call
    /// stopping. It fails with [`Error::CallClosed`] once that call has
    /// completed, and with an error if `context` is another isolate's.
    pub fn call_in(
        &self,
        context: &CallContext,
        args: impl IntoIterator<Item = Handle>,
    ) -> Call<R> {
        self.start_in(
            context,
            CallArgs::Handles(args.into_iter().collect()),
            as_handle,
        )
    }

    fn start<T>(
        &self,
        args: CallArgs,
        options: CallOptions,
        result: fn(&mut dyn Scheme, &Handle) -> Result<T, Error>,
    ) -> Call<R, T> {
        let run = CallState {
            step: Exclusive::new(Some(Step::Start {
                procedure: self.procedure.clone(),
                args,
                task: 0,
                link: None,
            })),
            account: Account::new(options),
            nested: false,
        };
        Call::new(&self.drive, run, result, true)
    }

    fn start_in<T>(
        &self,
        context: &CallContext,
        args: CallArgs,
        result: fn(&mut dyn Scheme, &Handle) -> Result<T, Error>,
    ) -> Call<R, T> {
        let step = if same_drive(&self.drive, &context.drive) {
            Step::Start {
                procedure: self.procedure.clone(),
                args,
                task: context.task,
                link: context.link.clone(),
            }
        } else {
            Step::Fail(Error::scheme(
                "call_in: the call context belongs to another isolate",
            ))
        };
        let run = CallState {
            step: Exclusive::new(Some(step)),
            account: Arc::clone(&context.account),
            nested: true,
        };
        Call::new(&self.drive, run, result, false)
    }
}

/// The arguments of a [`SchemeFn`]: a tuple of Rust values, each
/// [`IntoScheme`], `Send` and `'static`, converted when the call is first
/// driven.
pub trait IntoArgs: Send + 'static {
    /// How many arguments the tuple holds.
    const COUNT: usize;

    /// Converts each argument, in order, and roots it.
    fn into_args(self, cx: &mut dyn Scheme) -> Result<Vec<Handle>, Error>;
}

macro_rules! into_args {
    ($count:expr; $($name:ident),*) => {
        impl<$($name: IntoScheme + Send + 'static),*> IntoArgs for ($($name,)*) {
            const COUNT: usize = $count;

            #[allow(non_snake_case, unused_variables, unused_mut)]
            fn into_args(self, cx: &mut dyn Scheme) -> Result<Vec<Handle>, Error> {
                let ($($name,)*) = self;
                let mut args = Vec::with_capacity($count);
                $(
                    let value = $name.into_scheme(cx)?;
                    // SAFETY: `into_scheme` returns a valid value.
                    args.push(unsafe { cx.root(value) });
                )*
                Ok(args)
            }
        }
    };
}

into_args!(0;);
into_args!(1; A);
into_args!(2; A, B);
into_args!(3; A, B, C);
into_args!(4; A, B, C, D);
into_args!(5; A, B, C, D, E);
into_args!(6; A, B, C, D, E, F);
into_args!(7; A, B, C, D, E, F, G);
into_args!(8; A, B, C, D, E, F, G, H);

/// A Scheme procedure with Rust types: its arguments, a tuple, convert
/// through [`IntoScheme`] and its result through [`FromScheme`], so a host
/// makes no handles (ADR 0026 #5). Make one with
/// [`Isolate::function`](crate::Isolate::function), which checks once that
/// the procedure takes that many arguments. `Clone`, and cheap to clone.
///
/// A result that does not convert fails the call, naming the type it
/// needed; so does an argument that does not.
pub struct SchemeFn<Args, Ret, R: Runtime = Smol> {
    callable: Callable<R>,
    types: PhantomData<fn(Args) -> Ret>,
}

impl<Args, Ret, R: Runtime> Clone for SchemeFn<Args, Ret, R> {
    fn clone(&self) -> SchemeFn<Args, Ret, R> {
        SchemeFn {
            callable: self.callable.clone(),
            types: PhantomData,
        }
    }
}

impl<Args, Ret, R: Runtime> fmt::Debug for SchemeFn<Args, Ret, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchemeFn")
            .field("options", &self.callable.options)
            .finish_non_exhaustive()
    }
}

impl<Args: IntoArgs, Ret: FromScheme, R: Runtime> SchemeFn<Args, Ret, R> {
    pub(crate) fn new(callable: Callable<R>) -> SchemeFn<Args, Ret, R> {
        SchemeFn {
            callable,
            types: PhantomData,
        }
    }

    /// The untyped callable it wraps.
    pub fn callable(&self) -> &Callable<R> {
        &self.callable
    }

    /// The options its calls start with.
    pub fn options(&self) -> CallOptions {
        self.callable.options
    }

    /// Sets the options its calls start with.
    pub fn set_options(&mut self, options: CallOptions) {
        self.callable.options = options;
    }

    /// A call with `args`, under the function's options. Nothing runs, and
    /// nothing converts, until the call is driven.
    pub fn call(&self, args: Args) -> Call<R, Ret> {
        self.call_with(args, self.callable.options)
    }

    /// A call with `args`, under `options`.
    pub fn call_with(&self, args: Args, options: CallOptions) -> Call<R, Ret> {
        let convert: Convert = Box::new(move |cx| args.into_args(cx));
        self.callable
            .start(CallArgs::Rust(convert), options, converted::<Ret>)
    }

    /// A call with `args` in the context of the call a bridge runs in, as
    /// [`Callable::call_in`] makes one.
    pub fn call_in(&self, context: &CallContext, args: Args) -> Call<R, Ret> {
        let convert: Convert = Box::new(move |cx| args.into_args(cx));
        self.callable
            .start_in(context, CallArgs::Rust(convert), converted::<Ret>)
    }
}

/// A call into Scheme: a future that runs it when driven (ADR 0026 #6),
/// resolving to `T`, a [`Handle`] unless the call is a [`SchemeFn`]'s.
///
/// It resolves to the procedure's result, or to [`Stopped`]: failed, or
/// out of fuel and handed back. Driving it consumes it, and polling it
/// after it completed panics, as polling any completed future may. It is
/// `Send`, `Unpin` and `'static`, so it can be spawned. Dropping it
/// discards its run, which the isolate tears down at its next entry; no
/// `dynamic-wind` after-thunk runs (ADR 0026 #23). Calls of one isolate
/// interleave only at their pauses.
#[must_use = "a call does nothing unless it is driven"]
pub struct Call<R: Runtime = Smol, T = Handle> {
    drive: Arc<dyn Drive>,
    run: CallState,
    result: fn(&mut dyn Scheme, &Handle) -> Result<T, Error>,
    /// Whether dropping or completing this closes the account: a root
    /// call's, until it hands its run on.
    owns: bool,
    runtime: PhantomData<fn() -> R>,
}

impl<R: Runtime, T> Drop for Call<R, T> {
    fn drop(&mut self) {
        if self.owns {
            self.run.account.close();
        }
    }
}

impl<R: Runtime, T> fmt::Debug for Call<R, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("options", &self.run.account.options())
            .field("used", &self.run.account.used())
            .finish_non_exhaustive()
    }
}

impl<R: Runtime, T> Call<R, T> {
    fn new(
        drive: &Arc<dyn Drive>,
        run: CallState,
        result: fn(&mut dyn Scheme, &Handle) -> Result<T, Error>,
        owns: bool,
    ) -> Call<R, T> {
        Call {
            drive: Arc::clone(drive),
            run,
            result,
            owns,
            runtime: PhantomData,
        }
    }

    /// Runs the call to its end from a synchronous bridge of the same
    /// isolate, and gives its result: how Rust code that cannot be a future,
    /// a sort's comparator say, calls back into Scheme (ADR 0004 #10). The
    /// call runs inline, as a nested run, with no pause. If it waits, the
    /// thread blocks until it is done, through the runtime's
    /// [`Runtime::block_in_place`], and hands the isolate over meanwhile, so
    /// other calls go on: Rust values the bridge took from the heap, as
    /// opposed to handles, are not to be used after. Bridges blocked on
    /// different threads go on in the reverse of the order they blocked in:
    /// one whose call is done waits for those that blocked after it to
    /// return, so a call must not wait for the run of a bridge that blocked
    /// before its own. It fails if called
    /// anywhere but a synchronous bridge of the call's isolate, if the call
    /// waits where the thread cannot block, or if it runs out of fuel, which
    /// it cannot wait for. A call that escapes to the run that called the
    /// bridge, or one further out, fails with an error the bridge returns,
    /// and the run goes on from the escape whatever the bridge returns.
    pub fn block(mut self) -> Result<T, Error> {
        let account = Arc::clone(&self.run.account);
        let drive = Arc::clone(&self.drive);
        let mut out = None;
        let mut poll = |task: &mut Context<'_>| match Pin::new(&mut self).poll(task) {
            Poll::Pending => false,
            Poll::Ready(result) => {
                out = Some(result.map_err(|stopped| match stopped {
                    Stopped::Failed(e) => e,
                    Stopped::OutOfFuel(call) => Error::OutOfFuel {
                        used: call.fuel_used().unwrap_or(0),
                    },
                }));
                true
            }
        };
        let mut wait = |f: &mut dyn FnMut()| R::block_in_place(f);
        drive.block(&account, &mut wait, &mut poll)?;
        out.expect("a finished call has a result")
    }

    /// The fuel the call has used so far, in all its polls; `None` in an
    /// isolate that is not metered.
    pub fn fuel_used(&self) -> Option<u64> {
        self.drive.metered().then(|| self.run.account.used())
    }

    /// Raises the call's fuel limit by `fuel`, if it has one: what a host
    /// does to a call handed back in [`Stopped::OutOfFuel`] before driving
    /// it again.
    pub fn add_fuel(&mut self, fuel: u64) {
        self.run.account.add_fuel(fuel);
    }

    /// The options the call runs under: for a call made with `call_in`,
    /// those of the call it continues.
    pub fn options(&self) -> CallOptions {
        self.run.account.options()
    }

    /// Sets the options the call runs under from its next poll on. A fuel
    /// limit counts all the fuel the call has used, before too. For a call
    /// made with `call_in`, they are the call's it continues.
    pub fn set_options(&mut self, options: CallOptions) {
        self.run.account.set_options(options);
    }
}

/// Runs the tasks spawned in `account` that are ready: `None` if the call
/// goes on, or why it stops.
fn run_spawned(account: &Account, task: &mut Context<'_>) -> Option<Result<(), Stop>> {
    match crate::futures::poll_spawned(account, task) {
        // One failed with an error no handler sees, an exit say, which ends
        // the call.
        Err(e) => Some(Err(Stop::Failed(e))),
        // One ran out of fuel: the host refuels the root.
        Ok(()) if account.stop_for_starving() => Some(Err(Stop::OutOfFuel)),
        Ok(()) => None,
    }
}

/// The root call's poll, open while it lasts.
struct RootPoll(Arc<Account>);

impl RootPoll {
    fn begin(account: &Arc<Account>, waker: &Waker) -> RootPoll {
        account.begin_poll(waker, crate::isolate::thread_token());
        RootPoll(Arc::clone(account))
    }
}

impl Drop for RootPoll {
    fn drop(&mut self) {
        self.0.end_poll();
    }
}

impl<R: Runtime, T> Future for Call<R, T> {
    type Output = Result<T, Stopped<R, T>>;

    fn poll(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(
            this.run.step.get_mut().is_some(),
            "a call is polled after it completed"
        );
        std::task::ready!(R::poll_proceed(task));
        // The root call's poll, its run's and its spawned tasks', spends
        // one poll budget, measured from here (ADR 0026 #12).
        let _poll = (!this.run.nested).then(|| RootPoll::begin(&this.run.account, task.waker()));
        let convert = this.result;
        let mut value = None;
        let mut finish = |cx: &mut dyn Scheme, handle: &Handle| {
            value = Some(convert(cx, handle)?);
            Ok(())
        };
        // After a poll whose budget its own run spent, a root call runs the
        // tasks its chain spawned first, then itself first again, so under a
        // small budget they take turns at spending it.
        let spawned_first = this.owns && this.run.account.take_spawned_first();
        let first = if spawned_first {
            run_spawned(&this.run.account, task)
        } else {
            None
        };
        let polled = match first {
            Some(stopped) => stopped,
            None => match this.drive.poll_run(&mut this.run, task, &mut finish) {
                Poll::Ready(polled) => polled,
                Poll::Pending if !this.owns => return Poll::Pending,
                // While its own run waits, a root call runs the tasks its
                // chain spawned (ADR 0027 #1).
                Poll::Pending => {
                    if !spawned_first && this.run.account.poll_spent() {
                        this.run.account.root_spent_poll();
                    }
                    match run_spawned(&this.run.account, task) {
                        Some(stopped) => stopped,
                        None => return Poll::Pending,
                    }
                }
            },
        };
        match polled {
            Ok(()) => {
                *this.run.step.get_mut() = None;
                if this.owns {
                    this.run.account.close();
                }
                Poll::Ready(Ok(value.expect("a returned call has a result")))
            }
            Err(Stop::Failed(e)) => {
                *this.run.step.get_mut() = None;
                if this.owns {
                    this.run.account.close();
                }
                Poll::Ready(Err(Stopped::Failed(e)))
            }
            Err(Stop::OutOfFuel) => {
                // The run goes to a new call, with the account; this one is
                // complete.
                this.run.account.hand_back();
                let run = CallState {
                    step: Exclusive::new(this.run.step.get_mut().take()),
                    account: Arc::clone(&this.run.account),
                    nested: this.run.nested,
                };
                let handed = Call::new(&this.drive, run, this.result, this.owns);
                this.owns = false;
                Poll::Ready(Err(Stopped::OutOfFuel(handed)))
            }
        }
    }
}

/// Why a [`Call`] did not return a value (ADR 0026 #10).
pub enum Stopped<R: Runtime = Smol, T = Handle> {
    /// The call used its fuel, or the isolate reached its cap. The run is
    /// paused in the `Call` here: add fuel and drive it again, or drop it,
    /// which discards the run. [`Call::fuel_used`] gives what it has spent.
    OutOfFuel(Call<R, T>),
    /// The call failed: a Scheme error, an exit, a result or argument that
    /// did not convert, or a call the isolate could not run.
    Failed(Error),
}

impl<R: Runtime, T> fmt::Debug for Stopped<R, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stopped::OutOfFuel(call) => f.debug_tuple("OutOfFuel").field(call).finish(),
            Stopped::Failed(e) => f.debug_tuple("Failed").field(e).finish(),
        }
    }
}

impl<R: Runtime, T> fmt::Display for Stopped<R, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stopped::OutOfFuel(call) => match call.fuel_used() {
                Some(used) => write!(f, "out of fuel, after {used} units"),
                None => f.write_str("out of fuel"),
            },
            Stopped::Failed(e) => e.fmt(f),
        }
    }
}

impl<R: Runtime, T> std::error::Error for Stopped<R, T> {}

impl<R: Runtime, T> From<Stopped<R, T>> for Error {
    /// The error, or [`Error::OutOfFuel`] for a run handed back, which this
    /// discards: the hard stop, so `?` works when the host does not resume.
    fn from(stopped: Stopped<R, T>) -> Error {
        match stopped {
            Stopped::OutOfFuel(call) => Error::OutOfFuel {
                used: call.run.account.used(),
            },
            Stopped::Failed(e) => e,
        }
    }
}

/// A call can be spawned, and a callable shared (ADR 0026 #2).
const _: fn() = || {
    fn send<T: Send + Unpin + 'static>() {}
    fn send_sync<T: Send + Sync>() {}
    send::<Call>();
    send::<Call<Smol, String>>();
    send_sync::<Callable>();
    send_sync::<SchemeFn<(i64, String), String>>();
};

#[cfg(test)]
mod tests {
    use super::*;

    /// However the root call came to stop for fuel, it does not stop again
    /// for a call that was waiting for fuel by then: the host was told.
    #[test]
    fn one_shortage_stops_the_root_once() {
        let account = Account::new(CallOptions::default());
        account.starve(Waker::noop());
        // Its own run ran out, before it saw the waiting call.
        account.hand_back();
        assert!(!account.stop_for_starving());
        assert!(!account.starving(), "the waiting call tries again");
        // Still short, it stops the root, and once only.
        account.starve(Waker::noop());
        assert!(account.stop_for_starving());
        account.hand_back();
        assert!(!account.stop_for_starving());
        // A stop with no call waiting leaves nothing behind.
        account.hand_back();
        account.starve(Waker::noop());
        assert!(account.stop_for_starving());
    }
}
