//! What calls into Rust cost in fuel (ADR 0026 #8): the base unit, more in
//! proportion for a primitive whose work grows with its input, what a
//! bridge declares, and a pause before a call the run cannot afford.

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::{
    Cx, DeferredHeadered, DeferredSideCounts, Error, Handle, HeapConfig, ModuleId, NativeLibrary,
    NoCollection, PreciseHeadered, PreciseSideCounts, Run, Strategy,
};

fn library() -> NativeLibrary {
    NativeLibrary::new(&["test", "costs"])
        .function("plain", |n: i64| n)
        .function("priced", |n: i64| n)
        .cost(500)
        .function("by-length", |s: String| s.len())
        .cost_with(|args| args.length(0).unwrap_or(0) as u64 / 10)
}

/// Serves `(test costs)` as a native library.
struct Libraries;

impl Loader for Libraries {
    fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test costs)").then(|| {
            Source::native(
                Identity::new("native:test/costs"),
                std::sync::Arc::new(library()),
            )
        }))
    }
}

const PROGRAM: &str = r#"(import (scheme base) (scheme char) (scheme read) (srfi 151) (test costs))
(define (make n acc) (if (= n 0) acc (make (- n 1) (cons n acc))))
(define big (make 8000 '()))
(define (len xs) (length xs))
(define (upcase s) (string-upcase s))
(define (tree n) (if (<= n 1) (list n) (cons (tree (quotient n 2)) (tree (- n (quotient n 2))))))
(define (same? a b) (equal? a b))
(define (cycle) (let ((c (list 1 2 3))) (set-cdr! (cddr c) c) c))
(define (len+1 xs) (+ 1 (length xs)))
;; The list only the paused frames hold: a tail call, and an ordinary one.
(define (fresh-tail n) (length (make n '())))
(define (fresh-call n) (+ 1 (length (make n '()))))
;; Each called through a variable, which `set!` keeps from being inlined,
;; then a function entry after it: where a run that overspent would pause.
(define tail-ref fresh-tail)
(define call-ref fresh-call)
(set! tail-ref tail-ref)
(set! call-ref call-ref)
(define (then-tail n) (let ((r (tail-ref n))) (make 2 '()) r))
(define (then-call n) (let ((r (call-ref n))) (make 2 '()) r))
(define (plain-call) (plain 1))
(define (priced-call) (priced 1))
(define (by-length-call s) (by-length s))
(define (read-all s) (read (open-input-string s)))
(define (read-bad s) (guard (e (#t (quote bad))) (read (open-input-string s))))
(define (line-of s) (read-line (open-input-string s)))
(define (copy s) (string-copy s))
(define (vector-of n) (guard (e ((error-object? e) (error-object-message e))) (make-vector n)))
(define (bytes-of n) (guard (e ((error-object? e) (error-object-message e))) (make-bytevector n)))
(define (string-of n) (guard (e ((error-object? e) (error-object-message e))) (make-string n)))
(define (power b k) (guard (e (#t (quote refused))) (expt b k)))
(define (shift n k) (guard (e (#t (quote refused))) (arithmetic-shift n k)))
"#;

fn program<S: Strategy>() -> (Cx<S>, ModuleId) {
    let program = compile_program(PROGRAM, &Identity::new("costs"), &Libraries)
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

/// The fuel a call of `name` with `args` uses.
fn cost<S: Strategy>(cx: &mut Cx<S>, id: ModuleId, name: &str, args: &[Handle]) -> u64 {
    let procedure = cx.variable(id, name).unwrap();
    let before = cx.fuel_used().unwrap();
    cx.call(&procedure, args).unwrap();
    cx.fuel_used().unwrap() - before
}

#[test]
fn a_primitive_costs_in_proportion_to_its_input() {
    let (mut cx, id) = program::<NoCollection>();
    let big = cx.variable(id, "big").unwrap();
    let short = cost(&mut cx, id, "len", &[Handle::empty_list()]);
    let long = cost(&mut cx, id, "len", &[big]);
    // 8000 elements, at 8 a unit.
    assert_eq!(long - short, 1000);
    let text = cx.string(&"x".repeat(6400)).unwrap();
    let empty = cx.string("").unwrap();
    let short = cost(&mut cx, id, "upcase", &[empty]);
    let long = cost(&mut cx, id, "upcase", &[text]);
    // 6400 bytes, at 128 a unit.
    assert_eq!(long - short, 50);
}

#[test]
fn a_bridge_costs_what_it_declares() {
    let (mut cx, id) = program::<NoCollection>();
    let plain = cost(&mut cx, id, "plain-call", &[]);
    let priced = cost(&mut cx, id, "priced-call", &[]);
    assert_eq!(priced - plain, 500);
    let text = cx.string(&"x".repeat(1000)).unwrap();
    let empty = cx.string("").unwrap();
    let short = cost(&mut cx, id, "by-length-call", &[empty]);
    let long = cost(&mut cx, id, "by-length-call", &[text]);
    assert_eq!(long - short, 100);
}

/// A call the limit cannot cover ends the run before it starts: the fuel
/// used stays within the limit, not past it by the call's cost.
#[test]
fn an_unaffordable_call_stops_before_it_runs() {
    let (mut cx, id) = program::<NoCollection>();
    let big = cx.variable(id, "big").unwrap();
    for name in ["len", "len+1"] {
        let procedure = cx.variable(id, name).unwrap();
        cx.set_fuel_limit(Some(cx.fuel_used().unwrap() + 50))
            .unwrap();
        let Err(Error::OutOfFuel { used }) = cx.call(&procedure, std::slice::from_ref(&big)) else {
            panic!("{name}: ran out of no fuel");
        };
        assert!(used <= 50, "{name}: used {used}");
        cx.set_fuel_limit(None).unwrap();
    }
}

/// Resumes `run`, which started when the fuel counter stood at `start`,
/// with `step` units of fuel at a time, collecting and allocating between,
/// until it returns. Gives what it returned, written, how many times it
/// paused, and the fuel it used, not counting what ran between.
fn finish<S: Strategy>(
    cx: &mut Cx<S>,
    id: ModuleId,
    mut run: Run,
    mut start: u64,
    step: u64,
) -> (String, usize, u64) {
    let make = cx.variable(id, "make").unwrap();
    let (mut pauses, mut used) = (0, 0);
    loop {
        used += cx.fuel_used().unwrap() - start;
        match run {
            Run::Returned(value) => return (cx.write_string(&value).unwrap(), pauses, used),
            Run::Paused(paused) => {
                pauses += 1;
                cx.set_fuel_limit(None).unwrap();
                cx.collect_garbage();
                cx.call(&make, &[int(100), Handle::empty_list()]).unwrap();
                cx.collect_garbage();
                start = cx.fuel_used().unwrap();
                cx.set_fuel_limit(Some(start + step)).unwrap();
                run = cx.resume(paused).unwrap();
            }
        }
    }
}

/// A run pauses before a call it cannot afford, and makes it as it
/// resumes, even one that costs more than each step allows, and in full:
/// the run uses as much fuel as it does unpaused. The arguments, which
/// only the paused frame holds, survive collections.
fn paused_before<S: Strategy>() {
    let (mut cx, id) = program::<S>();
    for (name, expected) in [("then-tail", "4000"), ("then-call", "4001")] {
        let unpaused = cost(&mut cx, id, name, &[int(4000)]);
        let procedure = cx.variable(id, name).unwrap();
        // 50 a step: it pauses before `length`, which costs 500, and
        // makes the call as it resumes.
        let start = cx.fuel_used().unwrap();
        cx.set_fuel_limit(Some(start + 50)).unwrap();
        let run = cx.start(&procedure, &[int(4000)]).unwrap();
        let (result, pauses, used) = finish(&mut cx, id, run, start, 50);
        assert_eq!(result, expected, "{}: {name}", S::NAME);
        assert!(pauses > 1, "{}: {name}: {pauses} pauses", S::NAME);
        assert_eq!(used, unpaused, "{}: {name}", S::NAME);
        assert_eq!(cx.paused_runs(), 0, "{}", S::NAME);
        cx.set_fuel_limit(None).unwrap();
    }
}

#[test]
fn a_run_pauses_before_an_unaffordable_call() {
    paused_before::<NoCollection>();
    paused_before::<DeferredHeadered>();
    paused_before::<DeferredSideCounts>();
    paused_before::<PreciseHeadered>();
    paused_before::<PreciseSideCounts>();
}

/// `equal?` costs by every node it may compare, nested ones too, and
/// nothing more for one object compared with itself, even a cycle.
#[test]
fn equal_costs_by_the_whole_structure() {
    let (mut cx, id) = program::<NoCollection>();
    let tree = cx.variable(id, "tree").unwrap();
    let mut trees = Vec::new();
    for n in [1, 1, 1000, 1000] {
        trees.push(cx.call(&tree, &[int(n)]).unwrap());
    }
    let small = cost(&mut cx, id, "same?", &[trees[0].clone(), trees[1].clone()]);
    let large = cost(&mut cx, id, "same?", &[trees[2].clone(), trees[3].clone()]);
    // A tree of 1000 leaves, each a list of one, has 1999 pairs, at 2
    // units each.
    assert!(large - small > 3900, "{small} then {large}");
    let cycle = cx.variable(id, "cycle").unwrap();
    let cycle = cx.call(&cycle, &[]).unwrap();
    let itself = cost(&mut cx, id, "same?", &[cycle.clone(), cycle]);
    assert_eq!(itself, cost(&mut cx, id, "same?", &[int(1), int(1)]));
}

/// A reader is charged for what it read, after it read, as a string
/// copy of as much is; `read` for parsing it too, all of it if it fails.
#[test]
fn a_reader_costs_what_it_read() {
    let (mut cx, id) = program::<NoCollection>();
    let text = format!("({})", "1 ".repeat(100_000));
    let string = cx.string(&text).unwrap();
    let copied = cost(&mut cx, id, "copy", std::slice::from_ref(&string));
    let read = cost(&mut cx, id, "read-all", std::slice::from_ref(&string));
    let line = cost(&mut cx, id, "line-of", std::slice::from_ref(&string));
    assert!(read > 2 * copied, "read {read}, copy {copied}");
    assert!(line >= copied / 2, "read-line {line}, copy {copied}");
    let bad = cx.string(&format!("({}", "1 ".repeat(100_000))).unwrap();
    let failed = cost(&mut cx, id, "read-bad", &[bad]);
    assert!(failed > 2 * copied, "failed read {failed}, copy {copied}");
}

/// A size no object could have is refused as a condition a handler
/// catches, before the work, and costs no more than a small one.
#[test]
fn a_size_no_object_could_have_is_refused_cheaply() {
    let (mut cx, id) = program::<NoCollection>();
    let huge = int(1_000_000_000_000_000);
    for name in ["vector-of", "bytes-of", "string-of"] {
        let procedure = cx.variable(id, name).unwrap();
        let before = cx.fuel_used().unwrap();
        let message = cx.call(&procedure, std::slice::from_ref(&huge)).unwrap();
        let spent = cx.fuel_used().unwrap() - before;
        let message = cx.write_string(&message).unwrap();
        assert!(message.contains("do not fit"), "{name}: {message}");
        assert!(spent < 100, "{name}: {spent}");
    }
    let small = cost(&mut cx, id, "power", &[int(3), int(10)]);
    let refused = cost(&mut cx, id, "power", &[int(3), int(1_000_000_000_000_000)]);
    assert!(refused <= small + 50, "expt: {refused}");
    let refused = cost(&mut cx, id, "shift", &[int(1), int(1_000_000_000_000_000)]);
    assert!(refused < 100, "arithmetic-shift: {refused}");
}

/// Within the heap's limit, a size past it is refused the same way.
#[test]
fn a_size_past_the_heap_limit_is_refused() {
    let program = compile_program(PROGRAM, &Identity::new("costs"), &Libraries)
        .unwrap_or_else(|e| panic!("{}", e.message));
    let mut cx = Cx::<DeferredHeadered>::new(&HeapConfig {
        metered: true,
        max_bytes: Some(64 << 20),
        ..Default::default()
    });
    cx.install_primitives().unwrap();
    let id = vali_compiler::load(&mut cx, program).unwrap();
    cx.run(id).unwrap();
    let message = {
        let procedure = cx.variable(id, "vector-of").unwrap();
        let value = cx.call(&procedure, &[int(100 << 20)]).unwrap();
        cx.write_string(&value).unwrap()
    };
    assert!(message.contains("do not fit"), "{message}");
}
