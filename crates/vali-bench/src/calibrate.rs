//! `vali-bench calibrate`: measures what the cost table's block sizes
//! should be (ADR 0026 #8), so a unit of fuel takes about as long in a
//! primitive as in Scheme code.
//!
//! A unit's time is the median, over the benchmarks run metered, of their
//! time over the fuel they use. A primitive's time per element, byte or
//! limb is the difference between calls on a large input and a small one,
//! over the difference in size, in a metered isolate, so it includes
//! working out the cost. Against the fuel the larger input is charged
//! more, that gives how long each unit charged takes, over a unit's time:
//! 1 when the table is calibrated, more when the primitive is charged too
//! little, less when too much.

use std::hint::black_box;
use std::time::Instant;

use vali_compiler::Identity;
use vali_runtime::{Cx, DeferredHeadered, Handle, HeapConfig, ModuleId};

use crate::{NoLibraries, compile, discover};

type S = DeferredHeadered;

/// Runs `b` metered: nanoseconds per unit of fuel, fastest of `runs`.
fn unit_time(b: &crate::Benchmark, runs: usize) -> Result<f64, String> {
    let mut best = f64::INFINITY;
    for _ in 0..runs {
        let program = compile(b)?;
        let mut cx = Cx::<S>::new(&HeapConfig {
            metered: true,
            ..Default::default()
        });
        let failed = |e: vali_runtime::Error| format!("{}: {e}", b.name);
        cx.install_primitives().map_err(failed)?;
        let id = vali_compiler::load(&mut cx, program).map_err(failed)?;
        let before = cx.fuel_used().unwrap_or(0);
        let start = Instant::now();
        cx.run(id).map_err(failed)?;
        let elapsed = start.elapsed().as_nanos() as f64;
        let used = cx.fuel_used().unwrap_or(0) - before;
        best = best.min(elapsed / used.max(1) as f64);
    }
    Ok(best)
}

/// The inputs: each helper makes an input of size `n`.
const PROGRAM: &str = r#"(import (scheme base) (scheme char) (scheme write))
(define (a-list n) (make-list n 1))
(define (a-vector n) (make-vector n 1))
(define (a-string n) (make-string n #\a))
(define (a-bytevector n) (make-bytevector n 1))
;; About `n` limbs: 7^23 is just over 2^64.
(define (a-bignum n) (+ 1 (expt 7 (* 23 n))))
;; About half as many, prime to it: a divisor, and a gcd that takes steps.
(define (a-half-bignum n) (+ 2 (expt 3 (* 20 n))))
(define (a-number-string n) (number->string (a-bignum n)))
(define (a-count n) n)
;; The exponent that makes 7^k about `n` limbs.
(define (a-power n) (* 23 n))
(define (a-tree n) (if (<= n 1) (list 1) (let ((half (quotient n 2))) (cons (a-tree half) (a-tree (- n half))))))
(define (write-it x) (write x (open-output-string)))
"#;

/// How a primitive's work grows.
#[derive(Clone, Copy, PartialEq)]
enum Growth {
    Elements,
    Bytes,
    Limbs,
    /// With the square of the limbs.
    Squared,
    /// With the square of the result's limbs.
    Result,
}

impl Growth {
    fn name(self) -> &'static str {
        match self {
            Growth::Elements => "elements",
            Growth::Bytes => "bytes",
            Growth::Limbs => "limbs",
            Growth::Squared => "limbs squared",
            Growth::Result => "result squared",
        }
    }
}

/// A primitive to measure: its name, how it grows, the helper that makes
/// its main input, and how its arguments are made from that input.
struct Case {
    primitive: &'static str,
    growth: Growth,
    input: &'static str,
    /// From the input and another of the same size, made separately so
    /// the two are not `eq?`.
    args: fn(&Handle, &Handle) -> Vec<Handle>,
    /// The sizes to measure at, small and large.
    sizes: (u64, u64),
}

fn one(x: &Handle, _: &Handle) -> Vec<Handle> {
    vec![x.clone()]
}

fn two(x: &Handle, y: &Handle) -> Vec<Handle> {
    vec![x.clone(), y.clone()]
}

fn fill(x: &Handle, _: &Handle) -> Vec<Handle> {
    vec![x.clone(), Handle::fixnum(0).unwrap()]
}

fn seven(x: &Handle, _: &Handle) -> Vec<Handle> {
    vec![Handle::fixnum(7).unwrap(), x.clone()]
}

fn missing(x: &Handle, _: &Handle) -> Vec<Handle> {
    vec![Handle::fixnum(2).unwrap(), x.clone()]
}

fn cases() -> Vec<Case> {
    let list = (16, 4096);
    let bytes = (64, 65536);
    let limbs = (4, 512);
    let squared = (4, 128);
    vec![
        Case {
            primitive: "%string-ci-hash",
            growth: Growth::Bytes,
            input: "a-string",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "string-foldcase",
            growth: Growth::Bytes,
            input: "a-string",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "string-ci=?",
            growth: Growth::Bytes,
            input: "a-string",
            args: two,
            sizes: bytes,
        },
        Case {
            primitive: "make-vector",
            growth: Growth::Elements,
            input: "a-count",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "vector-fill!",
            growth: Growth::Elements,
            input: "a-vector",
            args: fill,
            sizes: list,
        },
        Case {
            primitive: "append",
            growth: Growth::Elements,
            input: "a-list",
            args: two,
            sizes: list,
        },
        Case {
            primitive: "make-string",
            growth: Growth::Bytes,
            input: "a-count",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "make-bytevector",
            growth: Growth::Bytes,
            input: "a-count",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "string->symbol",
            growth: Growth::Bytes,
            input: "a-string",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "%equal-hash",
            growth: Growth::Elements,
            input: "a-tree",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "equal?",
            growth: Growth::Elements,
            input: "a-tree",
            args: two,
            sizes: list,
        },
        Case {
            primitive: "write-it",
            growth: Growth::Elements,
            input: "a-list",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "expt",
            growth: Growth::Result,
            input: "a-power",
            args: seven,
            sizes: (4, 256),
        },
        Case {
            primitive: "length",
            growth: Growth::Elements,
            input: "a-list",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "reverse",
            growth: Growth::Elements,
            input: "a-list",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "memq",
            growth: Growth::Elements,
            input: "a-list",
            args: missing,
            sizes: list,
        },
        Case {
            primitive: "list->vector",
            growth: Growth::Elements,
            input: "a-list",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "equal?",
            growth: Growth::Elements,
            input: "a-list",
            args: two,
            sizes: list,
        },
        Case {
            primitive: "vector->list",
            growth: Growth::Elements,
            input: "a-vector",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "string-upcase",
            growth: Growth::Bytes,
            input: "a-string",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "string=?",
            growth: Growth::Bytes,
            input: "a-string",
            args: two,
            sizes: bytes,
        },
        Case {
            primitive: "string-append",
            growth: Growth::Bytes,
            input: "a-string",
            args: two,
            sizes: bytes,
        },
        Case {
            primitive: "string->list",
            growth: Growth::Elements,
            input: "a-string",
            args: one,
            sizes: list,
        },
        Case {
            primitive: "string->utf8",
            growth: Growth::Bytes,
            input: "a-string",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "%string-hash",
            growth: Growth::Bytes,
            input: "a-string",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "bytevector-copy",
            growth: Growth::Bytes,
            input: "a-bytevector",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "utf8->string",
            growth: Growth::Bytes,
            input: "a-bytevector",
            args: one,
            sizes: bytes,
        },
        Case {
            primitive: "string->number",
            growth: Growth::Bytes,
            input: "a-number-string",
            args: one,
            sizes: (2, 64),
        },
        Case {
            primitive: "+",
            growth: Growth::Limbs,
            input: "a-bignum",
            args: two,
            sizes: limbs,
        },
        Case {
            primitive: "=",
            growth: Growth::Limbs,
            input: "a-bignum",
            args: two,
            sizes: limbs,
        },
        Case {
            primitive: "bitwise-and",
            growth: Growth::Limbs,
            input: "a-bignum",
            args: two,
            sizes: limbs,
        },
        Case {
            primitive: "*",
            growth: Growth::Squared,
            input: "a-bignum",
            args: two,
            sizes: squared,
        },
        Case {
            primitive: "quotient",
            growth: Growth::Squared,
            input: "a-bignum",
            args: two,
            sizes: squared,
        },
        Case {
            primitive: "number->string",
            growth: Growth::Squared,
            input: "a-bignum",
            args: one,
            sizes: squared,
        },
        Case {
            primitive: "gcd",
            growth: Growth::Squared,
            input: "a-bignum",
            args: two,
            sizes: squared,
        },
    ]
}

/// Nanoseconds a call of `procedure` with `args` takes, fastest of several
/// batches.
fn call_time(cx: &mut Cx<S>, procedure: &Handle, args: &[Handle]) -> Result<f64, String> {
    // Enough calls a batch to take about a millisecond.
    let start = Instant::now();
    cx.call(procedure, args).map_err(|e| e.to_string())?;
    let once = start.elapsed().as_nanos().max(1) as f64;
    let calls = ((1_000_000.0 / once) as usize).clamp(3, 100_000);
    let mut best = f64::INFINITY;
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..calls {
            black_box(cx.call(procedure, args).map_err(|e| e.to_string())?);
        }
        best = best.min(start.elapsed().as_nanos() as f64 / calls as f64);
        cx.collect_garbage();
    }
    Ok(best)
}

/// The size of the input `cx` made: what the cost counts.
fn size(primitive: &str, growth: Growth, n: u64, input: &str) -> f64 {
    let n = n as f64;
    // The limbs of the operands: two of `n`, or `n` and about `n / 2`.
    let limbs = match primitive {
        "number->string" => n,
        "quotient" | "gcd" => 1.5 * n,
        _ => 2.0 * n,
    };
    match (growth, input) {
        (Growth::Limbs, _) => limbs,
        (Growth::Squared, _) => limbs * limbs,
        (Growth::Result, _) => n * n,
        // A number's decimal digits: about 19.3 a limb.
        (_, "a-number-string") => 19.3 * n,
        _ => n,
    }
}

pub(crate) fn calibrate(args: &[String]) -> Result<(), String> {
    let runs = 5;
    let benchmarks = discover(&[])?;
    let mut units = Vec::new();
    for b in &benchmarks {
        let t = unit_time(b, runs)?;
        println!("{:<18} {t:>7.2} ns a unit", b.name);
        units.push(t);
    }
    units.sort_by(f64::total_cmp);
    let unit = units[units.len() / 2];
    println!("median             {unit:>7.2} ns a unit\n");

    let program = pollster::block_on(vali_compiler::compile_program(
        PROGRAM,
        &Identity::new("calibrate"),
        &NoLibraries,
    ))
    .map_err(|e| e.to_string())?;
    let mut cx = Cx::<S>::new(&HeapConfig {
        metered: true,
        ..Default::default()
    });
    cx.install_primitives().map_err(|e| e.to_string())?;
    let id: ModuleId = vali_compiler::load(&mut cx, program).map_err(|e| e.to_string())?;
    cx.run(id).map_err(|e| e.to_string())?;
    let global = |cx: &mut Cx<S>, name: &str| -> Result<Handle, String> {
        // A primitive, or a helper of the program here.
        match cx.primitive(name) {
            Some(p) => Ok(p),
            None => cx
                .variable(id, name)
                .ok_or_else(|| format!("{name}: not bound")),
        }
    };
    println!(
        "{:<16} {:<14} {:>10} {:>10} {:>12}",
        "primitive", "grows with", "ns each", "units more", "ns/unit÷unit"
    );
    let only: Vec<&String> = args.iter().collect();
    for case in cases() {
        if !only.is_empty() && !only.iter().any(|o| o.as_str() == case.primitive) {
            continue;
        }
        let procedure = global(&mut cx, case.primitive)?;
        let make = cx.variable(id, case.input).ok_or("no input helper")?;
        let (mut times, mut fuel) = ([0.0; 2], [0u64; 2]);
        for (i, n) in [case.sizes.0, case.sizes.1].into_iter().enumerate() {
            let input = cx
                .call(&make, &[Handle::fixnum(n as i64).unwrap()])
                .map_err(|e| e.to_string())?;
            let second = match case.primitive {
                "quotient" | "gcd" => "a-half-bignum",
                _ => case.input,
            };
            let second = cx.variable(id, second).ok_or("no input helper")?;
            let other = cx
                .call(&second, &[Handle::fixnum(n as i64).unwrap()])
                .map_err(|e| e.to_string())?;
            let args = (case.args)(&input, &other);
            times[i] = call_time(&mut cx, &procedure, &args)?;
            let before = cx.fuel_used().unwrap_or(0);
            cx.call(&procedure, &args).map_err(|e| e.to_string())?;
            fuel[i] = cx.fuel_used().unwrap_or(0) - before;
        }
        let (small, large) = (
            size(case.primitive, case.growth, case.sizes.0, case.input),
            size(case.primitive, case.growth, case.sizes.1, case.input),
        );
        let each = ((times[1] - times[0]) / (large - small)).max(1e-6);
        // How long each unit the larger input costs more takes, against
        // a unit of Scheme code: 1 is calibrated, more is undercharged.
        let more = fuel[1].saturating_sub(fuel[0]);
        let ratio = (times[1] - times[0]) / more.max(1) as f64 / unit;
        println!(
            "{:<16} {:<14} {:>10.4} {:>10} {:>12.2}",
            case.primitive,
            case.growth.name(),
            each,
            more,
            ratio
        );
    }
    Ok(())
}
