//! Callbacks in their call's continuation (ADR 0004 #10): a callback an
//! async bridge makes with `call_in` runs in the dynamic state its bridge
//! was called in, and escapes to the run it is nested in, by continuation
//! or by raise, dropping the bridges in between.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::bridge::Answer;
use vali_runtime::{
    CallContext, Callable, DeferredHeadered, DeferredSideCounts, Error, HeapConfig, Isolate,
    NativeLibrary, NoCollection, PreciseHeadered, PreciseSideCounts, Strategy,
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
