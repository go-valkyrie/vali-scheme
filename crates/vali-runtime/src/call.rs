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

use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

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
}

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
    Start { procedure: Handle, args: CallArgs },
    Resume(Paused),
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
    pub(crate) options: CallOptions,
    /// The fuel the call has used, metered or not.
    pub(crate) used: u64,
}

impl CallState {
    /// The step to run, which the poll owns while it runs.
    pub(crate) fn take(&mut self) -> Step {
        self.step
            .get_mut()
            .take()
            .expect("a call is polled after it completed")
    }

    /// Keeps the paused run for the next poll.
    pub(crate) fn park(&mut self, paused: Paused) {
        *self.step.get_mut() = Some(Step::Resume(paused));
    }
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

    fn start<T>(
        &self,
        args: CallArgs,
        options: CallOptions,
        result: fn(&mut dyn Scheme, &Handle) -> Result<T, Error>,
    ) -> Call<R, T> {
        Call {
            drive: Arc::clone(&self.drive),
            run: CallState {
                step: Exclusive::new(Some(Step::Start {
                    procedure: self.procedure.clone(),
                    args,
                })),
                options,
                used: 0,
            },
            result,
            runtime: PhantomData,
        }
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
    runtime: PhantomData<fn() -> R>,
}

impl<R: Runtime, T> fmt::Debug for Call<R, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("options", &self.run.options)
            .field("used", &self.run.used)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime, T> Call<R, T> {
    /// The fuel the call has used so far, in all its polls; `None` in an
    /// isolate that is not metered.
    pub fn fuel_used(&self) -> Option<u64> {
        self.drive.metered().then_some(self.run.used)
    }

    /// Raises the call's fuel limit by `fuel`, if it has one: what a host
    /// does to a call handed back in [`Stopped::OutOfFuel`] before driving
    /// it again.
    pub fn add_fuel(&mut self, fuel: u64) {
        if let Some(limit) = &mut self.run.options.fuel {
            *limit = limit.saturating_add(fuel);
        }
    }

    /// The options the call runs under.
    pub fn options(&self) -> CallOptions {
        self.run.options
    }

    /// Sets the options the call runs under from its next poll on. A fuel
    /// limit counts all the fuel the call has used, before too.
    pub fn set_options(&mut self, options: CallOptions) {
        self.run.options = options;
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
        let convert = this.result;
        let mut value = None;
        let mut finish = |cx: &mut dyn Scheme, handle: &Handle| {
            value = Some(convert(cx, handle)?);
            Ok(())
        };
        let polled = std::task::ready!(this.drive.poll_run(&mut this.run, task, &mut finish));
        match polled {
            Ok(()) => {
                *this.run.step.get_mut() = None;
                Poll::Ready(Ok(value.expect("a returned call has a result")))
            }
            Err(Stop::Failed(e)) => {
                *this.run.step.get_mut() = None;
                Poll::Ready(Err(Stopped::Failed(e)))
            }
            Err(Stop::OutOfFuel) => {
                // The run goes to a new call; this one is complete.
                let handed = Call {
                    drive: Arc::clone(&this.drive),
                    run: CallState {
                        step: Exclusive::new(this.run.step.get_mut().take()),
                        options: this.run.options,
                        used: this.run.used,
                    },
                    result: this.result,
                    runtime: PhantomData,
                };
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
                used: call.run.used,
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
