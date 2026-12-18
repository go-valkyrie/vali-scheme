//! Vali's compiler: core forms to run-format bytecode.
//!
//! [`compile`] reads Scheme text and compiles it to a [`Module`] whose body
//! runs the program's forms in order and returns the last one's value.
//! Top-level `define`s make module variables; every other free identifier
//! is a module variable linked to the global of that name when the module
//! is loaded.
//!
//! The expander (ADR 0015) resolves every identifier by sets of scopes and
//! produces the compiler's tree. Everything compiled goes through the IR
//! (ADR 0017): the tree is lowered to it, and the IR is converted to
//! bytecode. The optimiser's passes over the IR come later.

mod ast;
pub mod cache;
mod eval;
mod expand;
mod features;
mod library;
mod loader;
mod loaders;
mod lower;
mod pattern;
mod phase;
pub mod prebuilt;
mod repl;
mod run;

pub use cache::{Cache, CacheReport, CacheStats};
#[doc(hidden)]
pub use expand::MACRO_PRIMITIVES;
pub use library::{LibraryName, NamePart};
pub use loader::{AsyncLoader, Identity, LoadError, Loader, Source};
pub use loaders::{Chain, Directory, Libraries};
pub use repl::Repl;
pub use run::prepare_run;
/// Why source text does not compile (ADR 0028 #4).
pub use vali_syntax::Diagnostic;

use std::sync::Arc;

use vali_bytecode::{Converted, Module};
use vali_syntax::{Datum, Span};

static EAGER_CONVERSION: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether a library's functions are all converted to run-format bytecode
/// as it loads, and not each as it is first called (ADR 0017 #2): on after
/// [`set_eager_conversion`]`(true)`, or if the `VALI_EAGER` environment
/// variable is set and it has not been called. A build that reports every
/// conversion problem before running anything, and the test suite's second
/// pass, want it on.
pub(crate) fn eager_conversion() -> bool {
    use std::sync::atomic::Ordering;
    match EAGER_CONVERSION.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ENV.get_or_init(|| std::env::var_os("VALI_EAGER").is_some())
        }
    }
}

/// Sets whether libraries compiled from now on convert all their functions
/// as they load (`true`) or each as it is first called (`false`, the
/// default), whatever `VALI_EAGER` says. It is process-wide.
pub fn set_eager_conversion(eager: bool) {
    EAGER_CONVERSION.store(
        if eager { 2 } else { 1 },
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// A compiled program: the libraries it needs, each after the libraries it
/// imports, and its body.
#[derive(Debug)]
pub struct Program {
    /// Each library, with its identity.
    pub libraries: Vec<(Identity, Converted)>,
    /// The identity of each library by each name the program and its
    /// libraries imported it under, which [`load`] gives the isolate, so a
    /// host can name a library as its source does (ADR 0026 #5).
    pub library_names: Vec<(LibraryName, Identity)>,
    /// What each library exports, by external name, which [`load`] gives
    /// the isolate, so a host calls exports by the names libraries give
    /// them.
    pub interfaces: Interfaces,
    /// The program's body.
    pub body: Module,
    /// What syntax objects at run time need, if the program or a library
    /// uses them: [`load`] gives it to the isolate.
    pub syntax: Option<SyntaxData>,
    /// The native libraries among `libraries`, which [`load`] registers
    /// with the isolate before their modules run (ADR 0016 #8).
    pub natives: Vec<(Identity, std::sync::Arc<vali_runtime::NativeLibrary>)>,
    /// What `eval` needs, if the program imports `(scheme eval)`: the
    /// expander that compiled it, which [`load`] keeps in the isolate.
    pub evaluator: Option<Evaluator>,
    /// The body's IR as lowered, before it was optimised, for Vali's own
    /// tests.
    #[doc(hidden)]
    pub ir: Option<vali_dist::Module>,
    /// Each library's artifact, in the order they were compiled, when
    /// [`compile_program_with`] was asked for them.
    #[doc(hidden)]
    pub artifacts: Vec<(Identity, Vec<u8>)>,
    /// The libraries loaded from artifacts rather than compiled.
    #[doc(hidden)]
    pub loaded: Vec<Identity>,
    /// The libraries whose source the import graph was read from; a
    /// standard library with a prebuilt artifact is not among them.
    #[doc(hidden)]
    pub read: Vec<Identity>,
    /// What [`compile_program_cached`] did with its cache; empty
    /// otherwise.
    pub cache: CacheReport,
}

/// Library artifacts to use in place of compiling libraries, by identity,
/// and whether to write the artifacts of those compiled (ADR 0001 #5).
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct Artifacts {
    pub read: std::collections::HashMap<String, Vec<u8>>,
    pub write: bool,
}

/// As [`compile_internal_program`], loading each library that `artifacts`
/// has an artifact for from it rather than compiling it, and writing each
/// library's artifact if asked. For Vali's own tests and build.
#[doc(hidden)]
pub fn compile_program_with(
    source: &str,
    identity: &Identity,
    loader: &impl Loader,
    artifacts: &Artifacts,
) -> Result<Program, Diagnostic> {
    compile_sync(source, identity, loader, artifacts, None, true)
}

/// Lets a program import `(vali primitive)`'s internal names, and imports
/// them implicitly if it has no `import` form.
fn make_internal(program: &mut loader::Program) {
    program.internal = true;
    if program.implicit {
        // Only the internal names: (scheme base) exports the others.
        let internal = vali_runtime::primitive_names()
            .into_iter()
            .chain(phase::SYNTAX_PROCEDURES.iter().copied())
            .chain(eval::EVAL_PROCEDURES.iter().copied())
            .filter(|n| n.starts_with('%'))
            .map(str::to_owned)
            .collect();
        program.imports.push(library::ImportSet::Only(
            Box::new(library::ImportSet::Library(
                LibraryName::new(["vali", "primitive"]),
                None,
            )),
            internal,
        ));
    }
}

/// Why building a program stopped.
enum Attempt {
    Failed(Diagnostic),
    /// Expansion met a `cond-expand` test of a library that only it could
    /// name, as a macro's argument, which the import graph's walk did not
    /// ask the loader about. The answer is the loader's: fetch the graph
    /// again with it, and build again.
    Need(LibraryName, String),
}

impl From<Diagnostic> for Attempt {
    fn from(e: Diagnostic) -> Attempt {
        Attempt::Failed(e)
    }
}

/// The failure for a library expansion asks about again after it was
/// answered, which would loop for ever.
fn asked_twice(name: &LibraryName) -> Diagnostic {
    Diagnostic::new(format!(
        "library {name}: asked about again after it was answered"
    ))
}

/// Reads, fetches and builds the program `source` with a synchronous
/// loader, once more for each library a `cond-expand` asks about that the
/// walk did not (`Attempt::Need`).
fn compile_sync(
    source: &str,
    identity: &Identity,
    loader: &impl Loader,
    artifacts: &Artifacts,
    cache: Option<&Cache>,
    internal: bool,
) -> Result<Program, Diagnostic> {
    let mut seed = loader::Available::new();
    loop {
        let mut sources = vali_syntax::Sources::new();
        let mut program = loader::program(&read(source, identity.as_str(), &mut sources)?)
            .map_err(|e| e.located(&sources))?;
        if internal {
            make_internal(&mut program);
        }
        let graph = loader::fetch_seeded(&program, identity, loader, &mut sources, &seed)
            .map_err(|e| e.located(&sources))?;
        match build(&program, graph, identity, sources, artifacts, cache) {
            Ok(built) => return Ok(built),
            Err(Attempt::Failed(e)) => return Err(e),
            Err(Attempt::Need(name, importer)) => {
                if seed.contains_key(&name) {
                    return Err(asked_twice(&name));
                }
                let found = loader::ask(&program, &importer, &name, loader);
                seed.insert(name, found);
            }
        }
    }
}

/// The expander that compiled a program that imports `(scheme eval)`,
/// with all it knows of the program's libraries, which `eval` expands new
/// code against (ADR 0013 #7: programs that cannot evaluate code keep
/// nothing).
pub struct Evaluator(Box<eval::Evaluator>);

impl std::fmt::Debug for Evaluator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Evaluator")
    }
}

/// The scopes, bindings and compiled patterns and templates that syntax
/// objects at run time need (ADR 0015 #10). Kept in memory for now: an
/// isolate holds one program's at a time, and loading another replaces it.
#[derive(Clone)]
pub struct SyntaxData(phase::Shared);

impl std::fmt::Debug for SyntaxData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SyntaxData")
    }
}

/// Whether `module` calls the procedures syntax objects at run time use.
pub(crate) fn uses_syntax(module: &Module) -> bool {
    module.variables.iter().any(|v| {
        v.link == vali_bytecode::Link::Primitive && phase::SYNTAX_PRIMITIVES.contains(&&*v.name)
    })
}

/// A loader with no libraries.
struct NoLibraries;

impl Loader for NoLibraries {
    fn load(
        &self,
        _name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok(None)
    }
}

/// Reads `source`, registered in `sources` as `identity`.
fn read(
    source: &str,
    identity: &str,
    sources: &mut vali_syntax::Sources,
) -> Result<Vec<Datum>, Diagnostic> {
    let id = sources.add(identity, source);
    let read = vali_syntax::read(source, id);
    if let Some(e) = read.errors.first() {
        let error = Diagnostic {
            message: format!("read: {}", e.kind),
            span: Some(Span {
                source: id,
                range: e.range,
            }),
            location: None,
        };
        return Err(error.located(sources));
    }
    Ok(read.datums)
}

/// Reads and compiles `source`, a program that imports only standard
/// libraries, as a module named `name`. The module must not need any
/// library's variables at run time: standard libraries that only provide
/// macros and the procedures implemented in Rust, as `(scheme base)` does,
/// need nothing loaded. Otherwise, use [`compile_program`] and [`load`].
pub fn compile(source: &str, name: &str) -> Result<Module, Diagnostic> {
    let program = compile_program(source, &Identity::new(name), &NoLibraries)?;
    let linked = program.body.variables.iter().find_map(|v| match &v.link {
        vali_bytecode::Link::Imported(library) => Some(library),
        _ => None,
    });
    if program.syntax.is_some() {
        return Err(Diagnostic::new(
            "the program uses syntax objects at run time: use compile_program and load",
        ));
    }
    if let Some(library) = linked {
        return Err(Diagnostic::new(format!(
            "the program uses the library {library} at run time: use compile_program and load"
        )));
    }
    Ok(program.body)
}

/// Reads and compiles the program `source`, whose identity is `identity`,
/// with the libraries it imports from `loader`.
pub fn compile_program(
    source: &str,
    identity: &Identity,
    loader: &impl Loader,
) -> Result<Program, Diagnostic> {
    compile_sync(source, identity, loader, &Artifacts::default(), None, false)
}

/// As [`compile_program`], for Vali's own tests: the program may import
/// `(vali primitive)`, and does implicitly if it has no `import` form.
#[doc(hidden)]
pub fn compile_internal_program(
    source: &str,
    identity: &Identity,
    loader: &impl Loader,
) -> Result<Program, Diagnostic> {
    compile_program_with(source, identity, loader, &Artifacts::default())
}

/// As [`compile_program`], with an asynchronous loader: the import graph
/// is fetched first, awaiting the loader, then compiled.
pub async fn compile_program_async(
    source: &str,
    identity: &Identity,
    loader: &impl AsyncLoader,
) -> Result<Program, Diagnostic> {
    let mut seed = loader::Available::new();
    loop {
        let mut sources = vali_syntax::Sources::new();
        let program = loader::program(&read(source, identity.as_str(), &mut sources)?)
            .map_err(|e| e.located(&sources))?;
        let graph = loader::fetch_async_seeded(&program, identity, loader, &mut sources, &seed)
            .await
            .map_err(|e| e.located(&sources))?;
        match build(
            &program,
            graph,
            identity,
            sources,
            &Artifacts::default(),
            None,
        ) {
            Ok(built) => return Ok(built),
            Err(Attempt::Failed(e)) => return Err(e),
            Err(Attempt::Need(name, importer)) => {
                if seed.contains_key(&name) {
                    return Err(asked_twice(&name));
                }
                let found = loader::ask_async(&program, &importer, &name, loader).await;
                seed.insert(name, found);
            }
        }
    }
}

/// Expands and compiles each library of the graph, or loads it from its
/// artifact, then the program.
fn build(
    program: &loader::Program,
    graph: loader::Graph,
    identity: &Identity,
    sources: vali_syntax::Sources,
    artifacts: &Artifacts,
    cache: Option<&Cache>,
) -> Result<Program, Attempt> {
    // The libraries a cache may hold: those a host served from source it
    // read, not Vali's own, native or the program's own.
    let cacheable: Vec<(Identity, vali_dist::Digest)> = match cache {
        Some(_) => graph
            .libraries
            .iter()
            .filter(|l| !l.own && l.native.is_none() && l.form.is_some())
            .filter_map(|l| Some((l.identity.clone(), l.source?)))
            .collect(),
        None => Vec::new(),
    };
    let mut report = CacheReport::default();
    let read = graph
        .libraries
        .iter()
        .filter(|l| l.form.is_some() && l.native.is_none())
        .map(|l| l.identity.clone())
        .collect();
    let mut expander = expand::Expander::new()?;
    expander.sources = sources;
    let caching = cache.map(|cache| (cache, &cacheable[..]));
    let library_names = graph
        .by_name
        .iter()
        .map(|(name, &i)| (name.clone(), graph.libraries[i].identity.clone()))
        .collect();
    match expand_all(
        &mut expander,
        program,
        graph,
        identity,
        &artifacts.read,
        caching,
        &mut report,
    ) {
        Ok((libraries, body, natives, names_eval)) => {
            let ir = expander.last_lowered.take();
            let loaded = libraries
                .iter()
                .filter(|(identity, _)| expander.loaded_from_artifact(identity.as_str()))
                .map(|(identity, _)| identity.clone())
                .collect();
            let mut written = Vec::new();
            if artifacts.write {
                for (identity, _) in &libraries {
                    if natives.iter().any(|(i, _)| i == identity) {
                        continue;
                    }
                    let unit = expander
                        .unit_of(identity.as_str())
                        .expect("every library is a unit");
                    let bytes = expander
                        .library_artifact(unit)
                        .map_err(|e| e.located(&expander.sources))?;
                    written.push((identity.clone(), bytes));
                }
            }
            if let Some(cache) = cache {
                let mut wrote = false;
                for (library, source) in &cacheable {
                    if report.hits.contains(library) {
                        continue;
                    }
                    let unit = expander
                        .unit_of(library.as_str())
                        .expect("every library is a unit");
                    // A library whose artifact cannot be made, as one whose
                    // syntax export holds more datum labels than an
                    // artifact may, is left out.
                    let bytes = match expander.library_artifact(unit) {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            report.failed.push((library.clone(), e.message));
                            continue;
                        }
                    };
                    match cache.put(library.as_str(), source, &bytes) {
                        Ok(()) => {
                            wrote = true;
                            report.stored.push(library.clone());
                        }
                        Err(e) => report.failed.push((library.clone(), e.to_string())),
                    }
                }
                if wrote {
                    let _ = cache.prune();
                }
            }
            let interfaces = libraries
                .iter()
                .map(|(identity, _)| {
                    (
                        identity.clone(),
                        expander.exported_interface(identity.as_str()),
                    )
                })
                .collect();
            let syntax = (uses_syntax(&body) || libraries.iter().any(|(_, m)| uses_syntax(m)))
                .then(|| SyntaxData(expander.syntax_data()));
            let evaluator = names_eval.then(|| Evaluator(Box::new(eval::Evaluator::new(expander))));
            Ok(Program {
                libraries,
                library_names,
                interfaces,
                body,
                syntax,
                natives,
                evaluator,
                ir,
                artifacts: written,
                loaded,
                read,
                cache: report,
            })
        }
        Err(e) => Err(match expander.take_needed() {
            Some((name, importer)) => Attempt::Need(name, importer),
            None => Attempt::Failed(e.located(&expander.sources)),
        }),
    }
}

/// As [`compile_program`], reusing the libraries `cache` has compiled and
/// storing the ones it does not (ADR 0001 #10). Each library loaded from
/// the cache is checked as an artifact always is, so an entry that is
/// stale or damaged, or fails validation, is refused, the library is compiled
/// from source, and its entry is replaced; [`Program::cache`] says which
/// it was for each library. The cache is only ever an optimisation: what
/// cannot be written is reported there, not raised.
pub fn compile_program_cached(
    source: &str,
    identity: &Identity,
    loader: &impl Loader,
    cache: &Cache,
) -> Result<Program, Diagnostic> {
    compile_sync(
        source,
        identity,
        loader,
        &Artifacts::default(),
        Some(cache),
        false,
    )
}

/// What expanding a program and its libraries gives: the libraries'
/// modules, the program's, its native libraries, and whether it imports
/// `(scheme eval)`.
type Expanded = (
    Vec<(Identity, Converted)>,
    Module,
    Vec<(Identity, std::sync::Arc<vali_runtime::NativeLibrary>)>,
    bool,
);

fn expand_all(
    expander: &mut expand::Expander,
    program: &loader::Program,
    graph: loader::Graph,
    identity: &Identity,
    artifacts: &std::collections::HashMap<String, Vec<u8>>,
    cache: Option<(&Cache, &[(Identity, vali_dist::Digest)])>,
    report: &mut CacheReport,
) -> Result<Expanded, Diagnostic> {
    expander.set_includes(graph.includes);
    expander.add_available(graph.available);
    let names_eval = graph
        .by_name
        .contains_key(&LibraryName::new(["scheme", "eval"]));
    let mut names: Vec<Vec<LibraryName>> = vec![Vec::new(); graph.libraries.len()];
    for (name, i) in graph.by_name {
        names[i].push(name);
    }
    let mut libraries = Vec::new();
    let natives: Vec<_> = graph
        .libraries
        .iter()
        .filter_map(|l| Some((l.identity.clone(), l.native.clone()?)))
        .collect();
    for (identity, library) in &natives {
        expander.add_native(identity.as_str(), std::sync::Arc::clone(library));
    }
    for (library, names) in graph.libraries.iter().zip(names) {
        for name in names {
            expander.name_next(name);
        }
        let identity = library.identity.as_str();
        let cached = cache.and_then(|(cache, cacheable)| {
            let (_, source) = cacheable.iter().find(|(i, _)| i == &library.identity)?;
            cache.get(identity, source)
        });
        let module = match (artifacts.get(identity), cached) {
            (Some(bytes), _) => {
                expander.load_library(identity, bytes, library.own, library.source)?
            }
            // An entry that is refused is compiled over, and replaced.
            (None, Some(bytes)) => {
                match expander.load_library(identity, &bytes, false, library.source) {
                    Ok(module) => {
                        report.hits.push(library.identity.clone());
                        module
                    }
                    Err(e) => {
                        // Refused for want of an answer: ask, rather than
                        // compile what the answer may make a hit.
                        if expander.needs_answer() {
                            return Err(e);
                        }
                        report.refused.push((library.identity.clone(), e.message));
                        compile_library(expander, library)?
                    }
                }
            }
            (None, None) => compile_library(expander, library)?,
        };
        libraries.push((library.identity.clone(), module));
    }
    let body = expander.program(
        identity.as_str(),
        &program.imports,
        program.implicit,
        &program.body,
        program.internal,
    )?;
    Ok((libraries, body, natives, names_eval))
}

/// Loads a compiled program into `cx`: each library not there already is
/// loaded, run and registered under its identity, then the body is loaded.
/// Returns the body's module, to run. If the program imports `(scheme
/// eval)`, evaluated code reaches Vali's own libraries and those the
/// program loaded; [`load_with`] lets it reach the host's too.
pub fn load<S: vali_runtime::Strategy>(
    cx: &mut vali_runtime::Cx<S>,
    program: Program,
) -> Result<vali_runtime::ModuleId, vali_runtime::Error> {
    load_inner(cx, program, None)
}

/// As [`load_with`], with an asynchronous loader: `eval` awaits it to
/// fetch what evaluated code imports, before expanding (ADR 0026 #28), so
/// only a run a [`Call`](vali_runtime::Call) drives can evaluate code
/// that imports a library the loader is slow to give.
pub fn load_with_async<S: vali_runtime::Strategy>(
    cx: &mut vali_runtime::Cx<S>,
    program: Program,
    loader: impl AsyncLoader + Send + Sync + 'static,
) -> Result<vali_runtime::ModuleId, vali_runtime::Error> {
    load_inner(cx, program, Some(Arc::new(eval::AsyncOf(loader))))
}

/// As [`load`], keeping `loader` for `eval`: evaluated code that imports a
/// library not loaded yet fetches it there, and what it includes is read
/// there too.
pub fn load_with<S: vali_runtime::Strategy>(
    cx: &mut vali_runtime::Cx<S>,
    program: Program,
    loader: std::sync::Arc<dyn Loader + Send + Sync>,
) -> Result<vali_runtime::ModuleId, vali_runtime::Error> {
    load_inner(cx, program, Some(Arc::new(eval::SyncLoader(loader))))
}

/// Merges a program's syntax data for run time into the isolate's, so the
/// syntax objects of programs loaded before keep their meaning.
pub(crate) fn merge_syntax_data<S: vali_runtime::Strategy>(
    cx: &mut vali_runtime::Cx<S>,
    shared: phase::Shared,
) -> Result<(), vali_runtime::Error> {
    let existing = cx.set_expander_data(None).and_then(|data| {
        (data as Box<dyn std::any::Any>)
            .downcast::<phase::Shared>()
            .ok()
    });
    let merged = match existing {
        Some(mut into) => {
            let merged = expand::merge_syntax(&mut into, shared);
            let failed = merged.err();
            cx.set_expander_data(Some(into));
            return match failed {
                Some(e) => Err(vali_runtime::Error::scheme(e.to_string())),
                None => Ok(()),
            };
        }
        None => shared,
    };
    cx.set_expander_data(Some(Box::new(merged)));
    Ok(())
}

fn load_inner<S: vali_runtime::Strategy>(
    cx: &mut vali_runtime::Cx<S>,
    program: Program,
    loader: Option<Arc<dyn eval::EvalLoader>>,
) -> Result<vali_runtime::ModuleId, vali_runtime::Error> {
    let Linked {
        libraries,
        body,
        names,
    } = link(cx, program, loader)?;
    names.record(cx, &libraries)?;
    for (identity, module) in libraries {
        // The isolate has it already, as `record` checked.
        if cx.library(identity.as_str()).is_some() {
            continue;
        }
        let id = cx.load_converted(module)?;
        cx.run(id)?;
        cx.register_library(identity.as_str(), id);
    }
    cx.load(body)
}

/// What each library exports, by identity and external name.
type Interfaces = Vec<(Identity, Vec<(String, vali_runtime::Exported)>)>;

/// What a program leaves to load once `link` has set the isolate up.
pub(crate) struct Linked {
    /// Its libraries, each after those it imports.
    pub(crate) libraries: Vec<(Identity, Converted)>,
    pub(crate) body: Module,
    pub(crate) names: Names,
}

/// The names a program imports its libraries by, and what they export,
/// which the host reaches them through (ADR 0026 #5).
pub(crate) struct Names {
    names: Vec<(LibraryName, Identity)>,
    interfaces: Interfaces,
}

impl Names {
    /// Records them in `cx`, just before `libraries`, the program's, are
    /// loaded. A library the isolate has must be the one the program was
    /// compiled against: linking to another of the same name would be
    /// wrong silently. If one is not, this fails with nothing recorded, so
    /// the names keep meaning the libraries that are loaded.
    pub(crate) fn record<S: vali_runtime::Strategy>(
        self,
        cx: &mut vali_runtime::Cx<S>,
        libraries: &[(Identity, Converted)],
    ) -> Result<(), vali_runtime::Error> {
        for (identity, module) in libraries {
            if let Some(id) = cx.library(identity.as_str())
                && !cx.is_loaded_from(id, module)
            {
                return Err(vali_runtime::Error::scheme(format!(
                    "library {identity} is already loaded, compiled differently: \
                     this program was compiled against another version of it"
                )));
            }
        }
        for (name, identity) in &self.names {
            cx.name_library(&name.parts(), identity.as_str());
        }
        for (identity, exports) in self.interfaces {
            cx.set_interface(identity.as_str(), exports);
        }
        Ok(())
    }
}

/// Gives `cx` what `program` needs besides its libraries' modules and its
/// body: its evaluator, syntax data and native libraries. Returns what is
/// left to load.
pub(crate) fn link<S: vali_runtime::Strategy>(
    cx: &mut vali_runtime::Cx<S>,
    mut program: Program,
    loader: Option<Arc<dyn eval::EvalLoader>>,
) -> Result<Linked, vali_runtime::Error> {
    phase::install(cx)?;
    if let Some(Evaluator(mut evaluator)) = program.evaluator.take() {
        evaluator.loader = loader;
        cx.set_evaluator(Some(evaluator));
    }
    if let Some(SyntaxData(shared)) = program.syntax {
        merge_syntax_data(cx, shared)?;
    }
    for (identity, library) in program.natives {
        cx.register_native_library(identity.as_str(), library);
    }
    Ok(Linked {
        libraries: program.libraries,
        body: program.body,
        names: Names {
            names: program.library_names,
            interfaces: program.interfaces,
        },
    })
}

/// Compiles `library`, or loads it from its prebuilt artifact if it is one
/// of Vali's own and was not served by a host. A prebuilt artifact that
/// does not fit, because what it was compiled against differs, is set
/// aside and the library compiled from source, which the import graph
/// did not read if it meant to load the artifact.
pub(crate) fn compile_library(
    expander: &mut expand::Expander,
    library: &loader::Library,
) -> Result<Converted, Diagnostic> {
    let identity = library.identity.as_str();
    if library.own
        && let Some(bytes) = prebuilt::artifact(identity)
        && let Ok(module) = expander.load_library(identity, bytes, true, library.source)
    {
        return Ok(module);
    }
    match &library.form {
        Some(form) => expander.library(identity, form, library.own, library.source),
        None => {
            let form = loader::standard_form(&library.name, &mut expander.sources)?;
            expander.library(identity, &form, library.own, None)
        }
    }
}

/// The names of Vali's own libraries written in Scheme, which
/// `vali-stdlib` compiles ahead of time.
#[doc(hidden)]
pub fn standard_libraries() -> Vec<LibraryName> {
    loader::standard_names()
}
