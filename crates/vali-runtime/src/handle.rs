//! Handles: how Rust code holds Scheme values (ADR 0003).
//!
//! A [`Handle`] is an ordinary Rust value, `Send`, `Sync`, `Clone` and
//! `'static`. A handle to a heap object points to a root slot in its
//! isolate's [`RootTable`]; the slot has its own atomic count, which only Rust
//! clones and drops change. The object itself has one ordinary reference,
//! from the slot, which only the isolate adds and removes. Using a handle
//! takes the isolate's context, which proves the isolate is not running
//! anywhere else; dropping one takes nothing, and queues the slot for the
//! isolate to release at its next safepoint. Immediates need no slot.

use std::cell::UnsafeCell;
use std::fmt;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use vali_abi::Tag;

use crate::page::OutOfMemory;
use crate::value::Value;

/// What can go wrong using a handle or running Scheme code.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Allocation failed.
    OutOfMemory,
    /// The isolate reached a cap the host set in its [`HeapConfig`], such as
    /// the number of symbols it may intern (ADR 0023). Nothing was
    /// allocated, so the isolate is as it was, and Scheme code can catch
    /// this.
    ///
    /// [`HeapConfig`]: crate::HeapConfig
    LimitExceeded(Limit),
    /// The handle belongs to another isolate. Values move between isolates
    /// by being sent through a channel, which copies them (ADR 0008).
    WrongIsolate,
    /// The value is not of the type the operation needs.
    WrongType {
        /// What the operation needs.
        expected: &'static str,
    },
    /// An index is out of range.
    OutOfRange,
    /// Scheme code called `exit` or `emergency-exit`: the run ended, with
    /// this exit code, which the host may pass on or not. Scheme code
    /// cannot catch it.
    Exit(i32),
    /// The run used more fuel, procedures entered and backward jumps
    /// taken, than the limit the host set (`Cx::set_fuel_limit`, ADR 0009
    /// #21), or than its call's (`CallOptions::fuel`), and was discarded
    /// (ADR 0026 #10). Scheme code cannot catch it.
    OutOfFuel {
        /// The fuel the call had used.
        used: u64,
    },
    /// The isolate was entered with `Isolate::with` on the thread that is
    /// already inside it: from a bridge's synchronous part, say (ADR 0026
    /// #4). The isolate is as it was.
    Reentered,
    /// The host asked for a fuel limit on an isolate that does not count
    /// fuel: one made without `HeapConfig::metered` (ADR 0026 #8).
    NotMetered,
    /// A call made with [`call_in`](crate::Callable::call_in) was driven
    /// after the call whose context it continues had returned, failed or
    /// been dropped (ADR 0026 #15).
    CallClosed,
    /// A core primitive panicked, so the isolate may hold a half-updated
    /// object: it is poisoned, and refuses every later call. The host
    /// should drop it. Scheme code cannot catch this, and no Scheme code
    /// runs after it, not even `dynamic-wind` cleanup. The text names the
    /// primitive and what it said (ADR 0016 #9).
    Poisoned(String),
    /// A callback's run escaped to a run it is nested in, which goes on
    /// from there (ADR 0004 #10). The callback's call fails with it once
    /// that run has taken the escape, or never will, which only a bridge
    /// that drives the callback apart from its own future sees: the run
    /// drops the bridge's future as it takes the escape.
    Escaped,
    /// Scheme code raised an error. Until Scheme has conditions, errors
    /// unwind to the host with a backtrace.
    Scheme(Box<SchemeError>),
    /// Source text did not compile: a program, or what it imports (ADR
    /// 0028 #4).
    Compile(Box<vali_syntax::Diagnostic>),
}

impl From<vali_syntax::Diagnostic> for Error {
    fn from(diagnostic: vali_syntax::Diagnostic) -> Error {
        Error::Compile(Box::new(diagnostic))
    }
}

/// Which cap an [`Error::LimitExceeded`] reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Limit {
    /// `HeapConfig::max_symbols`: symbols and keywords interned.
    Symbols,
    /// `HeapConfig::max_syntaxes`: runtime syntax objects alive.
    Syntaxes,
}

impl fmt::Display for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Limit::Symbols => "symbols",
            Limit::Syntaxes => "syntax objects",
        })
    }
}

/// Which predicate, besides `error-object?`, accepts the condition a handler
/// sees for a Scheme error that raised nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Condition {
    /// Only `error-object?`.
    Error,
    /// `file-error?` too.
    File,
    /// `read-error?` too.
    Read,
}

impl Condition {
    /// The code stored in an error object.
    pub(crate) fn code(self) -> i64 {
        match self {
            Condition::Error => 0,
            Condition::File => 1,
            Condition::Read => 2,
        }
    }
}

/// An error raised while running Scheme code.
#[derive(Clone, Debug)]
pub struct SchemeError {
    /// What went wrong.
    pub message: String,
    /// The procedures that were running, innermost first.
    pub backtrace: Vec<Frame>,
    /// What Scheme code raised, if it raised something: an error object
    /// for `error`, or any value for `raise`. Errors from Rust procedures
    /// raise nothing; a handler sees them as error objects with their
    /// message.
    pub raised: Option<Handle>,
    /// Whether `%raise` raised it: an escape straight to the innermost
    /// `%catch`. Any other error from Scheme code first calls the raise
    /// procedure (scheme base) registers, where it happened, while an
    /// exception handler is installed.
    pub(crate) escaping: bool,
    /// What kind of condition a handler sees, when the error raised nothing.
    pub(crate) kind: Condition,
}

/// One frame of a backtrace: the procedure running, and where in its
/// source, if its code carries positions (ADR 0014 #9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    /// The procedure's name.
    pub name: String,
    /// The call it was making, or the instruction that failed, in the
    /// innermost frame.
    pub position: Option<Position>,
}

/// `name (source:line:column)`, or the name alone.
impl fmt::Display for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.position {
            Some(position) => write!(f, "{} ({position})", self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// Where an instruction came from: a source's identity, a line from 1 and a
/// column from 0.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Position {
    /// The source's identity.
    pub source: Box<str>,
    /// The line, from 1.
    pub line: u32,
    /// The column, from 0.
    pub column: u32,
}

/// `source:line:column`, the column from 1, as compilers print positions.
impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}:{}", self.source, self.line, self.column + 1)
    }
}

/// Errors are equal if their messages and backtraces are; what they raised
/// is not compared.
impl PartialEq for SchemeError {
    fn eq(&self, other: &SchemeError) -> bool {
        self.message == other.message && self.backtrace == other.backtrace
    }
}

impl Eq for SchemeError {}

impl Error {
    /// A Scheme error with `message` and no backtrace yet.
    pub fn scheme(message: impl Into<String>) -> Error {
        Error::Scheme(Box::new(SchemeError {
            message: message.into(),
            backtrace: Vec::new(),
            raised: None,
            escaping: false,
            kind: Condition::Error,
        }))
    }

    /// A Scheme error that `file-error?` accepts (R7RS 6.11), for a host
    /// procedure that could not open or use a file. A handler sees an error
    /// object with `message`.
    pub fn file_error(message: impl Into<String>) -> Error {
        Error::with_condition(message, Condition::File)
    }

    /// A Scheme error that `read-error?` accepts (R7RS 6.11), for a host
    /// procedure that met malformed input while reading. A handler sees an
    /// error object with `message`.
    pub fn read_error(message: impl Into<String>) -> Error {
        Error::with_condition(message, Condition::Read)
    }

    fn with_condition(message: impl Into<String>, kind: Condition) -> Error {
        Error::Scheme(Box::new(SchemeError {
            message: message.into(),
            backtrace: Vec::new(),
            raised: None,
            escaping: false,
            kind,
        }))
    }

    /// An error that raises `raised`, described by `message`.
    pub fn raise(message: impl Into<String>, raised: Handle) -> Error {
        Error::Scheme(Box::new(SchemeError {
            message: message.into(),
            backtrace: Vec::new(),
            raised: Some(raised),
            escaping: false,
            kind: Condition::Error,
        }))
    }

    /// An escape that raises `raised` straight to the innermost `%catch`,
    /// described by `message`.
    pub(crate) fn escape(message: impl Into<String>, raised: Handle) -> Error {
        Error::Scheme(Box::new(SchemeError {
            message: message.into(),
            backtrace: Vec::new(),
            raised: Some(raised),
            escaping: true,
            kind: Condition::Error,
        }))
    }

    /// Whether Scheme exception handlers see this error where it happened,
    /// through the raise procedure: whether it is neither an escape nor
    /// the heap running out.
    pub(crate) fn reaches_handlers(&self) -> bool {
        match self {
            Error::Scheme(e) => !e.escaping,
            Error::OutOfMemory
            | Error::Exit(_)
            | Error::OutOfFuel { .. }
            | Error::Reentered
            | Error::NotMetered
            | Error::CallClosed
            | Error::Poisoned(_)
            | Error::Escaped => false,
            _ => true,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::OutOfMemory => f.write_str("out of memory"),
            Error::LimitExceeded(limit) => {
                write!(f, "resource limit reached: too many {limit}")
            }
            Error::WrongIsolate => f.write_str(
                "this handle belongs to another isolate; send the value through a channel to copy it",
            ),
            Error::WrongType { expected } => write!(f, "expected {expected}"),
            Error::OutOfRange => f.write_str("index out of range"),
            Error::Exit(code) => write!(f, "the program exited with code {code}"),
            Error::OutOfFuel { used } => write!(
                f,
                "out of fuel: the run used more than its limit ({used} units)"
            ),
            Error::CallClosed => f.write_str(
                "the call this one continues has returned, so this one cannot run",
            ),
            Error::Reentered => {
                f.write_str("the isolate was entered again on the thread already inside it")
            }
            Error::NotMetered => f.write_str(
                "the isolate does not count fuel: make it with HeapConfig::metered to limit it",
            ),
            Error::Poisoned(what) => write!(f, "the isolate is poisoned: {what}"),
            Error::Escaped => f.write_str("the callback escaped to a run it is nested in"),
            Error::Compile(diagnostic) => diagnostic.fmt(f),
            Error::Scheme(e) => {
                f.write_str(&e.message)?;
                for frame in &e.backtrace {
                    write!(f, "\n  in {frame}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<OutOfMemory> for Error {
    fn from(_: OutOfMemory) -> Error {
        Error::OutOfMemory
    }
}

const SLOTS_PER_CHUNK: usize = 256;
const NONE: u32 = u32::MAX;

/// One root: a value held for Rust, with Rust's count of handles to it.
#[derive(Debug)]
pub(crate) struct Slot {
    /// The value. Only the owning isolate reads or writes it.
    value: AtomicU64,
    /// How many handles point here. Any thread changes it.
    count: AtomicU32,
    /// The next slot in the release stack, while this one is on it.
    next: AtomicU32,
    /// This slot's index in its table.
    index: u32,
}

#[derive(Debug, Default)]
struct Owned {
    chunks: Vec<Box<[Slot]>>,
    free: Vec<u32>,
}

/// An isolate's root slots. Slots live in chunks that never move, so handles
/// point straight at them.
pub(crate) struct RootTable {
    /// The top of the stack of slots whose count reached zero: an index, or
    /// `NONE`. Handles push onto it from any thread; the owner takes the
    /// whole stack at once, so the stack has no ABA problem.
    released: AtomicU32,
    /// Only the owning isolate touches this, through `&mut Cx`.
    owned: UnsafeCell<Owned>,
}

// SAFETY: `released` and each slot's `count` and `next` are atomics, used
// from any thread. `owned` and each slot's `value` are only used by the
// owning isolate, which `&mut Cx` makes exclusive.
unsafe impl Send for RootTable {}
// SAFETY: as above.
unsafe impl Sync for RootTable {}

impl fmt::Debug for RootTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RootTable").finish_non_exhaustive()
    }
}

impl RootTable {
    pub(crate) fn new() -> Arc<RootTable> {
        Arc::new(RootTable {
            released: AtomicU32::new(NONE),
            owned: UnsafeCell::new(Owned::default()),
        })
    }

    /// The owner's part of the table.
    ///
    /// # Safety
    ///
    /// Only the owning isolate may call this, with exclusive access to itself.
    #[allow(clippy::mut_from_ref)]
    unsafe fn owned(&self) -> &mut Owned {
        // SAFETY: passed on to the caller.
        unsafe { &mut *self.owned.get() }
    }

    /// A slot holding `v` with a count of one.
    ///
    /// # Safety
    ///
    /// As for [`RootTable::owned`].
    pub(crate) unsafe fn insert(&self, v: Value) -> NonNull<Slot> {
        // SAFETY: passed on to the caller.
        let owned = unsafe { self.owned() };
        let index = owned.free.pop().unwrap_or_else(|| {
            let start = owned.chunks.len() * SLOTS_PER_CHUNK;
            let chunk = (start..start + SLOTS_PER_CHUNK)
                .map(|i| Slot {
                    value: AtomicU64::new(Value::FALSE.raw()),
                    count: AtomicU32::new(0),
                    next: AtomicU32::new(NONE),
                    index: i as u32,
                })
                .collect();
            owned.chunks.push(chunk);
            owned
                .free
                .extend((start as u32 + 1..(start + SLOTS_PER_CHUNK) as u32).rev());
            start as u32
        });
        let slot =
            &owned.chunks[index as usize / SLOTS_PER_CHUNK][index as usize % SLOTS_PER_CHUNK];
        slot.value.store(v.raw(), Ordering::Relaxed);
        slot.count.store(1, Ordering::Relaxed);
        NonNull::from(slot)
    }

    /// Takes every released slot, frees it, and passes each value it held
    /// to `release`.
    ///
    /// # Safety
    ///
    /// As for [`RootTable::owned`].
    pub(crate) unsafe fn reclaim(&self, mut release: impl FnMut(Value)) {
        if self.released.load(Ordering::Relaxed) == NONE {
            return;
        }
        let mut index = self.released.swap(NONE, Ordering::Acquire);
        // SAFETY: passed on to the caller.
        let owned = unsafe { self.owned() };
        while index != NONE {
            let slot =
                &owned.chunks[index as usize / SLOTS_PER_CHUNK][index as usize % SLOTS_PER_CHUNK];
            // SAFETY: a root slot holds a valid value, which it kept alive.
            let value =
                unsafe { Value::from_raw(slot.value.swap(Value::FALSE.raw(), Ordering::Relaxed)) };
            release(value);
            owned.free.push(index);
            index = slot.next.load(Ordering::Relaxed);
        }
    }

    /// How many slots are in use, for tests and diagnostics.
    ///
    /// # Safety
    ///
    /// As for [`RootTable::owned`].
    pub(crate) unsafe fn live(&self) -> usize {
        // SAFETY: passed on to the caller.
        let owned = unsafe { self.owned() };
        owned.chunks.len() * SLOTS_PER_CHUNK - owned.free.len()
    }

    /// Pushes `slot`, whose count has reached zero, for the owner to free.
    fn push_released(&self, slot: &Slot) {
        let mut head = self.released.load(Ordering::Relaxed);
        loop {
            slot.next.store(head, Ordering::Relaxed);
            match self.released.compare_exchange_weak(
                head,
                slot.index,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(current) => head = current,
            }
        }
    }
}

/// A Scheme value held by Rust code.
pub struct Handle(Inner);

enum Inner {
    Immediate(Value),
    Rooted {
        table: Arc<RootTable>,
        slot: NonNull<Slot>,
        tag: Tag,
    },
}

// SAFETY: a rooted handle only touches its slot's atomic count, and its
// table's release stack, without its owning isolate; the slot lives as long as
// the table, which the handle keeps alive.
unsafe impl Send for Handle {}
// SAFETY: as above; every method on `&Handle` that reads the value goes
// through the owning isolate.
unsafe impl Sync for Handle {}

impl Handle {
    /// A handle to a fixnum, if `n` fits in 61 bits.
    pub fn fixnum(n: i64) -> Option<Handle> {
        Value::fixnum(n).map(|v| Handle(Inner::Immediate(v)))
    }

    /// A handle to a boolean.
    pub fn boolean(b: bool) -> Handle {
        Handle(Inner::Immediate(Value::boolean(b)))
    }

    /// A handle to a character.
    pub fn character(c: char) -> Handle {
        Handle(Inner::Immediate(Value::character(c)))
    }

    /// A handle to the empty list.
    pub fn empty_list() -> Handle {
        Handle(Inner::Immediate(Value::EMPTY_LIST))
    }

    pub(crate) fn immediate(v: Value) -> Handle {
        debug_assert!(!v.is_pointer());
        Handle(Inner::Immediate(v))
    }

    pub(crate) fn rooted(table: Arc<RootTable>, slot: NonNull<Slot>, tag: Tag) -> Handle {
        Handle(Inner::Rooted { table, slot, tag })
    }

    /// The value's tag, which needs no context.
    pub fn tag(&self) -> Tag {
        match &self.0 {
            Inner::Immediate(v) => v.tag(),
            Inner::Rooted { tag, .. } => *tag,
        }
    }

    /// Whether this is a pair.
    pub fn is_pair(&self) -> bool {
        self.tag() == Tag::Pair
    }

    /// The fixnum, if this is one. Needs no context.
    pub fn as_fixnum(&self) -> Option<i64> {
        self.as_immediate()?.as_fixnum()
    }

    /// The boolean, if this is one. Needs no context.
    pub fn as_boolean(&self) -> Option<bool> {
        self.as_immediate()?.as_boolean()
    }

    /// The character, if this is one. Needs no context.
    pub fn as_character(&self) -> Option<char> {
        self.as_immediate()?.as_character()
    }

    fn as_immediate(&self) -> Option<Value> {
        match &self.0 {
            Inner::Immediate(v) => Some(*v),
            Inner::Rooted { .. } => None,
        }
    }

    /// The raw value, if `table` is the owner's root table.
    pub(crate) fn value_in(&self, table: &Arc<RootTable>) -> Result<Value, Error> {
        match &self.0 {
            Inner::Immediate(v) => Ok(*v),
            Inner::Rooted {
                table: own, slot, ..
            } => {
                if !Arc::ptr_eq(own, table) {
                    return Err(Error::WrongIsolate);
                }
                // SAFETY: the slot lives as long as its table, which this
                // handle keeps alive; the caller is the owning isolate. A
                // root slot holds a valid value, which it keeps alive.
                unsafe {
                    let slot = slot.as_ref();
                    Ok(Value::from_raw(slot.value.load(Ordering::Relaxed)))
                }
            }
        }
    }
}

impl Clone for Handle {
    fn clone(&self) -> Handle {
        match &self.0 {
            Inner::Immediate(v) => Handle(Inner::Immediate(*v)),
            Inner::Rooted { table, slot, tag } => {
                // SAFETY: the slot lives as long as its table.
                let count = unsafe { slot.as_ref() }
                    .count
                    .fetch_add(1, Ordering::Relaxed);
                assert!(count < u32::MAX / 2, "too many clones of one handle");
                Handle(Inner::Rooted {
                    table: Arc::clone(table),
                    slot: *slot,
                    tag: *tag,
                })
            }
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if let Inner::Rooted { table, slot, .. } = &self.0 {
            // SAFETY: the slot lives as long as its table.
            let slot = unsafe { slot.as_ref() };
            if slot.count.fetch_sub(1, Ordering::Release) == 1 {
                fence(Ordering::Acquire);
                table.push_released(slot);
            }
        }
    }
}

impl fmt::Debug for Handle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Inner::Immediate(v) => write!(f, "Handle({v:?})"),
            Inner::Rooted { tag, .. } => write!(f, "Handle(#<{tag:?}>)"),
        }
    }
}
