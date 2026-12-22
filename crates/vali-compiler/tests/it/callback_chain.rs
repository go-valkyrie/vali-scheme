//! Callbacks in their call's continuation (ADR 0004 #10): a callback an
//! async bridge makes with `call_in` runs in the dynamic state its bridge
//! was called in, and escapes to the run it is nested in, by continuation
//! or by raise, dropping the bridges in between.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::bridge::Answer;
use vali_runtime::{
    CallContext, CallOptions, Callable, DeferredHeadered, DeferredSideCounts, Error, HeapConfig,
    Isolate, NativeLibrary, NoCollection, PreciseHeadered, PreciseSideCounts, Strategy,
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

/// Waits until `done`, looking again each millisecond.
async fn until(done: impl Fn() -> bool) {
    std::future::poll_fn(|task| {
        if done() {
            return Poll::Ready(());
        }
        let waker = task.waker().clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1));
            waker.wake();
        });
        Poll::Pending
    })
    .await
}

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

/// A queued callback, and what it ends with.
type Queued = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

thread_local! {
    /// The callbacks `later` queued, on the thread that drives the call.
    static QUEUE: std::cell::RefCell<std::collections::VecDeque<Queued>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

fn queue(f: &Callable, context: &CallContext) {
    let call = f.call_in(context, []);
    QUEUE.with_borrow_mut(|q| {
        q.push_back(Box::pin(async move {
            call.await
                .map(|_| ())
                .map_err(|e| Error::from(e).to_string())
        }));
    });
}

/// Counts its wakes.
#[derive(Default)]
struct Woken(AtomicUsize);

impl std::task::Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::AcqRel);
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
        .function("tick", || {
            Answer::later(async {
                yield_once().await;
                Ok::<_, Error>("tick".to_owned())
            })
        })
        // Polls its callback once, and returns whatever it did, as a race
        // with a timeout can.
        .function("race", |f: Callable, context: CallContext| {
            Answer::later(async move {
                let mut call = std::pin::pin!(f.call_in(&context, []));
                std::future::poll_fn(|task| {
                    let _ = call.as_mut().poll(task);
                    Poll::Ready(())
                })
                .await;
                "raced".to_owned()
            })
        })
        // Polls two callbacks together, as a join does.
        .function("both", |f: Callable, g: Callable, context: CallContext| {
            Answer::later(async move {
                let mut first = std::pin::pin!(f.call_in(&context, []));
                let mut second = std::pin::pin!(g.call_in(&context, []));
                let (mut a, mut b) = (false, false);
                std::future::poll_fn(|task| {
                    a = a || first.as_mut().poll(task).is_ready();
                    b = b || second.as_mut().poll(task).is_ready();
                    if a && b {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                "both".to_owned()
            })
        })
        // Drives its callback on a thread of its own, and waits for it
        // through a waker, as a bridge that spawns it on an executor does.
        .function("on-thread", |f: Callable, context: CallContext| {
            Answer::later(async move {
                let slot = Arc::new(Mutex::new((None::<String>, None::<Waker>)));
                let theirs = Arc::clone(&slot);
                ON_THREAD.fetch_add(1, Ordering::AcqRel);
                std::thread::spawn(move || {
                    // `block_on` sleeps until the call is woken.
                    let result = pollster::block_on(f.call_in(&context, []));
                    ON_THREAD.fetch_sub(1, Ordering::AcqRel);
                    let written = match result {
                        Ok(_) => "returned".to_owned(),
                        Err(e) => format!("failed: {}", Error::from(e)),
                    };
                    let mut slot = theirs.lock().unwrap();
                    slot.0 = Some(written);
                    if let Some(waker) = slot.1.take() {
                        waker.wake();
                    }
                });
                std::future::poll_fn(|task| {
                    let mut slot = slot.lock().unwrap();
                    match slot.0.take() {
                        Some(written) => Poll::Ready(written),
                        None => {
                            slot.1 = Some(task.waker().clone());
                            Poll::Pending
                        }
                    }
                })
                .await
            })
        })
        // Drives its callback on a thread, and returns at once, as a bridge
        // that registers a timer or a listener does.
        .function("detach", |f: Callable, context: CallContext| {
            Answer::later(async move {
                std::thread::spawn(move || {
                    let written = match pollster::block_on(f.call_in(&context, [])) {
                        Ok(_) => "returned".to_owned(),
                        Err(e) => format!("failed: {}", Error::from(e)),
                    };
                    *DETACHED.lock().unwrap() = Some(written);
                });
                "started".to_owned()
            })
        })
        // Waits until the run that called `detach` has gone on, to `sleepy`.
        .function("gone-on", || {
            Answer::later(async {
                until(|| GONE_ON.load(Ordering::Acquire)).await;
                "gone on".to_owned()
            })
        })
        // Waits until the callback `detach` drove has ended.
        .function("sleepy", || {
            Answer::later(async {
                GONE_ON.store(true, Ordering::Release);
                until(|| DETACHED.lock().unwrap().is_some()).await;
                Ok::<_, Error>("slept".to_owned())
            })
        })
        // Queues its callback for `drain` to drive, and returns at once, as a
        // timer does.
        .function("later", |f: Callable, context: CallContext| {
            queue(&f, &context);
            "queued".to_owned()
        })
        // As `later`, but polls its callback once before it returns, so the
        // callback's own bridge call is made while this one still waits.
        .function("later-started", |f: Callable, context: CallContext| {
            Answer::later(async move {
                yield_once().await;
                queue(&f, &context);
                let mut call = QUEUE.with_borrow_mut(|q| q.pop_back()).expect("queued");
                let ended =
                    std::future::poll_fn(|task| Poll::Ready(call.as_mut().poll(task).is_ready()))
                        .await;
                if !ended {
                    QUEUE.with_borrow_mut(|q| q.push_back(call));
                }
                "started".to_owned()
            })
        })
        // Drives what `later` queued until none is left.
        .function("drain", || {
            Answer::later(async {
                std::future::poll_fn(|task| {
                    while let Some(mut call) = QUEUE.with_borrow_mut(|q| q.pop_front()) {
                        if call.as_mut().poll(task).is_pending() {
                            QUEUE.with_borrow_mut(|q| q.push_back(call));
                        }
                    }
                    Poll::Ready(())
                })
                .await;
                "drained".to_owned()
            })
        })
        // Queues its callback and never answers.
        .function("queue-and-hang", |f: Callable, context: CallContext| {
            Answer::later(async move {
                queue(&f, &context);
                std::future::pending::<()>().await;
                "never".to_owned()
            })
        })
        // Drives its callback until it hangs, drops it, and drives what it
        // queued, first before the drop if `early`: what that ended with,
        // or that it is still pending.
        .function(
            "abandon",
            |f: Callable, early: bool, context: CallContext| {
                Answer::later(async move {
                    let mut call = Box::pin(f.call_in(&context, []));
                    std::future::poll_fn(|task| {
                        assert!(call.as_mut().poll(task).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    let mut inner = QUEUE.with_borrow_mut(|q| q.pop_front()).expect("queued");
                    let woken = Arc::new(Woken::default());
                    let waker = Waker::from(Arc::clone(&woken));
                    let mut task = Context::from_waker(&waker);
                    if early {
                        assert!(inner.as_mut().poll(&mut task).is_pending());
                        woken.0.store(0, Ordering::Release);
                    }
                    drop(call);
                    if early && woken.0.load(Ordering::Acquire) == 0 {
                        return "not woken".to_owned();
                    }
                    match inner.as_mut().poll(&mut task) {
                        Poll::Ready(Ok(())) => "returned".to_owned(),
                        Poll::Ready(Err(e)) => format!("failed: {e}"),
                        Poll::Pending => "pending".to_owned(),
                    }
                })
            },
        )
        .function("call-catching", |f: Callable, context: CallContext| {
            Answer::later(async move {
                match f.call_in(&context, []).await {
                    Ok(_) => "returned".to_owned(),
                    Err(e) => format!("failed: {}", Error::from(e)),
                }
            })
        })
}

/// How many threads `on-thread` drives a callback on.
static ON_THREAD: AtomicUsize = AtomicUsize::new(0);

/// What the callback `detach` drove ended with.
static DETACHED: Mutex<Option<String>> = Mutex::new(None);

/// Whether the run that called `detach` has gone on from it.
static GONE_ON: AtomicBool = AtomicBool::new(false);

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

const PROGRAM: &str = r#"(import (scheme base) (vali async) (vali exit) (test chain))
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
(define (guard-no-match)
  (list 'rest
    (with-exception-handler
      (lambda (e) 10)
      (lambda ()
        (guard (e ((string? e) e))
          (+ 1 (call-later (lambda () (raise-continuable 'boom)))))))))
(define (guard-nested-no-match)
  (guard (o (#t (list 'outer o)))
    (guard (e ((string? e) e))
      (call-later (lambda () (raise 'boom))))))
(define (escape-and-finish)
  (let ((n 0))
    (let* ((r (call/cc (lambda (k) (race (lambda () (k 'escaped))))))
           (t (begin (set! n (+ n 1)) (tick)))
           (u (tick)))
      (list r t u n))))
(define (two-escapes)
  (let ((log '()))
    (let* ((r (call/cc
                (lambda (k) (both (lambda () (k 'first)) (lambda () (k 'second))))))
           (t (begin (set! log (cons r log)) (tick))))
      (list r t (reverse log)))))
(define (two-raises)
  (let* ((r (guard (e (#t (list 'caught e)))
              (both (lambda () (raise 'a)) (lambda () (raise 'b)))))
         (t (tick)))
    (list r t)))
(define (one-of-two x)
  (future
    (lambda ()
      (guard (e (#t (list 'caught e)))
        (call-later (lambda () (raise x)))))))
(define (escapes-in-two-futures) (await-all (one-of-two 'a) (one-of-two 'b)))
(define (escapes-in-a-future) (await (one-of-two 'a)))
(define (cancelled) (guard (e (#t (list 'caught e))) (call-later (lambda () (raise 'cancelled)))))
(define (after-cancelled) (guard (e (#t (list 'caught e))) (tick)))
(define (escapes-elsewhere) (guard (e (#t (list 'caught e))) (on-thread (lambda () (raise 'a)))))
(define (returns-elsewhere) (on-thread (lambda () 1)))
(define log '())
(define (note x) (set! log (cons x log)))
(define (logged thunk)
  (set! log '())
  (let ((r (thunk)))
    (list r (reverse log))))
(define (wind-two)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'in))
            (lambda () (both (lambda () (k 1)) (lambda () (k 2))))
            (lambda () (note 'out))))))))
(define (wind-race)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'in))
            (lambda () (race (lambda () (k 1))))
            (lambda () (note 'out) (tick) (note 'out-done))))))))
(define (wind-own)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'in))
            (lambda ()
              (call-later
                (lambda ()
                  (dynamic-wind
                    (lambda () (note 'cb-in))
                    (lambda () (k 1))
                    (lambda () (note 'cb-out) (tick) (note 'cb-out-done))))))
            (lambda () (note 'out))))))))
(define (wind-exit)
  (logged
    (lambda ()
      (dynamic-wind
        (lambda () (note 'in))
        (lambda () (call-catching (lambda () (exit 3))))
        (lambda () (note 'out))))))
(define (wind-middle)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'a-in))
            (lambda ()
              (call-later
                (lambda ()
                  (dynamic-wind
                    (lambda () (note 'b-in))
                    (lambda ()
                      (call-later
                        (lambda ()
                          (dynamic-wind
                            (lambda () (note 'c-in))
                            (lambda () (k 1))
                            (lambda () (note 'c-out))))))
                    (lambda () (note 'b-out))))))
            (lambda () (note 'a-out))))))))
(define (exit-through how)
  (set! log '())
  (dynamic-wind
    (lambda () (note 'a-in))
    (lambda ()
      (call-later
        (lambda ()
          (dynamic-wind
            (lambda () (note 'b-in))
            (lambda () (how 3))
            (lambda () (note 'b-out))))))
    (lambda () (note 'a-out))))
(define (wind-exit-on) (exit-through exit))
(define (wind-emergency) (exit-through emergency-exit))
(define (logged-now) (reverse log))
(define (outlived)
  (list (guard (e (#t (list 'g1 e))) (detach (lambda () (gone-on) (raise 'late))))
        (guard (e (#t (list 'g2 e))) (sleepy))
        'end))
(define seen '())
(define (outlived-deeper)
  (guard (e (#t (list 'g1 e)))
    (detach (lambda ()
      (gone-on)
      (set! seen (list 'bridge-got (call-catching (lambda () (raise 'x))))))))
  (sleepy))
(define (seen-now) seen)
(define (timer n) (if (> n 0) (later (lambda () (timer (- n 1)))) 'end))
(define (long-timer) (timer 100000) (drain))
(define (timer-started n)
  (if (> n 0) (later-started (lambda () (timer-started (- n 1)))) 'end))
(define (long-timer-started) (timer-started 100000) (drain))
(define (hangs) (guard (e (#t (list 'c e))) (queue-and-hang (lambda () (raise 'lost)))))
(define (abandoned) (abandon hangs #f))
(define (abandoned-escaping) (abandon hangs #t))
"#;

fn program<S: Strategy>() -> (Isolate<S>, vali_runtime::ModuleId) {
    program_in(&HeapConfig::default())
}

fn program_in<S: Strategy>(config: &HeapConfig) -> (Isolate<S>, vali_runtime::ModuleId) {
    let program = pollster::block_on(compile_program(PROGRAM, &Identity::new("chain"), &Chain))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<S>::new(config);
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
    run_with(isolate, id, name, CallOptions::default())
}

/// As `run`, under `options`, giving up after a million polls.
fn run_with<S: Strategy>(
    isolate: &Isolate<S>,
    id: vali_runtime::ModuleId,
    name: &str,
    options: CallOptions,
) -> String {
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, name).expect("defined")))
        .unwrap();
    let mut call = isolate.callable(&procedure).call_with([], options);
    let mut task = Context::from_waker(Waker::noop());
    let mut polls = 0;
    let result = loop {
        if let Poll::Ready(result) = Pin::new(&mut call).poll(&mut task) {
            break result;
        }
        polls += 1;
        assert!(polls < 1_000_000, "{name} is still pending");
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

fn guard_without_a_clause<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // Re-raised from the guard: the callback, and its handler's
    // continuation, ended with the escape.
    assert_eq!(run(&isolate, id, "guard-no-match"), "(rest 10)");
    assert_eq!(run(&isolate, id, "guard-nested-no-match"), "(outer boom)");
}

#[test]
fn a_guard_with_no_clause_for_a_callback_raise_raises_on() {
    under_every_strategy!(guard_without_a_clause);
}

fn several_escapes<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // The bridge finished in the poll its callback escaped in: the next
    // bridge call gets its own answer.
    assert_eq!(
        run(&isolate, id, "escape-and-finish"),
        "(escaped \"tick\" \"tick\" 1)"
    );
    // Two callbacks escape to one run: it takes the first, once.
    assert_eq!(run(&isolate, id, "two-escapes"), "(first \"tick\" (first))");
    assert_eq!(run(&isolate, id, "two-raises"), "((caught a) \"tick\")");
    // Two runs of one call each take their own.
    assert_eq!(
        run(&isolate, id, "escapes-in-two-futures"),
        "((caught a) (caught b))"
    );
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn escapes_of_several_callbacks_each_reach_their_run_once() {
    under_every_strategy!(several_escapes);
}

fn cancelled<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, "cancelled").expect("defined")))
        .unwrap();
    for polls in 1..=4 {
        let mut call = isolate.callable(&procedure).call([]);
        let mut task = Context::from_waker(Waker::noop());
        for _ in 0..polls {
            if Pin::new(&mut call).poll(&mut task).is_ready() {
                break;
            }
        }
        drop(call);
        // Nothing of the dropped call's escape reaches the next.
        assert_eq!(run(&isolate, id, "after-cancelled"), "\"tick\"", "{polls}");
    }
}

#[test]
fn a_cancelled_calls_escape_goes_with_it() {
    under_every_strategy!(cancelled);
}

#[test]
fn a_future_escaped_to_before_it_marks_its_task_takes_the_escape() {
    let (isolate, id) = program_in::<DeferredHeadered>(&HeapConfig {
        metered: true,
        ..HeapConfig::default()
    });
    for budget in (1..80).chain([200, 1000]) {
        let options = CallOptions {
            poll_budget: Some(budget),
            ..Default::default()
        };
        assert_eq!(
            run_with(&isolate, id, "escapes-in-a-future", options),
            "(caught a)",
            "{budget}"
        );
    }
}

fn elsewhere<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let isolate = Arc::new(isolate);
    let (send, receive) = std::sync::mpsc::channel();
    let ours = Arc::clone(&isolate);
    std::thread::spawn(move || {
        let call = |name: &str| {
            let procedure = ours
                .with(|cx| Ok(cx.variable(id, name).expect("defined")))
                .unwrap();
            // `block_on` sleeps until the call is woken.
            let value = pollster::block_on(ours.callable(&procedure).call([])).unwrap();
            ours.with(|cx| cx.write_string(&value)).unwrap()
        };
        let _ = send.send((call("returns-elsewhere"), call("escapes-elsewhere")));
    });
    let written = receive
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the escape wakes its call");
    assert_eq!(
        written,
        ("\"returned\"".to_owned(), "(caught a)".to_owned())
    );
    // The escaped callback's call fails once its escape is taken, so the
    // thread driving it ends.
    let start = std::time::Instant::now();
    while ON_THREAD.load(Ordering::Acquire) > 0 {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "a thread still drives an escaped callback"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn an_escape_wakes_its_run_wherever_the_callback_ran() {
    under_every_strategy!(elsewhere);
}

fn winds<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // The run leaves its extent once, as it takes the first escape.
    assert_eq!(run(&isolate, id, "wind-two"), "(1 (in out))");
    // The bridge returned as its callback escaped: the run still leaves
    // its extent once, from the escape, though the after thunk pauses.
    assert_eq!(run(&isolate, id, "wind-race"), "(1 (in out out-done))");
    // The callback leaves its own extent, then the run its.
    assert_eq!(
        run(&isolate, id, "wind-own"),
        "(1 (in cb-in cb-out cb-out-done out))"
    );
    // `exit` in a callback leaves only the callback's extent: the error
    // goes to the bridge, and the run leaves its own as it returns.
    assert_eq!(
        run(&isolate, id, "wind-exit"),
        "(\"failed: the program exited with code 3\" (in out))"
    );
    // An escape past a callback between leaves that one's extent too.
    assert_eq!(
        run(&isolate, id, "wind-middle"),
        "(1 (a-in b-in c-in c-out b-out a-out))"
    );
    // An exit the bridge passes on leaves the run's extent too, as it
    // goes on to the host; an emergency exit leaves none.
    assert_eq!(
        run(&isolate, id, "wind-exit-on"),
        "error: the program exited with code 3"
    );
    assert_eq!(run(&isolate, id, "logged-now"), "(a-in b-in b-out a-out)");
    assert_eq!(
        run(&isolate, id, "wind-emergency"),
        "error: the program exited with code 3"
    );
    assert_eq!(run(&isolate, id, "logged-now"), "(a-in b-in)");
}

#[test]
fn a_continuation_escape_leaves_each_extent_once() {
    under_every_strategy!(winds);
}

#[test]
fn a_callback_that_outlives_its_bridge_call_cannot_escape_to_it() {
    let (isolate, id) = program::<PreciseHeadered>();
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, "outlived").expect("defined")))
        .unwrap();
    let value = pollster::block_on(isolate.callable(&procedure).call([])).unwrap();
    let written = isolate.with(|cx| cx.write_string(&value)).unwrap();
    assert_eq!(written, "(\"started\" \"slept\" end)");
    // The raise is the callback's error, which its bridge's call gets.
    let detached = DETACHED
        .lock()
        .unwrap()
        .clone()
        .expect("the callback ended");
    assert!(
        detached.starts_with("failed: uncaught exception: late"),
        "{detached}"
    );
    // A raise in a callback of the detached one is that callback's error:
    // the gone `guard` further out takes no part.
    *DETACHED.lock().unwrap() = None;
    GONE_ON.store(false, Ordering::Release);
    assert_eq!(run(&isolate, id, "outlived-deeper"), "\"slept\"");
    let seen = run(&isolate, id, "seen-now");
    assert!(
        seen.starts_with("(bridge-got \"failed: uncaught exception: x"),
        "{seen}"
    );
    assert_eq!(DETACHED.lock().unwrap().as_deref(), Some("returned"));
}

fn timers<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "long-timer"), "\"drained\"");
}

/// Each callback is made in the run of the one before, which has gone on:
/// the runs it is nested in don't add up, which would overflow the native
/// stack as they are dropped.
#[test]
fn a_callback_that_schedules_the_next_keeps_no_run_before_it() {
    under_every_strategy!(timers);
}

fn started_timers<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "long-timer-started"), "\"drained\"");
}

/// The same, though each made its bridge call while the one before still
/// waited.
#[test]
fn a_callback_started_before_its_run_goes_on_keeps_no_run_before_it() {
    under_every_strategy!(started_timers);
}

fn abandoned<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let error = run(&isolate, id, "abandoned");
    assert!(
        error.starts_with("\"failed: uncaught exception: lost"),
        "{error}"
    );
    // It escaped before the run was dropped, so nothing takes the escape.
    assert_eq!(
        run(&isolate, id, "abandoned-escaping"),
        "\"failed: the callback escaped to a run it is nested in\""
    );
}

#[test]
fn a_callback_ends_though_the_run_it_is_nested_in_was_dropped() {
    under_every_strategy!(abandoned);
}
