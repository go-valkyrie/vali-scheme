//! Async bridges (ADR 0026 #13 to #16): a bridge that answers later.
//!
//! A bridge answers at once, with an [`IntoScheme`] value, or defers, per
//! call: it returns [`Answer::Later`] with a future, or takes a [`Resume`]
//! and calls it when it has the result. The run pauses at the call, its
//! task parked, while the [`Call`](crate::Call) driving it polls the future
//! outside the isolate's lock; when it resolves, the output converts under
//! the lock and the run goes on with it as the call's result. An error
//! raises at the call, naming the bridge, so a `guard` around it sees it.
//!
//! The future is `Send + 'static` and holds no borrow: what it needs, the
//! bridge's synchronous part takes under its borrows, a clone or an `Arc`.
//! It never touches the heap: a [`Handle`](crate::Handle) it holds is read
//! only through a call. To call Scheme back, it awaits
//! [`Callable::call_in`](crate::Callable::call_in) with the bridge's
//! [`CallContext`] parameter.
//!
//! Only a run a `Call` drives can pause. Elsewhere, in `Cx::call` or while
//! expanding, an async bridge raises a condition instead.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll, Waker};

use crate::bridge::{BadArg, Context, FromScheme, IntoScheme, Param, ParamKind};
use crate::call::{CallContext, Callable, IntoArgs, SchemeFn};
use crate::handle::Error;
use crate::runtime::{Runtime, RuntimeId};
use crate::task::{Deferred, Deliver};
use crate::value::Value;

/// A bridge's result, given now or later (ADR 0026 #14). `Later` pauses the
/// call until the future resolves, outside the isolate's lock; its output
/// converts as a result given now does.
///
/// ```no_run
/// # use std::collections::HashMap;
/// # use std::sync::Arc;
/// use vali_runtime::bridge::{Answer, NativeLibrary};
///
/// # async fn download(url: &str) -> Result<String, std::io::Error> { Ok(url.to_owned()) }
/// let cache: Arc<HashMap<String, String>> = Arc::default();
/// let library = NativeLibrary::new(&["app", "web"]).function("fetch", move |url: String| {
///     match cache.get(&url) {
///         Some(page) => Answer::Now(Ok(page.clone())),
///         None => Answer::later(async move { download(&url).await }),
///     }
/// });
/// ```
pub enum Answer<T> {
    /// The result, at once.
    Now(T),
    /// A future of the result.
    Later(Pin<Box<dyn Future<Output = T> + Send>>),
}

impl<T> Answer<T> {
    /// The result of `future`, once it resolves.
    pub fn later(future: impl Future<Output = T> + Send + 'static) -> Answer<T> {
        Answer::Later(Box::pin(future))
    }
}

impl<T> fmt::Debug for Answer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Answer::Now(_) => "Answer::Now(..)",
            Answer::Later(_) => "Answer::Later(..)",
        })
    }
}

// SAFETY: `Now` converts as `T` does; `Later` returns an immediate, and its
// output converts as `T` does, under the lock, when the run resumes.
unsafe impl<T: IntoScheme + Send + 'static> IntoScheme for Answer<T> {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        match self {
            Answer::Now(x) => x.into_scheme(cx),
            Answer::Later(future) => {
                let deferred: Deferred = Box::pin(async move {
                    let output = future.await;
                    Box::new(move |cx: &mut dyn Context| output.into_scheme(cx)) as Deliver
                });
                cx.defer(deferred);
                Ok(Value::UNSPECIFIED)
            }
        }
    }
}

/// A one-shot completion token, for callback-style APIs (ADR 0026 #16): a
/// bridge that takes one, a parameter that takes no argument, answers
/// when [`Resume::resume`] is called, from any thread. The call waits until
/// then, as for [`Answer::Later`].
///
/// Dropping it unresumed raises an error at the call, naming the bridge.
/// Once the call is cancelled, resuming it or dropping it does nothing.
///
/// ```no_run
/// use vali_runtime::bridge::{Bytes, NativeLibrary, Resume};
///
/// # fn read_from_device(n: usize, then: impl FnOnce(Result<Vec<u8>, String>) + Send + 'static) {}
/// let library = NativeLibrary::new(&["app", "device"]).function(
///     "read",
///     |n: usize, done: Resume<Bytes>| read_from_device(n, move |bytes| done.resume(bytes.map(Bytes))),
/// );
/// ```
pub struct Resume<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

/// Where a [`Resume`] leaves its result for the call's future.
enum Slot<T> {
    /// Not resumed: the waker of the poll waiting on it, if one has.
    Waiting(Option<Waker>),
    Resumed(Result<T, Error>),
    /// Dropped unresumed.
    Dropped,
    /// The future has taken the result.
    Taken,
}

impl<T> fmt::Debug for Resume<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resume").finish_non_exhaustive()
    }
}

impl<T> Resume<T> {
    /// Gives the call its result, or an error to raise at it.
    pub fn resume<E: fmt::Display + 'static>(self, result: Result<T, E>) {
        let result = result.map_err(|e| {
            (&e as &dyn std::any::Any)
                .downcast_ref::<Error>()
                .cloned()
                .unwrap_or_else(|| Error::scheme(e.to_string()))
        });
        self.settle(Slot::Resumed(result));
    }

    fn settle(&self, to: Slot<T>) {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Slot::Waiting(waker) = &mut *slot {
            let waker = waker.take();
            *slot = to;
            drop(slot);
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

impl<T> Drop for Resume<T> {
    fn drop(&mut self) {
        self.settle(Slot::Dropped);
    }
}

/// The future a [`Resume`] answers, which the call polls.
struct Resumed<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

impl<T: IntoScheme + Send + 'static> Future for Resumed<T> {
    type Output = Deliver;

    fn poll(self: Pin<&mut Self>, task: &mut TaskContext<'_>) -> Poll<Deliver> {
        let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *slot, Slot::Taken) {
            Slot::Waiting(_) => {
                *slot = Slot::Waiting(Some(task.waker().clone()));
                Poll::Pending
            }
            Slot::Resumed(result) => Poll::Ready(Box::new(move |cx: &mut dyn Context| {
                result?.into_scheme(cx)
            })),
            Slot::Dropped => Poll::Ready(Box::new(|_: &mut dyn Context| {
                Err(Error::scheme("dropped its Resume without resuming it"))
            })),
            Slot::Taken => unreachable!("a resolved future is not polled again"),
        }
    }
}

impl<T: IntoScheme + Send + 'static> Param for Resume<T> {
    const KIND: ParamKind = ParamKind::Context;

    unsafe fn take(cx: &mut dyn Context, _: &[Value], _: &mut usize) -> Result<Self, BadArg> {
        let slot = Arc::new(Mutex::new(Slot::Waiting(None)));
        cx.defer(Box::pin(Resumed {
            slot: Arc::clone(&slot),
        }));
        Ok(Resume { slot })
    }
}

impl Param for CallContext {
    const KIND: ParamKind = ParamKind::Context;

    unsafe fn take(cx: &mut dyn Context, _: &[Value], _: &mut usize) -> Result<Self, BadArg> {
        cx.call_context().ok_or(BadArg::unavailable(
            "a CallContext parameter needs a call through a Call: this is a synchronous one",
        ))
    }
}

/// Any procedure, continuations included, as a [`Callable`] of the isolate
/// the bridge runs in: one a host made, an isolate's, not a bare [`Cx`]'s
/// (ADR 0026 #15). It captures no call: a call made with it later is a new
/// one, unless it is made with `call_in`. `R` must be the isolate's
/// runtime, which it defaults to only if that is [`Smol`]: a bridge taking
/// one is linked only into isolates on `R`.
///
/// [`Cx`]: crate::Cx
/// [`Smol`]: crate::Smol
impl<R: Runtime> FromScheme for Callable<R> {
    const EXPECTED: &'static str = "a procedure";

    /// A bridge taking one is linked only into isolates on `R`.
    fn runtime() -> Option<RuntimeId> {
        Some(RuntimeId::of::<R>())
    }

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // An isolate on another runtime: linking refuses such a bridge, but
        // a host converting a result itself may still ask.
        if cx
            .runtime()
            .is_some_and(|running| running != RuntimeId::of::<R>())
        {
            return None;
        }
        // SAFETY: passed on to the caller.
        unsafe { cx.procedure_accepts(v, 0) }?;
        let drive = cx.drive()?;
        // SAFETY: as above.
        Some(Callable::new(drive.0, unsafe { cx.root(v) }))
    }
}

/// A procedure that takes as many arguments as `Args` holds, as a
/// [`SchemeFn`]: as for [`Callable`].
impl<Args: IntoArgs, Ret: FromScheme, R: Runtime> FromScheme for SchemeFn<Args, Ret, R> {
    const EXPECTED: &'static str = "a procedure that takes the arguments it is given";

    fn runtime() -> Option<RuntimeId> {
        Some(RuntimeId::of::<R>())
    }

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller.
        if unsafe { cx.procedure_accepts(v, Args::COUNT) } != Some(true) {
            return None;
        }
        // SAFETY: as above.
        unsafe { Callable::from_scheme(cx, v) }.map(SchemeFn::new)
    }
}
