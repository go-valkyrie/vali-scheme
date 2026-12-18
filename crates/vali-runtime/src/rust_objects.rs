//! Rust objects (ADR 0016): Rust values exposed to Scheme.
//!
//! A Rust object lives boxed in its isolate's table; a heap object of type
//! `RustObject`, a header and a table index, stands for it in Scheme. The
//! value never moves, so a moving collector may move the heap object freely.
//! When the memory strategy frees the heap object, at an epoch or in a
//! cycle collection, the table drops the value; whatever is left is dropped
//! with the isolate. `Drop` runs with no access to the isolate, so it cannot
//! call Scheme.
//!
//! Each entry carries a borrow state, checked whenever Rust borrows the
//! value through a handle or a bridge argument, so a conflicting borrow is
//! an error, never two references that alias.

use std::any::Any;
use std::fmt;

use vali_abi::{Header, Tag, TypeCode};

use crate::cx::{Cx, get, put};
use crate::handle::{Error, Handle};
use crate::page::OutOfMemory;
use crate::strategy::Strategy;
use crate::value::Value;

/// The tables a freed object is cut off from (`Cx::finalize_in`).
pub(crate) struct Tables<'a, S: Strategy> {
    pub(crate) objects: &'a mut Objects,
    pub(crate) instances: &'a mut crate::code::Instances<S>,
    pub(crate) syntaxes: &'a mut crate::syntax::SyntaxTable,
}

/// The index of a Rust object or continuation whose record was dropped
/// (`Cx::retire`).
const RETIRED: u64 = u64::MAX;

/// A Rust type whose values Scheme can hold.
///
/// It is `Send`, since an isolate is, and holds Scheme values only through
/// handles (ADR 0003), which keep what they refer to alive.
pub trait RustObject: Any + Send {
    /// The name Scheme shows it by: `#<NAME>`, and in errors.
    const NAME: &'static str;

    /// How `write` and `display` show it. By default `#<NAME>`, never with
    /// an address (ADR 0001).
    fn write(&self, out: &mut String) {
        out.push_str("#<");
        out.push_str(Self::NAME);
        out.push('>');
    }

    /// Fuel the method call that just returned measured as it ran, beyond
    /// what its library declared before it: taken, so the next call starts
    /// from nothing. For a method whose work is only known once it is
    /// done, such as a reader's; a metered isolate charges it after the
    /// call, and a run that cannot afford it pauses at its next check (ADR
    /// 0026 #8). None by default.
    fn take_fuel(&mut self) -> u64 {
        0
    }
}

/// A Rust object with its type erased, as the table keeps it and bridges'
/// conversions see it. Every [`RustObject`] is one.
#[doc(hidden)]
pub trait ErasedObject: Any + Send {
    /// How `write` shows it.
    fn write_to(&self, out: &mut String);
    /// It, to downcast.
    fn as_any(&self) -> &dyn Any;
    /// It, to downcast and change.
    fn as_any_mut(&mut self) -> &mut dyn Any;
    /// [`RustObject::take_fuel`].
    fn take_measured_fuel(&mut self) -> u64;
}

impl<T: RustObject> ErasedObject for T {
    fn write_to(&self, out: &mut String) {
        self.write(out);
    }

    fn take_measured_fuel(&mut self) -> u64 {
        <T as RustObject>::take_fuel(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// How an entry is borrowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Borrow {
    #[default]
    Free,
    /// Borrowed shared this many times.
    Shared(u32),
    Exclusive,
}

pub(crate) struct Entry {
    pub(crate) value: Box<dyn ErasedObject>,
    pub(crate) borrow: Borrow,
}

impl Entry {
    /// The value's type.
    pub(crate) fn type_id(&self) -> std::any::TypeId {
        self.value.as_any().type_id()
    }

    /// The value, to borrow while the entry's borrow state says so.
    pub(crate) fn pointer(&mut self) -> std::ptr::NonNull<dyn ErasedObject> {
        std::ptr::NonNull::from(&mut *self.value)
    }
}

/// An isolate's Rust objects, by index. Freed indices are reused.
#[derive(Default)]
pub(crate) struct Objects {
    entries: Vec<Option<Entry>>,
    free: Vec<usize>,
}

impl fmt::Debug for Objects {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Objects")
            .field("live", &self.live())
            .finish()
    }
}

impl Objects {
    pub(crate) fn insert(&mut self, value: Box<dyn ErasedObject>) -> usize {
        let entry = Some(Entry {
            value,
            borrow: Borrow::Free,
        });
        match self.free.pop() {
            Some(i) => {
                self.entries[i] = entry;
                i
            }
            None => {
                self.entries.push(entry);
                self.entries.len() - 1
            }
        }
    }

    /// Drops the value at `i`, whose heap object is gone.
    pub(crate) fn remove(&mut self, i: usize) {
        if self.entries.get_mut(i).and_then(Option::take).is_some() {
            self.free.push(i);
        }
    }

    pub(crate) fn entry(&self, i: usize) -> Option<&Entry> {
        self.entries.get(i).and_then(Option::as_ref)
    }

    pub(crate) fn entry_mut(&mut self, i: usize) -> Option<&mut Entry> {
        self.entries.get_mut(i).and_then(Option::as_mut)
    }

    /// How many Rust objects are alive.
    pub(crate) fn live(&self) -> usize {
        self.entries.len() - self.free.len()
    }
}

impl<S: Strategy> Cx<S> {
    /// The table index of `v`, if it is a Rust object.
    pub(crate) fn rust_object_index(v: Value) -> Option<usize> {
        if v.tag() != Tag::Other {
            return None;
        }
        let t = TypeCode::RustObject;
        let header = Self::LAYOUT.header(t)?;
        // SAFETY: a valid value tagged "other" is a live object starting
        // with its header; a Rust object's one field is its index.
        unsafe {
            (Header(get(v, header)).type_code() == Some(t))
                .then(|| get(v, Self::LAYOUT.field(t, 0)) as usize)
        }
    }

    /// The table index of `v`, if it is a Rust object or a continuation,
    /// whose record the table holds too, and has not been retired.
    pub(crate) fn table_index(v: Value) -> Option<usize> {
        let t = Self::table_type(v)?;
        // SAFETY: both types keep the index in their first field.
        let i = unsafe { get(v, Self::LAYOUT.field(t, 0)) };
        (i != RETIRED).then_some(i as usize)
    }

    /// `v`'s type, if it is a Rust object or a continuation.
    fn table_type(v: Value) -> Option<TypeCode> {
        if v.tag() != Tag::Other {
            return None;
        }
        let header = Self::LAYOUT.header(TypeCode::RustObject)?;
        // SAFETY: a valid value tagged "other" is a live object starting
        // with its header.
        match unsafe { Header(get(v, header)).type_code() } {
            Some(t @ (TypeCode::RustObject | TypeCode::Continuation)) => Some(t),
            _ => None,
        }
    }

    /// Cuts `v`, a Rust object or continuation being freed, off from what
    /// the table holds for it, and returns its index there, for the caller
    /// to remove. A cycle candidate keeps a freed block until the next
    /// cycle collection, which reads it again: after this, its index and a
    /// continuation's record are no longer reachable through it, and a
    /// second call returns `None`.
    pub(crate) fn retire(v: Value) -> Option<usize> {
        let i = Self::table_index(v)?;
        let t = Self::table_type(v)?;
        // SAFETY: both types have the index field, and a continuation the
        // pointer to its record.
        unsafe {
            put(v, Self::LAYOUT.field(t, 0), RETIRED);
            if t == TypeCode::Continuation {
                put(v, Self::LAYOUT.field(t, 1), 0);
            }
        }
        Some(i)
    }

    /// A new Rust object holding `value`.
    pub(crate) fn object_raw(
        &mut self,
        value: Box<dyn ErasedObject>,
    ) -> Result<Value, OutOfMemory> {
        let t = TypeCode::RustObject;
        let v = self.new_object(t, 1, 0)?;
        let i = self.objects.insert(value);
        // SAFETY: just allocated with room for the index.
        unsafe { put(v, Self::LAYOUT.field(t, 0), i as u64) };
        Ok(v)
    }

    /// Drops the Rust value `v` stands for, if it is a Rust object, or its
    /// record, if it is a continuation, and empties the slot of a syntax
    /// object: the strategy is freeing it.
    pub(crate) fn finalize(&mut self, v: Value) {
        let (heap, mut tables) = self.heap_and_tables();
        let slots = Self::finalize_in(&mut tables, v);
        if slots > 0 {
            S::release_external(heap, slots * crate::cx::SYNTAX_SLOT_BYTES);
        }
    }

    /// What `finalize` does to the tables, for the cycle collection too,
    /// which holds the heap meanwhile: how many syntax slots it emptied, for
    /// the caller to give back their charge.
    pub(crate) fn finalize_in(tables: &mut Tables<'_, S>, v: Value) -> usize {
        if let Some(i) = Self::retire(v) {
            tables.objects.remove(i);
        } else if let Some(i) = Self::retire_module(v) {
            tables.instances.retire(i);
        } else if let Some(i) = Self::retire_syntax(v) {
            return usize::from(tables.syntaxes.remove(i));
        }
        0
    }

    /// If `v` is the object of a module that is freed once nothing refers to
    /// it, which the strategy is freeing: the index of its instance, which
    /// the object no longer reaches, so that describing it again, as a
    /// cycle collection may, finds nothing it holds.
    pub(crate) fn retire_module(v: Value) -> Option<usize> {
        // SAFETY: `v` is a live object; only an "other" object has a header
        // to read, and a module's object has one field.
        unsafe {
            if Self::object_type(v)? != TypeCode::Code {
                return None;
            }
            let at = Self::LAYOUT.field(TypeCode::Code, 0);
            let instance = get(v, at) as *const crate::code::Instance<S>;
            if instance.is_null() {
                return None;
            }
            put(v, at, 0);
            Some((*instance).index)
        }
    }

    /// How `write` shows the Rust object at `i`.
    pub(crate) fn write_object(&self, i: usize, out: &mut String) {
        match self.objects.entry(i) {
            Some(entry) => entry.value.write_to(out),
            None => out.push_str("#<freed>"),
        }
    }

    /// Moves `value` into the isolate, as a Scheme value.
    pub fn object<T: RustObject>(&mut self, value: T) -> Result<Handle, Error> {
        let v = self.object_raw(Box::new(value))?;
        // SAFETY: just allocated.
        Ok(unsafe { self.root(v) })
    }

    /// Whether `h` is a Rust object of type `T`.
    pub fn is_object<T: RustObject>(&self, h: &Handle) -> bool {
        self.get(h)
            .ok()
            .and_then(Self::rust_object_index)
            .and_then(|i| self.objects.entry(i))
            .is_some_and(|entry| entry.value.as_any().is::<T>())
    }

    /// Calls `f` with the Rust object of type `T` that `h` is. An error if
    /// it is not one, or if it is already borrowed.
    pub fn with_object<T: RustObject, R>(
        &mut self,
        h: &Handle,
        f: impl FnOnce(&mut T) -> R,
    ) -> Result<R, Error> {
        let not_one = || Error::WrongType { expected: T::NAME };
        let i = Self::rust_object_index(self.get(h)?).ok_or_else(not_one)?;
        let entry = self.objects.entry_mut(i).ok_or_else(not_one)?;
        if entry.borrow != Borrow::Free {
            return Err(Error::scheme(format!("{} is already borrowed", T::NAME)));
        }
        let value = entry
            .value
            .as_any_mut()
            .downcast_mut::<T>()
            .ok_or_else(not_one)?;
        Ok(f(value))
    }

    /// How many Rust objects the isolate holds.
    pub fn live_objects(&self) -> usize {
        self.objects.live()
    }
}
