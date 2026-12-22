//! Rust bridges (ADR 0016): Rust functions and methods exposed to Scheme.
//!
//! A [`NativeLibrary`] is built from ordinary Rust functions. Each
//! parameter converts from a Scheme value through [`Param`], usually by
//! way of [`FromScheme`], and the result back through [`IntoScheme`]; a
//! function's arity follows from its signature. A method's receiver,
//! `&T` or `&mut T` for a [`RustObject`] type `T`, is borrowed from the
//! isolate's table for the call only, checked against other borrows.
//!
//! Bridges see the isolate through [`Context`], the object-safe view of its
//! [`Cx`], so a native library works with any memory strategy.
//!
//! [`RustObject`]: crate::RustObject

use std::any::TypeId;
use std::fmt;
use std::marker::PhantomData;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::Arc;

use vali_bytecode::Arity;
use vali_num::Number;

pub use crate::answer::{Answer, Resume};
pub use crate::task::{Deferred, Deliver};

use crate::RustObject;
use crate::call::{CallContext, DriveRef};
use crate::cx::Cx;
use crate::handle::{Error, Handle};
use crate::runtime::RuntimeId;
use crate::rust_objects::{Borrow, ErasedObject};
use crate::strategy::Strategy;
use crate::value::Value;

/// An isolate's context as a bridge's conversions see it: a [`Cx`] with its
/// strategy erased. Object-safe, so one native library serves isolates of
/// every memory strategy.
///
/// The methods taking a [`Value`] are `unsafe`: the value must be one the
/// bridge was called with, or one these methods made during the call.
pub trait Context {
    /// The number `v` is, if it is one.
    ///
    /// # Safety
    ///
    /// `v` must be a valid value.
    unsafe fn number(&self, v: Value) -> Option<Number>;
    /// `n` as a value.
    fn number_value(&mut self, n: &Number) -> Result<Value, Error>;
    /// The text of `v`, if it is a string.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn string(&self, v: Value) -> Option<String>;
    /// A new string.
    fn string_value(&mut self, s: &str) -> Result<Value, Error>;
    /// The bytes of `v`, if it is a bytevector.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn bytes(&self, v: Value) -> Option<Vec<u8>>;
    /// A new bytevector.
    fn bytes_value(&mut self, bytes: &[u8]) -> Result<Value, Error>;
    /// The elements of `v`, if it is a proper list.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn list(&self, v: Value) -> Option<Vec<Value>>;
    /// A new list of `items`.
    ///
    /// # Safety
    ///
    /// `items` must be valid values.
    unsafe fn list_value(&mut self, items: &[Value]) -> Result<Value, Error>;
    /// The elements of `v`, if it is a vector.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn vector(&self, v: Value) -> Option<Vec<Value>>;
    /// A new vector of `items`.
    ///
    /// # Safety
    ///
    /// As `list_value`.
    unsafe fn vector_value(&mut self, items: &[Value]) -> Result<Value, Error>;
    /// Holds `v` as a handle.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn root(&mut self, v: Value) -> Handle;
    /// The value `h` holds.
    fn handle_value(&self, h: &Handle) -> Result<Value, Error>;
    /// Whether `v` is a Rust object of the type `id`.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn is_object(&self, v: Value, id: TypeId) -> bool;
    /// Moves `value` into the isolate's table, as a new Rust object.
    fn object_value(&mut self, value: Box<dyn ErasedObject>) -> Result<Value, Error>;
    /// Borrows the Rust object `v`, which must be of the type `id`, until
    /// [`Context::release_object`]: an error if it is not one, or if a
    /// conflicting borrow is held.
    ///
    /// # Safety
    ///
    /// As `number`. The pointer is valid until the borrow is released, and
    /// only as `&mut` if `exclusive`.
    unsafe fn borrow_object(
        &mut self,
        v: Value,
        id: TypeId,
        exclusive: bool,
    ) -> Result<NonNull<dyn ErasedObject>, BorrowError>;
    /// Releases a borrow of the Rust object `v`.
    ///
    /// # Safety
    ///
    /// As `number`, with a borrow held.
    unsafe fn release_object(&mut self, v: Value);
    /// `v` as `write` prints it, cut short, for error messages.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn written(&self, v: Value) -> String;
    /// Whether `v`, a procedure, takes `argc` arguments; `None` if it is
    /// not a procedure.
    ///
    /// # Safety
    ///
    /// As `number`.
    unsafe fn procedure_accepts(&self, v: Value, argc: usize) -> Option<bool>;
    /// Defers the bridge's answer to `future`: the run pauses at the call
    /// until it resolves, and its output gives the call's result (ADR 0026
    /// #14). What [`Answer::Later`] and [`Resume`] do; a bridge defers once.
    #[doc(hidden)]
    fn defer(&mut self, future: Deferred);
    /// The call the bridge runs in, if a [`Call`](crate::Call) drives it,
    /// for callbacks nested in the run that called the bridge (ADR 0004
    /// #10).
    #[doc(hidden)]
    fn call_context(&mut self) -> Option<CallContext>;
    /// The call the bridge runs in, for runs of their own, as futures'.
    #[doc(hidden)]
    fn unlinked_call_context(&self) -> Option<CallContext>;
    /// Ends the running task's slice within `fuel`, if it is sooner than
    /// the run's deadline: `false` if the run does not count fuel, so
    /// cannot be preempted before it pauses (ADR 0027 #5).
    #[doc(hidden)]
    fn preempt_within(&mut self, fuel: u64) -> bool;
    /// The isolate the context is in, if it is in one.
    #[doc(hidden)]
    fn drive(&self) -> Option<DriveRef>;
    /// The runtime of the isolate the context is in, if it is in one.
    #[doc(hidden)]
    fn runtime(&self) -> Option<RuntimeId>;
    /// The length of `v`, if it has one: a string's or bytevector's
    /// bytes, a vector's or a list's elements, for [`CostArgs`].
    ///
    /// # Safety
    ///
    /// As `number`.
    #[doc(hidden)]
    unsafe fn length(&self, v: Value) -> Option<usize>;
    /// Charges what the Rust object `v` measured during the method call
    /// that just returned ([`RustObject::take_fuel`]).
    #[doc(hidden)]
    fn charge_object_fuel(&mut self, v: Value);
}

/// Why a Rust object could not be borrowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BorrowError {
    /// The value is not a Rust object of the type asked for.
    WrongType,
    /// A conflicting borrow is held.
    Borrowed,
}

impl<S: Strategy> Context for Cx<S> {
    unsafe fn number(&self, v: Value) -> Option<Number> {
        Cx::number(self, v)
    }

    fn number_value(&mut self, n: &Number) -> Result<Value, Error> {
        Ok(self.number_raw(n)?)
    }

    unsafe fn string(&self, v: Value) -> Option<String> {
        // SAFETY: passed on to the caller.
        (v.tag() == vali_abi::Tag::String).then(|| unsafe { self.string_str(v) }.to_owned())
    }

    fn string_value(&mut self, s: &str) -> Result<Value, Error> {
        Ok(self.string_raw(s, false)?)
    }

    unsafe fn bytes(&self, v: Value) -> Option<Vec<u8>> {
        // SAFETY: passed on to the caller.
        unsafe {
            (self.header_type(v) == Some(vali_abi::TypeCode::Bytevector))
                .then(|| self.bytevector_bytes(v).to_vec())
        }
    }

    fn bytes_value(&mut self, bytes: &[u8]) -> Result<Value, Error> {
        Ok(self.bytevector_raw(bytes)?)
    }

    unsafe fn list(&self, v: Value) -> Option<Vec<Value>> {
        crate::primitives::elements(self, "list", v).ok()
    }

    unsafe fn list_value(&mut self, items: &[Value]) -> Result<Value, Error> {
        let mut list = Value::EMPTY_LIST;
        for &item in items.iter().rev() {
            // SAFETY: passed on to the caller; allocating frees nothing.
            list = unsafe { self.cons_raw(item, list) }?;
        }
        Ok(list)
    }

    unsafe fn vector(&self, v: Value) -> Option<Vec<Value>> {
        // SAFETY: passed on to the caller.
        unsafe {
            (self.header_type(v) == Some(vali_abi::TypeCode::Vector)).then(|| {
                (0..self.vector_length(v))
                    .map(|i| self.vector_ref(v, i))
                    .collect()
            })
        }
    }

    unsafe fn vector_value(&mut self, items: &[Value]) -> Result<Value, Error> {
        // SAFETY: passed on to the caller.
        unsafe {
            let v = self.make_vector_raw(items.len(), Value::UNSPECIFIED)?;
            for (i, &item) in items.iter().enumerate() {
                self.vector_set(v, i, item);
            }
            Ok(v)
        }
    }

    unsafe fn root(&mut self, v: Value) -> Handle {
        // SAFETY: passed on to the caller.
        unsafe { Cx::root(self, v) }
    }

    fn handle_value(&self, h: &Handle) -> Result<Value, Error> {
        self.get(h)
    }

    unsafe fn is_object(&self, v: Value, id: TypeId) -> bool {
        Self::rust_object_index(v)
            .and_then(|i| self.objects.entry(i))
            .is_some_and(|entry| entry.type_id() == id)
    }

    fn object_value(&mut self, value: Box<dyn ErasedObject>) -> Result<Value, Error> {
        Ok(self.object_raw(value)?)
    }

    unsafe fn borrow_object(
        &mut self,
        v: Value,
        id: TypeId,
        exclusive: bool,
    ) -> Result<NonNull<dyn ErasedObject>, BorrowError> {
        let entry = Self::rust_object_index(v)
            .and_then(|i| self.objects.entry_mut(i))
            .filter(|entry| entry.type_id() == id)
            .ok_or(BorrowError::WrongType)?;
        entry.borrow = match (entry.borrow, exclusive) {
            (Borrow::Free, true) => Borrow::Exclusive,
            (Borrow::Free, false) => Borrow::Shared(1),
            (Borrow::Shared(n), false) => Borrow::Shared(n + 1),
            _ => return Err(BorrowError::Borrowed),
        };
        Ok(entry.pointer())
    }

    unsafe fn release_object(&mut self, v: Value) {
        if let Some(entry) = Self::rust_object_index(v).and_then(|i| self.objects.entry_mut(i)) {
            entry.borrow = match entry.borrow {
                Borrow::Shared(n) if n > 1 => Borrow::Shared(n - 1),
                _ => Borrow::Free,
            };
        }
    }

    unsafe fn written(&self, v: Value) -> String {
        Cx::written(self, v)
    }

    unsafe fn procedure_accepts(&self, v: Value, argc: usize) -> Option<bool> {
        // SAFETY: passed on to the caller.
        unsafe { self.procedure_code(v) }
            .ok()
            .map(|code| code.arity.accepts(argc))
    }

    fn defer(&mut self, future: Deferred) {
        if self.deferred.is_some() {
            self.deferred_twice = true;
        }
        self.deferred = Some(future);
    }

    fn preempt_within(&mut self, fuel: u64) -> bool {
        // The run counts if the isolate is metered or it started with a
        // deadline, as `interpret` was chosen.
        if !self.limits.metered && self.run_deadline == u64::MAX {
            return false;
        }
        let deadline = self.fuel_counter().saturating_add(fuel);
        self.set_run_deadline(Some(self.run_deadline.min(deadline)));
        true
    }

    fn unlinked_call_context(&self) -> Option<CallContext> {
        Some(CallContext {
            drive: self.drive.as_ref()?.upgrade()?,
            account: Arc::clone(self.account.as_ref()?),
            task: self.task.works_for,
            link: None,
        })
    }

    fn call_context(&mut self) -> Option<CallContext> {
        let drive = self.drive.as_ref()?.upgrade()?;
        let account = Arc::clone(self.account.as_ref()?);
        // A callback made in this context runs nested in this run, as it
        // is now (ADR 0004 #10).
        let run = Arc::clone(
            self.task
                .closed
                .get_or_insert_with(|| self.parked.new_closed()),
        );
        run.may_be_escaped_to();
        // Only while the run waits on this bridge call: it ends as the call
        // returns or its answer is delivered.
        let outer = Arc::clone(self.task.linked_call.get_or_insert_with(|| {
            Arc::new(crate::task::Outer {
                task: self.task.id,
                call: run.calls(),
                catches: self.task.catches.len(),
                run,
                next: std::sync::Mutex::new(self.task.outer.clone()),
            })
        }));
        let [winders, handlers, parameterization] = self.task.dynamic;
        // SAFETY: the registers hold valid values.
        let dynamic = unsafe {
            [
                self.root(winders),
                self.root(handlers),
                self.root(parameterization),
            ]
        };
        Some(CallContext {
            drive,
            account,
            task: self.task.works_for,
            link: Some(Arc::new(crate::task::Link {
                outer: Some(outer),
                dynamic,
            })),
        })
    }

    fn drive(&self) -> Option<DriveRef> {
        Some(DriveRef(self.drive.as_ref()?.upgrade()?))
    }

    fn runtime(&self) -> Option<RuntimeId> {
        self.runtime
    }

    unsafe fn length(&self, v: Value) -> Option<usize> {
        if v.is_pair() || v == Value::EMPTY_LIST {
            return Some(self.list_length(v, u64::MAX / crate::costs::WALKED));
        }
        let is = |t| self.is_other(v, t);
        (is(vali_abi::TypeCode::Vector)
            || v.tag() == vali_abi::Tag::String
            || is(vali_abi::TypeCode::Bytevector))
        .then(|| self.sequence_length(v))
    }

    fn charge_object_fuel(&mut self, v: Value) {
        Cx::charge_object_fuel(self, v);
    }
}

/// A Rust type a Scheme value converts to.
pub trait FromScheme: Sized {
    /// What the value must be, for errors: "an exact integer".
    const EXPECTED: &'static str;

    /// `v` as this type, or `None` if it is not one.
    ///
    /// # Safety
    ///
    /// `v` must be a value the bridge was called with.
    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self>;

    /// The runtime the type belongs to, if it belongs to one: a
    /// `Callable<R>`'s. A bridge taking one is linked only into isolates on
    /// that runtime.
    #[doc(hidden)]
    fn runtime() -> Option<RuntimeId> {
        None
    }
}

/// A Rust type that converts to a Scheme value.
///
/// # Safety
///
/// `into_scheme` must return a value valid in `cx`'s isolate: an
/// immediate, or an object `cx` made during the call. The VM trusts it.
pub unsafe trait IntoScheme {
    /// This as a Scheme value. An error is raised as a condition.
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error>;
}

/// How a parameter takes its arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamKind {
    /// One argument, which must be given.
    Required,
    /// One argument, which may be left out.
    Optional,
    /// All the remaining arguments.
    Rest,
    /// No argument: what the call gives, such as its
    /// [`CallContext`] or a [`Resume`].
    Context,
}

/// A parameter of a bridge: one argument converted through [`FromScheme`],
/// an optional one ([`Option`]), or the rest ([`Rest`]).
pub trait Param: Sized {
    /// How it takes its arguments.
    const KIND: ParamKind;

    /// Takes its arguments from `args` at `*next`, moving `next` past them.
    ///
    /// # Safety
    ///
    /// `args` must be the values the bridge was called with.
    unsafe fn take(cx: &mut dyn Context, args: &[Value], next: &mut usize) -> Result<Self, BadArg>;

    /// The runtime the parameter belongs to, as for
    /// [`FromScheme::runtime`].
    #[doc(hidden)]
    fn runtime() -> Option<RuntimeId> {
        None
    }
}

/// An argument that did not convert: its position, from 1, what it had to
/// be, and the value.
#[derive(Clone, Copy, Debug)]
pub struct BadArg {
    position: usize,
    expected: &'static str,
    got: Value,
    /// For a parameter that could not be made whatever the argument, why.
    pub(crate) unavailable: Option<&'static str>,
}

impl BadArg {
    /// A parameter could not be made, whatever its argument: `why`.
    pub(crate) fn unavailable(why: &'static str) -> BadArg {
        BadArg {
            position: 0,
            expected: "",
            got: Value::UNSPECIFIED,
            unavailable: Some(why),
        }
    }
}

impl<T: FromScheme> Param for T {
    const KIND: ParamKind = ParamKind::Required;

    fn runtime() -> Option<RuntimeId> {
        T::runtime()
    }

    unsafe fn take(cx: &mut dyn Context, args: &[Value], next: &mut usize) -> Result<Self, BadArg> {
        let v = args[*next];
        *next += 1;
        // SAFETY: passed on to the caller.
        if let Some(taken) = unsafe { T::from_scheme(cx, v) } {
            return Ok(taken);
        }
        // Only a type that calls back into an isolate belongs to a runtime,
        // and none converts outside one, whatever the argument.
        if T::runtime().is_some() && cx.drive().is_none() {
            return Err(BadArg::unavailable(
                "a Callable or SchemeFn parameter needs an isolate: this Cx is not in one",
            ));
        }
        Err(BadArg {
            position: *next,
            expected: T::EXPECTED,
            got: v,
            unavailable: None,
        })
    }
}

impl<T: FromScheme> Param for Option<T> {
    const KIND: ParamKind = ParamKind::Optional;

    fn runtime() -> Option<RuntimeId> {
        T::runtime()
    }

    unsafe fn take(cx: &mut dyn Context, args: &[Value], next: &mut usize) -> Result<Self, BadArg> {
        match args.get(*next).copied().filter(|&v| v != Value::DEFAULT) {
            None => {
                *next += 1;
                Ok(None)
            }
            // SAFETY: passed on to the caller.
            Some(_) => unsafe { T::take(cx, args, next) }.map(Some),
        }
    }
}

/// The remaining arguments, each converted to `T`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rest<T>(pub Vec<T>);

impl<T: FromScheme> Param for Rest<T> {
    const KIND: ParamKind = ParamKind::Rest;

    fn runtime() -> Option<RuntimeId> {
        T::runtime()
    }

    unsafe fn take(cx: &mut dyn Context, args: &[Value], next: &mut usize) -> Result<Self, BadArg> {
        let mut items = Vec::new();
        while *next < args.len() {
            // SAFETY: passed on to the caller.
            items.push(unsafe { T::take(cx, args, next) }?);
        }
        Ok(Rest(items))
    }
}

/// A function's arity, from its parameters' kinds.
fn arity_of(kinds: &[ParamKind]) -> Arity {
    let count = |k| kinds.iter().filter(|&&kind| kind == k).count() as u8;
    Arity {
        required: count(ParamKind::Required),
        optional: count(ParamKind::Optional),
        rest: kinds.contains(&ParamKind::Rest),
    }
}

/// Panics unless `kinds` is required parameters, then optional ones, then at
/// most one rest parameter: the only order the VM's argument layout
/// can follow. A library is built once, at start-up, so a signature that
/// breaks it is a bug in the host, reported as the builder reports others
/// by panicking.
#[track_caller]
fn check_order(name: &str, kinds: &[ParamKind]) {
    let mut stage = ParamKind::Required;
    for (i, &kind) in kinds.iter().enumerate() {
        let rank = |k| match k {
            ParamKind::Required | ParamKind::Context => 0,
            ParamKind::Optional => 1,
            ParamKind::Rest => 2,
        };
        // What takes no argument goes anywhere.
        if kind == ParamKind::Context {
            continue;
        }
        let ok = if kind == ParamKind::Rest {
            kinds[i + 1..].iter().all(|&k| k == ParamKind::Context)
        } else {
            rank(kind) >= rank(stage)
        };
        assert!(
            ok,
            "{name}: parameter {} ({kind:?}) is out of order: required parameters come \
             first, then optional ones, then at most one rest parameter, last",
            i + 1,
        );
        stage = kind;
    }
}

// Conversions.

macro_rules! integers {
    ($($t:ty),*) => {$(
        impl FromScheme for $t {
            const EXPECTED: &'static str = concat!("an exact integer that fits in ", stringify!($t));

            unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
                if let Some(n) = v.as_fixnum() {
                    return <$t>::try_from(n).ok();
                }
                // SAFETY: passed on to the caller.
                match unsafe { cx.number(v) }? {
                    Number::Integer(n) => n.to_i128().and_then(|n| <$t>::try_from(n).ok()),
                    _ => None,
                }
            }
        }

        // SAFETY: it returns an immediate, or a value `cx` makes in the call.
        unsafe impl IntoScheme for $t {
            fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
                match i64::try_from(self).ok().and_then(Value::fixnum) {
                    Some(v) => Ok(v),
                    None => cx.number_value(&Number::from(self)),
                }
            }
        }
    )*};
}

integers!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

impl FromScheme for f64 {
    const EXPECTED: &'static str = "a real number";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller.
        match vali_num::arith::to_inexact(&unsafe { cx.number(v) }?) {
            Number::Real(x) => Some(x),
            _ => None,
        }
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for f64 {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.number_value(&Number::Real(self))
    }
}

impl FromScheme for Number {
    const EXPECTED: &'static str = "a number";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller.
        unsafe { cx.number(v) }
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for Number {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.number_value(&self)
    }
}

impl FromScheme for bool {
    const EXPECTED: &'static str = "a boolean";

    unsafe fn from_scheme(_cx: &mut dyn Context, v: Value) -> Option<Self> {
        v.as_boolean()
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for bool {
    fn into_scheme(self, _cx: &mut dyn Context) -> Result<Value, Error> {
        Ok(Value::boolean(self))
    }
}

impl FromScheme for char {
    const EXPECTED: &'static str = "a character";

    unsafe fn from_scheme(_cx: &mut dyn Context, v: Value) -> Option<Self> {
        v.as_character()
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for char {
    fn into_scheme(self, _cx: &mut dyn Context) -> Result<Value, Error> {
        Ok(Value::character(self))
    }
}

impl FromScheme for String {
    const EXPECTED: &'static str = "a string";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller.
        unsafe { cx.string(v) }
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for String {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.string_value(&self)
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for &str {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.string_value(self)
    }
}

/// A bytevector's bytes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

impl FromScheme for Bytes {
    const EXPECTED: &'static str = "a bytevector";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller.
        unsafe { cx.bytes(v) }.map(Bytes)
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for Bytes {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.bytes_value(&self.0)
    }
}

impl FromScheme for Handle {
    const EXPECTED: &'static str = "a value";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller.
        Some(unsafe { cx.root(v) })
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for Handle {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.handle_value(&self)
    }
}

/// Any value, ignored: the result of a Scheme procedure called for what
/// it does (`SchemeFn<Args, ()>`).
impl FromScheme for () {
    const EXPECTED: &'static str = "any value";

    unsafe fn from_scheme(_cx: &mut dyn Context, _v: Value) -> Option<()> {
        Some(())
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for () {
    fn into_scheme(self, _cx: &mut dyn Context) -> Result<Value, Error> {
        Ok(Value::UNSPECIFIED)
    }
}

/// The end-of-file object, as `read-char` returns at the end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Eof;

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl IntoScheme for Eof {
    fn into_scheme(self, _cx: &mut dyn Context) -> Result<Value, Error> {
        Ok(Value::EOF)
    }
}

/// A proper list, each element converted to `T`.
impl<T: FromScheme> FromScheme for Vec<T> {
    const EXPECTED: &'static str = "a proper list";

    fn runtime() -> Option<RuntimeId> {
        T::runtime()
    }

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller; the elements are its values.
        unsafe {
            cx.list(v)?
                .into_iter()
                .map(|item| T::from_scheme(cx, item))
                .collect()
        }
    }
}

/// A list of the elements.
// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl<T: IntoScheme> IntoScheme for Vec<T> {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        let items = self
            .into_iter()
            .map(|item| item.into_scheme(cx))
            .collect::<Result<Vec<_>, _>>()?;
        // SAFETY: the conversions made these values; allocating frees
        // nothing.
        unsafe { cx.list_value(&items) }
    }
}

/// A vector, each element converted to `T`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Vector<T>(pub Vec<T>);

impl<T: FromScheme> FromScheme for Vector<T> {
    const EXPECTED: &'static str = "a vector";

    fn runtime() -> Option<RuntimeId> {
        T::runtime()
    }

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller; the elements are its values.
        unsafe {
            cx.vector(v)?
                .into_iter()
                .map(|item| T::from_scheme(cx, item))
                .collect::<Option<Vec<T>>>()
                .map(Vector)
        }
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl<T: IntoScheme> IntoScheme for Vector<T> {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        let items = self
            .0
            .into_iter()
            .map(|item| item.into_scheme(cx))
            .collect::<Result<Vec<_>, _>>()?;
        // SAFETY: as for lists.
        unsafe { cx.vector_value(&items) }
    }
}

/// `None` is `#f`.
// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl<T: IntoScheme> IntoScheme for Option<T> {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        match self {
            Some(x) => x.into_scheme(cx),
            None => Ok(Value::FALSE),
        }
    }
}

/// An error is raised as a condition, its text the message. An [`Error`] is
/// raised as it is, so a host can return `Error::file_error(..)`.
// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl<T: IntoScheme, E: fmt::Display + 'static> IntoScheme for Result<T, E> {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        match self {
            Ok(x) => x.into_scheme(cx),
            // A runtime `Error`, such as `Error::file_error`, keeps its kind.
            Err(e) => Err((&e as &dyn std::any::Any)
                .downcast_ref::<Error>()
                .cloned()
                .unwrap_or_else(|| Error::scheme(e.to_string()))),
        }
    }
}

/// A Rust value moves into the isolate's table.
// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl<T: RustObject> IntoScheme for T {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.object_value(Box::new(self))
    }
}

/// A typed handle to a Rust object of type `T`: to keep it beyond a call,
/// or to return it again. Its value is reached through the isolate
/// ([`Cx::with`]).
pub struct Obj<T: RustObject> {
    handle: Handle,
    marker: PhantomData<fn() -> T>,
}

impl<T: RustObject> Clone for Obj<T> {
    fn clone(&self) -> Self {
        Obj {
            handle: self.handle.clone(),
            marker: PhantomData,
        }
    }
}

impl<T: RustObject> fmt::Debug for Obj<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Obj<{}>({:?})", T::NAME, self.handle)
    }
}

impl<T: RustObject> Obj<T> {
    /// The handle.
    pub fn handle(&self) -> &Handle {
        &self.handle
    }
}

impl<T: RustObject> FromScheme for Obj<T> {
    const EXPECTED: &'static str = T::NAME;

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller.
        unsafe {
            cx.is_object(v, TypeId::of::<T>()).then(|| Obj {
                handle: cx.root(v),
                marker: PhantomData,
            })
        }
    }
}

// SAFETY: it returns an immediate, or a value `cx` makes in the call.
unsafe impl<T: RustObject> IntoScheme for Obj<T> {
    fn into_scheme(self, cx: &mut dyn Context) -> Result<Value, Error> {
        cx.handle_value(&self.handle)
    }
}

impl<S: Strategy> Cx<S> {
    /// Registers `library` under `identity`, so the library's compiled form
    /// finds its functions (ADR 0016 #8). Loading a compiled program does
    /// this for the native libraries it imports.
    pub fn register_native_library(&mut self, identity: &str, library: Arc<NativeLibrary>) {
        self.native_libraries.insert(identity.into(), library);
    }

    /// Calls `f` with the Rust object `obj` refers to.
    pub fn with<T: RustObject, R>(
        &mut self,
        obj: &Obj<T>,
        f: impl FnOnce(&mut T) -> R,
    ) -> Result<R, Error> {
        self.with_object(&obj.handle, f)
    }
}

thread_local! {
    /// The context of the bridge this thread is running, as `lend` lent
    /// it, or null.
    static LENT: std::cell::Cell<*mut ()> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Runs `f`, a bridge after its arguments are converted, with `cx` lent to
/// the calls it blocks on: a call [`Call::block`](crate::Call::block) runs
/// reaches the context through a pointer taken from `cx` here, the
/// innermost borrow of it, so the frames further out, which hold `cx`'s
/// parents, are not used until `f` returns (ADR 0004 #10).
pub(crate) fn lend<R>(cx: &mut dyn Context, f: impl FnOnce() -> R) -> R {
    /// Puts back the bridge further out, even if `f` panics.
    struct Restore(*mut ());
    impl Drop for Restore {
        fn drop(&mut self) {
            LENT.set(self.0);
        }
    }
    let _restore = Restore(LENT.replace(cx as *mut dyn Context as *mut ()));
    f()
}

/// The context `lend` lent the bridge this thread is running, if it is.
pub(crate) fn lent() -> *mut () {
    LENT.get()
}

/// What `#[vali::bridge]`'s generated code calls: not for use by hand.
#[doc(hidden)]
pub mod __private {
    use super::*;

    pub use std::any::TypeId;

    /// Runs `f`, the bridge itself, with `cx` lent to the calls it blocks
    /// on with [`Call::block`](crate::Call::block), which reach the context
    /// through a pointer taken from `cx` (ADR 0004 #10).
    pub fn lend<R>(cx: &mut dyn Context, f: impl FnOnce() -> R) -> R {
        super::lend(cx, f)
    }

    /// A function's arity, from its parameters' kinds.
    ///
    /// # Panics
    ///
    /// If `kinds` is not in the order [`NativeLibrary`] accepts.
    #[track_caller]
    pub fn arity(name: &str, kinds: &[ParamKind]) -> Arity {
        check_order(name, kinds);
        arity_of(kinds)
    }

    /// Takes the next parameter.
    ///
    /// # Safety
    ///
    /// `args` must be the values the bridge was called with.
    pub unsafe fn take<P: Param>(
        cx: &mut dyn Context,
        args: &[Value],
        next: &mut usize,
    ) -> Result<P, Error> {
        // SAFETY: passed on to the caller.
        unsafe { P::take(cx, args, next) }.map_err(|bad| bad_arg(cx, bad))
    }

    /// Takes the next argument as a string, to lend as `&str`.
    ///
    /// # Safety
    ///
    /// As `take`.
    pub unsafe fn text(
        cx: &mut dyn Context,
        args: &[Value],
        next: &mut usize,
    ) -> Result<String, Error> {
        // SAFETY: passed on to the caller.
        unsafe { take::<String>(cx, args, next) }
    }

    /// Takes the next argument as a bytevector, to lend as `&[u8]`.
    ///
    /// # Safety
    ///
    /// As `take`.
    pub unsafe fn bytes(
        cx: &mut dyn Context,
        args: &[Value],
        next: &mut usize,
    ) -> Result<Vec<u8>, Error> {
        // SAFETY: passed on to the caller.
        unsafe { take::<Bytes>(cx, args, next) }.map(|b| b.0)
    }

    /// Borrows the next argument, a Rust object of type `T`, until
    /// `release`; the value is returned to release it with.
    ///
    /// # Safety
    ///
    /// As `take`; the pointer is valid until the borrow is released, and
    /// only as `&mut` if `exclusive`.
    pub unsafe fn borrow<T: RustObject>(
        cx: &mut dyn Context,
        args: &[Value],
        next: &mut usize,
        exclusive: bool,
    ) -> Result<(NonNull<T>, Value), Error> {
        let v = args[*next];
        *next += 1;
        // SAFETY: passed on to the caller.
        let mut object = unsafe {
            cx.borrow_object(v, TypeId::of::<T>(), exclusive)
                .map_err(|e| match e {
                    BorrowError::WrongType => bad_arg(
                        cx,
                        BadArg {
                            position: *next,
                            expected: T::NAME,
                            got: v,
                            unavailable: None,
                        },
                    ),
                    BorrowError::Borrowed => {
                        Error::scheme(format!("{} is already borrowed", T::NAME))
                    }
                })?
        };
        // SAFETY: the borrow just taken makes the pointer valid.
        let target = unsafe { object.as_mut() }
            .as_any_mut()
            .downcast_mut::<T>()
            .expect("the type was checked");
        Ok((NonNull::from(target), v))
    }

    /// Releases borrows taken with `borrow`.
    ///
    /// # Safety
    ///
    /// Each value must hold a borrow.
    pub unsafe fn release(cx: &mut dyn Context, values: &[Value]) {
        for &v in values {
            // SAFETY: passed on to the caller.
            unsafe { cx.release_object(v) };
        }
    }

    /// Converts a result.
    pub fn finish<R: IntoScheme>(cx: &mut dyn Context, r: R) -> Result<Value, Error> {
        r.into_scheme(cx)
    }

    /// Catches a panic in a bridged function, to release its borrows
    /// before it goes on.
    pub fn guarded<R>(f: impl FnOnce() -> R) -> std::thread::Result<R> {
        catch_unwind(AssertUnwindSafe(f))
    }

    /// Goes on with a panic caught by `guarded`.
    pub fn resume(panic: Box<dyn std::any::Any + Send>) -> ! {
        std::panic::resume_unwind(panic)
    }
}

// Functions and methods.

type Call = dyn Fn(&mut dyn Context, &[Value]) -> Result<Value, Error> + Send + Sync;

/// A Rust function exposed to Scheme: its name, arity and conversions.
pub struct NativeFunction {
    pub(crate) name: Box<str>,
    pub(crate) arity: Arity,
    /// The runtime it was built for, if any: linked only into isolates on
    /// that runtime.
    runtime: Option<RuntimeId>,
    call: Box<Call>,
    /// Its version, if its author marked it expansion-safe (ADR 0009 #15).
    expansion_safe: Option<u32>,
    /// What a call costs beyond the base unit: a fixed cost, and one
    /// computed from the arguments (ADR 0026 #8).
    fixed_cost: u64,
    cost_with: Option<Arc<CostWith>>,
}

/// A bridge's cost function.
type CostWith = dyn Fn(&CostArgs<'_>) -> u64 + Send + Sync;

/// A call's arguments, as a bridge's cost function sees them before the
/// call runs (ADR 0026 #8): how many there are, and how large each is.
pub struct CostArgs<'a> {
    cx: &'a dyn Context,
    args: &'a [Value],
}

impl fmt::Debug for CostArgs<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CostArgs")
            .field("count", &self.args.len())
            .finish_non_exhaustive()
    }
}

impl CostArgs<'_> {
    /// How many arguments the call has.
    pub fn count(&self) -> usize {
        self.args.len()
    }

    /// The length of argument `i`, from 0, if it has one: a string's
    /// bytes, a bytevector's, a vector's or a list's elements.
    pub fn length(&self, i: usize) -> Option<usize> {
        // SAFETY: the arguments are valid for the call.
        self.args.get(i).and_then(|&v| unsafe { self.cx.length(v) })
    }

    /// Argument `i`, from 0, if it is an exact integer that fits in `i64`.
    pub fn integer(&self, i: usize) -> Option<i64> {
        self.args.get(i).and_then(|v| v.as_fixnum())
    }
}

impl fmt::Debug for NativeFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeFunction")
            .field("name", &self.name)
            .field("arity", &self.arity)
            .finish_non_exhaustive()
    }
}

impl NativeFunction {
    /// Its Scheme name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The arguments it takes.
    pub fn arity(&self) -> Arity {
        self.arity
    }

    /// Its version, if it is marked expansion-safe: deterministic in what
    /// Vali can see, so it may run at expansion time (ADR 0009 #16).
    pub fn expansion_safe(&self) -> Option<u32> {
        self.expansion_safe
    }

    /// What a call with `args` costs beyond the base unit.
    pub(crate) fn cost(&self, cx: &dyn Context, args: &[Value]) -> u64 {
        let computed = self
            .cost_with
            .as_ref()
            .map_or(0, |f| f(&CostArgs { cx, args }));
        self.fixed_cost.saturating_add(computed)
    }

    /// Calls it with `args`, which the VM has checked against its arity. A
    /// panic goes on unwinding, for the VM to poison the isolate with.
    pub(crate) fn invoke(&self, cx: &mut dyn Context, args: &[Value]) -> Result<Value, Error> {
        (self.call)(cx, args).map_err(|e| named(&self.name, e))
    }
}

/// `e`, raised by the bridge `name`, as its caller sees it: a message that
/// starts with the name.
pub(crate) fn named(name: &str, e: Error) -> Error {
    match e {
        Error::Scheme(mut e) => {
            if !e.message.starts_with(name) {
                e.message = format!("{name}: {}", e.message);
            }
            Error::Scheme(e)
        }
        // An exit, as from a future's task (ADR 0026 #24), ends the run as
        // it would have where it happened, and a poisoned isolate stays so.
        e @ (Error::Exit(_) | Error::Poisoned(_)) => e,
        e => Error::scheme(format!("{name}: {e}")),
    }
}

/// What a caught panic said, if it said it with a string.
pub(crate) fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".into())
}

/// A conversion failure as an error.
fn bad_arg(cx: &dyn Context, bad: BadArg) -> Error {
    if let Some(why) = bad.unavailable {
        return Error::scheme(why);
    }
    // SAFETY: the value is one the bridge was called with.
    let got = unsafe { cx.written(bad.got) };
    Error::scheme(format!(
        "argument {}: expected {}, got {got}",
        bad.position, bad.expected
    ))
}

/// A Rust function a bridge can call: `Fn(A, ...) -> R` with each `A` a
/// [`Param`] and `R` an [`IntoScheme`]. `M` tells the implementations
/// apart.
pub trait IntoFunction<M>: Send + Sync + 'static {
    /// Its arity.
    fn arity() -> Arity {
        arity_of(&Self::kinds())
    }
    /// Its parameters' kinds, in order.
    fn kinds() -> Vec<ParamKind>;
    /// The runtimes its parameters belong to, in order.
    #[doc(hidden)]
    fn runtimes() -> Vec<Option<RuntimeId>>;
    /// Converts the arguments, calls it, and converts the result.
    ///
    /// # Safety
    ///
    /// `args` must be the values the bridge was called with.
    unsafe fn call(&self, cx: &mut dyn Context, args: &[Value]) -> Result<Value, Error>;
}

/// A Rust method a bridge can call: its receiver `&T` or `&mut T`, then
/// parameters as for [`IntoFunction`].
pub trait IntoMethod<T, M>: Send + Sync + 'static {
    /// Its arity, the receiver included.
    fn arity() -> Arity {
        arity_of(&Self::kinds())
    }
    /// Its parameters' kinds, in order, the receiver included.
    fn kinds() -> Vec<ParamKind>;
    /// The runtimes its parameters belong to, in order.
    #[doc(hidden)]
    fn runtimes() -> Vec<Option<RuntimeId>>;
    /// Borrows the receiver, converts the other arguments, calls it, and
    /// converts the result.
    ///
    /// # Safety
    ///
    /// As [`IntoFunction::call`].
    unsafe fn call(&self, cx: &mut dyn Context, args: &[Value]) -> Result<Value, Error>;
}

/// Marks a method whose receiver is `&mut T`.
#[derive(Debug)]
pub struct Exclusive;
/// Marks a method whose receiver is `&T`.
#[derive(Debug)]
pub struct Shared;

macro_rules! functions {
    ($($a:ident),*) => {
        impl<F, R, $($a,)*> IntoFunction<(R, $($a,)*)> for F
        where
            F: Fn($($a),*) -> R + Send + Sync + 'static,
            R: IntoScheme,
            $($a: Param,)*
        {
            fn runtimes() -> Vec<Option<RuntimeId>> {
                vec![$(<$a as Param>::runtime()),*]
            }

            fn kinds() -> Vec<ParamKind> {
                vec![$($a::KIND),*]
            }

            #[allow(non_snake_case, unused_mut, unused_variables)]
            unsafe fn call(&self, cx: &mut dyn Context, args: &[Value]) -> Result<Value, Error> {
                let mut next = 0;
                // SAFETY: passed on to the caller.
                $(let $a = unsafe { $a::take(cx, args, &mut next) }.map_err(|bad| bad_arg(cx, bad))?;)*
                lend(cx, || (self)($($a),*)).into_scheme(cx)
            }
        }

        impl<T, F, R, $($a,)*> IntoMethod<T, (Exclusive, R, $($a,)*)> for F
        where
            T: RustObject,
            F: for<'a> Fn(&'a mut T, $($a),*) -> R + Send + Sync + 'static,
            R: IntoScheme,
            $($a: Param,)*
        {
            fn runtimes() -> Vec<Option<RuntimeId>> {
                vec![$(<$a as Param>::runtime()),*]
            }

            fn kinds() -> Vec<ParamKind> {
                vec![ParamKind::Required, $($a::KIND),*]
            }

            #[allow(non_snake_case, unused_mut, unused_variables)]
            unsafe fn call(&self, cx: &mut dyn Context, args: &[Value]) -> Result<Value, Error> {
                let mut next = 1;
                // SAFETY: passed on to the caller.
                $(let $a = unsafe { $a::take(cx, args, &mut next) }.map_err(|bad| bad_arg(cx, bad))?;)*
                // SAFETY: as above; the receiver is borrowed exclusively until
                // it is released below, and the pointer is valid until then.
                let result = unsafe {
                    let mut receiver = receiver(cx, args[0], TypeId::of::<T>(), true, T::NAME)?;
                    let target = receiver
                        .as_mut()
                        .as_any_mut()
                        .downcast_mut::<T>()
                        .expect("the type was checked");
                    let result = lend(cx, || catch_unwind(AssertUnwindSafe(|| (self)(target, $($a),*))));
                    cx.release_object(args[0]);
                    result
                };
                match result {
                    Ok(r) => r.into_scheme(cx),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
        }

        impl<T, F, R, $($a,)*> IntoMethod<T, (Shared, R, $($a,)*)> for F
        where
            T: RustObject,
            F: for<'a> Fn(&'a T, $($a),*) -> R + Send + Sync + 'static,
            R: IntoScheme,
            $($a: Param,)*
        {
            fn runtimes() -> Vec<Option<RuntimeId>> {
                vec![$(<$a as Param>::runtime()),*]
            }

            fn kinds() -> Vec<ParamKind> {
                vec![ParamKind::Required, $($a::KIND),*]
            }

            #[allow(non_snake_case, unused_mut, unused_variables)]
            unsafe fn call(&self, cx: &mut dyn Context, args: &[Value]) -> Result<Value, Error> {
                let mut next = 1;
                // SAFETY: passed on to the caller.
                $(let $a = unsafe { $a::take(cx, args, &mut next) }.map_err(|bad| bad_arg(cx, bad))?;)*
                // SAFETY: as above, borrowed shared.
                let result = unsafe {
                    let receiver = receiver(cx, args[0], TypeId::of::<T>(), false, T::NAME)?;
                    let target = receiver
                        .as_ref()
                        .as_any()
                        .downcast_ref::<T>()
                        .expect("the type was checked");
                    let result = lend(cx, || catch_unwind(AssertUnwindSafe(|| (self)(target, $($a),*))));
                    cx.release_object(args[0]);
                    result
                };
                match result {
                    Ok(r) => r.into_scheme(cx),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
        }
    };
}

functions!();
functions!(A1);
functions!(A1, A2);
functions!(A1, A2, A3);
functions!(A1, A2, A3, A4);
functions!(A1, A2, A3, A4, A5);
functions!(A1, A2, A3, A4, A5, A6);

/// Borrows a method's receiver, or an error saying why it cannot be.
///
/// # Safety
///
/// As [`Context::borrow_object`].
unsafe fn receiver(
    cx: &mut dyn Context,
    v: Value,
    id: TypeId,
    exclusive: bool,
    name: &'static str,
) -> Result<NonNull<dyn ErasedObject>, Error> {
    // SAFETY: passed on to the caller.
    unsafe { cx.borrow_object(v, id, exclusive) }.map_err(|e| match e {
        BorrowError::WrongType => bad_arg(
            cx,
            BadArg {
                position: 1,
                expected: name,
                got: v,
                unavailable: None,
            },
        ),
        BorrowError::Borrowed => Error::scheme(format!("{name} is already borrowed")),
    })
}

/// The function `name` of the native library registered under `identity`,
/// which a module links to as it loads. Where no such library is
/// registered, or in the expander's isolate for a function not marked
/// expansion-safe, a stub that raises when called (ADR 0009 #17).
pub(crate) fn native_function<S: Strategy>(
    cx: &Cx<S>,
    identity: &str,
    name: &str,
) -> Result<Arc<NativeFunction>, Error> {
    let found = match cx.native_libraries.get(identity) {
        Some(library) => Some(
            library
                .functions()
                .iter()
                .find(|f| *f.name == *name)
                .cloned()
                .ok_or_else(|| Error::scheme(format!("{identity} has no function {name}")))?,
        ),
        None => None,
    };
    // A bridge built for one runtime is not linked into an isolate on
    // another, whose executor could not run its futures.
    if let Some(f) = &found
        && let (Some(wanted), Some(running)) = (f.runtime, cx.runtime)
        && wanted != running
    {
        return Err(Error::scheme(format!(
            "{name}: the native library {identity} was built for the {} runtime, \
             and this isolate runs on {}",
            wanted.name(),
            running.name()
        )));
    }
    Ok(match found {
        Some(f) if !cx.expanding || f.expansion_safe.is_some() => f,
        _ => {
            let message = if cx.expanding {
                format!("{name}: cannot be called at expansion time")
            } else {
                format!("{name}: the native library {identity} is not registered")
            };
            Arc::new(NativeFunction {
                name: name.into(),
                arity: Arity {
                    required: 0,
                    optional: 0,
                    rest: true,
                },
                runtime: None,
                call: Box::new(move |_, _| Err(Error::scheme(message.clone()))),
                expansion_safe: None,
                fixed_cost: 0,
                cost_with: None,
            })
        }
    })
}

/// A library of Rust functions and methods, built once and bound into any
/// number of isolates (ADR 0016).
#[derive(Debug, Default)]
pub struct NativeLibrary {
    name: Vec<String>,
    functions: Vec<Arc<NativeFunction>>,
    /// The runtime it was built for, if any (`for_runtime`).
    runtime: Option<RuntimeId>,
}

impl NativeLibrary {
    /// An empty library named `name`, as in `(import (vali ports))`.
    pub fn new(name: &[&str]) -> NativeLibrary {
        NativeLibrary {
            name: name.iter().map(|&part| part.to_owned()).collect(),
            functions: Vec::new(),
            runtime: None,
        }
    }

    /// Marks the library built for runtime `R`, as one whose bridges'
    /// futures use `R`'s timers, I/O or spawning is: linking it into an
    /// isolate on another runtime is an error, where its futures would
    /// otherwise fail at the first await, or panic, with no reactor to run
    /// them. A bridge taking a [`Callable<R>`](crate::Callable) or
    /// [`SchemeFn`](crate::SchemeFn) parameter marks its library so itself.
    ///
    /// ```
    /// use vali_runtime::bridge::{Answer, NativeLibrary};
    /// use vali_runtime::Runtime;
    ///
    /// fn timers<R: Runtime>() -> NativeLibrary {
    ///     NativeLibrary::new(&["app", "timers"])
    ///         .for_runtime::<R>()
    ///         .function("sleep-ms", |ms: u64| {
    ///             Answer::later(R::sleep(std::time::Duration::from_millis(ms)))
    ///         })
    /// }
    /// # let _ = timers::<vali_runtime::Smol>();
    /// ```
    ///
    /// # Panics
    ///
    /// If the library, or a function added already, belongs to another
    /// runtime.
    #[track_caller]
    pub fn for_runtime<R: crate::Runtime>(mut self) -> NativeLibrary {
        let runtime = RuntimeId::of::<R>();
        for f in &mut self.functions {
            let f = Arc::get_mut(f).expect("a library being built is not shared yet");
            f.runtime = Some(one_runtime(&f.name, f.runtime, Some(runtime)).expect("one"));
        }
        self.runtime = one_runtime(&self.name.join(" "), self.runtime, Some(runtime));
        self
    }

    /// The runtime it was built for, if it was built for one.
    #[doc(hidden)]
    pub fn runtime(&self) -> Option<RuntimeId> {
        self.functions
            .iter()
            .find_map(|f| f.runtime)
            .or(self.runtime)
    }

    /// Its name.
    pub fn name(&self) -> &[String] {
        &self.name
    }

    /// Its functions, in the order they were added.
    pub fn functions(&self) -> &[Arc<NativeFunction>] {
        &self.functions
    }

    #[track_caller]
    fn add(
        mut self,
        name: &str,
        arity: Arity,
        runtimes: &[Option<RuntimeId>],
        call: Box<Call>,
    ) -> NativeLibrary {
        let mut runtime = self.runtime;
        for &r in runtimes {
            runtime = one_runtime(name, runtime, r);
        }
        if let Some(r) = runtime
            && let Some(other) = self.functions.iter().find_map(|f| f.runtime)
            && other != r
        {
            panic!(
                "{name}: belongs to {}, and the library's other functions to {}",
                r.name(),
                other.name()
            );
        }
        self.functions.push(Arc::new(NativeFunction {
            name: name.into(),
            arity,
            runtime,
            call,
            expansion_safe: None,
            fixed_cost: 0,
            cost_with: None,
        }));
        self
    }

    /// Makes each call of the function added last cost `fuel` beyond the
    /// base unit, in a metered isolate: what its work is worth, outside
    /// Scheme (ADR 0026 #8). The time a future it defers to takes is the
    /// host's; this is what Scheme pays.
    pub fn cost(mut self, fuel: u64) -> NativeLibrary {
        if let Some(last) = self.functions.last_mut() {
            Arc::get_mut(last)
                .expect("a library being built is not shared yet")
                .fixed_cost = fuel;
        }
        self
    }

    /// Makes each call of the function added last cost, beyond the base
    /// unit and any [`cost`](NativeLibrary::cost), what `f` computes from
    /// its arguments before the call runs: by their lengths, say. A run
    /// that cannot afford it pauses before the call.
    ///
    /// ```
    /// use vali_runtime::NativeLibrary;
    ///
    /// let library = NativeLibrary::new(&["app", "text"])
    ///     .function("checksum", |text: String| text.bytes().map(u64::from).sum::<u64>())
    ///     .cost_with(|args| args.length(0).unwrap_or(0) as u64 / 64);
    /// ```
    pub fn cost_with(
        mut self,
        f: impl Fn(&CostArgs<'_>) -> u64 + Send + Sync + 'static,
    ) -> NativeLibrary {
        if let Some(last) = self.functions.last_mut() {
            Arc::get_mut(last)
                .expect("a library being built is not shared yet")
                .cost_with = Some(Arc::new(f));
        }
        self
    }

    /// Adds a function whose conversions are written out, as
    /// `#[vali::bridge]` writes them.
    ///
    /// # Safety
    ///
    /// `call` must return only values valid in the isolate it is called
    /// with, as [`IntoScheme`] must, and keep none past the call.
    #[doc(hidden)]
    #[track_caller]
    pub unsafe fn raw(
        self,
        name: &str,
        arity: Arity,
        runtimes: &[Option<RuntimeId>],
        call: impl Fn(&mut dyn Context, &[Value]) -> Result<Value, Error> + Send + Sync + 'static,
    ) -> NativeLibrary {
        self.add(name, arity, runtimes, Box::new(call))
    }

    /// Marks the function added last expansion-safe, at `version`: it is
    /// deterministic in what Vali can see, so macros may call it (ADR 0009
    /// #15 and #16). Raise the version when its results change.
    pub fn expansion_safe(mut self, version: u32) -> NativeLibrary {
        if let Some(last) = self.functions.last_mut() {
            Arc::get_mut(last)
                .expect("a library being built is not shared yet")
                .expansion_safe = Some(version);
        }
        self
    }

    /// Marks every function added so far expansion-safe, at `version`.
    pub fn all_expansion_safe(mut self, version: u32) -> NativeLibrary {
        for f in &mut self.functions {
            Arc::get_mut(f)
                .expect("a library being built is not shared yet")
                .expansion_safe = Some(version);
        }
        self
    }

    /// Adds the function `f`, as `name`.
    ///
    /// # Panics
    ///
    /// If its parameters are not required ones, then optional ones
    /// ([`Option`]), then at most one [`Rest`], last.
    #[track_caller]
    pub fn function<M, F: IntoFunction<M>>(self, name: &str, f: F) -> NativeLibrary {
        // SAFETY: the VM calls it with the values it was called with.
        check_order(name, &F::kinds());
        self.add(
            name,
            F::arity(),
            &F::runtimes(),
            Box::new(move |cx, args| unsafe { f.call(cx, args) }),
        )
    }

    /// Adds the method `f`, whose receiver is a `T`, as `name`.
    ///
    /// # Panics
    ///
    /// As [`NativeLibrary::function`].
    #[track_caller]
    pub fn method<T: RustObject, M, F: IntoMethod<T, M>>(self, name: &str, f: F) -> NativeLibrary {
        // SAFETY: as above.
        check_order(name, &F::kinds());
        self.add(
            name,
            F::arity(),
            &F::runtimes(),
            Box::new(move |cx, args| {
                let result = unsafe { f.call(cx, args) };
                // The receiver may have measured what the call did.
                cx.charge_object_fuel(args[0]);
                result
            }),
        )
    }

    /// Adds `name`, a predicate true of the Rust objects of type `T`.
    pub fn predicate<T: RustObject>(self, name: &str) -> NativeLibrary {
        self.add(
            name,
            Arity::exactly(1),
            &[],
            // SAFETY: the value is one the bridge was called with.
            Box::new(|cx, args| {
                Ok(Value::boolean(unsafe {
                    cx.is_object(args[0], TypeId::of::<T>())
                }))
            }),
        )
    }
}

/// The runtime a function belongs to, given what it belonged to so far and
/// one more parameter's or its library's: they must agree.
#[track_caller]
fn one_runtime(
    name: &str,
    so_far: Option<RuntimeId>,
    next: Option<RuntimeId>,
) -> Option<RuntimeId> {
    match (so_far, next) {
        (Some(a), Some(b)) if a != b => panic!(
            "{name}: belongs to both the {} and the {} runtime",
            a.name(),
            b.name()
        ),
        (a, b) => a.or(b),
    }
}
