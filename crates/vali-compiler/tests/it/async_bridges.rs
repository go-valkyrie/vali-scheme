//! Async bridges (ADR 0026 #13 to #17): a bridge that answers later pauses
//! the run at its call, wherever the call is, until its future resolves;
//! errors raise at the call; a bridge calls Scheme back in its call's
//! context, charging its account.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::bridge::{Answer, Resume, Vector};
use vali_runtime::{
    Call, CallContext, CallOptions, Callable, Cx, DeferredHeadered, DeferredSideCounts, Error,
    Handle, HeapConfig, Isolate, NativeLibrary, NoCollection, PreciseHeadered, PreciseSideCounts,
    Runtime, SchemeFn, Smol, Stopped, Strategy, Tokio,
};

/// A future that is pending once, waking itself, then ready: an await
/// that really pauses.
async fn yield_once() {
    let mut yielded = false;
    std::future::poll_fn(|task| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            task.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// The context a bridge kept past its call.
static KEPT: Mutex<Option<CallContext>> = Mutex::new(None);

fn library() -> NativeLibrary {
    NativeLibrary::new(&["test", "async"])
        .function("later", |x: i64| {
            Answer::later(async move {
                yield_once().await;
                x
            })
        })
        .function("maybe-later", |now: bool, x: i64| {
            if now {
                Answer::Now(x)
            } else {
                Answer::later(async move { x })
            }
        })
        .function("fail-later", || {
            Answer::<Result<i64, String>>::later(async {
                yield_once().await;
                Err("no luck".to_owned())
            })
        })
        .function("resume-later", |x: i64, done: Resume<i64>| {
            std::thread::spawn(move || done.resume::<String>(Ok(x)));
        })
        .function("drop-resume", |done: Resume<i64>| drop(done))
        .function(
            "twice",
            |f: SchemeFn<(i64,), i64>, x: i64, context: CallContext| {
                Answer::later(async move {
                    let once = f.call_in(&context, (x,)).await?;
                    let twice = f.call_in(&context, (once,)).await?;
                    Ok::<i64, Error>(twice)
                })
            },
        )
        .function(
            "elsewhere",
            |f: SchemeFn<(i64,), i64>, x: i64, context: CallContext, done: Resume<i64>| {
                // The callback is driven by a thread of its own, not by
                // the call that waits for it.
                std::thread::spawn(move || {
                    let result = pollster::block_on(f.call_in(&context, (x,)));
                    done.resume(result.map_err(|e| e.to_string()));
                });
            },
        )
        .function("boom", || -> i64 { panic!("kaboom") })
        .function("panic-later", || {
            Answer::<i64>::later(async {
                yield_once().await;
                panic!("later kaboom")
            })
        })
        .function("keep-context", |context: CallContext| {
            *KEPT.lock().unwrap() = Some(context);
        })
        .function("call-kept", |f: Callable| {
            Answer::later(async move {
                let kept = KEPT.lock().unwrap().take().expect("kept");
                match f.call_in(&kept, []).await {
                    Err(Stopped::Failed(Error::CallClosed)) => "closed".to_owned(),
                    other => format!("{other:?}"),
                }
            })
        })
}

/// Serves `(test async)` as a native library.
struct Async;

impl Loader for Async {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test async)")
            .then(|| Source::native(Identity::new("native:test/async"), Arc::new(library()))))
    }
}

const PROGRAM: &str = r#"(import (scheme base) (scheme write) (test async))
(define (plus-later x) (+ 1 (later x)))
(define (tail-later x) (later x))
(define (deep n) (if (= n 0) (later 0) (+ 1 (deep (- n 1)))))
(define (caught thunk)
  (guard (e ((error-object? e) (error-object-message e)) (#t e))
    (thunk)))
(define (fail-caught) (caught (lambda () (+ 1 (fail-later)))))
(define (fail-caught-tail) (caught fail-later))
(define p (make-parameter 1))
(define (parameterized) (parameterize ((p 2)) (later 0) (p)))
(define (wound)
  (let ((log '()))
    (dynamic-wind
      (lambda () (set! log (cons 'in log)))
      (lambda () (later 0))
      (lambda () (set! log (cons 'out log))))
    log))
(define (resumed x) (+ 1 (resume-later x)))
(define (dropped) (caught drop-resume))
(define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
(define (spin-twice n) (+ 1 (twice spin n)))
(define (doubled x) (twice (lambda (y) (* 2 y)) x))
(define (keep) (keep-context) 'kept)
(define (use-kept) (call-kept (lambda () 1)))
(define (laters n acc) (if (= n 0) acc (laters (- n 1) (+ acc (later 1)))))
(define (ready-laters n acc)
  (if (= n 0) acc (ready-laters (- n 1) (+ acc (maybe-later #f 1)))))
(define (spin-elsewhere n) (+ 1 (elsewhere spin n)))
(define (guarded-boom) (guard (e (#t (quote caught))) (+ 1 (boom))))
(define (guarded-panic-later) (guard (e (#t (quote caught))) (+ 1 (panic-later))))
"#;

/// An isolate with `PROGRAM` loaded and run, metered.
fn program<S: Strategy>() -> (Isolate<S>, vali_runtime::ModuleId) {
    let program = pollster::block_on(compile_program(PROGRAM, &Identity::new("async"), &Async))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<S>::new(&HeapConfig {
        metered: true,
        ..Default::default()
    });
    let (id, body) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            Ok((id, cx.module_body(id)?))
        })
        .unwrap();
    pollster::block_on(isolate.callable(&body).call([])).unwrap();
    (isolate, id)
}

/// The procedure `name` of `PROGRAM`.
fn procedure<S: Strategy>(
    isolate: &Isolate<S>,
    id: vali_runtime::ModuleId,
    name: &str,
) -> Callable {
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, name).expect("defined")))
        .unwrap();
    isolate.callable(&procedure)
}

/// Drives `call` to completion, collecting garbage at every pause, so the
/// parked task's frames must keep what they hold. Returns its output and
/// how many polls returned `Pending`.
fn drive<S: Strategy, T>(
    isolate: &Isolate<S>,
    mut call: impl Future<Output = T> + Unpin,
) -> (T, usize) {
    let mut task = Context::from_waker(Waker::noop());
    let mut pending = 0;
    loop {
        if let Poll::Ready(output) = Pin::new(&mut call).poll(&mut task) {
            return (output, pending);
        }
        pending += 1;
        isolate
            .with(|cx| {
                cx.collect_garbage();
                Ok(())
            })
            .unwrap();
        std::thread::yield_now();
    }
}

fn int(n: i64) -> Handle {
    Handle::fixnum(n).unwrap()
}

/// Runs `name` with `args` to its value, written.
fn written<S: Strategy>(
    isolate: &Isolate<S>,
    id: vali_runtime::ModuleId,
    name: &str,
    args: Vec<Handle>,
) -> String {
    let (value, _) = drive(isolate, procedure(isolate, id, name).call(args));
    let value = value.unwrap_or_else(|e| panic!("{name}: {e}"));
    isolate.with(|cx| cx.write_string(&value)).unwrap()
}

macro_rules! under_every_strategy {
    ($f:ident) => {
        $f::<NoCollection>();
        $f::<DeferredHeadered>();
        $f::<DeferredSideCounts>();
        $f::<PreciseHeadered>();
        $f::<PreciseSideCounts>();
    };
}

/// An await in an ordinary call, in a tail call, deep in the stack, and in
/// a loop, each delivering the future's output as the call's result
/// (ADR 0026 #19 and #20).
fn awaits_anywhere<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let plus = procedure(&isolate, id, "plus-later");
    let (value, pending) = drive(&isolate, plus.call([int(41)]));
    assert_eq!(value.unwrap().as_fixnum(), Some(42));
    assert_eq!(pending, 1, "the future was pending once");
    assert_eq!(written(&isolate, id, "tail-later", vec![int(7)]), "7");
    assert_eq!(written(&isolate, id, "deep", vec![int(200)]), "200");
    assert_eq!(written(&isolate, id, "laters", vec![int(50), int(0)]), "50");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn an_await_delivers_its_result_wherever_the_call_is() {
    under_every_strategy!(awaits_anywhere);
}

/// The host calls an async bridge itself: the run is the bridge's call.
fn host_awaits<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let later = isolate
        .with(|cx| cx.exported_procedure(&["test", "async"], "later"))
        .unwrap();
    let (value, pending) = drive(&isolate, isolate.callable(&later).call([int(5)]));
    assert_eq!(value.unwrap().as_fixnum(), Some(5));
    assert_eq!(pending, 1);
    let maybe = isolate
        .with(|cx| cx.exported_procedure(&["test", "async"], "maybe-later"))
        .unwrap();
    let maybe = isolate.function_of::<(bool, i64), i64>(&maybe).unwrap();
    assert_eq!(drive(&isolate, maybe.call((true, 1))).0.unwrap(), 1);
    assert_eq!(drive(&isolate, maybe.call((false, 2))).0.unwrap(), 2);
    let _ = id;
}

#[test]
fn a_host_awaits_an_async_bridge_it_calls() {
    under_every_strategy!(host_awaits);
}

/// An error the future resolves to raises at the call, naming the bridge,
/// so a `guard` around it catches it, in an ordinary call and a tail call
/// (ADR 0026 #14).
fn errors_raise<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(
        written(&isolate, id, "fail-caught", vec![]),
        "\"fail-later: no luck\""
    );
    assert_eq!(
        written(&isolate, id, "fail-caught-tail", vec![]),
        "\"fail-later: no luck\""
    );
    let fail = isolate
        .with(|cx| cx.exported_procedure(&["test", "async"], "fail-later"))
        .unwrap();
    match drive(&isolate, isolate.callable(&fail).call([])).0 {
        Err(Stopped::Failed(e)) => assert_eq!(e.to_string(), "fail-later: no luck"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn an_error_from_the_future_raises_at_the_call() {
    under_every_strategy!(errors_raise);
}

/// A pause keeps the task's dynamic state: a parameterization, and
/// `dynamic-wind`'s, whose thunks do not run at the pause (ADR 0026 #20).
fn dynamic_state<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(written(&isolate, id, "parameterized", vec![]), "2");
    assert_eq!(written(&isolate, id, "wound", vec![]), "(out in)");
}

#[test]
fn a_pause_keeps_the_dynamic_state() {
    under_every_strategy!(dynamic_state);
}

/// A `Resume` answers from another thread; dropped unresumed, it raises
/// (ADR 0026 #16).
fn resumed<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(written(&isolate, id, "resumed", vec![int(9)]), "10");
    assert_eq!(
        written(&isolate, id, "dropped", vec![]),
        "\"drop-resume: dropped its Resume without resuming it\""
    );
}

#[test]
fn a_resume_answers_from_another_thread() {
    under_every_strategy!(resumed);
}

/// A bridge calls Scheme back in its call's context (ADR 0026 #15).
fn calls_back<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(written(&isolate, id, "doubled", vec![int(5)]), "20");
}

#[test]
fn a_bridge_calls_scheme_back_in_its_call() {
    under_every_strategy!(calls_back);
}

/// The calls a bridge makes in its call's context charge its fuel: out of
/// it, the call the host made stops, and refuelled, it goes on where the
/// callback stopped (ADR 0026 #15).
#[test]
fn a_callback_charges_the_call_it_continues() {
    let (isolate, id) = program::<DeferredHeadered>();
    let spin = procedure(&isolate, id, "spin-twice");
    let whole = drive(&isolate, spin.call([int(3000)])).0.unwrap();
    assert_eq!(whole.as_fixnum(), Some(3001));
    let options = CallOptions {
        fuel: Some(1000),
        ..Default::default()
    };
    let mut call: Call = spin.call_with([int(3000)], options);
    let mut handed = 0;
    let value = loop {
        match drive(&isolate, call).0 {
            Ok(value) => break value,
            Err(Stopped::OutOfFuel(back)) => {
                handed += 1;
                assert!(back.fuel_used().unwrap() > 1000 * handed);
                call = back;
                call.add_fuel(1000);
            }
            Err(Stopped::Failed(e)) => panic!("{e}"),
        }
    };
    assert_eq!(value.as_fixnum(), Some(3001));
    // Two spins of 3,000 iterations, a unit each, and a few entries.
    assert!((6..=7).contains(&handed), "{handed}");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

/// A loop of calls to an async bridge whose future is ready at once
/// still ends its poll when the poll budget is spent: the budget counts
/// from the start of the poll, not of each run between pauses (ADR 0026
/// #12).
#[test]
fn ready_bridges_end_the_poll_at_its_budget() {
    let (isolate, id) = program::<DeferredHeadered>();
    let options = CallOptions {
        poll_budget: Some(1000),
        ..Default::default()
    };
    let call = procedure(&isolate, id, "ready-laters").call_with([int(20_000), int(0)], options);
    let (value, pending) = drive(&isolate, call);
    assert_eq!(value.unwrap().as_fixnum(), Some(20_000));
    // A unit or so an iteration: one poll for every thousand.
    assert!(pending >= 10, "{pending}");
}

/// A callback driven by another thread that runs out of fuel wakes the
/// call it continues, which stops for the host to refuel.
#[test]
fn a_callback_elsewhere_that_runs_out_wakes_its_call() {
    let (isolate, id) = program::<DeferredHeadered>();
    let spin = procedure(&isolate, id, "spin-elsewhere");
    let options = CallOptions {
        fuel: Some(1000),
        ..Default::default()
    };
    let call = spin.call_with([int(3000)], options);
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // `block_on` sleeps until the call is woken.
        let mut call = call;
        let mut handed = 0;
        let value = loop {
            match pollster::block_on(call) {
                Ok(value) => break value.as_fixnum(),
                Err(Stopped::OutOfFuel(back)) => {
                    handed += 1;
                    call = back;
                    call.add_fuel(1000);
                }
                Err(Stopped::Failed(e)) => panic!("{e}"),
            }
        };
        send.send((value, handed)).unwrap();
    });
    let (value, handed) = receive
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the call was never woken");
    assert_eq!(value, Some(3001));
    assert!(handed >= 2, "{handed}");
}

/// A context kept past its call no longer runs calls: they fail (ADR 0026
/// #15).
#[test]
fn a_context_kept_past_its_call_is_closed() {
    let (isolate, id) = program::<PreciseHeadered>();
    assert_eq!(written(&isolate, id, "keep", vec![]), "kept");
    assert_eq!(written(&isolate, id, "use-kept", vec![]), "\"closed\"");
}

/// A synchronous call cannot pause: an async bridge raises there, and so
/// does a bridge that needs the call's context (ADR 0026 #17).
#[test]
fn a_synchronous_call_cannot_await() {
    let (isolate, id) = program::<PreciseHeadered>();
    isolate
        .with(|cx: &mut Cx<PreciseHeadered>| {
            let plus = cx.variable(id, "plus-later").expect("defined");
            let error = cx.call(&plus, &[int(1)]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("later: an async bridge cannot run here"),
                "{error}"
            );
            let doubled = cx.variable(id, "doubled").expect("defined");
            let error = cx.call(&doubled, &[int(1)]).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("twice: a CallContext parameter needs a call"),
                "{error}"
            );
            // An answer given at once needs no pause.
            let maybe = cx.exported_procedure(&["test", "async"], "maybe-later")?;
            let value = cx.call(&maybe, &[Handle::boolean(true), int(3)])?;
            assert_eq!(value.as_fixnum(), Some(3));
            Ok(())
        })
        .unwrap();
}

/// Dropping a call that waits on a future discards its run, which the
/// isolate tears down at its next entry (ADR 0026 #23).
fn dropped_while_waiting<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let deep = procedure(&isolate, id, "deep");
    let mut call = deep.call([int(100)]);
    let mut task = Context::from_waker(Waker::noop());
    assert!(Pin::new(&mut call).poll(&mut task).is_pending());
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 1);
    drop(call);
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
    // The isolate goes on.
    assert_eq!(written(&isolate, id, "deep", vec![int(10)]), "10");
}

#[test]
fn dropping_a_waiting_call_discards_its_run() {
    under_every_strategy!(dropped_while_waiting);
}

/// Two calls waiting on futures interleave at their awaits.
#[test]
fn waiting_calls_interleave() {
    let (isolate, id) = program::<PreciseSideCounts>();
    let laters = procedure(&isolate, id, "laters");
    let mut a = laters.call([int(20), int(0)]);
    let mut b = laters.call([int(30), int(100)]);
    let mut task = Context::from_waker(Waker::noop());
    let (mut ra, mut rb) = (None, None);
    while ra.is_none() || rb.is_none() {
        if ra.is_none()
            && let Poll::Ready(v) = Pin::new(&mut a).poll(&mut task)
        {
            ra = Some(v.unwrap());
        }
        if rb.is_none()
            && let Poll::Ready(v) = Pin::new(&mut b).poll(&mut task)
        {
            rb = Some(v.unwrap());
        }
    }
    assert_eq!(ra.unwrap().as_fixnum(), Some(20));
    assert_eq!(rb.unwrap().as_fixnum(), Some(130));
}

/// A Rust object with async bridges, written with `#[bridge]`.
#[vali_runtime::object]
struct Store {
    base: i64,
}

#[vali_runtime::bridge]
impl Store {
    #[scheme(name = "make-store")]
    fn new(base: i64) -> Store {
        Store { base }
    }

    /// The split form: the method borrows, its future does not.
    #[scheme(name = "store-add")]
    fn add(&self, x: i64) -> impl Future<Output = i64> + Send + use<> {
        let base = self.base;
        async move {
            yield_once().await;
            base + x
        }
    }

    #[scheme(name = "slow-length")]
    async fn slow_length(text: String, _context: CallContext, more: Option<String>) -> usize {
        yield_once().await;
        text.len() + more.map_or(0, |m| m.len())
    }
}

/// Serves `(test store)`.
struct Stores;

impl Loader for Stores {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test store)").then(|| {
            Source::native(
                Identity::new("native:test/store"),
                Arc::new(Store::bridge(NativeLibrary::new(&["test", "store"]))),
            )
        }))
    }
}

/// `#[bridge]` writes async bridges: an `async fn`, and a method whose
/// synchronous part borrows the object (ADR 0026 #13).
#[test]
fn the_bridge_macro_writes_async_bridges() {
    let source = "(import (scheme base) (test store))
                  (define (go)
                    (let ((s (make-store 40)))
                      (list (store-add s 2) (slow-length \"abc\") (slow-length \"ab\" \"cd\"))))";
    let program = pollster::block_on(compile_program(source, &Identity::new("store"), &Stores))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered>::new(&HeapConfig::default());
    let id = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            cx.run(id)?;
            Ok(id)
        })
        .unwrap();
    assert_eq!(written(&isolate, id, "go", vec![]), "(42 3 4)");
}

/// Serves one native library as `(test runtime)`.
struct One(Arc<NativeLibrary>);

impl Loader for One {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test runtime)")
            .then(|| Source::native(Identity::new("native:test/runtime"), Arc::clone(&self.0))))
    }
}

/// Loads a program calling `(test runtime)`'s `nap` into an isolate on
/// runtime `R`.
fn napping<R: Runtime>(
    library: NativeLibrary,
) -> Result<(Isolate<PreciseHeadered, R>, Handle), Error> {
    let source = "(import (scheme base) (test runtime)) (define (go) (+ 1 (nap 2)))";
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("runtime"),
        &One(Arc::new(library)),
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered, R>::new(&HeapConfig::default());
    let go = isolate.with(|cx| {
        cx.install_primitives()?;
        let id = vali_compiler::load(cx, program)?;
        cx.run(id)?;
        Ok(cx.variable(id, "go").expect("defined"))
    })?;
    Ok((isolate, go))
}

/// A library whose bridges sleep on runtime `R`'s timer.
fn timers<R: Runtime>() -> NativeLibrary {
    NativeLibrary::new(&["test", "runtime"])
        .for_runtime::<R>()
        .function("nap", |ms: u64| {
            Answer::later(async move {
                R::sleep(std::time::Duration::from_millis(ms)).await;
                ms
            })
        })
}

/// A library linked into a context in no isolate is checked when the
/// context becomes an isolate's, so the runtime check has no way around.
#[test]
#[should_panic(
    expected = "the native library native:test/runtime was built for the Tokio runtime, \
                and the isolate runs on Smol"
)]
fn a_context_linked_before_it_is_an_isolate_is_checked() {
    let source = "(import (scheme base) (test runtime)) (define (go) (+ 1 (nap 2)))";
    let library = Arc::new(timers::<Tokio>());
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("runtime"),
        &One(library),
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let mut cx = Cx::<PreciseHeadered>::new(&HeapConfig::default());
    cx.install_primitives().unwrap();
    vali_compiler::load(&mut cx, program).unwrap();
    let _isolate: Isolate<PreciseHeadered, Smol> = Isolate::from(cx);
}

/// A library built for one runtime links only into isolates on it, where
/// its futures can run (ADR 0026 #3).
#[test]
fn a_library_links_only_into_isolates_on_its_runtime() {
    let error = napping::<Smol>(timers::<Tokio>()).unwrap_err();
    assert!(
        error.to_string().contains(
            "nap: the native library native:test/runtime was built for the Tokio runtime, \
             and this isolate runs on Smol"
        ),
        "{error}"
    );
    let (isolate, go) = napping::<Tokio>(timers::<Tokio>()).unwrap();
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let value = tokio.block_on(isolate.callable(&go).call([])).unwrap();
    assert_eq!(value.as_fixnum(), Some(3));
    let (isolate, go) = napping::<Smol>(timers::<Smol>()).unwrap();
    let value = pollster::block_on(isolate.callable(&go).call([])).unwrap();
    assert_eq!(value.as_fixnum(), Some(3));
}

/// A bridge taking a `Callable<R>` belongs to `R`'s isolates, unmarked.
#[test]
fn a_callable_parameter_names_its_runtime() {
    let library = NativeLibrary::new(&["test", "runtime"])
        .function("nap", |ms: u64| ms)
        .function("call-later", |f: Callable<Tokio>, context: CallContext| {
            Answer::later(async move { f.call_in(&context, []).await.map_err(Error::from) })
        });
    assert_eq!(
        library.runtime(),
        Some(vali_runtime::runtime::RuntimeId::of::<Tokio>())
    );
    // Importing the library links all of it.
    let error = napping::<Smol>(library).unwrap_err();
    assert!(
        error.to_string().contains("call-later: the native library"),
        "{error}"
    );
    // An optional parameter names its runtime too, and so does a list or a
    // vector of them.
    let library = || NativeLibrary::new(&["test", "runtime"]);
    for library in [
        library().function("nap", |ms: u64, _f: Option<Callable<Tokio>>| ms),
        library().function("nap", |ms: u64, _fs: Vec<Callable<Tokio>>| ms),
        library().function("nap", |ms: u64, _fs: Vector<Callable<Tokio>>| ms),
    ] {
        let error = napping::<Smol>(library).unwrap_err();
        assert!(
            error.to_string().contains("built for the Tokio runtime"),
            "{error}"
        );
    }
}

/// A procedure cannot be called back outside an isolate, and the error
/// says so rather than blaming the argument (#75).
#[test]
fn a_callback_needs_an_isolate() {
    let host = NativeLibrary::new(&["test", "runtime"])
        .function("callable", |_f: Callable| 1i64)
        .function("typed", |_f: SchemeFn<(i64,), i64>| 1i64)
        .function("listed", |_fs: Vec<Callable>| 1i64)
        .function("maybe", |f: Option<Callable>| i64::from(f.is_some()));
    let source = "(import (scheme base) (test runtime))
        (define (message thunk)
          (guard (e (#t (error-object-message e))) (thunk)))
        (list (message (lambda () (callable car)))
              (message (lambda () (typed car)))
              (message (lambda () (listed (list car))))
              (message (lambda () (maybe car)))
              (maybe))";
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("callback"),
        &One(Arc::new(host)),
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let mut cx = Cx::<PreciseHeadered>::new(&HeapConfig::default());
    cx.install_primitives().unwrap();
    let id = vali_compiler::load(&mut cx, program).unwrap();
    let result = cx.run(id).unwrap();
    let why = "a Callable or SchemeFn parameter needs an isolate: this Cx is not in one";
    let said = |name| format!("\"{name}: {why}\"");
    assert_eq!(
        cx.write_string(&result).unwrap(),
        format!(
            "({} {} {} {} 0)",
            said("callable"),
            said("typed"),
            said("listed"),
            said("maybe")
        )
    );
}

/// In an isolate, a wrong argument to a `Callable` or `SchemeFn` parameter
/// is blamed, as any other is.
#[test]
fn a_callback_argument_is_checked_in_an_isolate() {
    let host = NativeLibrary::new(&["test", "runtime"])
        .function("callable", |_f: Callable| 1i64)
        .function("typed", |_f: SchemeFn<(i64,), i64>| 1i64);
    let source = "(import (scheme base) (test runtime))
        (define (message thunk)
          (guard (e (#t (error-object-message e))) (thunk)))
        (define (go)
          (list (message (lambda () (callable 5)))
                (message (lambda () (typed cons)))
                (typed car)))";
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("callback"),
        &One(Arc::new(host)),
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered>::new(&HeapConfig::default());
    let id = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            cx.run(id)?;
            Ok(id)
        })
        .unwrap();
    assert_eq!(
        written(&isolate, id, "go", vec![]),
        "(\"callable: argument 1: expected a procedure, got 5\" \
         \"typed: argument 1: expected a procedure that takes the arguments it is given, \
         got #<procedure cons>\" 1)"
    );
}

/// A library cannot belong to two runtimes.
#[test]
#[should_panic(expected = "belongs to both the Smol and the Tokio runtime")]
fn a_library_of_two_runtimes_is_refused() {
    let _ = NativeLibrary::new(&["test", "runtime"])
        .for_runtime::<Smol>()
        .function("call", |f: Callable<Tokio>| f.procedure().clone());
}

/// Nor can one with no function yet be marked for two.
#[test]
#[should_panic(expected = "belongs to both the Smol and the Tokio runtime")]
fn a_library_marked_for_two_runtimes_is_refused() {
    let _ = NativeLibrary::new(&["test", "runtime"])
        .for_runtime::<Smol>()
        .for_runtime::<Tokio>();
}

/// A bare context, in no isolate, links any library: it runs no futures.
#[test]
fn a_bare_context_links_any_library() {
    let source = "(import (scheme base) (test runtime)) (define (go) 1)";
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("runtime"),
        &One(Arc::new(timers::<Tokio>())),
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let mut cx = Cx::<PreciseHeadered>::new(&HeapConfig::default());
    cx.install_primitives().unwrap();
    vali_compiler::load(&mut cx, program).unwrap();
}

/// Drives `call`, which must panic, and gives what the panic said.
fn panics<T: std::fmt::Debug>(call: impl Future<Output = T> + Unpin) -> String {
    let outcome =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pollster::block_on(call)));
    let panic = outcome.expect_err("the call panicked");
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_default()
}

/// A bridge's panic poisons the isolate: no `guard` sees it, the `Call`'s
/// poll unwinds with it, and the isolate refuses everything after, calls
/// paused before it included (ADR 0026 #18).
fn a_panic_poisons<S: Strategy>(name: &str, said: &str, bridge: &str) {
    let (isolate, id) = program::<S>();
    // A call waiting on a future when the panic comes.
    let deep = procedure(&isolate, id, "deep");
    let plus = procedure(&isolate, id, "plus-later");
    let mut waiting = deep.call([int(3)]);
    let mut task = Context::from_waker(Waker::noop());
    assert!(Pin::new(&mut waiting).poll(&mut task).is_pending());

    assert_eq!(panics(procedure(&isolate, id, name).call([])), said);
    let what = format!("{bridge}: panicked: {said}");
    assert_eq!(
        isolate.with(|_| Ok(())).unwrap_err(),
        Error::Poisoned(what.clone())
    );
    let fresh = pollster::block_on(plus.call([int(1)]));
    assert!(
        matches!(fresh, Err(Stopped::Failed(Error::Poisoned(ref w))) if *w == what),
        "{fresh:?}"
    );
    let paused = pollster::block_on(waiting);
    assert!(
        matches!(paused, Err(Stopped::Failed(Error::Poisoned(_)))),
        "{paused:?}"
    );
}

fn sync_panic<S: Strategy>() {
    a_panic_poisons::<S>("guarded-boom", "kaboom", "boom");
}

fn future_panic<S: Strategy>() {
    a_panic_poisons::<S>("guarded-panic-later", "later kaboom", "panic-later");
}

#[test]
fn a_bridge_panic_poisons_the_isolate() {
    under_every_strategy!(sync_panic);
}

#[test]
fn a_panic_in_a_bridge_future_poisons_the_isolate() {
    under_every_strategy!(future_panic);
}

/// On Tokio, a spawned call that panics is a `JoinError` that says so, and
/// the isolate is poisoned (ADR 0026 #18).
#[test]
fn a_spawned_call_that_panics_is_a_join_error() {
    let (isolate, go) = napping::<Tokio>(
        NativeLibrary::new(&["test", "runtime"])
            .function("nap", |_ms: u64| -> i64 { panic!("nap time") }),
    )
    .unwrap();
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let call = isolate.callable(&go).call([]);
    let joined = tokio.block_on(async { tokio::spawn(call).await });
    assert!(joined.unwrap_err().is_panic());
    assert_eq!(
        isolate.with(|_| Ok(())).unwrap_err(),
        Error::Poisoned("nap: panicked: nap time".to_owned())
    );
}

/// A panic in a closure passed to `with` poisons the isolate, saying so.
#[test]
fn a_panic_in_with_poisons_the_isolate_as_with() {
    let (isolate, _) = program::<PreciseHeadered>();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        isolate.with(|_| -> Result<(), Error> { panic!("host bug") })
    }));
    assert!(unwound.is_err());
    assert_eq!(
        isolate.with(|_| Ok(())).unwrap_err(),
        Error::Poisoned("a closure passed to `with` panicked: host bug".to_owned())
    );
}

/// A value whose conversion panics.
struct Explosive;

// SAFETY: it never returns a value.
unsafe impl vali_runtime::bridge::IntoScheme for Explosive {
    fn into_scheme(
        self,
        _: &mut dyn vali_runtime::bridge::Context,
    ) -> Result<vali_runtime::Value, Error> {
        panic!("explosive argument")
    }
}

/// A panic converting a call's arguments, under the isolate's lock, poisons
/// it too, and the lock is still entered to say so.
#[test]
fn a_panic_under_the_lock_poisons_the_isolate() {
    let (isolate, id) = program::<PreciseHeadered>();
    let plus = isolate
        .with(|cx| Ok(cx.variable(id, "plus-later").expect("defined")))
        .unwrap();
    let plus = isolate.function_of::<(Explosive,), i64>(&plus).unwrap();
    assert_eq!(panics(plus.call((Explosive,))), "explosive argument");
    assert_eq!(
        isolate.with(|_| Ok(())).unwrap_err(),
        Error::Poisoned("a call panicked: explosive argument".to_owned())
    );
}
