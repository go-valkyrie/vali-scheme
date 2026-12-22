//! Callbacks in their call's continuation (ADR 0004 #10): a callback a
//! bridge makes with `call_in` runs in the dynamic state its bridge was
//! called in, and escapes to the run it is nested in, by continuation or
//! by raise, dropping the bridges in between. One that does not wait runs
//! inline, and a synchronous bridge blocks on one that does.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::bridge::Answer;
use vali_runtime::{
    CallContext, Callable, DeferredHeadered, DeferredSideCounts, Error, HeapConfig, Isolate,
    NativeLibrary, NoCollection, PreciseHeadered, PreciseSideCounts, Runtime, SchemeFn, Strategy,
    Tokio,
};

/// A future that is pending once, waking itself, then ready.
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

/// Whether `release` was called, and the waker of the future waiting for
/// it, and whether it is waiting.
static RELEASED: AtomicBool = AtomicBool::new(false);
static RELEASE: Mutex<Option<Waker>> = Mutex::new(None);
static WAITING: AtomicBool = AtomicBool::new(false);

/// Two gates a future can wait at until another call opens it.
struct Gate {
    open: AtomicBool,
    waiting: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

static GATES: [Gate; 2] = [const {
    Gate {
        open: AtomicBool::new(false),
        waiting: AtomicBool::new(false),
        waker: Mutex::new(None),
    }
}; 2];

thread_local! {
    /// How many bridges' futures were dropped before they finished, on
    /// this thread, which drives the test's calls: tests run side by side.
    static DROPPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts a drop in `DROPPED` unless the future finished.
struct Unfinished(bool);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.0 {
            DROPPED.set(DROPPED.get() + 1);
        }
    }
}

fn library() -> NativeLibrary {
    NativeLibrary::new(&["test", "chain"])
        .function("call-later", |f: Callable, context: CallContext| {
            Answer::later(async move {
                let mut unfinished = Unfinished(false);
                yield_once().await;
                let result = f.call_in(&context, []).await.map_err(Error::from);
                yield_once().await;
                unfinished.0 = true;
                result
            })
        })
        .function("call-now", |f: Callable, context: CallContext| {
            Answer::later(async move { f.call_in(&context, []).await.map_err(Error::from) })
        })
        // Synchronous bridges that call back, blocking on the call.
        .function("call-blocking", |f: Callable, context: CallContext| {
            f.call_in(&context, []).block()
        })
        .function(
            "call-blocking-catching",
            |f: Callable, context: CallContext| match f.call_in(&context, []).block() {
                Ok(_) => "returned".to_owned(),
                Err(e) => format!("failed: {e}"),
            },
        )
        .function(
            "sort-by",
            |items: Vec<i64>, less: SchemeFn<(i64, i64), bool>, context: CallContext| {
                let mut items = items;
                let mut failed = None;
                items.sort_by(|&a, &b| {
                    if failed.is_some() {
                        return std::cmp::Ordering::Equal;
                    }
                    match less.call_in(&context, (a, b)).block() {
                        Ok(true) => std::cmp::Ordering::Less,
                        Ok(false) => std::cmp::Ordering::Greater,
                        Err(e) => {
                            failed = Some(e);
                            std::cmp::Ordering::Equal
                        }
                    }
                });
                match failed {
                    Some(e) => Err(e),
                    None => Ok(items),
                }
            },
        )
        // A future that waits until `release` is called, from another call.
        .function("wait-for-release", || {
            Answer::later(async {
                std::future::poll_fn(|task| {
                    if RELEASED.load(Ordering::SeqCst) {
                        return Poll::Ready(Ok::<_, Error>(1));
                    }
                    *RELEASE.lock().unwrap() = Some(task.waker().clone());
                    WAITING.store(true, Ordering::SeqCst);
                    if RELEASED.load(Ordering::SeqCst) {
                        Poll::Ready(Ok(1))
                    } else {
                        Poll::Pending
                    }
                })
                .await
            })
        })
        .function("release", || {
            RELEASED.store(true, Ordering::SeqCst);
            if let Some(waker) = RELEASE.lock().unwrap().take() {
                waker.wake();
            }
            2
        })
        // A future that waits until `open-gate` opens gate `n`.
        .function("wait-gate", |n: usize| {
            Answer::later(async move {
                let gate = &GATES[n];
                std::future::poll_fn(|task| {
                    *gate.waker.lock().unwrap() = Some(task.waker().clone());
                    gate.waiting.store(true, Ordering::SeqCst);
                    if gate.open.load(Ordering::SeqCst) {
                        Poll::Ready(Ok::<_, Error>(1))
                    } else {
                        Poll::Pending
                    }
                })
                .await
            })
        })
        .function("open-gate", |n: usize| {
            let gate = &GATES[n];
            gate.open.store(true, Ordering::SeqCst);
            if let Some(waker) = gate.waker.lock().unwrap().take() {
                waker.wake();
            }
        })
        .function("call-catching", |f: Callable, context: CallContext| {
            Answer::later(async move {
                match f.call_in(&context, []).await {
                    Ok(_) => "returned".to_owned(),
                    Err(e) => format!("failed: {}", Error::from(e)),
                }
            })
        })
}

struct Chain;

impl Loader for Chain {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test chain)")
            .then(|| Source::native(Identity::new("native:test/chain"), Arc::new(library()))))
    }
}

const PROGRAM: &str = r#"(import (scheme base) (test chain))
(define p (make-parameter 1))
(define (inherits-parameter) (parameterize ((p 2)) (call-later (lambda () (p)))))
(define (inherits-handler)
  (with-exception-handler
    (lambda (e) 10)
    (lambda () (+ 1 (call-later (lambda () (raise-continuable 'x)))))))
(define (escapes)
  (let ((n 0))
    (let ((r (call/cc (lambda (k) (call-later (lambda () (k 'out)))))))
      (set! n (+ n 1))
      (list r n))))
(define (escapes-deep)
  (call/cc (lambda (k) (call-later (lambda () (call-later (lambda () (k 'deep))))))))
(define (unwinds)
  (let ((log '()))
    (define (note x) (set! log (cons x log)))
    (call/cc
      (lambda (k)
        (dynamic-wind
          (lambda () (note 'in))
          (lambda ()
            (call-later
              (lambda ()
                (dynamic-wind
                  (lambda () (note 'cb-in))
                  (lambda () (k 0))
                  (lambda () (note 'cb-out))))))
          (lambda () (note 'out)))))
    (reverse log)))
(define (guarded-raise)
  (guard (e ((symbol? e) (list 'caught e))) (call-later (lambda () (raise 'boom)))))
(define (guarded-error)
  (guard (e ((error-object? e) (error-object-message e)))
    (call-later (lambda () (error "bad")))))
(define (guarded-deep)
  (guard (e (#t (list 'caught e)))
    (call-later (lambda () (call-later (lambda () (raise 'deep)))))))
(define (guard-in-callback)
  (call-later (lambda () (guard (e (#t (list 'inner e))) (raise 'x)))))
(define (uncaught) (call-catching (lambda () (raise 'nobody))))
(define (uncaught-error) (call-catching (lambda () (car '()))))
(define saved #f)
(define (save) (call-later (lambda () (call/cc (lambda (k) (set! saved k) 1)))))
(define (reenter) (saved 2))
(define (plain) (call-later (lambda () 7)))
(define (inline-sum) (+ 1 (call-now (lambda () (+ 40 (call-now (lambda () 1)))))))
(define (inline-heavy)
  (let ((keep (list (make-vector 2 (quote kept)) (string-copy "outer"))))
    (call-now
      (lambda ()
        (let loop ((i 0) (acc (quote ())))
          (if (< i 20000)
              (loop (+ i 1) (cons (make-vector 3 i) acc))
              (length acc)))))
    keep))
(define (inline-escape) (call/cc (lambda (k) (call-now (lambda () (k (quote out)))))))
(define (inline-guard)
  (guard (e ((symbol? e) (list (quote caught) e))) (call-now (lambda () (raise (quote boom))))))
(define (inline-then-wait) (call-now (lambda () (+ 1 (call-later (lambda () 2))))))
(define (sorted) (sort-by (list 5 3 4 1 2) (lambda (a b) (< a b))))
(define (sorted-waits) (sort-by (list 3 1 2) (lambda (a b) (call-later (lambda () (< a b))))))
(define (sorted-fails) (guard (e (#t (list (quote caught) e))) (sort-by (list 2 1) (lambda (a b) (raise (quote cmp))))))
(define (sync-sum) (+ 1 (call-blocking (lambda () (+ 40 (call-blocking (lambda () 1)))))))
(define (sync-waits) (call-blocking (lambda () (+ 1 (call-later (lambda () 4))))))
(define (sync-parameter) (parameterize ((p 3)) (call-blocking (lambda () (p)))))
(define (sync-heavy)
  (let ((keep (list (make-vector 2 (quote kept)) (string-copy "outer"))))
    (call-blocking
      (lambda ()
        (call-later (lambda () 0))
        (let loop ((i 0) (acc (quote ())))
          (if (< i 20000)
              (loop (+ i 1) (cons (make-vector 3 i) acc))
              (length acc)))))
    keep))
(define (sync-escape)
  (let ((n 0))
    (let ((r (call/cc (lambda (k) (call-blocking (lambda () (k (quote out))))))))
      (set! n (+ n 1))
      (list r n))))
(define (sync-escape-waits)
  (call/cc (lambda (k) (call-blocking (lambda () (call-later (lambda () 0)) (k (quote late)))))))
(define (sync-escape-deep)
  (call/cc (lambda (k) (call-blocking (lambda () (call-blocking (lambda () (k (quote deep)))))))))
(define (sync-escape-mixed)
  (call/cc (lambda (k) (call-later (lambda () (call-blocking (lambda () (k (quote mixed)))))))))
(define (sync-escape-swallowed)
  (call/cc (lambda (k) (call-blocking-catching (lambda () (k (quote kept)))))))
(define (sync-guard)
  (guard (e ((symbol? e) (list (quote caught) e))) (call-blocking (lambda () (raise (quote boom))))))
(define (sync-guard-waits)
  (guard (e ((symbol? e) (list (quote caught) e)))
    (call-blocking (lambda () (call-later (lambda () 0)) (raise (quote late-boom))))))
(define (blocked) (call-blocking (lambda () (+ 10 (wait-for-release)))))
(define (releaser) (release))
(define (blocked-first) (call-blocking (lambda () (+ 10 (wait-gate 0)))))
(define (blocked-second) (call-blocking (lambda () (+ 20 (wait-gate 1)))))
(define (open-first) (open-gate 0))
(define (open-second) (open-gate 1))
"#;

fn program<S: Strategy>() -> (Isolate<S>, vali_runtime::ModuleId) {
    let program = pollster::block_on(compile_program(PROGRAM, &Identity::new("chain"), &Chain))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<S>::new(&HeapConfig::default());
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

/// Runs `name` to its value, written, or its error, collecting garbage
/// at every pause.
fn run<S: Strategy>(isolate: &Isolate<S>, id: vali_runtime::ModuleId, name: &str) -> String {
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, name).expect("defined")))
        .unwrap();
    let mut call = isolate.callable(&procedure).call([]);
    let mut task = Context::from_waker(Waker::noop());
    let result = loop {
        if let Poll::Ready(result) = Pin::new(&mut call).poll(&mut task) {
            break result;
        }
        isolate
            .with(|cx| {
                cx.collect_garbage();
                Ok(())
            })
            .unwrap();
    };
    match result {
        Ok(value) => isolate.with(|cx| cx.write_string(&value)).unwrap(),
        Err(e) => format!("error: {}", Error::from(e)),
    }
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

fn inherits<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "inherits-parameter"), "2");
    assert_eq!(run(&isolate, id, "inherits-handler"), "11");
    assert_eq!(run(&isolate, id, "guard-in-callback"), "(inner x)");
}

#[test]
fn a_callback_runs_in_the_dynamic_state_of_its_bridge_call() {
    under_every_strategy!(inherits);
}

fn escapes<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let dropped = |name: &str| {
        let before = DROPPED.get();
        let written = run(&isolate, id, name);
        (written, DROPPED.get() - before)
    };
    assert_eq!(dropped("escapes"), ("(out 1)".to_owned(), 1));
    assert_eq!(dropped("escapes-deep"), ("deep".to_owned(), 2));
    assert_eq!(dropped("unwinds"), ("(in cb-in cb-out out)".to_owned(), 1));
    assert_eq!(dropped("guarded-raise"), ("(caught boom)".to_owned(), 1));
    assert_eq!(dropped("guarded-error"), ("\"bad\"".to_owned(), 1));
    assert_eq!(dropped("guarded-deep"), ("(caught deep)".to_owned(), 2));
    // The isolate is whole after the escapes: the dropped callbacks' runs
    // are torn down, and the next call runs.
    assert_eq!(run(&isolate, id, "plain"), "7");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_callback_escapes_to_the_run_it_is_nested_in() {
    under_every_strategy!(escapes);
}

fn uncaught<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let nobody = run(&isolate, id, "uncaught");
    assert!(
        nobody.contains("failed:") && nobody.contains("nobody"),
        "{nobody}"
    );
    let error = run(&isolate, id, "uncaught-error");
    assert!(error.starts_with("\"failed:"), "{error}");
}

#[test]
fn what_no_handler_takes_goes_to_the_bridge() {
    under_every_strategy!(uncaught);
}

/// Drives `name` to its value, written, and how many polls returned
/// `Pending`.
fn polls<S: Strategy>(
    isolate: &Isolate<S>,
    id: vali_runtime::ModuleId,
    name: &str,
) -> (String, usize) {
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, name).expect("defined")))
        .unwrap();
    let mut call = isolate.callable(&procedure).call([]);
    let mut task = Context::from_waker(Waker::noop());
    let mut pending = 0;
    let value = loop {
        if let Poll::Ready(result) = Pin::new(&mut call).poll(&mut task) {
            break result.unwrap_or_else(|e| panic!("{name}: {}", Error::from(e)));
        }
        pending += 1;
    };
    (isolate.with(|cx| cx.write_string(&value)).unwrap(), pending)
}

fn inline<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // A callback that does not wait runs inline: no pause, at any depth.
    assert_eq!(polls(&isolate, id, "inline-sum"), ("42".to_owned(), 0));
    // The outer run's frame keeps what it holds while the callback
    // allocates enough for the collector to run.
    assert_eq!(
        polls(&isolate, id, "inline-heavy"),
        ("(#(kept kept) \"outer\")".to_owned(), 0)
    );
    assert_eq!(polls(&isolate, id, "inline-escape").0, "out");
    assert_eq!(polls(&isolate, id, "inline-guard").0, "(caught boom)");
    // One that waits pauses the whole chain, and goes on.
    let (value, pending) = polls(&isolate, id, "inline-then-wait");
    assert_eq!(value, "3");
    assert!(pending > 0, "the inner bridge paused");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_callback_that_does_not_wait_runs_inline() {
    under_every_strategy!(inline);
}

fn barrier<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "save"), "1");
    let reentered = run(&isolate, id, "reenter");
    assert!(
        reentered.contains("captured in callback task")
            && reentered.contains("cannot be invoked in the call's own task"),
        "{reentered}"
    );
}

#[test]
fn a_continuation_from_a_finished_callback_cannot_be_reentered() {
    under_every_strategy!(barrier);
}

fn blocking<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // A comparator that does not wait runs inline, with no pause.
    assert_eq!(polls(&isolate, id, "sorted"), ("(1 2 3 4 5)".to_owned(), 0));
    assert_eq!(polls(&isolate, id, "sync-sum"), ("42".to_owned(), 0));
    assert_eq!(polls(&isolate, id, "sync-parameter").0, "3");
    // One that waits blocks the bridge's thread, not the outer call.
    assert_eq!(
        polls(&isolate, id, "sorted-waits"),
        ("(1 2 3)".to_owned(), 0)
    );
    assert_eq!(polls(&isolate, id, "sync-waits"), ("5".to_owned(), 0));
    // The outer run's frame keeps what it holds meanwhile.
    assert_eq!(run(&isolate, id, "sync-heavy"), "(#(kept kept) \"outer\")");
    assert_eq!(run(&isolate, id, "sorted-fails"), "(caught cmp)");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_synchronous_bridge_blocks_on_its_callback() {
    under_every_strategy!(blocking);
}

fn sync_escapes<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "sync-escape"), "(out 1)");
    assert_eq!(run(&isolate, id, "sync-escape-waits"), "late");
    assert_eq!(run(&isolate, id, "sync-escape-deep"), "deep");
    assert_eq!(run(&isolate, id, "sync-escape-mixed"), "mixed");
    // The bridge swallowed the error: the run takes the escape anyway.
    assert_eq!(run(&isolate, id, "sync-escape-swallowed"), "kept");
    assert_eq!(run(&isolate, id, "sync-guard"), "(caught boom)");
    assert_eq!(run(&isolate, id, "sync-guard-waits"), "(caught late-boom)");
    assert_eq!(run(&isolate, id, "plain"), "7");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_blocked_callback_escapes_to_the_run_it_is_nested_in() {
    under_every_strategy!(sync_escapes);
}

/// The waiting callback needs another call to run to go on: without the
/// handover, that call would wait for the lock the blocked thread holds.
#[test]
fn a_blocked_bridge_hands_the_isolate_over() {
    let (isolate, id) = program::<PreciseHeadered>();
    let callable = |name: &str| {
        let procedure = isolate
            .with(|cx| Ok(cx.variable(id, name).expect("defined")))
            .unwrap();
        isolate.callable(&procedure)
    };
    let (blocked, releaser) = (callable("blocked"), callable("releaser"));
    let (done, finished) = std::sync::mpsc::channel();
    let blocking = isolate.clone();
    std::thread::spawn(move || {
        let value = pollster::block_on(blocked.call([])).map_err(Error::from);
        let written = value.and_then(|v| blocking.with(|cx| cx.write_string(&v)));
        let _ = done.send(written);
    });
    while !WAITING.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    let (released, release_finished) = std::sync::mpsc::channel();
    let releasing = isolate.clone();
    std::thread::spawn(move || {
        let value = pollster::block_on(releaser.call([])).map_err(Error::from);
        let written = value.and_then(|v| releasing.with(|cx| cx.write_string(&v)));
        let _ = released.send(written);
    });
    let timeout = std::time::Duration::from_secs(20);
    let released = release_finished
        .recv_timeout(timeout)
        .expect("the release ran while the bridge blocked");
    assert_eq!(released.unwrap(), "2");
    let blocked = finished
        .recv_timeout(timeout)
        .expect("the blocked call ended");
    assert_eq!(blocked.unwrap(), "11");
}

/// A library for Tokio isolates: a synchronous bridge that blocks on its
/// callback, and a nap on Tokio's timer, which really waits.
fn tokio_library() -> NativeLibrary {
    NativeLibrary::new(&["test", "tokio"])
        .for_runtime::<Tokio>()
        .function(
            "call-blocking",
            |f: Callable<Tokio>, context: CallContext| f.call_in(&context, []).block(),
        )
        .function("nap", |ms: u64| {
            Answer::later(async move {
                Tokio::sleep(std::time::Duration::from_millis(ms)).await;
                ms
            })
        })
}

struct TokioChain;

impl Loader for TokioChain {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test tokio)").then(|| {
            Source::native(
                Identity::new("native:test/tokio"),
                Arc::new(tokio_library()),
            )
        }))
    }
}

/// `waits` blocks on a callback that naps; `quick` on one that doesn't.
fn tokio_program() -> (
    Isolate<PreciseHeadered, Tokio>,
    Callable<Tokio>,
    Callable<Tokio>,
) {
    let source = "(import (scheme base) (test tokio))
        (define (waits) (call-blocking (lambda () (+ 1 (nap 2)))))
        (define (quick) (call-blocking (lambda () 5)))";
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("tokio"),
        &TokioChain,
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered, Tokio>::new(&HeapConfig::default());
    let (waits, quick) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            cx.run(id)?;
            Ok((
                cx.variable(id, "waits").expect("defined"),
                cx.variable(id, "quick").expect("defined"),
            ))
        })
        .unwrap();
    (
        isolate.clone(),
        isolate.callable(&waits),
        isolate.callable(&quick),
    )
}

/// On a multi-thread runtime, a blocked bridge's worker hands its other
/// tasks over with `block_in_place`: with one worker, the timer the
/// callback waits on still fires.
#[test]
fn on_tokio_a_blocked_bridge_hands_its_worker_over() {
    let (_isolate, waits, quick) = tokio_program();
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()
        .unwrap();
    let value = tokio
        .block_on(async { tokio::spawn(waits.call([])).await })
        .unwrap()
        .unwrap();
    assert_eq!(value.as_fixnum(), Some(3));
    let value = tokio
        .block_on(async { tokio::spawn(quick.call([])).await })
        .unwrap()
        .unwrap();
    assert_eq!(value.as_fixnum(), Some(5));
}

/// A current-thread runtime has no thread to hand its tasks to: a callback
/// that doesn't wait still runs, and one that waits is refused.
#[test]
fn on_a_current_thread_runtime_a_blocking_callback_may_not_wait() {
    let (_isolate, waits, quick) = tokio_program();
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let value = tokio.block_on(quick.call([])).unwrap();
    assert_eq!(value.as_fixnum(), Some(5));
    let error = Error::from(tokio.block_on(waits.call([])).unwrap_err());
    assert!(
        error
            .to_string()
            .contains("the callback waits, and this runtime cannot block the thread it runs on"),
        "{error}"
    );
}

/// Bridges blocked on different threads take the isolate back in the
/// reverse of the order they blocked in: the second's thread holds borrows
/// taken from the first's, so the first goes on only once the second is
/// done, even if its own callback finished first.
#[test]
fn blocked_bridges_take_the_isolate_back_in_order() {
    let (isolate, id) = program::<PreciseHeadered>();
    let callable = |name: &str| {
        let procedure = isolate
            .with(|cx| Ok(cx.variable(id, name).expect("defined")))
            .unwrap();
        isolate.callable(&procedure)
    };
    let spawn = |call: Callable| {
        let (done, finished) = std::sync::mpsc::channel();
        let isolate = isolate.clone();
        std::thread::spawn(move || {
            let value = pollster::block_on(call.call([])).map_err(Error::from);
            let written = value.and_then(|v| isolate.with(|cx| cx.write_string(&v)));
            let _ = done.send(written);
        });
        finished
    };
    let run_here = |name: &str| pollster::block_on(callable(name).call([])).unwrap();
    let first = spawn(callable("blocked-first"));
    while !GATES[0].waiting.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    let second = spawn(callable("blocked-second"));
    while !GATES[1].waiting.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    run_here("open-first");
    // The first's callback is done, but the second still blocks.
    let short = std::time::Duration::from_millis(300);
    assert_eq!(
        first.recv_timeout(short),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    run_here("open-second");
    let long = std::time::Duration::from_secs(20);
    assert_eq!(second.recv_timeout(long).unwrap().unwrap(), "21");
    assert_eq!(first.recv_timeout(long).unwrap().unwrap(), "11");
}
