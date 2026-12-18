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
const COPIED: u64 = 128;
/// Bytevector bytes moved as they are per unit: `bytevector-copy`.
const MOVED: u64 = 512;
/// Bytes hashed or parsed per unit: `string-hash`, `string->number`.
const HASHED: u64 = 16;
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
    "string-ref",
    "string-set!",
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
    "exp",
    "log",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "make-rectangular",
    "make-polar",
    "real-part",
    "imag-part",
    "magnitude",
    "angle",
    "first-set-bit",
    "bit-set?",
    "copy-bit",
    "bit-field",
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
        "list-tail" | "list-ref" => |_, args, _| per(count(args[1]), WALKED),
        // Making a list.
        "reverse" | "%values->list" => |cx, args, cap| per(cx.list_length(args[0], cap), MADE),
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
        "make-vector" => |_, args, _| per(count(args[0]), FILLED),
        "vector-fill!" => |cx, args, _| per(cx.sequence_length(args[0]), FILLED),
        "make-string" => |_, args, _| per(count(args[0]), WRITTEN),
        "make-bytevector" => |_, args, _| per(count(args[0]), MOVED),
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
            let nodes = cx.structure_size(args[0], cap / EQUAL_NODE + 1);
            nodes.saturating_mul(EQUAL_NODE)
        },
        "%write-to" => |cx, args, cap| {
            let nodes = cx.structure_size(args[0], cap / WRITE_NODE + 1);
            nodes.saturating_mul(WRITE_NODE)
        },
        // Hashing stops after a few nodes; a string's are its bytes.
        "%equal-hash" => |cx, args, _| {
            if args[0].tag() == Tag::String {
                per(cx.sequence_length(args[0]), HASHED)
            } else {
                cx.structure_size(args[0], crate::hashing::NODE_BUDGET as u64) / (WALKED / 2)
            }
        },
        "eqv?" | "%eqv-hash" | "%number-hash" => |cx, args, _| cx.limbs(args[0]) / LIMBS,
        // Bignums: linear in the limbs.
        "+" | "-" | "=" | "<" | "<=" | ">" | ">=" | "abs" | "min" | "max" | "numerator"
        | "denominator" | "exact" | "inexact" | "exact->inexact" | "inexact->exact" | "floor"
        | "ceiling" | "truncate" | "round" | "bitwise-and" | "bitwise-ior" | "bitwise-xor"
        | "bitwise-not" | "bit-count" | "integer-length" => {
            |cx, args, _| cx.all_limbs(args) / LIMBS
        }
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
        // By the limbs of the result, which squaring makes.
        "expt" => |cx, args, _| {
            let bits = match args[0].as_fixnum() {
                Some(n) => u64::from(64 - n.unsigned_abs().leading_zeros()),
                None => cx.limbs(args[0]).saturating_mul(64),
            };
            squared(bits.saturating_mul(count(args[1]) as u64) / 64, DIVIDED)
        },
        "arithmetic-shift" => |cx, args, _| {
            let shift = args[1].as_fixnum().unwrap_or(0).max(0) as u64;
            (cx.limbs(args[0]) + shift / 64) / LIMBS
        },
        _ => return None,
    })
}

/// What `n` things cost at `block` to the unit.
fn per(n: usize, block: u64) -> u64 {
    n as u64 / block
}

/// What `limbs` cost when the work grows with their square, at `block`
/// squared limbs to the unit.
fn squared(limbs: u64, block: u64) -> u64 {
    limbs.saturating_mul(limbs) / block
}

/// A count or index argument, or 0 if it is not one: the call then fails
/// without doing the work.
fn count(v: Value) -> usize {
    v.as_fixnum().map_or(0, |n| n.max(0) as usize)
}

impl<S: Strategy> Cx<S> {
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

    /// A bignum's limbs, an exact rational's both parts', or 1.
    pub(crate) fn limbs(&self, v: Value) -> u64 {
        // SAFETY: as above.
        unsafe {
            if self.is_other(v, TypeCode::Bignum) {
                get(v, Self::LAYOUT.length(TypeCode::Bignum))
            } else if self.is_other(v, TypeCode::Ratnum) {
                let part = |i| Value::from_raw(get(v, Self::LAYOUT.field(TypeCode::Ratnum, i)));
                self.limbs(part(0)) + self.limbs(part(1))
            } else {
                1
            }
        }
    }

    /// The limbs of all of `args`.
    fn all_limbs(&self, args: &[Value]) -> u64 {
        args.iter().map(|&a| self.limbs(a)).sum()
    }

    /// How many nodes `v` has, up to `bound` and [`STRUCTURE_BOUND`]: its
    /// pairs, immutable pairs and vector elements, and a node for each
    /// [`COPIED`] bytes of a string or bytevector, so a long string costs
    /// as copying it would.
    pub(crate) fn structure_size(&self, v: Value, bound: u64) -> u64 {
        let bound = bound.min(STRUCTURE_BOUND);
        let (mut n, mut work) = (0u64, vec![v]);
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
                }
            }
        }
        n.min(bound)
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
