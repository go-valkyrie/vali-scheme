//! Runtimes: where an isolate's async work runs (ADR 0026 #2).
//!
//! An [`Isolate`](crate::Isolate) is generic over a [`Runtime`], which
//! supplies what host-side code and bridges need from an async runtime:
//! timers, somewhere to run blocking work, spawning, and a hook into the
//! runtime's cooperative budget. Vali has no executor or reactor of its
//! own. [`Smol`], the default, is always built; `Tokio` needs the `tokio`
//! feature. Features only add runtimes, so turning one on changes nothing a
//! crate that did not ask for it uses.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

/// Which runtime an isolate runs on, or a native library was built for:
/// compared when the library is linked, so a bridge whose future needs one
/// runtime's reactor never runs on another.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeId {
    id: std::any::TypeId,
    name: &'static str,
}

impl RuntimeId {
    /// `R`'s.
    pub fn of<R: Runtime>() -> RuntimeId {
        let path = std::any::type_name::<R>();
        RuntimeId {
            id: std::any::TypeId::of::<R>(),
            // `Tokio`, not `vali_runtime::runtime::Tokio`.
            name: path.rsplit("::").next().unwrap_or(path),
        }
    }

    /// The runtime's type name, without its path.
    pub fn name(&self) -> &'static str {
        self.name
    }
}

/// A boxed future, `Send` and `'static`, as the runtimes' handles are.
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

/// An async runtime an isolate's calls and bridges run on (ADR 0026 #2).
///
/// Every type it supplies is `Send`, `Sync` and `'static`, so a bridge
/// generic over the runtime that holds one across an await is `Send` with
/// no bound of its own. A panic in work handed to [`Runtime::spawn`] or
/// [`Runtime::blocking`] comes back as a [`Runtime::JoinError`] where its
/// handle is awaited, never as an unwind there (ADR 0026 #18).
pub trait Runtime: Send + Sync + Sized + 'static {
    /// Why spawned or blocking work did not finish: it panicked, or the
    /// runtime cancelled it.
    type JoinError: std::error::Error + Send + Sync + 'static;
    /// The runtime's I/O types, which the standard library's async ports are
    /// written against. Empty until async ports exist (ADR 0026 #31).
    type Io: Send + Sync + 'static;

    /// A future that is ready after `duration`.
    fn sleep(duration: Duration) -> BoxFuture<()>;

    /// Runs `future` on the runtime, and gives a handle that resolves to its
    /// output. The future runs whether or not the handle is awaited.
    fn spawn<T: Send + 'static>(
        future: impl Future<Output = T> + Send + 'static,
    ) -> BoxFuture<Result<T, Self::JoinError>>;

    /// Runs `work`, which may block, where it blocks no async task, and
    /// gives a handle that resolves to its result.
    fn blocking<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> BoxFuture<Result<T, Self::JoinError>>;

    /// Asks the runtime's cooperative budget whether a poll of a call may
    /// run Scheme: `Pending`, with the waker registered, if the task has
    /// used its budget and should yield first. Runtimes with no budget are
    /// always `Ready`.
    fn poll_proceed(cx: &mut Context<'_>) -> Poll<()> {
        let _ = cx;
        Poll::Ready(())
    }

    /// Polls `poll`, a callback a synchronous bridge blocks on, outside the
    /// runtime's cooperative budget: the bridge can't yield to get a new
    /// one, so a call that used it up would never go on. Runtimes with no
    /// budget poll it as it is.
    fn poll_blocked(
        cx: &mut Context<'_>,
        poll: &mut dyn FnMut(&mut Context<'_>) -> Poll<()>,
    ) -> Poll<()> {
        poll(cx)
    }

    /// Runs `f`, which blocks the thread until a callback a synchronous
    /// bridge made is done, where that blocks no other async task, as
    /// Tokio's `block_in_place` does: `false`, without running it, if the
    /// runtime cannot block the thread it runs on, so such a callback may
    /// not wait ([`Call::block`](crate::Call::block)).
    fn block_in_place(f: &mut dyn FnMut()) -> bool {
        f();
        true
    }
}

/// The runtime built on smol's `async-io` and `blocking` (ADR 0026 #2),
/// and the default. Its reactor drives itself from whichever thread waits
/// on it, or from a thread of its own, so its futures make progress under
/// any executor, a minimal `block_on` such as `pollster`'s included.
#[derive(Clone, Copy, Debug, Default)]
pub struct Smol;

/// Why work [`Smol`] ran did not finish: it panicked.
#[derive(Debug)]
pub struct SmolJoinError {
    message: String,
}

impl SmolJoinError {
    fn from_panic(payload: Box<dyn std::any::Any + Send>) -> SmolJoinError {
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic with no message".to_owned());
        SmolJoinError {
            message: format!("the task panicked: {message}"),
        }
    }

    fn cancelled() -> SmolJoinError {
        SmolJoinError {
            message: "the task was cancelled before it finished".to_owned(),
        }
    }
}

impl fmt::Display for SmolJoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SmolJoinError {}

impl Runtime for Smol {
    type JoinError = SmolJoinError;
    type Io = ();

    fn sleep(duration: Duration) -> BoxFuture<()> {
        Box::pin(async move {
            smol::Timer::after(duration).await;
        })
    }

    fn spawn<T: Send + 'static>(
        future: impl Future<Output = T> + Send + 'static,
    ) -> BoxFuture<Result<T, SmolJoinError>> {
        use futures_lite::FutureExt;
        // Detached, so it runs whether or not the handle is awaited, as
        // the trait says; a smol task dropped unawaited is cancelled.
        let (send, receive) = smol::channel::bounded(1);
        smol::spawn(async move {
            let result = std::panic::AssertUnwindSafe(future).catch_unwind().await;
            let _ = send.send(result).await;
        })
        .detach();
        Box::pin(async move {
            match receive.recv().await {
                Ok(result) => result.map_err(SmolJoinError::from_panic),
                Err(_) => Err(SmolJoinError::cancelled()),
            }
        })
    }

    fn blocking<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> BoxFuture<Result<T, SmolJoinError>> {
        let task =
            smol::unblock(move || std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)));
        Box::pin(async move { task.await.map_err(SmolJoinError::from_panic) })
    }
}

/// The Tokio runtime (ADR 0026 #2), with the `tokio` feature. Calls on it
/// are driven inside a Tokio runtime, as any Tokio future is, and consult
/// Tokio's cooperative budget before running Scheme.
#[cfg(feature = "tokio")]
#[derive(Clone, Copy, Debug, Default)]
pub struct Tokio;

#[cfg(feature = "tokio")]
impl Runtime for Tokio {
    type JoinError = tokio::task::JoinError;
    type Io = ();

    fn sleep(duration: Duration) -> BoxFuture<()> {
        Box::pin(tokio::time::sleep(duration))
    }

    fn spawn<T: Send + 'static>(
        future: impl Future<Output = T> + Send + 'static,
    ) -> BoxFuture<Result<T, tokio::task::JoinError>> {
        Box::pin(tokio::spawn(future))
    }

    fn blocking<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> BoxFuture<Result<T, tokio::task::JoinError>> {
        Box::pin(tokio::task::spawn_blocking(work))
    }

    fn poll_proceed(cx: &mut Context<'_>) -> Poll<()> {
        let restore = std::task::ready!(tokio::task::coop::poll_proceed(cx));
        restore.made_progress();
        Poll::Ready(())
    }

    fn poll_blocked(
        cx: &mut Context<'_>,
        poll: &mut dyn FnMut(&mut Context<'_>) -> Poll<()>,
    ) -> Poll<()> {
        let blocked = std::pin::pin!(tokio::task::unconstrained(std::future::poll_fn(poll)));
        blocked.poll(cx)
    }

    /// Hands the worker's other tasks to another thread first, with
    /// `block_in_place`. A current-thread runtime has none to hand them
    /// to, so its callbacks may not wait.
    fn block_in_place(f: &mut dyn FnMut()) -> bool {
        use tokio::runtime::{Handle, RuntimeFlavor};
        match Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::CurrentThread => false,
            Ok(_) => {
                // Inside a `LocalSet` on a multi-thread runtime, Tokio
                // refuses with a panic before `f` runs: the callback may
                // not wait there either.
                let mut ran = false;
                let blocked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    tokio::task::block_in_place(|| {
                        ran = true;
                        f();
                    });
                }));
                match blocked {
                    Ok(()) => true,
                    Err(_) if !ran => false,
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            Err(_) => {
                f();
                true
            }
        }
    }
}
