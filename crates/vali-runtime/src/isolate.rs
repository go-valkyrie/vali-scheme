//! Isolates: what a host holds (ADR 0008, ADR 0026 #2 to #7).
//!
//! An [`Isolate`] is the unit of memory and of sandboxing: a heap, its
//! library instances, its run-time symbols, its limits. It is a handle:
//! `Clone`, `Send` and `Sync`, with the state its clones share behind an
//! `Arc` and a lock, a flag beside the context's cell, so calls into it can
//! be awaited from any thread and on any runtime.
//!
//! Every way into Scheme gives a [`Call`](crate::Call), a future: a host
//! makes a [`Callable`] from a procedure and calls it. A poll takes the
//! lock with `try_lock`, and on contention registers its waker in a
//! waiter queue and returns `Pending`, so no executor thread waits for
//! another call; the poll that unlocks wakes the waiters. Calls interleave
//! only at their pauses (ADR 0026 #7).
//!
//! A host reaches the isolate's contents through its context, a [`Cx`],
//! which [`Isolate::with`] lends for the length of a closure, blocking
//! until the isolate is free. Holding the context is what proves the
//! isolate is not running Scheme code elsewhere, which using a [`Handle`]
//! requires (ADR 0003). Rust procedures that Scheme calls are lent the same
//! context, or its strategy-erased view,
//! [`bridge::Context`](crate::bridge::Context).
//!
//! Within the isolate, Scheme code runs as tasks (ADR 0008 #2): each has
//! its own stack and dynamic state, and they share everything else. A run
//! that pauses keeps its task parked in the isolate until it is resumed or
//! its `Call` is dropped (ADR 0026 #19 to #23).

use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use crate::bridge::FromScheme;
use crate::call::{
    Account, CallArgs, CallState, Callable, Drive, Finish, IntoArgs, SchemeFn, Step, Stop,
};
use crate::cx::Cx;
use crate::handle::{Error, Handle};
use crate::page::HeapConfig;
use crate::runtime::{Runtime, Smol};
use crate::strategy::Strategy;
use crate::task::Run;

/// An isolate: a heap and the libraries loaded into it, shared by its
/// clones, which call into it from any thread, on runtime `R`.
pub struct Isolate<S: Strategy = crate::DefaultStrategy, R: Runtime = Smol> {
    shared: Arc<Shared<S>>,
    runtime: PhantomData<fn() -> R>,
}

impl<S: Strategy, R: Runtime> Clone for Isolate<S, R> {
    fn clone(&self) -> Isolate<S, R> {
        Isolate {
            shared: Arc::clone(&self.shared),
            runtime: PhantomData,
        }
    }
}

impl<S: Strategy, R: Runtime> std::fmt::Debug for Isolate<S, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Isolate").finish_non_exhaustive()
    }
}

impl<S: Strategy, R: Runtime> Isolate<S, R> {
    /// An isolate with a fresh heap set up by `config`, nothing loaded.
    pub fn new(config: &HeapConfig) -> Isolate<S, R> {
        Isolate::from(Cx::new(config))
    }

    /// Enters the isolate: runs `f` with its context, and returns what `f`
    /// returns. Blocks while a call or another thread is inside it, so a
    /// future does not call this (ADR 0026 #13); on the thread already
    /// inside it, from a bridge, it returns [`Error::Reentered`] instead
    /// of waiting for itself. Runs whose `Call` was dropped are torn down
    /// first. A panic in `f` may leave the heap half-updated, so it poisons
    /// the isolate: every later entry and call fails with
    /// [`Error::Poisoned`], and the host should drop it (ADR 0026 #18).
    pub fn with<T>(&self, f: impl FnOnce(&mut Cx<S>) -> Result<T, Error>) -> Result<T, Error> {
        let mut cx = self.shared.enter()?;
        // A poisoned isolate may hold a half-updated heap: nothing reads it.
        if let Some(what) = &cx.poisoned {
            return Err(Error::Poisoned(what.clone()));
        }
        cx.tear_down_closed();
        let inner: &mut Cx<S> = &mut cx;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(inner))) {
            Ok(value) => value,
            Err(panic) => {
                let what = format!(
                    "a closure passed to `with` panicked: {}",
                    crate::bridge::panic_message(&*panic)
                );
                cx.poisoned.get_or_insert(what);
                // Unlocking copies the poisoning to `poison`.
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// `procedure`, a handle of this isolate, prepared to be called with
    /// [`Callable::call`], with no fuel limit or poll budget.
    pub fn callable(&self, procedure: &Handle) -> Callable<R> {
        Callable::new(
            Arc::clone(&self.shared) as Arc<dyn Drive>,
            procedure.clone(),
        )
    }

    /// The procedure the library imported as `library` exports as `name`,
    /// prepared as [`Isolate::callable`] prepares one: `&["app",
    /// "handlers"]` for `(app handlers)`, as a program imports it (ADR 0026
    /// #5). An error if no library of the isolate's has that name, it does
    /// not export `name`, or that is not a procedure.
    pub fn callable_named(&self, library: &[&str], name: &str) -> Result<Callable<R>, Error> {
        let procedure = self.with(|cx| cx.exported_procedure(library, name))?;
        Ok(self.callable(&procedure))
    }

    /// The procedure the library imported as `library` exports as `name`,
    /// with Rust types for its arguments, a tuple, and its result (ADR 0026
    /// #5). An error as for [`Isolate::callable_named`], or if the
    /// procedure does not take that many arguments.
    ///
    /// ```no_run
    /// # use vali_runtime::{Error, Isolate};
    /// # async fn serve(isolate: Isolate) -> Result<(), Error> {
    /// let handle = isolate.function::<(String,), i64>(&["app", "handlers"], "handle")?;
    /// let status = handle.call(("/index".to_owned(),)).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn function<Args: IntoArgs, Ret: FromScheme>(
        &self,
        library: &[&str],
        name: &str,
    ) -> Result<SchemeFn<Args, Ret, R>, Error> {
        let procedure = self.with(|cx| {
            let procedure = cx.exported_procedure(library, name)?;
            check_arity(cx, &procedure, Args::COUNT, name)?;
            Ok(procedure)
        })?;
        Ok(SchemeFn::new(self.callable(&procedure)))
    }

    /// `procedure`, a handle of this isolate, with Rust types for its
    /// arguments and result: as [`Isolate::function`], for a procedure the
    /// host already holds.
    pub fn function_of<Args: IntoArgs, Ret: FromScheme>(
        &self,
        procedure: &Handle,
    ) -> Result<SchemeFn<Args, Ret, R>, Error> {
        self.with(|cx| check_arity(cx, procedure, Args::COUNT, "the procedure"))?;
        Ok(SchemeFn::new(self.callable(procedure)))
    }

    /// The fuel the isolate has used, in all of its calls (ADR 0026 #11),
    /// as of the end of the last entry; `None` if it is not metered
    /// (`HeapConfig::metered`). Takes no lock.
    pub fn fuel_used(&self) -> Option<u64> {
        self.shared
            .metered
            .then(|| self.shared.fuel_used.load(Ordering::Relaxed))
    }

    /// Sets the most fuel the isolate may use, in all, or no limit
    /// ([`Cx::set_fuel_limit`]). Reaching it pauses every running call,
    /// each handing itself back in [`Stopped::OutOfFuel`]; raising it lets
    /// them go on when driven again (ADR 0026 #11). An isolate that is not
    /// metered refuses a limit with [`Error::NotMetered`].
    ///
    /// [`Stopped::OutOfFuel`]: crate::Stopped::OutOfFuel
    pub fn set_fuel_limit(&self, limit: Option<u64>) -> Result<(), Error> {
        self.with(|cx| cx.set_fuel_limit(limit))
    }
}

impl<S: Strategy, R: Runtime> From<Cx<S>> for Isolate<S, R> {
    /// The isolate whose context `cx` is.
    ///
    /// # Panics
    ///
    /// If a native library registered in `cx` was built for another
    /// runtime than `R` (ADR 0026 #3): a context in no isolate links one
    /// unchecked, since it runs no futures, so it is checked here.
    fn from(mut cx: Cx<S>) -> Isolate<S, R> {
        let metered = cx.limits.metered;
        let runtime = crate::runtime::RuntimeId::of::<R>();
        for (identity, library) in &cx.native_libraries {
            if let Some(built) = library.runtime().filter(|&built| built != runtime) {
                panic!(
                    "the native library {identity} was built for the {} runtime, \
                     and the isolate runs on {}",
                    built.name(),
                    runtime.name()
                );
            }
        }
        cx.runtime = Some(runtime);
        let fuel_used = cx.fuel_counter();
        Isolate {
            shared: Arc::new_cyclic(|shared: &std::sync::Weak<Shared<S>>| {
                // A bridge's `Callable` parameters call through it.
                cx.drive = Some(shared.clone() as std::sync::Weak<dyn Drive>);
                Shared {
                    cx: UnsafeCell::new(cx),
                    locked: AtomicBool::new(false),
                    lent: AtomicPtr::new(std::ptr::null_mut()),
                    lender: AtomicUsize::new(0),
                    holder: AtomicU64::new(0),
                    unwinding: AtomicBool::new(false),
                    waiters: Mutex::new(VecDeque::new()),
                    metered,
                    fuel_used: AtomicU64::new(fuel_used),
                    poison: Mutex::new(None),
                }
            }),
            runtime: PhantomData,
        }
    }
}

/// What an isolate's clones, callables and calls share.
pub(crate) struct Shared<S: Strategy> {
    /// The context, which only the holder of `locked` touches. A lock of
    /// its own, not a `Mutex`, so a synchronous bridge blocked on a
    /// callback can hand the isolate over and take it back without the
    /// guard a frame further out holds (ADR 0004 #10).
    cx: UnsafeCell<Cx<S>>,
    /// Whether a thread holds the context.
    locked: AtomicBool,
    /// The context as the synchronous bridge that blocked last lent it,
    /// while it waits, or null: the holder of `locked` reaches the context
    /// through it, a pointer taken from the innermost borrow on that
    /// bridge's thread, so the frames there, further out, see their own
    /// borrow used. Changed only under the lock (ADR 0004 #10).
    lent: AtomicPtr<Cx<S>>,
    /// Which bridge lent `lent`, as the address of its waiting frame: the
    /// pointers all have the context's address.
    lender: AtomicUsize,
    /// The thread holding `cx`'s lock, as [`thread_token`] numbers it, or
    /// zero: how `with` tells a re-entry from contention.
    holder: AtomicU64,
    /// Whether the thread holding it was unwinding already as it took it,
    /// from a panic that has nothing to do with the isolate: a `Drop` the
    /// host runs then doesn't poison it, as it would no `Mutex`.
    unwinding: AtomicBool,
    /// The wakers of polls that found the isolate busy, and of threads
    /// waiting for it, woken when it is unlocked. Locked only to push or
    /// take them, never while blocking on `cx`.
    waiters: Mutex<VecDeque<Waker>>,
    /// Whether the isolate counts fuel; fixed when it is made.
    metered: bool,
    /// The fuel counter as the last entry left it, for
    /// [`Isolate::fuel_used`].
    fuel_used: AtomicU64,
    /// Why the isolate is poisoned, if it is (ADR 0026 #18): kept here as
    /// well as in the context, so a panic in a bridge's future, polled
    /// outside the lock, poisons it without taking the lock.
    poison: Mutex<Option<String>>,
}

// SAFETY: the context is reached only by the thread holding `locked`, so
// it is shared as a `Mutex` shares what it holds: it need only be `Send`.
unsafe impl<S: Strategy> Sync for Shared<S> where Cx<S>: Send {}

impl<S: Strategy> Shared<S> {
    /// Why the isolate is poisoned, if it is.
    fn poisoned(&self) -> Option<String> {
        self.poison
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Poisons the isolate, unless it is already, and goes on unwinding
    /// with `panic` from the poll that caught it.
    fn poison_and_unwind(&self, what: String, panic: Box<dyn std::any::Any + Send>) -> ! {
        self.poison
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(what);
        std::panic::resume_unwind(panic)
    }
}

/// A number for the current thread, never zero.
pub(crate) fn thread_token() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TOKEN: u64 = NEXT.fetch_add(1, Ordering::Relaxed);
    }
    TOKEN.with(|token| *token)
}

/// Wakes a thread parked waiting for the isolate or for a callback, and
/// notes that it did: a `park` the thread makes meanwhile for something
/// else, a nested `Call::block` or a blocking wait in a bridge, may take
/// the unpark, but not the note.
struct Unpark {
    thread: std::thread::Thread,
    woken: AtomicBool,
}

impl Unpark {
    fn new() -> Arc<Unpark> {
        Arc::new(Unpark {
            thread: std::thread::current(),
            woken: AtomicBool::new(false),
        })
    }

    /// Whether it was woken since this was last asked.
    fn take_woken(&self) -> bool {
        self.woken.swap(false, Ordering::AcqRel)
    }

    /// Parks the thread until it is woken, if it was not already.
    fn wait(&self) {
        while !self.take_woken() {
            std::thread::park();
        }
    }
}

impl std::task::Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.thread.unpark();
    }
}

/// A waker that unparks the current thread.
fn unpark_waker() -> Waker {
    Waker::from(Unpark::new())
}

/// Wakes a blocked thread and the waker of the root call's poll it blocks
/// in: what wakes the root while one of its bridges blocks, since the
/// blocked thread runs the call's spawned tasks meanwhile.
struct Relay {
    unpark: Arc<Unpark>,
    root: Option<Waker>,
}

impl std::task::Wake for Relay {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        std::task::Wake::wake_by_ref(&self.unpark);
        if let Some(root) = &self.root {
            root.wake_by_ref();
        }
    }
}

impl<S: Strategy> Shared<S> {
    /// The context, for the holder of the lock: as the bridge that blocked
    /// last lent it, if one waits.
    fn cx_ptr(&self) -> *mut Cx<S> {
        let lent = self.lent.load(Ordering::Acquire);
        if lent.is_null() { self.cx.get() } else { lent }
    }

    /// Takes the lock if it is free, for this thread.
    fn try_lock(&self) -> bool {
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return false;
        }
        self.holder.store(thread_token(), Ordering::Release);
        self.unwinding
            .store(std::thread::panicking(), Ordering::Relaxed);
        // A panic outside the lock poisons the context too.
        // SAFETY: just locked.
        let cx = unsafe { &mut *self.cx_ptr() };
        if cx.poisoned.is_none() {
            cx.poisoned = self.poisoned();
        }
        true
    }

    /// Takes the lock, parking the thread until it is free.
    fn lock_blocking(&self) {
        let waker = unpark_waker();
        while !self.try_lock() {
            self.waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(waker.clone());
            if self.try_lock() {
                return;
            }
            std::thread::park();
        }
    }

    /// Takes the lock back for the bridge `me` that lent the context, once
    /// no bridge that blocked after it waits: their threads' frames hold
    /// borrows taken from its pointer, so it goes on only once they are
    /// done with them (ADR 0004 #10).
    fn lock_lent(&self, me: usize) {
        let waker = unpark_waker();
        loop {
            self.lock_blocking();
            if self.lender.load(Ordering::Acquire) == me {
                return;
            }
            // `lent` changes only under the lock, and the unlock that
            // follows wakes this thread, queued before it looks again.
            self.unlock();
            self.waiters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(waker.clone());
            if self.lender.load(Ordering::Acquire) != me {
                std::thread::park();
            }
        }
    }

    /// Releases the lock, publishing the fuel counter and any poisoning,
    /// and wakes every waiting poll. All of them, not one, since a waker
    /// may belong to a poll that has since taken the lock and finished.
    fn unlock(&self) {
        {
            // SAFETY: this thread holds the lock until the store below.
            let cx = unsafe { &mut *self.cx_ptr() };
            // A panic that began with the lock held may leave the heap
            // half-updated.
            if std::thread::panicking()
                && !self.unwinding.load(Ordering::Relaxed)
                && cx.poisoned.is_none()
            {
                cx.poisoned = Some("a call panicked inside the isolate".to_owned());
            }
            self.fuel_used.store(cx.fuel_counter(), Ordering::Relaxed);
            if let Some(what) = &cx.poisoned {
                self.poison
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get_or_insert_with(|| what.clone());
            }
        }
        self.holder.store(0, Ordering::Release);
        self.locked.store(false, Ordering::Release);
        let waiters = std::mem::take(&mut *self.waiters.lock().unwrap_or_else(|e| e.into_inner()));
        for waker in waiters {
            waker.wake();
        }
    }

    /// Takes the lock if it is free.
    fn try_enter(&self) -> Option<Entered<'_, S>> {
        // Built only once locked: dropping an `Entered` unlocks.
        self.try_lock().then(|| Entered {
            shared: self,
            cx: self.cx_ptr(),
            locked: true,
        })
    }

    /// Takes the lock, waiting for it, unless this thread holds it.
    fn enter(&self) -> Result<Entered<'_, S>, Error> {
        if let Some(entered) = self.try_enter() {
            return Ok(entered);
        }
        if self.holder.load(Ordering::Acquire) == thread_token() {
            return Err(Error::Reentered);
        }
        self.lock_blocking();
        Ok(Entered {
            shared: self,
            cx: self.cx_ptr(),
            locked: true,
        })
    }

    /// Takes the lock for a poll: `Pending`, with the waker queued, if it is
    /// held. It tries again after queueing, so an unlock in between is not
    /// missed. A poll on the thread that holds it, inside `with`, fails with
    /// [`Error::Reentered`]: it would wait for itself.
    fn poll_enter(&self, waker: &Waker) -> Poll<Result<Entered<'_, S>, Error>> {
        if let Some(lent) = inline_cx(self as *const Self as usize) {
            return Poll::Ready(Ok(Entered {
                shared: self,
                cx: lent.cast(),
                locked: false,
            }));
        }
        if let Some(entered) = self.try_enter() {
            return Poll::Ready(Ok(entered));
        }
        if self.holder.load(Ordering::Acquire) == thread_token() {
            return Poll::Ready(Err(Error::Reentered));
        }
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(waker.clone());
        match self.try_enter() {
            Some(entered) => Poll::Ready(Ok(entered)),
            None => Poll::Pending,
        }
    }
}

/// The isolate's lock, held, or an inline entry under a poll that holds
/// it; dropping a held one unlocks it.
struct Entered<'a, S: Strategy> {
    shared: &'a Shared<S>,
    /// The context, as the lock or the inline poll gave it.
    cx: *mut Cx<S>,
    /// Whether this entry took the lock. An inline entry holds none: the
    /// poll that holds it is polling this one.
    locked: bool,
}

/// How deep calls a bridge blocks on may nest on one thread. Each keeps
/// the VM's, the bridge's and the poll's native frames until it returns,
/// and cannot pause to give them back, so recursion through a blocking
/// bridge fails here before it overflows the native stack (ADR 0004 #10).
const MAX_BLOCK_DEPTH: u32 = 16;

thread_local! {
    /// How many calls bridges block on this thread is in, one inside
    /// another.
    static BLOCKED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };

    /// The isolates whose bridges' futures this thread is polling inline,
    /// innermost last, each as the address of its `Shared` and its context
    /// as the innermost borrow of it on this thread lent it. Zero stands
    /// for a poll under none, as a blocked bridge's while it has handed
    /// its isolate over: the polls further out are closed to it.
    static INLINE: std::cell::RefCell<Vec<(usize, *mut ())>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f`, a poll of a bridge's future, with the isolate `shared`'s
/// context open to the calls into it that `f` polls: they run inline, as
/// nested runs, instead of waiting for the lock this thread holds (ADR
/// 0004 #10). So do calls into isolates further out on the thread that
/// polled this one inline, a bridge's callback into the isolate whose
/// bridge called this one say. Zero opens none, and closes those.
pub(crate) fn inline<T>(shared: usize, cx: *mut (), f: impl FnOnce() -> T) -> T {
    /// Takes the entry off as `f` returns or unwinds.
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            INLINE.with_borrow_mut(|inline| inline.pop());
        }
    }
    INLINE.with_borrow_mut(|inline| inline.push((shared, cx)));
    let _pop = Pop;
    f()
}

/// The context of the isolate `shared`, if this thread polls one of its
/// bridges' futures inline, and no poll under none is further in.
fn inline_cx(shared: usize) -> Option<*mut ()> {
    INLINE.with_borrow(|inline| {
        inline
            .iter()
            .rev()
            .take_while(|(s, _)| *s != 0)
            .find(|(s, _)| *s == shared)
            .map(|(_, cx)| *cx)
    })
}

impl<S: Strategy> Deref for Entered<'_, S> {
    type Target = Cx<S>;
    fn deref(&self) -> &Cx<S> {
        // SAFETY: this thread holds the lock, itself or in the poll this
        // inline entry is under, which does not touch the context until
        // this one returns; `cx` is the pointer it was lent.
        unsafe { &*self.cx }
    }
}

impl<S: Strategy> DerefMut for Entered<'_, S> {
    fn deref_mut(&mut self) -> &mut Cx<S> {
        // SAFETY: as in `deref`.
        unsafe { &mut *self.cx }
    }
}

impl<S: Strategy> Drop for Entered<'_, S> {
    fn drop(&mut self) {
        if self.locked {
            self.shared.unlock();
        }
    }
}

impl<S: Strategy> Drive for Shared<S> {
    fn metered(&self) -> bool {
        self.metered
    }

    fn block(
        &self,
        account: &Account,
        wait: &mut dyn FnMut(&mut dyn FnMut()) -> bool,
        poll: &mut dyn FnMut(&mut Context<'_>) -> bool,
    ) -> Result<(), Error> {
        let refused = || {
            Error::scheme(
                "Call::block: only a synchronous bridge of the call's isolate blocks on a call",
            )
        };
        if self.holder.load(Ordering::Acquire) != thread_token() {
            return Err(refused());
        }
        // The context as the bridge's glue lent it, the innermost borrow of
        // it on this thread: what reaches it until this returns, here, in
        // the nested runs, and on the threads it is handed over to.
        let cx = crate::bridge::lent().cast::<Cx<S>>();
        if cx.is_null() || !std::ptr::addr_eq(cx, self.cx.get()) {
            return Err(refused());
        }
        let depth = BLOCKED.get();
        if depth >= MAX_BLOCK_DEPTH {
            return Err(Error::scheme(format!(
                "Call::block: calls blocked on nest more than {MAX_BLOCK_DEPTH} deep"
            )));
        }
        /// Counts this block out as it returns or unwinds.
        struct Unblock(u32);
        impl Drop for Unblock {
            fn drop(&mut self) {
                BLOCKED.set(self.0);
            }
        }
        BLOCKED.set(depth + 1);
        let _unblock = Unblock(depth);
        // SAFETY: this thread holds the lock, in a poll or `with` further
        // out, whose frames do not touch the context until this returns.
        let Some(frame) = (unsafe { (*cx).bridge_frame.take() }) else {
            return Err(refused());
        };
        // SAFETY: as above.
        let (me, outer) = unsafe { ((*cx).task.closed.clone(), (*cx).task.outer.clone()) };
        // SAFETY: as above.
        let saved = unsafe { (*cx).set_aside(frame) };
        // A callback escaped to this run or to one it is nested in: the
        // call blocked on will not return, or if it does, the run goes on
        // from the escape instead. An escape to this run wakes this thread.
        let escaped = || account.escapes_within(me.as_ref(), &outer);
        let unpark = Unpark::new();
        let waker = Waker::from(Arc::clone(&unpark));
        if let Some(me) = &me {
            me.set_poller(&waker);
        }
        let mut task = Context::from_waker(&waker);
        let stuck = || {
            if escaped() {
                Some(Error::Escaped)
            } else if account.starving() {
                // Out of fuel, it waits for the root call to be refuelled,
                // which cannot happen while the root's run blocks here.
                Some(Error::OutOfFuel {
                    used: account.used(),
                })
            } else {
                None
            }
        };
        let done = || {
            if escaped() {
                Err(Error::Escaped)
            } else {
                Ok(())
            }
        };
        // First inline, as a nested run, under the lock this thread holds:
        // a callback that does not wait needs no more, and one that only
        // yielded, at its slice's end say, is polled again. The thread
        // cannot yield while it blocks, so each poll here has a whole poll
        // budget, which would otherwise end at once.
        let first = loop {
            account.restart_poll();
            let polled = inline(self as *const Self as usize, cx.cast(), || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| poll(&mut task)))
            });
            match polled {
                Ok(false) if stuck().is_none() && unpark.take_woken() => continue,
                polled => break polled,
            }
        };
        let mut handed = 0;
        let outcome = match first {
            Err(panic) => Err(panic),
            Ok(true) => Ok(done()),
            Ok(false) => match stuck() {
                Some(e) => Ok(Err(e)),
                None => {
                    // It waits: hand the isolate over, so other calls run
                    // while this thread blocks, and take it back after.
                    // SAFETY: as above.
                    let before = unsafe { (*cx).fuel_counter() };
                    let mut waited = Ok(Ok(()));
                    // The call's spawned tasks, which its root runs while
                    // its run waits, run here: the root's run blocks.
                    let relay = Waker::from(Arc::new(Relay {
                        unpark: Arc::clone(&unpark),
                        root: account.root_waker(),
                    }));
                    let root = account.swap_root(Some(relay));
                    let blocked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        wait(&mut || {
                            // Whoever takes the lock meanwhile reaches the
                            // context through `cx`, a pointer from this
                            // frame's borrow.
                            let token = &waited as *const _ as usize;
                            let outer = (
                                self.lent.swap(cx, Ordering::AcqRel),
                                self.lender.swap(token, Ordering::AcqRel),
                            );
                            self.unlock();
                            waited = inline(0, std::ptr::null_mut(), || {
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    loop {
                                        account.restart_poll();
                                        if poll(&mut task) {
                                            break done();
                                        }
                                        if let Err(e) =
                                            crate::futures::poll_spawned(account, &mut task)
                                        {
                                            break Err(e);
                                        }
                                        if let Some(e) = stuck() {
                                            break Err(e);
                                        }
                                        unpark.wait();
                                    }
                                }))
                            });
                            self.lock_lent(token);
                            self.lent.store(outer.0, Ordering::Release);
                            self.lender.store(outer.1, Ordering::Release);
                        })
                    }));
                    account.swap_root(root);
                    match blocked {
                        Ok(true) => {
                            // SAFETY: as above: this thread holds the lock
                            // again.
                            handed = unsafe { (*cx).fuel_counter() } - before;
                            waited
                        }
                        Ok(false) => Ok(Err(Error::scheme(
                            "Call::block: the callback waits, and this runtime cannot \
                             block the thread it runs on",
                        ))),
                        // The runtime failed before it ran the wait: the
                        // isolate is as it was, and taken back below.
                        Err(panic) => Err(panic),
                    }
                }
            },
        };
        // SAFETY: as above.
        let cx = unsafe { &mut *cx };
        cx.take_back(saved, handed);
        cx.bridge_frame = Some(frame);
        match outcome {
            Err(panic) => std::panic::resume_unwind(panic),
            // A run poisoned the isolate meanwhile: this one does not go on
            // in it (ADR 0026 #18).
            _ if cx.poisoned.is_some() => {
                Err(Error::Poisoned(cx.poisoned.clone().expect("checked")))
            }
            Ok(Err(Error::Escaped)) => {
                // A callback escaped to this run, or to one it is in: the
                // bridge's result is ignored, and the run takes the escape.
                cx.bridge_escaped = true;
                Err(Error::Escaped)
            }
            Ok(result) => result,
        }
    }

    fn poll_run(
        &self,
        run: &mut CallState,
        task: &mut Context<'_>,
        finish: Finish<'_>,
    ) -> Poll<Result<(), Stop>> {
        let account = Arc::clone(&run.account);
        if let Some(what) = self.poisoned() {
            return Poll::Ready(Err(Stop::Failed(Error::Poisoned(what))));
        }
        if run.nested && account.is_closed() {
            return Poll::Ready(Err(Stop::Failed(Error::CallClosed)));
        }
        // A call whose run escaped is dropped with the bridge that made it
        // once the target takes the escape (ADR 0004 #10); driven
        // elsewhere, it fails once the escape has gone, taken or not.
        if let Some(Step::Escaped(wait)) = run.step_mut() {
            return escaped(wait.as_deref(), task);
        }
        // A call made in its context that waits for fuel stops this one,
        // the root, for the host to refuel, once; driven again, refuelled
        // or not, the waiting calls try again.
        if !run.nested && account.stop_for_starving() {
            return Poll::Ready(Err(Stop::OutOfFuel));
        }
        self.drive_run(run, &account, task, finish)
    }
}

impl<S: Strategy> Shared<S> {
    /// Drives `run` until it returns, fails or waits.
    fn drive_run(
        &self,
        run: &mut CallState,
        account: &Account,
        task: &mut Context<'_>,
        finish: Finish<'_>,
    ) -> Poll<Result<(), Stop>> {
        loop {
            // A run waiting on an async bridge's future polls it first,
            // outside the lock (ADR 0026 #13).
            if let Some(Step::Resume(paused)) = run.step_mut()
                && self.poll_future(paused, account, task).is_pending()
            {
                // A call made in its context that ran out of fuel stops
                // this one, the root, for the host to refuel.
                if !run.nested && account.stop_for_starving() {
                    return Poll::Ready(Err(Stop::OutOfFuel));
                }
                return Poll::Pending;
            }
            match std::task::ready!(self.poll_once(run, task, finish)) {
                Some(done) => return Poll::Ready(done),
                // Paused at an async bridge: poll its future at once.
                None => continue,
            }
        }
    }

    /// Runs `run` under the lock until it returns, fails or pauses: `None`
    /// if it paused at an async bridge, whose future is to be polled next.
    fn poll_once(
        &self,
        run: &mut CallState,
        task: &mut Context<'_>,
        finish: Finish<'_>,
    ) -> Poll<Option<Result<(), Stop>>> {
        let mut cx = match std::task::ready!(self.poll_enter(task.waker())) {
            Ok(cx) => cx,
            Err(e) => return Poll::Ready(Some(Err(Stop::Failed(e)))),
        };
        if let Some(what) = &cx.poisoned {
            return Poll::Ready(Some(Err(Stop::Failed(Error::Poisoned(what.clone())))));
        }
        let account = Arc::clone(&run.account);
        let options = account.options();
        if options.fuel.is_some() && !cx.limits.metered {
            return Poll::Ready(Some(Err(Stop::Failed(Error::NotMetered))));
        }
        // One deadline, the soonest of the call's limit, the end of the
        // poll budget and the end of the task's slice, each a value of the
        // fuel counter; the isolate's cap is the VM's own (ADR 0026 #12,
        // ADR 0027 #5). The budget is what is left of the root call's
        // poll, however many runs it has driven so far.
        let base = cx.fuel_counter();
        cx.charged = base;
        cx.slice_end = account.slice().map(|slice| base.saturating_add(slice));
        let deadline = cx.deadline_for(&account);
        cx.set_run_deadline(deadline);
        // A bridge's `CallContext` continues this call's account.
        cx.account = Some(Arc::clone(&account));
        let step = run.take();
        let mut id = 0;
        if let Step::Start { link: Some(_), .. } = &step {
            // A callback's run is in a task of its own (ADR 0004 #10).
            cx.callback_tasks += 1;
            id = crate::task::CALLBACK_TASK | cx.callback_tasks;
        }
        let waker = std::mem::replace(&mut cx.poll_waker, task.waker() as *const Waker as usize);
        let ran = self.guarded(&mut cx, |cx| match step {
            Step::Start {
                procedure,
                args,
                task,
                link,
            } => {
                let args = match args {
                    CallArgs::Handles(args) => Ok(args),
                    CallArgs::Rust(convert) => convert(&mut *cx),
                };
                args.and_then(|args| cx.start_for(task, id, link.as_deref(), &procedure, &args))
            }
            Step::Resume(paused) => cx.resume(paused),
            Step::Fail(e) => Err(e),
            Step::Escaped(_) => unreachable!("an escaped call is not run"),
        });
        cx.poll_waker = waker;
        // A bridge or primitive panicked, and the VM caught it: the poll
        // unwinds with it, the isolate poisoned (ADR 0026 #18).
        if let Some(panic) = cx.panic.take() {
            drop(cx);
            std::panic::resume_unwind(panic);
        }
        // Each poll charges what its own run ran, inline or not: a nested
        // run charges its own, and so do other calls' polls while a bridge
        // blocked in this one had handed the isolate over.
        cx.charge();
        cx.account = None;
        cx.slice_end = None;
        cx.set_run_deadline(None);
        Poll::Ready(Some(match ran {
            Err(Error::Escaped) => {
                // The run escaped to a run it is nested in, whose poll the
                // escape woke: it goes on from the escape, dropping the
                // bridge that waits for this call (ADR 0004 #10).
                let wait = cx.escaped.take();
                drop(cx);
                let poll = escaped(wait.as_deref(), task);
                run.escaped(wait);
                return poll.map(Some);
            }
            Err(e) => Err(Stop::Failed(e)),
            Ok(Run::Returned(value)) => self
                .guarded(&mut cx, |cx| finish(cx, &value))
                .map_err(Stop::Failed),
            Ok(Run::Paused(paused)) if paused.waiting() => {
                run.park(paused);
                return Poll::Ready(None);
            }
            Ok(Run::Paused(paused)) => {
                let out_of_fuel =
                    options.fuel.is_some_and(|fuel| account.used() > fuel) || cx.past_fuel_cap();
                run.park(paused);
                if out_of_fuel && run.nested {
                    // It waits for the root call to be refuelled, which
                    // that call's poll sees (ADR 0026 #15).
                    drop(cx);
                    account.starve(task.waker());
                    return Poll::Pending;
                } else if out_of_fuel {
                    Err(Stop::OutOfFuel)
                } else {
                    // The poll budget or the slice is spent: yield, and go
                    // on when the executor, or the root call, polls again.
                    drop(cx);
                    task.waker().wake_by_ref();
                    return Poll::Pending;
                }
            }
        }))
    }
}

/// A call whose run escaped, which `wait` says the escape of: it fails
/// once the escape has gone, which wakes it.
fn escaped(wait: Option<&crate::task::EscapeWait>, task: &Context<'_>) -> Poll<Result<(), Stop>> {
    match wait {
        Some(wait) if !wait.gone(task.waker()) => Poll::Pending,
        _ => Poll::Ready(Err(Stop::Failed(Error::Escaped))),
    }
}

/// An isolate crosses threads, and so do its clones (ADR 0026 #2).
const _: fn() = || {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Isolate<crate::NoCollection>>();
};

/// An error unless `procedure`, called `name`, takes `count` arguments.
fn check_arity<S: Strategy>(
    cx: &Cx<S>,
    procedure: &Handle,
    count: usize,
    name: &str,
) -> Result<(), Error> {
    if cx.accepts(procedure, count)? {
        Ok(())
    } else {
        Err(Error::scheme(format!(
            "{name} does not take {count} argument{}",
            if count == 1 { "" } else { "s" }
        )))
    }
}

impl<S: Strategy> Shared<S> {
    /// Runs `f` under the lock: a panic in it, converting a call's
    /// arguments or result say, poisons the isolate, unlocks it and goes on
    /// unwinding from the poll (ADR 0026 #18).
    fn guarded<T>(&self, cx: &mut Entered<'_, S>, f: impl FnOnce(&mut Cx<S>) -> T) -> T {
        let inner: &mut Cx<S> = cx;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(inner))) {
            Ok(value) => value,
            Err(panic) => {
                let what = format!("a call panicked: {}", crate::bridge::panic_message(&*panic));
                cx.poisoned.get_or_insert(what);
                cx.panic = None;
                // Unlocking copies the poisoning to `poison`.
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// Polls the future `paused` waits on. A callback its bridge made that
    /// escaped to the run drops the future instead: the run goes on from
    /// the escape (ADR 0004 #10). The callbacks of runs in between go on
    /// polling their bridges, so an escape the target passes on reaches the
    /// next.
    fn poll_future(
        &self,
        paused: &mut crate::Paused,
        account: &Account,
        task: &mut Context<'_>,
    ) -> Poll<()> {
        let run = match &paused.closed {
            Some(run) if paused.waiting() => Arc::clone(run),
            _ => return Poll::Ready(()),
        };
        // A future polled inline as its bridge returned said `Pending`, and
        // is woken when it can go on: it is not polled again until then.
        let polled = paused.take_polled();
        if !account.escapes_to(&run) {
            if !polled && self.poll_future_once(paused, task).is_ready() {
                return Poll::Ready(());
            }
            // An escape wakes this poll, wherever its callback ran: one
            // left before the waker was set is found here.
            run.set_poller(task.waker());
            if !account.escapes_to(&run) {
                return Poll::Pending;
            }
        }
        paused.drop_awaited();
        Poll::Ready(())
    }

    /// Polls the future a paused run waits on, outside the lock: a panic in
    /// it poisons the isolate, naming the bridge, and goes on unwinding.
    fn poll_future_once(&self, paused: &mut crate::Paused, task: &mut Context<'_>) -> Poll<()> {
        let polled =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| paused.poll_awaiting(task)));
        match polled {
            Ok(poll) => poll,
            Err(panic) => {
                let bridge = paused.bridge().unwrap_or("a bridge");
                let what = format!(
                    "{bridge}: panicked: {}",
                    crate::bridge::panic_message(&*panic)
                );
                self.poison_and_unwind(what, panic)
            }
        }
    }
}
