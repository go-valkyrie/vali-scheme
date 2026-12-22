//! The Rust side of `(vali async)` (ADR 0026 #24 to #26): the state a
//! Scheme future shares between the tasks that await it, and the bridges
//! that drive and wait on futures.
//!
//! A future is a Scheme record, which `(vali async)` defines: its thunk,
//! the parameterization it starts with, its outcome once it has one, and a
//! cell, here. The cell holds no Scheme value, so a future that refers to
//! itself is collected as any cycle is: what it says is whether the future
//! has run, is running, has settled, failed or been cancelled, who waits on
//! it, which futures its task awaits, and which call it belongs to.
//!
//! Awaiting is `%drive`, an async bridge. It starts each future not yet
//! started as a call in the context of the call awaiting it (ADR 0026 #15),
//! its own task and stack, and waits on those another task drives; its
//! future polls the calls it started inside the awaiting call's poll,
//! taking turns at their pauses. Dropping it, as the awaiting call is
//! dropped or cancelled, drops those calls, which cancels their futures.

use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context as TaskContext, Poll, Waker};

use crate::bridge::{
    Answer, BadArg, Context, FromScheme, IntoScheme, NativeLibrary, Param, ParamKind,
};
use crate::call::{Account, Call, CallContext, Callable, Stopped};
use crate::handle::{Error, Handle};
use crate::runtime::{BoxFuture, Runtime, Smol};
use crate::rust_objects::RustObject;
use crate::value::Value;

/// The identity `(vali async primitives)` is registered under.
pub(crate) const IDENTITY: &str = "vali:vali/async/primitives";

/// `(vali async primitives)`: what `(vali async)` is written with.
pub fn library() -> Arc<NativeLibrary> {
    static LIBRARY: std::sync::OnceLock<Arc<NativeLibrary>> = std::sync::OnceLock::new();
    Arc::clone(LIBRARY.get_or_init(|| {
        Arc::new(
            NativeLibrary::new(&["vali", "async", "primitives"])
                .function("%make-future-cell", |context: MaybeContext| {
                    FutureCell(Arc::new(Cell {
                        state: Mutex::new(State {
                            status: Status::Unstarted,
                            owner: context.0.map(|c| Arc::downgrade(&c.account)),
                            waiters: Vec::new(),
                            next_waiter: 0,
                            driver: None,
                            cancel: false,
                            awaits: Vec::new(),
                        }),
                    }))
                })
                .function("%future-cell-done?", |cell: CellRef| {
                    !matches!(cell.0.lock().status, Status::Unstarted | Status::Running)
                })
                .function("%future-cell-cancel!", future_cancel)
                .function("%drive", drive)
                .function("%spawn", spawn)
                .function("%yield", || Answer::later(YieldOnce(false))),
        )
    }))
}

/// A future's shared state, as a Scheme value.
pub(crate) struct FutureCell(Arc<Cell>);

impl RustObject for FutureCell {
    const NAME: &'static str = "future-cell";
}

struct Cell {
    state: Mutex<State>,
}

impl Cell {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends the future's run, which returned: cancelled if `future-cancel`
    /// was called while it ran, by the run itself say, and settled if not.
    /// Whether it settled.
    fn finish(&self) -> bool {
        let cancelled = self.lock().cancel;
        self.settle(if cancelled {
            Status::Cancelled
        } else {
            Status::Settled
        });
        !cancelled
    }

    /// Ends the future's run with `status`, waking those that wait on it.
    fn settle(&self, status: Status) {
        let waiters = {
            let mut state = self.lock();
            state.status = status;
            state.driver = None;
            state.awaits.clear();
            std::mem::take(&mut state.waiters)
        };
        for (_, waker) in waiters {
            waker.wake();
        }
    }
}

struct State {
    status: Status,
    /// The account of the call the future belongs to: the one it was made
    /// in, or, made outside any call, the first to await it.
    owner: Option<Weak<Account>>,
    /// The wakers of the tasks waiting on it, not driving it, one for each
    /// wait, by the key it holds: each poll of a wait replaces its own, and
    /// a wait given up takes its own out, so the list stays as long as the
    /// waits are many, not their polls.
    waiters: Vec<(u64, Waker)>,
    /// The key the next wait gets.
    next_waiter: u64,
    /// The waker of the task driving it, which `future-cancel` wakes.
    driver: Option<Waker>,
    /// Set by `future-cancel` while it runs: its driver drops its run.
    cancel: bool,
    /// The futures its own task awaits, driving or waiting on them: what
    /// `await` follows to find a cycle.
    awaits: Vec<Weak<Cell>>,
}

impl State {
    /// Keeps `waker` for the wait whose key is `key`, giving the wait a key
    /// if it has none.
    fn wait(&mut self, key: &mut Option<u64>, waker: &Waker) {
        if let Some(k) = *key
            && let Some((_, kept)) = self.waiters.iter_mut().find(|(w, _)| *w == k)
        {
            if !kept.will_wake(waker) {
                kept.clone_from(waker);
            }
            return;
        }
        let k = self.next_waiter;
        self.next_waiter += 1;
        *key = Some(k);
        self.waiters.push((k, waker.clone()));
    }
}

#[derive(Clone)]
enum Status {
    Unstarted,
    Running,
    /// Its thunk returned or raised; the record holds which, and what.
    Settled,
    /// Its run failed with an error no handler sees: an exit, a poisoned
    /// isolate or a closed call.
    Failed(Error),
    Cancelled,
}

/// A future cell, as a bridge's parameter.
struct CellRef(Arc<Cell>);

impl FromScheme for CellRef {
    const EXPECTED: &'static str = "a future";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        let id = std::any::TypeId::of::<FutureCell>();
        // SAFETY: passed on to the caller; the borrow is released below,
        // before anything else touches the table.
        unsafe {
            let object = cx.borrow_object(v, id, false).ok()?;
            let cell = object
                .as_ref()
                .as_any()
                .downcast_ref::<FutureCell>()
                .map(|c| CellRef(Arc::clone(&c.0)));
            cx.release_object(v);
            cell
        }
    }
}

/// A future cell, or `#f`.
struct MaybeCell(Option<Arc<Cell>>);

impl FromScheme for MaybeCell {
    const EXPECTED: &'static str = "a future or #f";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        if v == Value::FALSE {
            return Some(MaybeCell(None));
        }
        // SAFETY: passed on to the caller.
        unsafe { CellRef::from_scheme(cx, v) }.map(|c| MaybeCell(Some(c.0)))
    }
}

/// The call a bridge runs in, if it runs in one.
struct MaybeContext(Option<CallContext>);

impl Param for MaybeContext {
    const KIND: ParamKind = ParamKind::Context;

    unsafe fn take(cx: &mut dyn Context, _: &[Value], _: &mut usize) -> Result<Self, BadArg> {
        Ok(MaybeContext(cx.call_context()))
    }
}

// What `%drive`, `%spawn` and `%future-cell-cancel!` answer, for `(vali
// async)` to raise under the name of the procedure that was called: a
// future was cancelled, awaiting it would wait on itself, it belongs to
// another call, or the call is a synchronous one, which runs no futures.
// `%drive` answers an index otherwise, or `ALL` once all settled.
const ALL: i64 = -1;
const CANCELLED: i64 = -2;
const CYCLE: i64 = -3;
const FOREIGN: i64 = -4;
const NO_CALL: i64 = -5;

/// Whether the call `context` is may use `cell`, which it claims if nothing
/// has.
fn owned(cell: &Cell, context: &CallContext) -> bool {
    let mut state = cell.lock();
    match &state.owner {
        Some(owner) => std::ptr::eq(owner.as_ptr(), Arc::as_ptr(&context.account)),
        None => {
            state.owner = Some(Arc::downgrade(&context.account));
            true
        }
    }
}

/// `(future-cancel f)`: 1 if `f` had not settled and is now cancelled, 0 if
/// it had. A future another task drives is cancelled as its driver next
/// runs.
fn future_cancel(cell: CellRef, context: CallContext) -> i64 {
    if !owned(&cell.0, &context) {
        return FOREIGN;
    }
    let mut state = cell.0.lock();
    match state.status {
        Status::Unstarted => {
            drop(state);
            cell.0.settle(Status::Cancelled);
            1
        }
        Status::Running => {
            state.cancel = true;
            if let Some(driver) = state.driver.take() {
                driver.wake();
            }
            1
        }
        _ => 0,
    }
}

/// Whether the task running `from` waits, through the futures it awaits,
/// on `target`.
fn reaches(from: &Arc<Cell>, target: &Arc<Cell>) -> bool {
    let mut seen = HashSet::new();
    let mut stack = vec![Arc::clone(from)];
    while let Some(cell) = stack.pop() {
        if Arc::ptr_eq(&cell, target) {
            return true;
        }
        if !seen.insert(Arc::as_ptr(&cell)) {
            continue;
        }
        stack.extend(cell.lock().awaits.iter().filter_map(Weak::upgrade));
    }
    false
}

/// A runtime with no budget of its own, for the calls `%drive` makes: the
/// awaiting call has consulted its runtime's before polling them, and
/// they run on whatever runtime that is.
pub(crate) struct Inline;

impl Runtime for Inline {
    type JoinError = <Smol as Runtime>::JoinError;
    type Io = ();

    fn sleep(duration: std::time::Duration) -> BoxFuture<()> {
        Smol::sleep(duration)
    }

    fn spawn<T: Send + 'static>(
        future: impl Future<Output = T> + Send + 'static,
    ) -> BoxFuture<Result<T, Self::JoinError>> {
        Smol::spawn(future)
    }

    fn blocking<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> BoxFuture<Result<T, Self::JoinError>> {
        Smol::blocking(work)
    }
}

/// `(%drive any? current cells runners)`: drives or waits on the futures
/// whose cells are `cells` until they all settle, or with `any?` until one
/// does, which it answers the index of. `current` is the cell of the future
/// whose task awaits, `#f` in a call's own task. A future not started runs
/// the matching runner, as a call in this one's context.
fn drive(
    context: MaybeContext,
    any: bool,
    current: MaybeCell,
    cells: Vec<CellRef>,
    runners: Vec<Handle>,
) -> Result<Answer<Result<i64, Error>>, Error> {
    let Some(context) = context.0 else {
        return Ok(Answer::Now(Ok(NO_CALL)));
    };
    let current = current.0;
    // Every future is checked before any starts, so an error leaves none
    // started.
    for (index, CellRef(cell)) in cells.iter().enumerate() {
        if !owned(cell, &context) {
            return Ok(Answer::Now(Ok(FOREIGN)));
        }
        // Copied, so the lock is not held while `reaches` takes it.
        let status = cell.lock().status.clone();
        match &status {
            Status::Settled if any => return Ok(Answer::Now(Ok(index as i64))),
            Status::Failed(e) => return Err(e.clone()),
            Status::Cancelled => return Ok(Answer::Now(Ok(CANCELLED))),
            Status::Running => {
                if let Some(current) = &current
                    && (Arc::ptr_eq(cell, current) || reaches(cell, current))
                {
                    return Ok(Answer::Now(Ok(CYCLE)));
                }
            }
            Status::Settled | Status::Unstarted => {}
        }
    }
    let mut entries = Vec::with_capacity(cells.len());
    for (CellRef(cell), runner) in cells.into_iter().zip(runners) {
        let mut state = cell.lock();
        let entry = match state.status {
            Status::Unstarted => {
                state.status = Status::Running;
                let call = Callable::<Inline>::new(Arc::clone(&context.drive), runner)
                    .call_in(&context.unlinked(), []);
                Entry::Driving { call: Some(call) }
            }
            Status::Running => Entry::Waiting { key: None },
            _ => Entry::Settled,
        };
        drop(state);
        entries.push((cell, entry));
    }
    if entries.iter().all(|(_, e)| matches!(e, Entry::Settled)) {
        return Ok(Answer::Now(Ok(ALL)));
    }
    if let Some(current) = &current {
        current
            .lock()
            .awaits
            .extend(entries.iter().map(|(cell, _)| Arc::downgrade(cell)));
    }
    Ok(Answer::later(Driving {
        any,
        current,
        entries,
        cancelled: false,
    }))
}

/// What `%drive` does with one future.
enum Entry {
    /// It runs the future: the call, until it completes.
    Driving {
        call: Option<Call<Inline>>,
    },
    /// Another task runs it. `key` is the wait's place in the cell's
    /// `waiters`, once it has one.
    Waiting {
        key: Option<u64>,
    },
    Settled,
}

/// `%drive`'s future.
struct Driving {
    any: bool,
    current: Option<Arc<Cell>>,
    entries: Vec<(Arc<Cell>, Entry)>,
    /// Whether one of them was cancelled, which is answered once all have
    /// settled, as one that raised is raised then.
    cancelled: bool,
}

impl Future for Driving {
    type Output = Result<i64, Error>;

    fn poll(self: Pin<&mut Self>, task: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        for (index, (cell, entry)) in this.entries.iter_mut().enumerate() {
            let settled;
            match entry {
                Entry::Settled => continue,
                Entry::Driving { call } => {
                    let cancel = {
                        let mut state = cell.lock();
                        state.driver = Some(task.waker().clone());
                        state.cancel
                    };
                    let polled = if cancel {
                        None
                    } else {
                        let call = call.as_mut().expect("driven until it completes");
                        Some(Pin::new(call).poll(task))
                    };
                    match polled {
                        Some(Poll::Pending) => continue,
                        None | Some(Poll::Ready(Ok(_))) => {
                            *call = None;
                            settled = cell.finish();
                        }
                        Some(Poll::Ready(Err(stopped))) => {
                            *call = None;
                            let error = match stopped {
                                Stopped::Failed(e) => e,
                                // A call made in another's context waits for
                                // fuel instead of stopping.
                                stopped => Error::from(stopped),
                            };
                            cell.settle(Status::Failed(error.clone()));
                            *entry = Entry::Settled;
                            return Poll::Ready(Err(error));
                        }
                    }
                }
                Entry::Waiting { key } => {
                    let mut state = cell.lock();
                    match &state.status {
                        Status::Running | Status::Unstarted => {
                            state.wait(key, task.waker());
                            continue;
                        }
                        Status::Settled => settled = true,
                        Status::Failed(e) => return Poll::Ready(Err(e.clone())),
                        Status::Cancelled => settled = false,
                    }
                }
            }
            *entry = Entry::Settled;
            if this.any {
                return Poll::Ready(Ok(if settled { index as i64 } else { CANCELLED }));
            }
            this.cancelled |= !settled;
        }
        let done = this
            .entries
            .iter()
            .all(|(_, e)| matches!(e, Entry::Settled));
        if done {
            Poll::Ready(Ok(if this.cancelled { CANCELLED } else { ALL }))
        } else {
            Poll::Pending
        }
    }
}

impl Drop for Driving {
    /// Cancels the futures it still runs, and forgets what its task awaits.
    fn drop(&mut self) {
        for (cell, entry) in &mut self.entries {
            match entry {
                Entry::Driving { call } => {
                    *call = None;
                    cell.settle(Status::Cancelled);
                }
                Entry::Waiting { key: Some(key) } => {
                    cell.lock().waiters.retain(|(k, _)| k != key);
                }
                _ => {}
            }
        }
        if let Some(current) = &self.current {
            current.lock().awaits.clear();
        }
    }
}

/// `(%spawn cell runner)`: starts the future whose cell is `cell` at once,
/// as a call in this one's context running `runner`, for the root call to
/// run as its own run waits (ADR 0027 #1 and #2). It runs whether or not
/// anything awaits it, until it settles or the call ends.
fn spawn(context: MaybeContext, cell: CellRef, runner: Handle) -> Result<Spawning, Error> {
    let Some(context) = context.0 else {
        return Ok(Spawning::Refused(NO_CALL));
    };
    if !owned(&cell.0, &context) {
        return Ok(Spawning::Refused(FOREIGN));
    }
    let call = Callable::<Inline>::new(Arc::clone(&context.drive), runner)
        .call_in(&context.unlinked(), []);
    let account = &context.account;
    let id = account.next_task();
    let wake = Arc::new(TaskWake {
        id,
        queued: AtomicBool::new(true),
        account: Arc::downgrade(account),
    });
    let waker = Waker::from(Arc::clone(&wake));
    {
        // Checked and started under one lock. The call is dropped unpolled
        // if the future has started.
        let mut state = cell.0.lock();
        if !matches!(state.status, Status::Unstarted) {
            return Err(Error::scheme("spawn: the future has started already"));
        }
        state.status = Status::Running;
        // What `future-cancel` wakes, for as long as the task runs.
        state.driver = Some(waker.clone());
    }
    account.count_tasks(1);
    let task = Spawned {
        cell: cell.0,
        call: Some(call),
        wake,
        waker,
    };
    account.spawned().insert(id, task);
    account.ready().push_back(id);
    Ok(Spawning::Started)
}

/// What `%spawn` answers: why it refused, or 0 for a task it started,
/// which the running task is preempted for from now on.
enum Spawning {
    Refused(i64),
    Started,
}

// SAFETY: what each answers converts as it does.
unsafe impl IntoScheme for Spawning {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        if let Spawning::Refused(code) = self {
            return code.into_scheme(cx);
        }
        let slice = cx.call_context().map(|c| c.account.slice_fuel());
        // With the slice off there is nothing to preempt for, nor to count.
        if slice.is_some_and(|slice| slice == u64::MAX || cx.preempt_within(slice)) {
            return 0.into_scheme(cx);
        }
        // The running task does not count fuel, so pauses once: its next
        // poll counts, with a slice.
        Answer::later(async {
            YieldOnce(false).await;
            0
        })
        .into_scheme(cx)
    }
}

/// A task `spawn` started: its future's cell, its call, and what wakes it,
/// also as the waker it is polled with.
pub(crate) struct Spawned {
    cell: Arc<Cell>,
    call: Option<Call<Inline>>,
    wake: Arc<TaskWake>,
    waker: Waker,
}

impl Spawned {
    /// Drops its run, settling its future as cancelled.
    pub(crate) fn cancel(mut self) {
        self.call = None;
        self.cell.settle(Status::Cancelled);
    }
}

/// A spawned task's waker: it queues the task to run, unless it is queued
/// already, and wakes the root call, which runs the tasks queued.
struct TaskWake {
    /// The task's key in `Account::spawned`.
    id: u64,
    /// Whether the task is in `Account::ready`.
    queued: AtomicBool,
    /// The account, which holds the task, and so its wakers.
    account: Weak<Account>,
}

impl std::task::Wake for TaskWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if !self.queued.swap(true, Ordering::AcqRel)
            && let Some(account) = self.account.upgrade()
        {
            account.ready().push_back(self.id);
            // Queued first: a root poll under way that misses this wake
            // finds the task in the queue as it ends.
            account.wake_root();
        }
    }
}

/// Runs the tasks spawned in `account` that are ready, each until it
/// pauses, settling those that end: what the root call does while its own
/// run waits. They run in the order they became ready, and a task waiting
/// costs nothing (ADR 0027 #1). One that becomes ready meanwhile, as one
/// that yields or is spawned does, runs at the root's next poll, which this
/// asks for, so each pass ends. So do those left once the poll's budget is
/// spent, first. `Err` if one failed with an error no handler sees, an exit
/// or a poisoned isolate, which ends the call; an ordinary error raised
/// where no handler was yet, the stack's limit reached as the task started
/// say, stays on its future, for `await` to raise.
pub(crate) fn poll_spawned(account: &Account, task: &mut TaskContext<'_>) -> Result<(), Error> {
    let round = account.ready().len();
    for _ in 0..round {
        if account.poll_spent() {
            break;
        }
        let Some(id) = account.ready().pop_front() else {
            break;
        };
        // Taken out while it runs, as it may spawn others.
        let Some(mut spawned) = account.spawned().remove(&id) else {
            continue;
        };
        // Before it runs, so a wake meanwhile queues it again.
        spawned.wake.queued.store(false, Ordering::Release);
        if spawned.cell.lock().cancel {
            account.count_tasks(-1);
            spawned.cancel();
            continue;
        }
        let call = spawned.call.as_mut().expect("run until it settles");
        let polled = Pin::new(call).poll(&mut TaskContext::from_waker(&spawned.waker));
        match polled {
            Poll::Pending => {
                account.spawned().insert(id, spawned);
            }
            Poll::Ready(Ok(_)) => {
                spawned.call = None;
                account.count_tasks(-1);
                spawned.cell.finish();
            }
            Poll::Ready(Err(stopped)) => {
                spawned.call = None;
                account.count_tasks(-1);
                let error = match stopped {
                    Stopped::Failed(e) => e,
                    stopped => Error::from(stopped),
                };
                spawned.cell.settle(Status::Failed(error.clone()));
                // An ordinary error, raised where no handler was yet, stays
                // on the future, for `await` to raise.
                if !matches!(error, Error::Scheme(_)) {
                    return Err(error);
                }
            }
        }
    }
    if !account.ready().is_empty() {
        task.waker().wake_by_ref();
    }
    Ok(())
}

/// `(yield)`'s future: pending once, its waker woken, as
/// `tokio::task::yield_now` is.
struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();

    fn poll(self: Pin<&mut Self>, task: &mut TaskContext<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.0 {
            return Poll::Ready(());
        }
        this.0 = true;
        task.waker().wake_by_ref();
        Poll::Pending
    }
}
