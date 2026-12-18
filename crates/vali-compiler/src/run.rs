//! Running a program as one call (ADR 0028 #6): its libraries' bodies and
//! its own body, all in the call, metered, able to pause and to await.
//!
//! [`prepare_run`] gives the isolate what the program needs besides its
//! modules, and returns a procedure and its argument: a runner, and the
//! program's modules held as a Rust object. Calling the runner loads the
//! libraries the isolate does not have, registering each instantiating as
//! `eval` does (ADR 0026 #29), runs each body and marks it instantiated,
//! then runs the program's body in tail position. A library whose body
//! does not return, because it failed or its call was dropped, is
//! abandoned when the run ends, so a later program loads it afresh.

use std::sync::{Arc, Mutex};

use vali_bytecode::Arity;
use vali_runtime::bridge::{Answer, Context, FromScheme};
use vali_runtime::{Cx, Error, Handle, LibrarySettled, RustObject, Strategy, Value};

use crate::library::LibraryName;
use crate::loader::{Identity, LoadError, Loader, Source};
use crate::{Linked, Program};

/// The identity the runner's module is registered under, once per isolate.
const RUNNER_IDENTITY: &str = "vali:program-runner";

/// The runner: `(%run-program pending)`. Preparing gives `#f` while a
/// library the program needs is being instantiated by another task: the
/// runner waits for it, then prepares again (ADR 0026 #29).
const RUNNER: &str = "
(import (scheme base)
        (only (vali primitive) %program-prepare %eval-instantiated)
        (only (vali eval fetch) %program-wait))
(define (%prepare pending)
  (let ((prepared (%program-prepare pending)))
    (if prepared
        prepared
        (begin (%program-wait pending) (%prepare pending)))))
(define (%run-program pending)
  (let ((prepared (%prepare pending)))
    (let loop ((rest (car prepared)))
      (if (pair? rest)
          (begin
            ((cdr (car rest)))
            (%eval-instantiated (car (car rest)))
            (loop (cdr rest)))))
    ((cdr prepared))))";

/// A program's modules, until its run loads them, and the libraries its
/// run waits for first.
struct Pending(Arc<PendingState>);

struct PendingState {
    modules: Mutex<Option<Linked>>,
    /// Set by `%program-prepare`, taken by `%program-wait`.
    waits: Mutex<Vec<LibrarySettled>>,
}

impl RustObject for Pending {
    const NAME: &'static str = "pending-program";
}

/// A pending program, as `%program-wait`'s parameter.
pub(crate) struct PendingRef(Arc<PendingState>);

impl FromScheme for PendingRef {
    const EXPECTED: &'static str = "a pending program";

    unsafe fn from_scheme(cx: &mut dyn Context, v: Value) -> Option<Self> {
        // SAFETY: passed on to the caller; the borrow is released below.
        unsafe {
            let object = cx
                .borrow_object(v, std::any::TypeId::of::<Pending>(), false)
                .ok()?;
            let pending = object
                .as_ref()
                .as_any()
                .downcast_ref::<Pending>()
                .map(|p| PendingRef(Arc::clone(&p.0)));
            cx.release_object(v);
            pending
        }
    }
}

/// `(%program-wait pending)`: waits for the libraries `%program-prepare`
/// found another task instantiating, until each has settled.
pub(crate) fn program_wait(pending: PendingRef) -> Answer<()> {
    let waits = std::mem::take(&mut *lock(&pending.0.waits));
    if waits.is_empty() {
        return Answer::Now(());
    }
    Answer::later(async move {
        for settled in waits {
            settled.await;
        }
    })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serves the runner's one import, `(vali eval fetch)`, for
/// `%program-wait`.
struct RunnerLoader;

impl Loader for RunnerLoader {
    fn load(&self, name: &LibraryName, _: Option<&Identity>) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(vali eval fetch)").then(|| {
            Source::native(
                Identity::new(crate::eval::FETCH_IDENTITY),
                crate::eval::fetch_library(),
            )
        }))
    }
}

/// Prepares `program` to run in `cx` as one call: gives `cx` what it
/// needs besides its modules, keeping `loader` for `eval`, and returns the
/// procedure to call and the argument to call it with.
pub fn prepare_run<S: Strategy>(
    cx: &mut Cx<S>,
    program: Program,
    loader: Arc<dyn Loader + Send + Sync>,
) -> Result<(Handle, Handle), Error> {
    let loader: Arc<dyn crate::eval::EvalLoader> = Arc::new(crate::eval::SyncLoader(loader));
    let linked = crate::link(cx, program, Some(loader))?;
    let runner = runner(cx)?;
    let pending = cx.object(Pending(Arc::new(PendingState {
        modules: Mutex::new(Some(linked)),
        waits: Mutex::new(Vec::new()),
    })))?;
    Ok((runner, pending))
}

/// The isolate's runner, loaded the first time it is needed.
fn runner<S: Strategy>(cx: &mut Cx<S>) -> Result<Handle, Error> {
    let id = match cx.library(RUNNER_IDENTITY) {
        Some(id) => id,
        None => {
            let program = crate::compile_internal_program(
                RUNNER,
                &Identity::new(RUNNER_IDENTITY),
                &RunnerLoader,
            )?;
            let id = crate::load(cx, program)?;
            cx.run(id)?;
            cx.register_library(RUNNER_IDENTITY, id);
            id
        }
    };
    cx.variable(id, "%run-program")
        .ok_or_else(|| Error::scheme("the program runner defines no %run-program"))
}

/// Binds `%program-prepare` in `cx`.
pub(crate) fn install<S: Strategy>(cx: &mut Cx<S>) -> Result<(), Error> {
    cx.define_primitive("%program-prepare", Arity::exactly(1), program_prepare)
}

/// `(%program-prepare pending)`: loads the program's libraries the isolate
/// does not have, each registered instantiating by the running call, and
/// its body. Returns `((identity . body) ...)`, the libraries' bodies to
/// run in order, paired with the program's body.
fn program_prepare<S: Strategy>(cx: &mut Cx<S>, args: &[Value]) -> Result<Value, Error> {
    // SAFETY: arguments are valid values.
    let pending = unsafe { cx.root(args[0]) };
    let state = cx
        .with_object(&pending, |p: &mut Pending| Arc::clone(&p.0))
        .map_err(|_| Error::scheme("expected a pending program"))?;
    // A library another task is instantiating is linked to by none but
    // that task until its body returns: wait for it, loading nothing now
    // (ADR 0026 #29).
    let busy: Vec<Identity> = lock(&state.modules)
        .as_ref()
        .ok_or_else(|| Error::scheme("the program has already run"))?
        .libraries
        .iter()
        .filter(|(identity, _)| cx.instantiating_elsewhere(identity.as_str()))
        .map(|(identity, _)| identity.clone())
        .collect();
    if !busy.is_empty() {
        *lock(&state.waits) = busy
            .iter()
            .map(|identity| cx.library_settled(identity.as_str()))
            .collect();
        return Ok(Value::FALSE);
    }
    let linked = lock(&state.modules)
        .take()
        .ok_or_else(|| Error::scheme("the program has already run"))?;
    let mut bodies = Vec::new();
    let loaded = load(cx, linked, &mut bodies);
    let prepared = loaded.and_then(|body| {
        let mut list = Handle::empty_list();
        for (identity, body) in bodies.iter().rev() {
            let identity = cx.string(identity.as_str())?;
            let library = cx.cons(&identity, body)?;
            list = cx.cons(&library, &list)?;
        }
        let prepared = cx.cons(&list, &body)?;
        cx.get(&prepared)
    });
    if prepared.is_err() {
        // No body will run: nothing may link to these libraries.
        for (identity, _) in &bodies {
            cx.abandon_instantiating(identity.as_str());
        }
    }
    prepared
}

/// Loads the program's libraries the isolate does not have, registering
/// each instantiating and adding its body to `bodies`, then the program's
/// own body, whose thunk it returns.
fn load<S: Strategy>(
    cx: &mut Cx<S>,
    linked: Linked,
    bodies: &mut Vec<(Identity, Handle)>,
) -> Result<Handle, Error> {
    let Linked {
        libraries,
        body,
        names,
    } = linked;
    names.record(cx, &libraries)?;
    for (identity, module) in libraries {
        // The isolate has it already, as `record` checked.
        if cx.library(identity.as_str()).is_some() {
            continue;
        }
        let id = cx.load_converted(module)?;
        cx.register_instantiating(identity.as_str(), id);
        bodies.push((identity, cx.module_body(id)?));
    }
    let id = cx.load(body)?;
    cx.module_body(id)
}
