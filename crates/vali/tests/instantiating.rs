//! A library is loaded once the run that loads it says so, not once any
//! run that re-enters an older one does (ADR 0026 #29).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use vali::bridge::{Answer, NativeLibrary};
use vali::load::Libraries;
use vali::{Engine, Isolate};

/// Keeps the continuation of its body, whose rest is to load the libraries
/// after it.
const KEEPS: &str = "
(define-library (app keeps)
  (import (scheme base))
  (export k)
  (begin
    (define k #f)
    (call-with-current-continuation (lambda (c) (set! k c)))))";

/// Its body fails in phase 1, waits for ever in phase 2, and returns in
/// phase 3.
const LATE: &str = "
(define-library (app late)
  (import (scheme base) (host phase))
  (export get-x)
  (begin
    (define x 0)
    (define (get-x) x)
    (case (phase)
      ((1) (error \"not yet\"))
      ((2) (wait)))
    (set! x 1)))";

fn poll_once<F: Future + Unpin>(future: &mut F) -> std::task::Poll<F::Output> {
    std::pin::Pin::new(future).poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
}

/// Runs `first`, which fails as it loads `(app late)`; `second`, which
/// pauses as it loads it afresh; then `third`, which calls the
/// continuation the first run left. The second run's library must stay out
/// of reach.
fn a_stale_continuation_settles_nothing(first: &str, second: &str, third: &str) {
    let phase = Arc::new(AtomicI64::new(1));
    let now = Arc::clone(&phase);
    let host = NativeLibrary::new(&["host", "phase"])
        .function("phase", move || now.load(Ordering::SeqCst))
        .function("wait", || Answer::later(std::future::pending::<()>()));
    let engine = Engine::builder()
        .loader(
            Libraries::new()
                .native(host)
                .scheme("(app keeps)", KEEPS)
                .scheme("(app late)", LATE),
        )
        .build();
    let isolate = engine.isolate().unwrap();
    let start = |source: &str| {
        isolate
            .run(pollster::block_on(engine.compile(source)).unwrap())
            .unwrap()
    };
    let refused = |isolate: &Isolate| {
        let error = isolate
            .callable_named("(app late)", "get-x")
            .map(|_| ())
            .expect_err("(app late) is out of reach");
        assert!(
            error.to_string().contains("still being instantiated"),
            "{error}"
        );
    };

    let error = pollster::block_on(start(first)).unwrap_err();
    assert!(error.to_string().contains("not yet"), "{error}");

    phase.store(2, Ordering::SeqCst);
    let mut paused = start(second);
    assert!(poll_once(&mut paused).is_pending());
    refused(&isolate);

    phase.store(3, Ordering::SeqCst);
    pollster::block_on(start(third)).unwrap();
    refused(&isolate);
    // A run that needs it waits for the paused one, then loads it afresh.
    let mut waiting = start(second);
    assert!(poll_once(&mut waiting).is_pending());
    drop(paused);
    let x = pollster::block_on(waiting).unwrap();
    assert_eq!(isolate.with(|cx| cx.write_string(&x)).unwrap(), "1");
}

#[test]
fn a_programs_stale_continuation_settles_nothing() {
    a_stale_continuation_settles_nothing(
        "(import (scheme base) (app keeps) (app late)) 'done",
        "(import (scheme base) (app late)) (get-x)",
        "(import (scheme base) (app keeps)) (k #f)",
    );
}

#[test]
fn an_evals_stale_continuation_settles_nothing() {
    a_stale_continuation_settles_nothing(
        "(import (scheme base) (scheme eval))
         (eval ''done (environment '(scheme base) '(app keeps) '(app late)))",
        "(import (scheme base) (scheme eval))
         (eval '(get-x) (environment '(app late)))",
        "(import (scheme base) (scheme eval))
         (eval '(k #f) (environment '(app keeps)))",
    );
}

/// As `LATE`, but importing `(app keeps)`, and in phase 3 its body calls
/// the continuation the first run left, the first time it runs.
const REENTERS: &str = "
(define-library (app reenters)
  (import (scheme base) (host phase) (app keeps))
  (export get-x)
  (begin
    (define x 0)
    (define (get-x) x)
    (case (phase)
      ((1) (error \"not yet\"))
      ((3) (if (once) (k #f))))
    (set! x 1)))";

/// Runs `first`, which fails as it loads `(app reenters)`, then `second`,
/// which loads it afresh, and whose library's body leaves for the first
/// run's loading of it and never returns. What the first run loaded is
/// another module, so the second's is not loaded: `third` loads it again.
fn a_run_does_not_settle_what_it_is_loading(first: &str, second: &str, third: &str) {
    let phase = Arc::new(AtomicI64::new(1));
    let now = Arc::clone(&phase);
    let called = AtomicBool::new(false);
    let host = NativeLibrary::new(&["host", "phase"])
        .function("phase", move || now.load(Ordering::SeqCst))
        .function("once", move || !called.swap(true, Ordering::SeqCst));
    let engine = Engine::builder()
        .loader(
            Libraries::new()
                .native(host)
                .scheme("(app keeps)", KEEPS)
                .scheme("(app reenters)", REENTERS),
        )
        .build();
    let isolate = engine.isolate().unwrap();
    let run = |source: &str| {
        let program = pollster::block_on(engine.compile(source)).unwrap();
        pollster::block_on(isolate.run(program).unwrap())
    };
    let error = run(first).unwrap_err();
    assert!(error.to_string().contains("not yet"), "{error}");

    phase.store(3, Ordering::SeqCst);
    let left = run(second).unwrap();
    assert_eq!(
        isolate.with(|cx| cx.write_string(&left)).unwrap(),
        "first",
        "the body left for the first run"
    );
    let error = isolate
        .callable_named("(app reenters)", "get-x")
        .map(|_| ())
        .expect_err("(app reenters) never finished loading");
    assert!(
        error
            .to_string()
            .contains("no library (app reenters) is loaded"),
        "{error}"
    );
    let x = run(third).unwrap();
    assert_eq!(isolate.with(|cx| cx.write_string(&x)).unwrap(), "1");
}

#[test]
fn a_program_does_not_settle_what_it_is_loading() {
    a_run_does_not_settle_what_it_is_loading(
        "(import (scheme base) (app keeps) (app reenters)) 'first",
        "(import (scheme base) (app reenters)) 'second",
        "(import (scheme base) (app reenters)) (get-x)",
    );
}

/// A stale continuation of an `eval`'s loop, called while a program loads
/// the library afresh, does not settle it (#89).
#[test]
fn an_evals_loop_does_not_settle_what_a_program_is_loading() {
    a_run_does_not_settle_what_it_is_loading(
        "(import (scheme base) (scheme eval))
         (eval ''first (environment '(scheme base) '(app keeps) '(app reenters)))",
        "(import (scheme base) (app reenters)) 'second",
        "(import (scheme base) (app reenters)) (get-x)",
    );
}

/// Here the second `eval`'s `dynamic-wind` after thunk abandons the
/// library as the body escapes to `k`, so this guards that path, not the
/// loop's.
#[test]
fn an_eval_does_not_settle_what_it_is_loading() {
    a_run_does_not_settle_what_it_is_loading(
        "(import (scheme base) (scheme eval))
         (eval ''first (environment '(scheme base) '(app keeps) '(app reenters)))",
        "(import (scheme base) (scheme eval))
         (eval ''second (environment '(scheme base) '(app reenters)))",
        "(import (scheme base) (scheme eval))
         (eval '(get-x) (environment '(app reenters)))",
    );
}
