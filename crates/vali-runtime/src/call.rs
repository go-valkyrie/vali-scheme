//! Calls into Scheme, as futures (ADR 0026 #4 to #10).
//!
//! A [`Callable`] is a procedure prepared once, with the [`CallOptions`] its
//! calls start with. Calling it gives a [`Call`], a future that runs the
//! procedure when it is driven: awaited, spawned, or given to any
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

/// The strategy-erased side of an isolate that drives its calls.
pub(crate) trait Drive: Send + Sync {
    /// Whether the isolate counts fuel.
    fn metered(&self) -> bool;
    /// Polls `run`: takes the isolate's lock, or queues the waker, and runs
    /// it until it returns, fails or pauses.
    fn poll_run(&self, run: &mut CallState, task: &mut Context<'_>) -> Poll<Result<Handle, Stop>>;
}

/// How a poll of a run that did not return ended.
pub(crate) enum Stop {
    /// It is parked, out of fuel.
    OutOfFuel,
    /// It failed, or could not start.
    Failed(Error),
}

/// What a call has left to do: start, resume, or nothing.
pub(crate) enum Step {
    Start {
        procedure: Handle,
        args: Vec<Handle>,
    },
    Resume(Paused),
}

/// A call's run and its account.
pub(crate) struct CallState {
    /// `None` once the call has completed, or while a poll runs it.
    step: Option<Step>,
    pub(crate) options: CallOptions,
    /// The fuel the call has used, metered or not.
    pub(crate) used: u64,
}

impl CallState {
    /// The step to run, which the poll owns while it runs.
    pub(crate) fn take(&mut self) -> Step {
        self.step
            .take()
            .expect("a call is polled after it completed")
    }

    /// Keeps the paused run for the next poll.
    pub(crate) fn park(&mut self, paused: Paused) {
        self.step = Some(Step::Resume(paused));
    }
}

/// A Scheme procedure prepared to be called, with the options its calls
/// start with: `Clone`, and cheap to clone (ADR 0026 #5). Make one with
/// [`Isolate::callable`](crate::Isolate::callable).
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
        Call {
            drive: Arc::clone(&self.drive),
            run: CallState {
                step: Some(Step::Start {
                    procedure: self.procedure.clone(),
                    args: args.into_iter().collect(),
                }),
                options,
                used: 0,
            },
            runtime: PhantomData,
        }
    }
}

/// A call into Scheme: a future that runs it when driven (ADR 0026 #6).
///
/// It resolves to the procedure's result, or to [`Stopped`]: failed, or
/// out of fuel and handed back. Driving it consumes it, and polling it
/// after it completed panics, as polling any completed future may. It is
/// `Send`, `Unpin` and `'static`, so it can be spawned. Dropping it
/// discards its run, which the isolate tears down at its next entry; no
/// `dynamic-wind` after-thunk runs (ADR 0026 #23). Calls of one isolate
/// interleave only at their pauses.
#[must_use = "a call does nothing unless it is driven"]
pub struct Call<R: Runtime = Smol> {
    drive: Arc<dyn Drive>,
    run: CallState,
    runtime: PhantomData<fn() -> R>,
}

impl<R: Runtime> fmt::Debug for Call<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Call")
            .field("options", &self.run.options)
            .field("used", &self.run.used)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> Call<R> {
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

impl<R: Runtime> Future for Call<R> {
    type Output = Result<Handle, Stopped<R>>;

    fn poll(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        assert!(
            this.run.step.is_some(),
            "a call is polled after it completed"
        );
        std::task::ready!(R::poll_proceed(task));
        match std::task::ready!(this.drive.poll_run(&mut this.run, task)) {
            Ok(value) => {
                this.run.step = None;
                Poll::Ready(Ok(value))
            }
            Err(Stop::Failed(e)) => {
                this.run.step = None;
                Poll::Ready(Err(Stopped::Failed(e)))
            }
            Err(Stop::OutOfFuel) => {
                // The run goes to a new call; this one is complete.
                let handed = Call {
                    drive: Arc::clone(&this.drive),
                    run: CallState {
                        step: this.run.step.take(),
                        options: this.run.options,
                        used: this.run.used,
                    },
                    runtime: PhantomData,
                };
                Poll::Ready(Err(Stopped::OutOfFuel(handed)))
            }
        }
    }
}

/// Why a [`Call`] did not return a value (ADR 0026 #10).
pub enum Stopped<R: Runtime = Smol> {
    /// The call used its fuel, or the isolate reached its cap. The run is
    /// paused in the `Call` here: add fuel and drive it again, or drop it,
    /// which discards the run. [`Call::fuel_used`] gives what it has spent.
    OutOfFuel(Call<R>),
    /// The call failed: a Scheme error, an exit, or a call the isolate
    /// could not run.
    Failed(Error),
}

impl<R: Runtime> fmt::Debug for Stopped<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stopped::OutOfFuel(call) => f.debug_tuple("OutOfFuel").field(call).finish(),
            Stopped::Failed(e) => f.debug_tuple("Failed").field(e).finish(),
        }
    }
}

impl<R: Runtime> fmt::Display for Stopped<R> {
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

impl<R: Runtime> std::error::Error for Stopped<R> {}

impl<R: Runtime> From<Stopped<R>> for Error {
    /// The error, or [`Error::OutOfFuel`] for a run handed back, which this
    /// discards: the hard stop, so `?` works when the host does not resume.
    fn from(stopped: Stopped<R>) -> Error {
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
    send_sync::<Callable>();
};
