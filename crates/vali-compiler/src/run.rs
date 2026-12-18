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

use vali_bytecode::{Arity, Converted, Module};
use vali_runtime::{Cx, Error, Handle, RustObject, Strategy, Value};

use crate::library::LibraryName;
use crate::loader::{Identity, LoadError, Loader, Source};
use crate::{Program, compiled_differently};

/// The identity the runner's module is registered under, once per isolate.
const RUNNER_IDENTITY: &str = "vali:program-runner";

/// The runner: `(%run-program pending)`.
const RUNNER: &str = "
(define (%run-program pending)
  (let ((prepared (%program-prepare pending)))
    (let loop ((rest (car prepared)))
      (if (pair? rest)
          (begin
            ((cdr (car rest)))
            (%eval-instantiated (car (car rest)))
            (loop (cdr rest)))))
    ((cdr prepared))))";

/// A program's libraries, each with its identity, and its body.
type Modules = (Vec<(Identity, Converted)>, Module);

/// A program's modules, until its run loads them.
struct Pending(Mutex<Option<Modules>>);

impl RustObject for Pending {
    const NAME: &'static str = "pending-program";
}

/// Serves nothing: the runner imports only `(vali primitive)`.
struct Nothing;

impl Loader for Nothing {
    fn load(&self, _: &LibraryName, _: Option<&Identity>) -> Result<Option<Source>, LoadError> {
        Ok(None)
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
    let (libraries, body) = crate::link(cx, program, Some(loader))?;
    let runner = runner(cx)?;
    let pending = cx.object(Pending(Mutex::new(Some((libraries, body)))))?;
    Ok((runner, pending))
}

/// The isolate's runner, loaded the first time it is needed.
fn runner<S: Strategy>(cx: &mut Cx<S>) -> Result<Handle, Error> {
    let id = match cx.library(RUNNER_IDENTITY) {
        Some(id) => id,
        None => {
            let program =
                crate::compile_internal_program(RUNNER, &Identity::new(RUNNER_IDENTITY), &Nothing)?;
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
    let (libraries, body) = cx
        .with_object(&pending, |p: &mut Pending| {
            p.0.lock().unwrap_or_else(|e| e.into_inner()).take()
        })
        .map_err(|_| Error::scheme("expected a pending program"))?
        .ok_or_else(|| Error::scheme("the program has already run"))?;
    let mut bodies = Vec::new();
    let loaded = load(cx, libraries, body, &mut bodies);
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

/// Loads `libraries` the isolate does not have, registering each
/// instantiating and adding its body to `bodies`, then `body`, whose
/// thunk it returns.
fn load<S: Strategy>(
    cx: &mut Cx<S>,
    libraries: Vec<(Identity, Converted)>,
    body: Module,
    bodies: &mut Vec<(Identity, Handle)>,
) -> Result<Handle, Error> {
    for (identity, module) in libraries {
        if cx.instantiating_elsewhere(identity.as_str()) {
            return Err(Error::scheme(format!(
                "library {identity} is being instantiated by another call: \
                 run this program once that call is done"
            )));
        }
        if let Some(id) = cx.library(identity.as_str()) {
            if !cx.is_loaded_from(id, &module) {
                return Err(compiled_differently(&identity));
            }
            continue;
        }
        let id = cx.load_converted(module)?;
        cx.register_instantiating(identity.as_str(), id);
        bodies.push((identity, cx.module_body(id)?));
    }
    let id = cx.load(body)?;
    cx.module_body(id)
}
