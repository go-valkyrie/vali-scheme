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
    fn load(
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
    let program = compile_program(PROGRAM, &Identity::new("calls"), &NoLibraries)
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
