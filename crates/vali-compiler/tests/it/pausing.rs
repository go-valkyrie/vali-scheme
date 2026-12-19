//! Pausing a run when its fuel runs out, and resuming it (ADR 0026 #19 to
//! #23): the frames, the dynamic state and the values they hold stay as
//! they were, under every memory strategy, while other runs come and go.

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::{
    Cx, DeferredHeadered, DeferredSideCounts, Error, Handle, HeapConfig, NoCollection,
    PreciseHeadered, PreciseSideCounts, Run, Strategy,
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
(define (deep n) (if (= n 0) 0 (+ 1 (deep (- n 1)))))
(define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
(define p (make-parameter 'outside))
(define (dynamic)
  (parameterize ((p 'inside))
    (guard (e ((symbol? e) (list e (p))))
      (spin 1000)
      (raise 'raised))))
"#;

/// An isolate with `PROGRAM` loaded and run, and a procedure of it.
fn program<S: Strategy>() -> (Cx<S>, vali_runtime::ModuleId) {
    let program = pollster::block_on(compile_program(
        PROGRAM,
        &Identity::new("pausing"),
        &NoLibraries,
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let mut cx = Cx::<S>::new(&HeapConfig {
        metered: true,
        ..Default::default()
    });
    cx.install_primitives().unwrap();
    let id = vali_compiler::load(&mut cx, program).unwrap();
    cx.run(id).unwrap();
    (cx, id)
}

fn int(n: i64) -> Handle {
    Handle::fixnum(n).unwrap()
}

/// Starts `name` with `args`, allowed `step` units of fuel at a time.
fn start<S: Strategy>(
    cx: &mut Cx<S>,
    id: vali_runtime::ModuleId,
    name: &str,
    args: &[Handle],
    step: u64,
) -> Run {
    let procedure = cx.variable(id, name).unwrap();
    cx.set_fuel_limit(Some(cx.fuel_used().unwrap() + step))
        .unwrap();
    cx.start(&procedure, args).unwrap()
}

/// Resumes `run`, `step` units of fuel at a time, until it returns, calling
/// `between` at each pause with no fuel limit. Returns what it returned,
/// written, and how many times it paused.
fn finish<S: Strategy>(
    cx: &mut Cx<S>,
    mut run: Run,
    step: u64,
    mut between: impl FnMut(&mut Cx<S>),
) -> (String, usize) {
    let mut pauses = 0;
    loop {
        match run {
            Run::Returned(value) => return (cx.write_string(&value).unwrap(), pauses),
            Run::Paused(paused) => {
                pauses += 1;
                cx.set_fuel_limit(None).unwrap();
                between(cx);
                cx.set_fuel_limit(Some(cx.fuel_used().unwrap() + step))
                    .unwrap();
                run = cx.resume(paused).unwrap();
            }
        }
    }
}

macro_rules! under_every_strategy {
    ($f:ident) => {{
        $f::<NoCollection>();
        $f::<DeferredHeadered>();
        $f::<DeferredSideCounts>();
        $f::<PreciseHeadered>();
        $f::<PreciseSideCounts>();
    }};
}

/// A list only the paused frames hold survives collections and other runs
/// that allocate while the run waits.
fn values_survive<S: Strategy>() {
    let (mut cx, id) = program::<S>();
    let make = cx.variable(id, "make").unwrap();
    let run = start(&mut cx, id, "work", &[int(2000)], 100);
    let (result, pauses) = finish(&mut cx, run, 100, |cx| {
        cx.collect_garbage();
        for _ in 0..3 {
            cx.call(&make, &[int(500), Handle::empty_list()]).unwrap();
        }
        cx.collect_garbage();
    });
    assert_eq!(result, "2001000", "{}", S::NAME);
    assert!(pauses > 20, "{}: {pauses} pauses", S::NAME);
    assert_eq!(cx.paused_runs(), 0, "{}", S::NAME);
}

#[test]
fn values_survive_a_pause() {
    under_every_strategy!(values_survive);
}

/// A deep stack, over many segments, pauses and resumes whole, while
/// another run uses the stack.
fn deep_stacks<S: Strategy>() {
    let (mut cx, id) = program::<S>();
    let deep = cx.variable(id, "deep").unwrap();
    let run = start(&mut cx, id, "deep", &[int(50_000)], 997);
    let (result, pauses) = finish(&mut cx, run, 997, |cx| {
        let other = cx.call(&deep, &[int(10_000)]).unwrap();
        assert_eq!(other.as_fixnum(), Some(10_000));
    });
    assert_eq!(result, "50000", "{}", S::NAME);
    assert!(pauses >= 50, "{}: {pauses} pauses", S::NAME);
}

#[test]
fn deep_stacks_pause_whole() {
    under_every_strategy!(deep_stacks);
}

/// The parameterization and the handlers in effect stay across a pause.
fn dynamic_state<S: Strategy>() {
    let (mut cx, id) = program::<S>();
    let run = start(&mut cx, id, "dynamic", &[], 50);
    let (result, pauses) = finish(&mut cx, run, 50, |_| {});
    assert_eq!(result, "(raised inside)", "{}", S::NAME);
    assert!(pauses > 10, "{}: {pauses} pauses", S::NAME);
}

#[test]
fn dynamic_state_survives_a_pause() {
    under_every_strategy!(dynamic_state);
}

/// Runs paused at once each keep their own stack, and resume in any order.
fn interleaved<S: Strategy>() {
    let (mut cx, id) = program::<S>();
    let Run::Paused(a) = start(&mut cx, id, "work", &[int(300)], 100) else {
        panic!("{}: expected a pause", S::NAME);
    };
    let Run::Paused(b) = start(&mut cx, id, "dynamic", &[], 100) else {
        panic!("{}: expected a pause", S::NAME);
    };
    assert_eq!(cx.paused_runs(), 2);
    cx.set_fuel_limit(None).unwrap();
    let b = cx.resume(b).unwrap();
    let (b, _) = finish(&mut cx, b, 100, |_| {});
    let a = cx.resume(a).unwrap();
    let (a, _) = finish(&mut cx, a, 100, |_| {});
    assert_eq!(
        (a.as_str(), b.as_str()),
        ("45150", "(raised inside)"),
        "{}",
        S::NAME
    );
    assert_eq!(cx.paused_runs(), 0);
}

#[test]
fn paused_runs_interleave() {
    under_every_strategy!(interleaved);
}

/// Dropping a paused run discards it: the isolate tears it down at its
/// next entry, and stays usable.
fn discarded<S: Strategy>() {
    let (mut cx, id) = program::<S>();
    let Run::Paused(paused) = start(&mut cx, id, "work", &[int(1000)], 100) else {
        panic!("{}: expected a pause", S::NAME);
    };
    drop(paused);
    assert_eq!(cx.paused_runs(), 1, "{}", S::NAME);
    cx.set_fuel_limit(None).unwrap();
    let work = cx.variable(id, "work").unwrap();
    let result = cx.call(&work, &[int(10)]).unwrap();
    assert_eq!(result.as_fixnum(), Some(55), "{}", S::NAME);
    assert_eq!(cx.paused_runs(), 0, "{}", S::NAME);
}

#[test]
fn dropping_a_paused_run_discards_it() {
    under_every_strategy!(discarded);
}

/// A host call that cannot be resumed still ends out of fuel, leaving no
/// paused run.
#[test]
fn calls_still_run_out_of_fuel() {
    let (mut cx, id) = program::<PreciseHeadered>();
    let work = cx.variable(id, "work").unwrap();
    cx.set_fuel_limit(Some(cx.fuel_used().unwrap() + 100))
        .unwrap();
    assert_eq!(
        cx.call(&work, &[int(1000)]).err(),
        Some(Error::OutOfFuel { used: 101 })
    );
    assert_eq!(cx.paused_runs(), 0);
    cx.set_fuel_limit(None).unwrap();
    assert_eq!(cx.call(&work, &[int(10)]).unwrap().as_fixnum(), Some(55));
}

/// A paused run is resumed only in its own isolate.
#[test]
fn a_paused_run_belongs_to_its_isolate() {
    let (mut cx, id) = program::<NoCollection>();
    let (mut other, _) = program::<NoCollection>();
    let Run::Paused(paused) = start(&mut cx, id, "work", &[int(1000)], 100) else {
        panic!("expected a pause");
    };
    assert!(other.resume(paused).is_err());
}

/// A run resumes wherever it paused: with every step from 1 up, the
/// pauses fall at each entry and backward jump of `guard`, `parameterize`
/// and `raise`, including after a continuation captured its entry frame.
fn every_pause_point<S: Strategy>() {
    for step in 1..=60 {
        let (mut cx, id) = program::<S>();
        let run = start(&mut cx, id, "dynamic", &[], step);
        let (result, _) = finish(&mut cx, run, step, |cx| cx.collect_garbage());
        assert_eq!(
            result,
            "(raised inside)",
            "{} with steps of {step}",
            S::NAME
        );
    }
}

#[test]
fn a_run_resumes_wherever_it_paused() {
    under_every_strategy!(every_pause_point);
}
