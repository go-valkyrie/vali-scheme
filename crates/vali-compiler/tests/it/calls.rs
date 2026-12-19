//! Calls into Scheme as futures (ADR 0026 #4 to #12): per-call fuel, the
//! isolate-wide cap, handing a run back and resuming it, yielding at a
//! poll budget, and calls interleaving at their pauses.

use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use pollster::block_on;
use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::{
    Call, CallOptions, Callable, DeferredHeadered, DeferredSideCounts, Error, Handle, HeapConfig,
    Isolate, NoCollection, PreciseHeadered, PreciseSideCounts, Runtime, Stopped, Strategy,
};

struct NoLibraries;

impl Loader for NoLibraries {
    async fn load(
        &self,
        _name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok(None)
    }
}

const PROGRAM: &str = r#"(import (scheme base))
(define (make n acc) (if (= n 0) acc (make (- n 1) (cons n acc))))
(define (sum xs)
  (let loop ((xs xs) (acc 0))
    (if (null? xs) acc (loop (cdr xs) (+ acc (car xs))))))
(define (work n) (let ((xs (make n '()))) (sum xs)))
(define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
"#;

/// An isolate on runtime `R` with `PROGRAM` loaded and run, metered or not.
fn program<S: Strategy, R: Runtime>(metered: bool) -> (Isolate<S, R>, vali_runtime::ModuleId) {
    let program = pollster::block_on(compile_program(
        PROGRAM,
        &Identity::new("calls"),
        &NoLibraries,
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<S, R>::new(&HeapConfig {
        metered,
        ..Default::default()
    });
    let (id, body) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            Ok((id, cx.module_body(id)?))
        })
        .unwrap();
    block_on(isolate.callable(&body).call([])).unwrap();
    (isolate, id)
}

/// The procedure `name` of `PROGRAM`.
fn procedure<S: Strategy, R: Runtime>(
    isolate: &Isolate<S, R>,
    id: vali_runtime::ModuleId,
    name: &str,
) -> Callable<R> {
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, name).expect("defined")))
        .unwrap();
    isolate.callable(&procedure)
}

/// Runs a collection, as a host might between polls.
fn collect<S: Strategy, R: Runtime>(isolate: &Isolate<S, R>) {
    isolate
        .with(|cx| {
            cx.collect_garbage();
            Ok(())
        })
        .unwrap();
}

fn int(n: i64) -> Handle {
    Handle::fixnum(n).unwrap()
}

fn fixnum(value: &Handle) -> i64 {
    value.as_fixnum().expect("a fixnum")
}

fn with_fuel(fuel: u64) -> CallOptions {
    CallOptions {
        fuel: Some(fuel),
        ..Default::default()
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

/// A call out of fuel hands its run back; the host adds fuel and drives
/// it again until it returns, with the same result, and the call's fuel
/// counts every poll (ADR 0026 #10).
fn refuelled<S: Strategy>() {
    let (isolate, id) = program::<S, vali_runtime::Smol>(true);
    let work = procedure(&isolate, id, "work");
    let whole = block_on(work.call([int(2000)])).unwrap();
    let before = isolate.fuel_used().unwrap();
    block_on(work.call([int(2000)])).unwrap();
    let cost = isolate.fuel_used().unwrap() - before;
    let mut call = work.call_with([int(2000)], with_fuel(500));
    let mut handed = 0;
    let value = loop {
        match block_on(call) {
            Ok(value) => break value,
            Err(Stopped::OutOfFuel(back)) => {
                handed += 1;
                assert!(back.fuel_used().unwrap() > 500 + (handed - 1) * 500);
                collect(&isolate);
                call = back;
                call.add_fuel(500);
            }
            Err(Stopped::Failed(e)) => panic!("{e}"),
        }
    };
    assert_eq!(fixnum(&value), fixnum(&whole));
    assert_eq!(handed, cost / 500);
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_call_out_of_fuel_is_handed_back_and_resumed() {
    under_every_strategy!(refuelled);
}

/// Dropping a call handed back discards its run, which the isolate tears
/// down at its next entry; `?` on `Stopped` gives the hard stop.
fn dropped<S: Strategy>() {
    let (isolate, id) = program::<S, vali_runtime::Smol>(true);
    let work = procedure(&isolate, id, "work");
    let stopped = block_on(work.call_with([int(2000)], with_fuel(100))).unwrap_err();
    assert!(matches!(stopped, Stopped::OutOfFuel(_)));
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 1);
    assert_eq!(Error::from(stopped), Error::OutOfFuel { used: 101 });
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
    let value = block_on(work.call([int(10)])).unwrap();
    assert_eq!(fixnum(&value), 55);
}

#[test]
fn dropping_a_call_discards_its_run() {
    under_every_strategy!(dropped);
}

/// Reaching the isolate's cap pauses every call, each handed back; raising
/// it lets them finish (ADR 0026 #11).
#[test]
fn the_isolate_cap_pauses_every_call() {
    let (isolate, id) = program::<PreciseHeadered, vali_runtime::Smol>(true);
    let spin = procedure(&isolate, id, "spin");
    let cap = isolate.fuel_used().unwrap() + 1000;
    isolate.set_fuel_limit(Some(cap)).unwrap();
    let first = match block_on(spin.call([int(5000)])) {
        Err(Stopped::OutOfFuel(call)) => call,
        other => panic!("{other:?}"),
    };
    // The cap is reached, so another call pauses at once.
    let second = match block_on(spin.call([int(10)])) {
        Err(Stopped::OutOfFuel(call)) => call,
        other => panic!("{other:?}"),
    };
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 2);
    isolate.set_fuel_limit(None).unwrap();
    assert_eq!(fixnum(&block_on(second).unwrap()), 10);
    assert_eq!(fixnum(&block_on(first).unwrap()), 5000);
}

/// Polls `call` until it is ready, with a waker that does nothing,
/// counting the polls that yielded.
fn drive<R: Runtime>(call: &mut Call<R>) -> (Result<Handle, Stopped<R>>, usize) {
    let mut task = Context::from_waker(Waker::noop());
    let mut yields = 0;
    loop {
        match Pin::new(&mut *call).poll(&mut task) {
            Poll::Ready(result) => return (result, yields),
            Poll::Pending => yields += 1,
        }
    }
}

/// A call with a poll budget yields once it has spent it, and goes on when
/// polled again, in an unmetered isolate too, which still reports no fuel
/// (ADR 0026 #12).
fn budgeted<S: Strategy>() {
    for metered in [true, false] {
        let (isolate, id) = program::<S, vali_runtime::Smol>(metered);
        let spin = procedure(&isolate, id, "spin");
        let options = CallOptions {
            poll_budget: Some(1000),
            ..Default::default()
        };
        let mut call = spin.call_with([int(20_000)], options);
        let (result, yields) = drive(&mut call);
        assert_eq!(fixnum(&result.unwrap()), 20_000);
        // About 20,002 units, an entry and 20,001 jumps, and a poll spends
        // 1,001: it pauses once the counter passes its deadline.
        assert_eq!(yields, 19, "metered: {metered}");
        assert_eq!(call.fuel_used().is_some(), metered);
        assert_eq!(isolate.fuel_used().is_some(), metered);
    }
}

#[test]
fn a_poll_budget_yields() {
    under_every_strategy!(budgeted);
}

/// Calls of one isolate interleave at their pauses, each with its own
/// stack, and each finishes with its own result.
#[test]
fn calls_interleave_at_their_pauses() {
    let (isolate, id) = program::<DeferredHeadered, vali_runtime::Smol>(false);
    let work = procedure(&isolate, id, "work");
    let options = CallOptions {
        poll_budget: Some(300),
        ..Default::default()
    };
    let mut calls: Vec<_> = (1..=4)
        .map(|n| Some(work.call_with([int(n * 500)], options)))
        .collect();
    let mut task = Context::from_waker(Waker::noop());
    let mut results = vec![0; calls.len()];
    let mut most_paused = 0;
    while calls.iter().any(Option::is_some) {
        for (call, result) in calls.iter_mut().zip(&mut results) {
            if let Some(running) = call
                && let Poll::Ready(value) = Pin::new(running).poll(&mut task)
            {
                *result = fixnum(&value.unwrap());
                *call = None;
            }
        }
        most_paused = most_paused.max(isolate.with(|cx| Ok(cx.paused_runs())).unwrap());
        collect(&isolate);
    }
    assert_eq!(most_paused, 4);
    let expected: Vec<i64> = (1..=4).map(|n| (n * 500) * (n * 500 + 1) / 2).collect();
    assert_eq!(results, expected);
}

/// On Tokio, a call is spawned as any future is, and a poll budget yields
/// to Tokio's scheduler.
#[test]
fn calls_run_on_tokio() {
    let (isolate, id) = program::<DeferredHeadered, vali_runtime::Tokio>(false);
    let work = procedure(&isolate, id, "work");
    let options = CallOptions {
        poll_budget: Some(500),
        ..Default::default()
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .unwrap();
    let results = runtime.block_on(async move {
        let handles: Vec<_> = (1..=4)
            .map(|n| tokio::spawn(work.call_with([int(n * 1000)], options)))
            .collect();
        let mut results = Vec::new();
        for handle in handles {
            results.push(fixnum(&handle.await.unwrap().unwrap()));
        }
        results
    });
    let expected: Vec<i64> = (1..=4).map(|n| (n * 1000) * (n * 1000 + 1) / 2).collect();
    assert_eq!(results, expected);
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

/// Serves `(app handlers)`, `(app v 2)` and `(app later)`.
struct Served;

impl Loader for Served {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        let text = match name.to_string().as_str() {
            "(app handlers)" => {
                "(define-library (app handlers)
                   (import (scheme base))
                   (export greet add answer count variadic spin twice
                           (rename inner-total total))
                   (begin
                     (define (helper x) (* 2 x))
                     (define-syntax twice (syntax-rules () ((_ x) (helper x))))
                     (define (greet name) (string-append \"hello, \" name))
                     (define (add a b) (+ a b))
                     (define (inner-total xs) (apply + xs))
                     (define (answer) 42)
                     (define count 0)
                     (define (variadic . xs) (length xs))
                     (define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))))"
            }
            "(app v 2)" => {
                "(define-library (app v 2)
                   (import (scheme base))
                   (export version)
                   (begin (define (version) 2)))"
            }
            "(app later)" => {
                "(define-library (app later)
                   (import (scheme base))
                   (export later)
                   (begin (define (later) 'later)))"
            }
            _ => return Ok(None),
        };
        Ok(Some(Source::scheme(
            Identity::new(&format!("served:{name}")),
            text,
        )))
    }
}

/// A metered isolate with a program importing `(app handlers)` and `(app v
/// 2)` loaded and run, whose `eval` can fetch `(app later)`.
fn served() -> (Isolate<DeferredHeadered>, vali_runtime::ModuleId) {
    let source = "(import (scheme base) (scheme eval) (app handlers) (app v 2))
                  (define (load-later) (eval '(later) (environment '(app later))))";
    let program = pollster::block_on(compile_program(source, &Identity::new("served"), &Served))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<DeferredHeadered>::new(&HeapConfig {
        metered: true,
        ..Default::default()
    });
    let (id, body) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load_with(cx, program, std::sync::Arc::new(Served))?;
            Ok((id, cx.module_body(id)?))
        })
        .unwrap();
    block_on(isolate.callable(&body).call([])).unwrap();
    (isolate, id)
}

/// A host names a library as a program imports it, and an export by the
/// name the library exports it under (ADR 0026 #5).
#[test]
fn a_host_calls_a_library_export_by_name() {
    let (isolate, _) = served();
    let add = isolate.callable_named(&["app", "handlers"], "add").unwrap();
    assert_eq!(fixnum(&block_on(add.call([int(2), int(3)])).unwrap()), 5);
    // A number in a name is a number, as it is to the compiler.
    let version = isolate
        .callable_named(&["app", "v", "02"], "version")
        .unwrap();
    assert_eq!(fixnum(&block_on(version.call([])).unwrap()), 2);
    // An export renamed is found by its exported name only.
    assert!(
        isolate
            .callable_named(&["app", "handlers"], "total")
            .is_ok()
    );
    let errors = [
        (
            &["app", "handlers"][..],
            "inner-total",
            "does not export inner-total",
        ),
        (
            &["app", "handlers"][..],
            "count",
            "count, which library (app handlers) exports, is not a procedure",
        ),
        (
            &["app", "missing"][..],
            "add",
            "no library (app missing) is loaded",
        ),
    ];
    // A primitive (scheme base) exports, and a re-export, are found.
    let car = isolate
        .function::<(Vec<i64>,), i64>(&["scheme", "base"], "car")
        .unwrap();
    assert_eq!(block_on(car.call((vec![7, 8],))).unwrap(), 7);
    let errors = errors.into_iter().chain([
        (
            &["scheme", "base"][..],
            "when",
            "when, which library (scheme base) exports, is syntax, not a procedure",
        ),
        (
            &["app", "handlers"][..],
            "twice",
            "is syntax, not a procedure",
        ),
        // A private procedure an exported macro uses stays private.
        (&["app", "handlers"][..], "helper", "does not export helper"),
    ]);
    for (library, name, message) in errors {
        let error = isolate.callable_named(library, name).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
}

/// Serves `(app h)`, one of two versions of it.
struct Versions(u32);

impl Loader for Versions {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        let (exports, other) = match self.0 {
            1 => ("handle other", 2),
            _ => ("(rename other handle)", 3),
        };
        Ok((name.to_string() == "(app h)").then(|| {
            Source::scheme(
                Identity::new("served:app/h"),
                format!(
                    "(define-library (app h) (import (scheme base)) (export {exports})
                       (begin (define (handle) 1) (define (other) {other})))"
                ),
            )
        }))
    }
}

/// A program refused because a library it imports is loaded already,
/// compiled differently, leaves the host's names for that library's
/// exports as they were.
#[test]
fn a_refused_load_keeps_the_names_of_what_is_loaded() {
    let isolate = Isolate::<DeferredHeadered>::new(&HeapConfig::default());
    let load = |version| {
        let program = pollster::block_on(compile_program(
            "(import (scheme base) (app h))",
            &Identity::new("versions"),
            &Versions(version),
        ))
        .unwrap_or_else(|e| panic!("{}", e.message));
        isolate.with(|cx| {
            cx.install_primitives()?;
            vali_compiler::load(cx, program).map(|_| ())
        })
    };
    load(1).unwrap();
    let error = load(2).unwrap_err();
    assert!(
        error.to_string().contains("compiled differently"),
        "{error}"
    );
    for (name, value) in [("handle", 1), ("other", 2)] {
        let f = isolate.function::<(), i64>(&["app", "h"], name).unwrap();
        assert_eq!(block_on(f.call(())).unwrap(), value, "{name}");
    }
}

/// A `SchemeFn` converts its arguments and result, so a host makes no
/// handles; its arity is checked when it is made.
#[test]
fn a_scheme_fn_converts_its_arguments_and_result() {
    let (isolate, _) = served();
    let add = isolate
        .function::<(i64, i64), i64>(&["app", "handlers"], "add")
        .unwrap();
    assert_eq!(block_on(add.call((40, 2))).unwrap(), 42);
    let greet = isolate
        .function::<(String,), String>(&["app", "handlers"], "greet")
        .unwrap();
    assert_eq!(
        block_on(greet.call(("vali".to_owned(),))).unwrap(),
        "hello, vali"
    );
    let total = isolate
        .function::<(Vec<i64>,), i64>(&["app", "handlers"], "total")
        .unwrap();
    assert_eq!(block_on(total.call((vec![1, 2, 3, 4],))).unwrap(), 10);
    let answer = isolate
        .function::<(), u8>(&["app", "handlers"], "answer")
        .unwrap();
    assert_eq!(block_on(answer.call(())).unwrap(), 42);
    // Called for what it does: any result will do.
    let ignored = isolate
        .function::<(), ()>(&["app", "handlers"], "answer")
        .unwrap();
    block_on(ignored.call(())).unwrap();
    let variadic = isolate
        .function::<(i64, bool, char), i64>(&["app", "handlers"], "variadic")
        .unwrap();
    assert_eq!(block_on(variadic.call((1, true, 'x'))).unwrap(), 3);

    let wrong = isolate.function::<(i64,), i64>(&["app", "handlers"], "add");
    assert_eq!(
        wrong.unwrap_err().to_string(),
        "add does not take 1 argument"
    );
    let mistyped = isolate
        .function::<(String,), i64>(&["app", "handlers"], "greet")
        .unwrap();
    match block_on(mistyped.call(("vali".to_owned(),))) {
        Err(Stopped::Failed(e)) => assert_eq!(
            e.to_string(),
            "the result: expected an exact integer that fits in i64, got \"hello, vali\""
        ),
        other => panic!("{other:?}"),
    }
}

/// A typed call handed back out of fuel stays typed when it is resumed.
#[test]
fn a_typed_call_resumes_typed() {
    let (isolate, _) = served();
    let spin = isolate
        .function::<(i64,), i64>(&["app", "handlers"], "spin")
        .unwrap();
    let mut call = spin.call_with((5000,), with_fuel(1000));
    let mut handed = 0;
    let n: i64 = loop {
        match block_on(call) {
            Ok(n) => break n,
            Err(Stopped::OutOfFuel(back)) => {
                handed += 1;
                call = back;
                call.add_fuel(1000);
            }
            Err(Stopped::Failed(e)) => panic!("{e}"),
        }
    };
    assert_eq!(n, 5000);
    // About 5,002 units: a pause past each 1,000.
    assert_eq!(handed, 5);
}

/// A library `eval` loads is named too, once loaded.
#[test]
fn a_library_eval_loads_is_named() {
    let (isolate, id) = served();
    assert!(isolate.callable_named(&["app", "later"], "later").is_err());
    let load_later = procedure(&isolate, id, "load-later");
    block_on(load_later.call([])).unwrap();
    let later = isolate
        .function::<(), String>(&["app", "later"], "later")
        .unwrap();
    // A symbol is not a string: the conversion says so.
    let error = Error::from(block_on(later.call(())).unwrap_err());
    assert!(error.to_string().contains("got later"), "{error}");
}
