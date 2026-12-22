//! What a call into Rust costs in fuel (ADR 0026 #8).
//!
//! A call into Rust, a primitive's or a bridge's, costs the base unit,
//! one, as a function entry does. A primitive whose work grows with its
//! input costs more, in proportion. The charge is computed from the
//! arguments before the call, so a run that cannot afford it pauses
//! before the call starts, never inside it.
//!
//! The block sizes below are calibrated so a unit takes about as long in
//! a primitive as in Scheme code: about 20 ns on the machine measured,
//! the median over the benchmarks of their time over their fuel.
//! `vali-bench calibrate` measures both, and what each size should be.
//! Making a pair or a list element takes as long as a unit; walking one,
//! an eighth. Copying a string's bytes runs about a hundred to the unit,
//! moving a bytevector's several hundred, hashing or parsing a few dozen,
//! folding case eight.
//! Bignum arithmetic is linear in the limbs for adding and comparing, and
//! the square of them for multiplying, dividing, `gcd` and printing,
//! each at its own rate.
//!
//! A port reader's cost is not known before it reads, so it is charged
//! after, for the bytes it consumed, and `read` for those it parsed too:
//! a run that could not afford it pauses at its next check.
//!
//! A count no object could have, larger than the heap's limit allows or
//! than [`MAX_OBJECT_BYTES`], costs nothing more: the call refuses it
//! without doing the work, as a condition a handler can catch. So does a
//! bignum result past `vali_num`'s [`MAX_BITS`](vali_num::bitwise::MAX_BITS).
//!
//! Every primitive is in this table or in [`CONSTANT`], and a test fails
//! for one in neither, so a new primitive gets a decision. A cost is an
//! estimate: walking a list or a structure for its cost stops at a cycle
//! of a list, once the charge passes what the run can afford, and at
//! [`STRUCTURE_BOUND`] nodes, so a cyclic structure costs no more than
//! that.

use vali_abi::{Tag, TypeCode};

use crate::cx::{Cx, get};
use crate::strategy::Strategy;
use crate::value::Value;

/// What a call costs beyond the base unit, from its arguments: `cap` is
/// what the run can still afford, past which the exact cost does not
/// matter, so walking a list may stop there.
pub(crate) type CostFn<S> = fn(&Cx<S>, &[Value], u64) -> u64;

/// List elements walked per unit: `length`, `memq`.
pub(crate) const WALKED: u64 = 8;
/// List elements compared with `equal?` per unit: `member`, `assoc`.
const COMPARED: u64 = 2;
/// Pairs made per unit: `reverse`, `append`, `vector->list`.
const MADE: u64 = 1;
/// Elements spread from a list into a vector, a string or the stack per
/// unit: `list->vector`, `apply`.
const SPREAD: u64 = 4;
/// Vector or bytevector elements written per unit: `make-vector`.
const FILLED: u64 = 16;
/// Characters written per unit: `make-string`.
const WRITTEN: u64 = 64;
/// String bytes read, converted or copied per unit: `string-append`.
pub(crate) const COPIED: u64 = 128;
/// Bytevector bytes moved as they are per unit: `bytevector-copy`.
pub(crate) const MOVED: u64 = 512;
/// Bytes hashed or parsed per unit: `string-hash`, `string->number`.
pub(crate) const HASHED: u64 = 16;
/// Bytes of a string that is not all ASCII scanned for a character's
/// place per unit: `string-ref`, `string-set!`.
const SCANNED: u64 = 32;
/// The most bytes one object may take with no heap limit: more than a
/// 64-bit process can address, so no request past it could succeed.
pub const MAX_OBJECT_BYTES: u64 = 1 << 47;
/// Bytes folded to one case per unit: `string-foldcase`, `string-ci=?`.
const FOLDED: u64 = 8;
/// Units per node of a structure `equal?` compares.
const EQUAL_NODE: u64 = 2;
/// Units per node of a structure written.
const WRITE_NODE: u64 = 3;
/// The most nodes of a structure walked for its cost.
pub(crate) const STRUCTURE_BOUND: u64 = 1 << 22;
/// Bignum limbs added, compared or masked per unit.
const LIMBS: u64 = 16;
/// Squared limbs per unit: multiplying.
const MULTIPLIED: u64 = 256;
/// Squared limbs per unit: dividing, and `expt` by its result's limbs.
const DIVIDED: u64 = 128;
/// Squared limbs per unit: `gcd`, `lcm`, exact division and square roots.
const REDUCED: u64 = 32;
/// Squared limbs per unit: `number->string`.
const PRINTED: u64 = 16;

/// The primitives that cost only the base unit: their work does not grow
/// with their arguments.
#[cfg(test)]
pub(crate) const CONSTANT: &[&str] = &[
    // Pairs, vectors and records, one element at a time.
    "cons",
    "car",
    "cdr",
    "null?",
    "pair?",
    "ipair",
    "icar",
    "icdr",
    "ipair?",
    "not",
    "eq?",
    "set-car!",
    "set-cdr!",
    "vector-ref",
    "vector-set!",
    "vector-length",
    "%check-mutable-vector",
    "boolean?",
    "procedure?",
    "vector?",
    "symbol=?",
    "%make-record-type",
    "%record-field-index",
    "%record-constructor-indices",
    "%make-record",
    "%record?",
    "%record-ref",
    "%record-set!",
    // Conditions and the console.
    "error",
    "%raise",
    "error-object?",
    "file-error?",
    "read-error?",
    "%raise-file-error",
    "%raise-read-error",
    "error-object-message",
    "error-object-irritants",
    "%console-input",
    "%console-output",
    "%console-error",
    "eof-object",
    "eof-object?",
    "features",
    // `%read` reads one datum from a port it already holds: what reading
    // costs is left to the ports' own charges.
    "%read",
    // Strings and characters, one at a time.
    "string?",
    "string-length",
    "symbol?",
    "symbol->string",
    "keyword?",
    "keyword->string",
    "char?",
    "char->integer",
    "integer->char",
    "char=?",
    "char<?",
    "char-ci=?",
    "char-ci<?",
    "char-ci>?",
    "char-ci<=?",
    "char-ci>=?",
    "char-upcase",
    "char-downcase",
    "char-foldcase",
    "char-alphabetic?",
    "char-numeric?",
    "char-whitespace?",
    "char-upper-case?",
    "char-lower-case?",
    "digit-value",
    "bytevector?",
    "bytevector-length",
    "bytevector-u8-ref",
    "bytevector-u8-set!",
    "%symbol-hash",
    "%eq-hash",
    // Number predicates and accessors that look at a header or a sign.
    "number?",
    "complex?",
    "real?",
    "rational?",
    "integer?",
    "exact-integer?",
    "exact?",
    "inexact?",
    "zero?",
    "positive?",
    "negative?",
    "odd?",
    "even?",
    "nan?",
    "infinite?",
    "finite?",
    "real-part",
    "imag-part",
    "angle",
    // The dynamic state and tasks.
    "%winders",
    "%set-winders!",
    "%handlers",
    "%set-handlers!",
    "%parameterization",
    "%set-parameterization!",
    "%set-raise-handler!",
    "%exit",
    "%become-future-task!",
    "%check-continuation-task",
    "%continuation-here?",
    "%outer-continuation?",
    "%escape-with",
    "%base-winders",
    "%catch-reachable?",
    "%set-exit-handler!",
    // Fixnums and flonums fit a word.
    "fixnum?",
    "fx=?",
    "fx<?",
    "fx>?",
    "fx<=?",
    "fx>=?",
    "fxzero?",
    "fxpositive?",
    "fxnegative?",
    "fxodd?",
    "fxeven?",
    "fxmax",
    "fxmin",
    "fx+",
    "fx-",
    "fxneg",
    "fx*",
    "fxquotient",
    "fxremainder",
    "fxabs",
    "fxsquare",
    "fxsqrt",
    "fx+/carry",
    "fx-/carry",
    "fx*/carry",
    "fxnot",
    "fxand",
    "fxior",
    "fxxor",
    "fxarithmetic-shift",
    "fxarithmetic-shift-left",
    "fxarithmetic-shift-right",
    "fxbit-count",
    "fxlength",
    "fxif",
    "fxbit-set?",
    "fxcopy-bit",
    "fxfirst-set-bit",
    "fxbit-field",
    "fxbit-field-rotate",
    "fxbit-field-reverse",
    "flonum?",
    "fl=?",
    "fl<?",
    "fl>?",
    "fl<=?",
    "fl>=?",
    "flunordered?",
    "flinteger?",
    "flzero?",
    "flpositive?",
    "flnegative?",
    "flodd?",
    "fleven?",
    "flfinite?",
    "flinfinite?",
    "flnan?",
    "flnormalized?",
    "fldenormalized?",
    "flmax",
    "flmin",
    "fl+",
    "fl*",
    "fl+*",
    "fl-",
    "fl/",
    "flabs",
    "flabsdiff",
    "flposdiff",
    "flsgn",
    "flnumerator",
    "fldenominator",
    "flfloor",
    "flceiling",
    "flround",
    "fltruncate",
    "flexp",
    "flexp2",
    "flexp-1",
    "flsquare",
    "flsqrt",
    "flcbrt",
    "flhypot",
    "flexpt",
    "fllog",
    "fllog1+",
    "fllog2",
    "fllog10",
    "flsin",
    "flcos",
    "fltan",
    "flasin",
    "flacos",
    "flatan",
    "flsinh",
    "flcosh",
    "fltanh",
    "flasinh",
    "flacosh",
    "flatanh",
    "flquotient",
    "flremainder",
    "flremquo",
    "flgamma",
    "flloggamma",
    "flfirst-bessel",
    "flsecond-bessel",
    "flerf",
    "flerfc",
    "fladjacent",
    "flcopysign",
    "make-flonum",
    "flinteger-fraction",
    "flexponent",
    "flinteger-exponent",
    "flnormalized-fraction-exponent",
    "flsign-bit",
];

/// The cost of the primitive `name`, if it is not [`CONSTANT`].
pub(crate) fn primitive<S: Strategy>(name: &str) -> Option<CostFn<S>> {
    Some(match name {
        // As many elements as arguments.
        "list" => |_, args, _| per(args.len(), MADE),
        "vector" | "values" | "string" | "bytevector" => |_, args, _| per(args.len(), FILLED),
        // Walking a list.
        "length" | "list?" | "%check-acyclic" => {
            |cx, args, cap| per(cx.list_length(args[0], cap), WALKED)
        }
        "memq" | "memv" | "assq" | "assv" => {
            |cx, args, cap| per(cx.list_length(args[1], cap), WALKED)
        }
        "member" | "assoc" => |cx, args, cap| per(cx.list_length(args[1], cap), COMPARED),
        "list-tail" | "list-ref" => {
            |cx, args, cap| per(cx.pairs_to(args[0], count(args[1]), cap), WALKED)
        }
        // Making a list.
        "reverse" | "%reverse-own" | "%values->list" => {
            |cx, args, cap| per(cx.list_length(args[0], cap), MADE)
        }
        "vector->list" | "string->list" => |cx, args, _| per(cx.sequence_length(args[0]), MADE),
        // Copying every list but the last.
        "append" => |cx, args, cap| {
            let n = args.len().saturating_sub(1);
            per(
                args[..n].iter().map(|&a| cx.list_length(a, cap)).sum(),
                MADE,
            )
        },
        // Spreading a list.
        "list->vector" | "list->string" => {
            |cx, args, cap| per(cx.list_length(args[0], cap), SPREAD)
        }
        "apply" => |cx, args, cap| per(cx.list_length(args[args.len() - 1], cap), SPREAD),
        // Filling.
        "make-vector" => |cx, args, _| per(cx.fitting(args[0], 8), FILLED),
        "vector-fill!" => |cx, args, _| per(cx.sequence_length(args[0]), FILLED),
        "make-string" => |cx, args, _| {
            let width = match fill(args) {
                None => 1,
                Some(v) => match v.as_character() {
                    Some(c) => c.len_utf8() as u64,
                    None => return 0,
                },
            };
            per(cx.fitting(args[0], width), WRITTEN)
        },
        "make-bytevector" => |cx, args, _| {
            let byte = |v: Value| v.as_fixnum().is_some_and(|n| (0..256).contains(&n));
            if fill(args).is_some_and(|v| !byte(v)) {
                return 0;
            }
            per(cx.fitting(args[0], 1), MOVED)
        },
        // A string's bytes.
        "string-fill!" | "string-upcase" | "string-downcase" | "string->utf8" | "utf8->string"
        | "string->symbol" | "string->keyword" | "substring" => {
            |cx, args, _| per(cx.sequence_length(args[0]), COPIED)
        }
        // Comparing bytes runs as moving them.
        "string=?" | "string<?" => {
            |cx, args, _| per(args.iter().map(|&a| cx.sequence_length(a)).sum(), MOVED)
        }
        "string-append" => {
            |cx, args, _| per(args.iter().map(|&a| cx.sequence_length(a)).sum(), COPIED)
        }
        // Folding case.
        "string-foldcase" | "%string-ci-hash" => {
            |cx, args, _| per(cx.sequence_length(args[0]), FOLDED)
        }
        "string-ci=?" | "string-ci<?" | "string-ci>?" | "string-ci<=?" | "string-ci>=?" => {
            |cx, args, _| per(args.iter().map(|&a| cx.sequence_length(a)).sum(), FOLDED)
        }
        "string-copy!" => |cx, args, _| per(cx.sequence_length(args[2]), COPIED),
        // Finding a character: at once in an all-ASCII string, by a scan
        // otherwise.
        "string-ref" => |cx, args, _| per(cx.scanned(args[0], args[1]), SCANNED),
        // And a new character of another width copies the rest.
        "string-set!" => |cx, args, _| {
            let scan = per(cx.scanned(args[0], args[1]), SCANNED);
            let ascii =
                cx.all_ascii(args[0]) && args[2].as_character().is_some_and(|c| c.is_ascii());
            if ascii {
                scan
            } else {
                scan + per(cx.sequence_length(args[0]), COPIED)
            }
        },
        "%string-hash" | "string->number" => |cx, args, _| per(cx.sequence_length(args[0]), HASHED),
        // A bytevector's bytes.
        "bytevector-copy" => |cx, args, _| per(cx.sequence_length(args[0]), MOVED),
        "bytevector-append" => {
            |cx, args, _| per(args.iter().map(|&a| cx.sequence_length(a)).sum(), MOVED)
        }
        "bytevector-copy!" => |cx, args, _| per(cx.sequence_length(args[2]), MOVED),
        // A whole structure.
        "equal?" => |cx, args, cap| {
            // The same object is equal at once, cycles or not.
            if crate::primitives::eqv_values(cx, args[0], args[1]) {
                return 0;
            }
            let (nodes, numbers) =
                cx.structure_size(args[0], cap / EQUAL_NODE + 1, |limbs| limbs / LIMBS);
            nodes.saturating_mul(EQUAL_NODE).saturating_add(numbers)
        },
        "%write-to" => |cx, args, cap| {
            let (nodes, numbers) = cx.structure_size(args[0], cap / WRITE_NODE + 1, |limbs| {
                squared(limbs, PRINTED)
            });
            nodes.saturating_mul(WRITE_NODE).saturating_add(numbers)
        },
        // Hashing stops after a few nodes; a string's are its bytes.
        "%equal-hash" => |cx, args, _| {
            if args[0].tag() == Tag::String {
                per(cx.sequence_length(args[0]), HASHED)
            } else {
                let budget = crate::hashing::NODE_BUDGET as u64;
                let (nodes, numbers) = cx.structure_size(args[0], budget, |limbs| limbs / LIMBS);
                nodes / (WALKED / 2) + numbers
            }
        },
        "eqv?" | "%eqv-hash" | "%number-hash" => |cx, args, _| cx.limbs(args[0]) / LIMBS,
        // Bignums: linear in the limbs.
        "+" | "-" | "=" | "<" | "<=" | ">" | ">=" | "abs" | "min" | "max" | "numerator"
        | "denominator" | "exact" | "inexact" | "exact->inexact" | "inexact->exact" | "floor"
        | "ceiling" | "truncate" | "round" | "bitwise-and" | "bitwise-ior" | "bitwise-xor"
        | "bitwise-not" | "bit-count" | "integer-length" | "first-set-bit" | "bit-set?"
        | "copy-bit" | "bit-field" | "magnitude" => |cx, args, _| cx.all_limbs(args) / LIMBS,
        // A bignum converted to a flonum first.
        "exp" | "log" | "sin" | "cos" | "tan" | "asin" | "acos" | "atan" | "make-rectangular"
        | "make-polar" => |cx, args, _| cx.all_limbs(args) / LIMBS,
        // Quadratic in the limbs.
        "*" => |cx, args, _| squared(cx.all_limbs(args), MULTIPLIED),
        "quotient" | "remainder" | "modulo" | "floor-quotient" | "floor-remainder" | "floor/"
        | "truncate-quotient" | "truncate-remainder" | "truncate/" => {
            |cx, args, _| squared(cx.all_limbs(args), DIVIDED)
        }
        "/" | "gcd" | "lcm" | "exact-integer-sqrt" | "sqrt" => {
            |cx, args, _| squared(cx.all_limbs(args), REDUCED)
        }
        "number->string" => |cx, args, _| squared(cx.limbs(args[0]), PRINTED),
        // By the limbs of the result, which squaring makes, if it is
        // exact: an exact base to an exact integer power.
        "expt" => |cx, args, _| {
            let exact = args[0].as_fixnum().is_some()
                || [TypeCode::Bignum, TypeCode::Ratnum, TypeCode::ExactComplex]
                    .into_iter()
                    .any(|t| cx.is_other(args[0], t));
            if !exact {
                return cx.all_limbs(args) / LIMBS;
            }
            // A negative power's result is as big, below the line.
            let Some(k) = args[1].as_fixnum().map(i64::unsigned_abs) else {
                // A flonum's work, or for 1/2 a square root.
                return squared(cx.limbs(args[0]), REDUCED);
            };
            let bits = match args[0].as_fixnum() {
                Some(n) => u64::from(64 - n.unsigned_abs().leading_zeros()),
                None => cx.limbs(args[0]).saturating_mul(64),
            };
            // A base of 0 or ±1 makes a result as small.
            if bits <= 1 {
                return 0;
            }
            // `expt` refuses k(b - 1) > 2·MAX_BITS, where b is the bits of
            // the base squared, 2·bits or one fewer: this refuses no call
            // it runs, so one that runs is never free.
            if k.saturating_mul(2 * bits - 2) > 2 * vali_num::bitwise::MAX_BITS {
                return 0;
            }
            squared(bits.saturating_mul(k) / 64, DIVIDED)
        },
        "arithmetic-shift" => |cx, args, _| {
            let shift = args[1].as_fixnum().unwrap_or(0).max(0) as u64;
            if shift > vali_num::bitwise::MAX_BITS {
                return 0;
            }
            (cx.limbs(args[0]) + shift / 64) / LIMBS
        },
        _ => return None,
    })
}

/// What `n` things cost at `block` to the unit.
pub(crate) fn per(n: usize, block: u64) -> u64 {
    n as u64 / block
}

/// What `limbs` cost when the work grows with their square, at `block`
/// squared limbs to the unit.
fn squared(limbs: u64, block: u64) -> u64 {
    limbs.saturating_mul(limbs) / block
}

/// The fill given to `make-string` or `make-bytevector`, if one is.
fn fill(args: &[Value]) -> Option<Value> {
    args.get(1).copied().filter(|&v| v != Value::DEFAULT)
}

/// A count or index argument, or 0 if it is not one: the call then fails
/// without doing the work.
fn count(v: Value) -> usize {
    v.as_fixnum().map_or(0, |n| n.max(0) as usize)
}

impl<S: Strategy> Cx<S> {
    /// The most bytes one object may take: the heap's limit, or with
    /// none, [`MAX_OBJECT_BYTES`].
    pub(crate) fn max_object_bytes(&self) -> u64 {
        self.config()
            .max_bytes
            .map_or(MAX_OBJECT_BYTES, |max| (max as u64).min(MAX_OBJECT_BYTES))
    }

    /// The count `v` asks for, of things `each` bytes long, or 0 if no
    /// object could hold that many: the call then refuses it.
    fn fitting(&self, v: Value, each: u64) -> usize {
        let n = count(v);
        if (n as u64).saturating_mul(each) > self.max_object_bytes() {
            0
        } else {
            n
        }
    }

    /// An error, which a handler can catch, unless `n` things `each` bytes
    /// long fit in one object: `who` asked for more than any could hold.
    pub(crate) fn check_fits(&self, who: &str, n: usize, each: u64) -> Result<(), crate::Error> {
        if (n as u64).saturating_mul(each) > self.max_object_bytes() {
            return Err(crate::Error::scheme(format!(
                "{who}: {n} elements do not fit in the heap"
            )));
        }
        Ok(())
    }

    /// Charges `fuel` a call measured as it ran, once it has, in a
    /// metered isolate: a run that could not afford it pauses at its next
    /// check.
    pub(crate) fn charge_after(&mut self, fuel: u64) {
        if self.limits.metered {
            self.fuel_used = self.fuel_used.saturating_add(fuel);
        }
    }

    /// Charges what the Rust object `v`, a `T`, measured during the method
    /// call that just returned ([`RustObject::take_fuel`]).
    ///
    /// [`RustObject::take_fuel`]: crate::RustObject::take_fuel
    pub(crate) fn charge_object_fuel(&mut self, v: Value) {
        if !self.limits.metered {
            return;
        }
        let fuel = Self::rust_object_index(v)
            .and_then(|i| self.objects.entry_mut(i))
            .map_or(0, |entry| entry.value.take_measured_fuel());
        self.charge_after(fuel);
    }

    /// How many pairs the list `v` has, stopping at a cycle and once that
    /// many would cost more than `cap` at the most a list is walked to
    /// the unit.
    pub(crate) fn list_length(&self, v: Value, cap: u64) -> usize {
        let bound = cap.saturating_add(1).saturating_mul(WALKED);
        let (mut slow, mut fast, mut n) = (v, v, 0u64);
        // SAFETY: arguments are valid values, and a pair's cdr is one.
        unsafe {
            while fast.is_pair() && n < bound {
                fast = self.cdr(fast);
                n += 1;
                if n % 2 == 0 {
                    slow = self.cdr(slow);
                    if slow == fast {
                        break;
                    }
                }
            }
        }
        n as usize
    }

    /// How many pairs finding index `k` of the list `v` walks: no more
    /// than the list has, or `k` if it is circular. Stops as
    /// [`Self::list_length`] does once that would cost more than `cap`.
    fn pairs_to(&self, v: Value, k: usize, cap: u64) -> usize {
        let bound = cap.saturating_add(1).saturating_mul(WALKED).min(k as u64);
        let (mut slow, mut fast, mut n) = (v, v, 0u64);
        // SAFETY: arguments are valid values, and a pair's cdr is one.
        unsafe {
            while fast.is_pair() && n < bound {
                fast = self.cdr(fast);
                n += 1;
                if n % 2 == 0 {
                    slow = self.cdr(slow);
                    if slow == fast {
                        // Circular, so the call walks all the way to `k`.
                        return k;
                    }
                }
            }
        }
        n as usize
    }

    /// The length of a vector, a string's bytes or a bytevector, or 0 for
    /// anything else.
    pub(crate) fn sequence_length(&self, v: Value) -> usize {
        // SAFETY: arguments are valid values; each is read as the type its
        // header says.
        unsafe {
            if self.is_other(v, TypeCode::Vector) {
                self.vector_length(v)
            } else if v.tag() == Tag::String {
                self.string_str(v).len()
            } else if self.is_other(v, TypeCode::Bytevector) {
                self.bytevector_bytes(v).len()
            } else {
                0
            }
        }
    }

    /// A bignum's limbs, an exact rational's both parts', an exact complex
    /// number's both, two small ones counting as one, or 1.
    pub(crate) fn limbs(&self, v: Value) -> u64 {
        // SAFETY: as above.
        unsafe {
            if self.is_other(v, TypeCode::Bignum) {
                get(v, Self::LAYOUT.length(TypeCode::Bignum))
            } else if self.is_other(v, TypeCode::Ratnum) {
                let part = |i| Value::from_raw(get(v, Self::LAYOUT.field(TypeCode::Ratnum, i)));
                self.limbs(part(0)) + self.limbs(part(1))
            } else if self.is_other(v, TypeCode::ExactComplex) {
                let t = TypeCode::ExactComplex;
                let part = |i| Value::from_raw(get(v, Self::LAYOUT.field(t, i)));
                self.limbs(part(0)) + self.limbs(part(1)) - 1
            } else {
                1
            }
        }
    }

    /// Whether `v` is a string known to be all ASCII, whose characters
    /// are found at once.
    fn all_ascii(&self, v: Value) -> bool {
        // SAFETY: arguments are valid values, read as strings only when
        // tagged so.
        v.tag() == Tag::String
            && unsafe { self.header_flags(v, TypeCode::String) } & vali_abi::data::ASCII != 0
    }

    /// About how many bytes of the string `v` are scanned to find its
    /// character `index`: none in an all-ASCII string, otherwise its
    /// share of the bytes, as far into the characters as `index` is.
    fn scanned(&self, v: Value, index: Value) -> usize {
        if v.tag() != Tag::String || self.all_ascii(v) {
            return 0;
        }
        // SAFETY: a live string.
        let chars = unsafe { self.string_length(v) }.max(1);
        let bytes = self.sequence_length(v);
        let i = count(index).min(chars);
        (bytes as u128 * i as u128 / chars as u128) as usize
    }

    /// The limbs of all of `args`.
    fn all_limbs(&self, args: &[Value]) -> u64 {
        args.iter().map(|&a| self.limbs(a)).sum()
    }

    /// How many nodes `v` has, up to `bound` and [`STRUCTURE_BOUND`]: its
    /// pairs, immutable pairs and vector elements, and a node for each
    /// [`COPIED`] bytes of a string or bytevector, so a long string costs
    /// as copying it would. And what `number` charges for the limbs of each
    /// number among them, which no bound cuts short.
    fn structure_size(&self, v: Value, bound: u64, number: fn(u64) -> u64) -> (u64, u64) {
        let bound = bound.min(STRUCTURE_BOUND);
        let (mut n, mut numbers, mut work) = (0u64, 0u64, vec![v]);
        // SAFETY: arguments are valid values, and so is every value they
        // reach; each is read as the type its tag or header says.
        unsafe {
            while let Some(v) = work.pop() {
                if n >= bound {
                    break;
                }
                if v.is_pair() {
                    n += 1;
                    work.push(self.cdr(v));
                    work.push(self.car(v));
                } else if v.tag() == Tag::String || self.is_other(v, TypeCode::Bytevector) {
                    n += 1 + per(self.sequence_length(v), COPIED);
                } else if self.is_other(v, TypeCode::Vector) {
                    let len = self.vector_length(v);
                    n += 1 + len as u64;
                    let room = bound.saturating_sub(n) as usize;
                    for i in 0..len.min(room) {
                        let element = self.vector_ref(v, i);
                        if element.is_pointer() {
                            work.push(element);
                        }
                    }
                } else if self.header_type(v) == Some(TypeCode::Ipair) {
                    n += 1;
                    work.push(self.icdr(v));
                    work.push(self.icar(v));
                } else {
                    // One limb, for anything else, charges nothing.
                    numbers = numbers.saturating_add(number(self.limbs(v)));
                }
            }
        }
        (n.min(bound), numbers)
    }

    /// What calling the Rust procedure `code` with `args` costs, the base
    /// unit included: in full if `full`, else known only up to the fuel
    /// left, past which the call pauses whatever it costs.
    pub(crate) fn rust_call_cost(
        &self,
        code: &crate::code::Code<S>,
        args: &[Value],
        full: bool,
    ) -> u64 {
        let cap = if full {
            u64::MAX
        } else {
            self.fuel_limit.saturating_sub(self.fuel_used)
        };
        let extra = match code.kind() {
            crate::code::Kind::Native(_) => code.cost.map_or(0, |cost| cost(self, args, cap)),
            crate::code::Kind::Bridge(f) => f.cost(self, args),
            _ => 0,
        };
        extra.saturating_add(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HeapConfig, NoCollection};

    /// Every primitive has a cost, or is listed as costing the base unit,
    /// not both: a new one gets a decision.
    #[test]
    fn every_primitive_has_a_cost_or_is_constant() {
        let mut cx = Cx::<NoCollection>::new(&HeapConfig::default());
        cx.install_primitives().unwrap();
        let mut missing = Vec::new();
        let mut both = Vec::new();
        let names = cx
            .natives
            .iter()
            .filter(|c| matches!(c.kind(), crate::code::Kind::Native(_)))
            .map(|c| c.name.to_string());
        for name in names {
            let costed = primitive::<NoCollection>(&name).is_some();
            let constant = CONSTANT.contains(&&*name);
            if !costed && !constant {
                missing.push(name);
            } else if costed && constant {
                both.push(name);
            }
        }
        assert!(missing.is_empty(), "no cost for {missing:?}");
        assert!(both.is_empty(), "a cost and constant: {both:?}");
    }
}
