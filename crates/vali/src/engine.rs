//! The engine and the isolates it makes (ADR 0028 #2 and #5 to #7).

use std::marker::PhantomData;
use std::sync::Arc;

use vali_compiler::{Cache, Chain, Identity, LibraryName, Loader, Program};
use vali_runtime::bridge::FromScheme;
use vali_runtime::{
    Call, CallOptions, Callable, DefaultStrategy, Error, HeapConfig, IntoArgs, Runtime, SchemeFn,
    Smol, Strategy,
};

/// What compiling needs, shared by the isolates made from it: the loaders
/// that serve libraries beyond Vali's own, the cache, and how each isolate
/// is set up. It is `Clone`, `Send` and `Sync`; its clones share it.
///
/// ```
/// use vali::Engine;
/// use vali::load::Libraries;
///
/// let engine = Engine::builder()
///     .loader(Libraries::new().scheme(
///         "(app main)",
///         "(define-library (app main) (import (scheme base)) (export double)
///            (begin (define (double x) (* 2 x))))",
///     ))
///     .build();
/// let isolate = engine.isolate()?;
/// let program = pollster::block_on(engine.compile("(import (app main))"))?;
/// pollster::block_on(isolate.run(program)?)?;
/// let double = isolate.function::<(i64,), i64>("(app main)", "double")?;
/// assert_eq!(pollster::block_on(double.call((21,)))?, 42);
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Engine<S: Strategy = DefaultStrategy, R: Runtime = Smol> {
    shared: Arc<Shared>,
    types: PhantomData<fn() -> (S, R)>,
}

struct Shared {
    loader: Arc<Chain>,
    cache: Option<Cache>,
    heap: HeapConfig,
    output: Console,
    error: Console,
}

/// Where an isolate's console output port, or its error port, writes.
#[derive(Clone)]
enum Console {
    /// The process's standard output, or standard error.
    Process,
    /// The port gathers it until the host takes it (`Cx::take_output`).
    Buffered,
    /// A writer made for each isolate.
    Writer(Arc<dyn Fn() -> Box<dyn std::io::Write + Send> + Send + Sync>),
}

impl Console {
    fn writer<W: std::io::Write + Send + 'static>(
        make: impl Fn() -> W + Send + Sync + 'static,
    ) -> Console {
        Console::Writer(Arc::new(move || Box::new(make())))
    }
}

/// The process's standard error, after what was written to its standard
/// output: that keeps a line in its buffer until it ends, so without this
/// an error would come out before the text written before it.
struct ProcessError;

impl std::io::Write for ProcessError {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // Its failing is for what next writes there to report.
        let _ = std::io::stdout().flush();
        std::io::stderr().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}

impl<S: Strategy, R: Runtime> Clone for Engine<S, R> {
    fn clone(&self) -> Engine<S, R> {
        Engine {
            shared: Arc::clone(&self.shared),
            types: PhantomData,
        }
    }
}

impl<S: Strategy, R: Runtime> std::fmt::Debug for Engine<S, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("loader", &self.shared.loader)
            .field("heap", &self.shared.heap)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// An engine with Vali's own libraries only, on the default strategy
    /// and runtime.
    pub fn new() -> Engine {
        Engine::builder().build()
    }

    /// A builder, on the default strategy and runtime until it is told
    /// otherwise.
    pub fn builder() -> Builder {
        Builder {
            loader: Chain::new(),
            cache: None,
            heap: HeapConfig::default(),
            prebuilt: true,
            output: Console::Process,
            error: Console::Process,
            types: PhantomData,
        }
    }
}

impl Default for Engine {
    fn default() -> Engine {
        Engine::new()
    }
}

impl<S: Strategy, R: Runtime> Engine<S, R> {
    /// Compiles the program `source`, with the libraries it imports from
    /// the engine's loaders and Vali's own, and from the cache if it has one.
    /// It awaits the loaders, then compiles, which takes a thread's time: an
    /// async host that compiles much does it off the threads that serve.
    /// An error that it does not compile is [`Error::Compile`].
    ///
    /// The program's identity is `program`, and a library it defines in its
    /// own text is named under that. So two programs that each define a
    /// library `(h)`, differently, do not both run in one isolate, which
    /// refuses the second: compile them with [`Engine::compile_as`], each
    /// under an identity of its own.
    pub async fn compile(&self, source: &str) -> Result<Program, Error> {
        self.compile_as(source, &Identity::new("program")).await
    }

    /// As [`Engine::compile`], for a program whose identity is `identity`:
    /// what its errors and backtraces name it, and what a loader decides
    /// its includes by.
    pub async fn compile_as(&self, source: &str, identity: &Identity) -> Result<Program, Error> {
        let loader = &*self.shared.loader;
        Ok(match &self.shared.cache {
            Some(cache) => {
                vali_compiler::compile_program_cached(source, identity, loader, cache).await?
            }
            None => vali_compiler::compile_program(source, identity, loader).await?,
        })
    }

    /// A fresh isolate, its primitives installed, whose `eval` finds
    /// libraries through the engine's loaders.
    pub fn isolate(&self) -> Result<Isolate<S, R>, Error> {
        Ok(Isolate {
            isolate: self.raw_isolate()?,
            loader: Arc::clone(&self.shared.loader),
        })
    }

    /// A REPL (R7RS 5.7) in a fresh isolate set up as [`Engine::isolate`]
    /// sets one up, whose `(import ...)` finds libraries through the
    /// engine's loaders. Starting it imports all of R7RS-small, so it is a
    /// call into Scheme, and async.
    pub async fn repl(&self) -> Result<vali_compiler::Repl<S, R>, Error> {
        let loader = Arc::clone(&self.shared.loader);
        vali_compiler::Repl::in_isolate(self.raw_isolate()?, loader).await
    }

    /// A fresh runtime isolate, its primitives installed and its console
    /// ports set up.
    fn raw_isolate(&self) -> Result<vali_runtime::Isolate<S, R>, Error> {
        let isolate = vali_runtime::Isolate::<S, R>::new(&self.shared.heap);
        isolate.with(|cx| {
            cx.install_primitives()?;
            match &self.shared.output {
                Console::Process => cx.set_console_output(std::io::stdout())?,
                Console::Buffered => {}
                Console::Writer(make) => cx.set_console_output(make())?,
            }
            match &self.shared.error {
                Console::Process => cx.set_console_error(ProcessError)?,
                Console::Buffered => {}
                Console::Writer(make) => cx.set_console_error(make())?,
            }
            Ok(())
        })?;
        Ok(isolate)
    }

    /// The loaders, as compiling asks them.
    pub fn loader(&self) -> &Chain {
        &self.shared.loader
    }
}

impl<S: Strategy, R: Runtime> std::fmt::Debug for Builder<S, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Builder")
            .field("loader", &self.loader)
            .field("heap", &self.heap)
            .finish_non_exhaustive()
    }
}

/// Configures an [`Engine`].
pub struct Builder<S: Strategy = DefaultStrategy, R: Runtime = Smol> {
    loader: Chain,
    cache: Option<Cache>,
    heap: HeapConfig,
    prebuilt: bool,
    output: Console,
    error: Console,
    types: PhantomData<fn() -> (S, R)>,
}

impl<S: Strategy, R: Runtime> Builder<S, R> {
    /// Whether to load Vali's own libraries from the artifacts compiled
    /// when Vali was built, with the `prebuilt` feature: yes by default.
    /// Without them, each is compiled from source, more slowly, when a
    /// program first imports it. The choice is the process's: the first
    /// engine built with them installs them for every engine after it.
    pub fn prebuilt(mut self, prebuilt: bool) -> Builder<S, R> {
        self.prebuilt = prebuilt;
        self
    }

    /// Serves libraries from `loader` too, asked after the loaders already
    /// given; Vali's own libraries come first, and no loader shadows them.
    /// A host that keeps a share of it gives an `Arc` of one.
    pub fn loader(mut self, loader: impl Loader + Send + Sync + 'static) -> Builder<S, R> {
        self.loader = self.loader.with(loader);
        self
    }

    /// Keeps compiled libraries in `cache`, between runs (ADR 0001 #10).
    pub fn cache(mut self, cache: Cache) -> Builder<S, R> {
        self.cache = Some(cache);
        self
    }

    /// Makes what each isolate writes to its console output port, the
    /// default current output port, go to a writer `make` makes for it, as
    /// it is written; by default, the process's standard output.
    ///
    /// Each Scheme write is a write to it, and the process's standard
    /// output writes out every line, to a file or a pipe too. A host that
    /// writes much there gives a `BufWriter` instead, which is written out
    /// when it fills, when the code calls `flush-output-port`, and when the
    /// isolate is dropped.
    pub fn output<W: std::io::Write + Send + 'static>(
        mut self,
        make: impl Fn() -> W + Send + Sync + 'static,
    ) -> Builder<S, R> {
        self.output = Console::writer(make);
        self
    }

    /// As [`Builder::output`], for the console error port; by default, the
    /// process's standard error.
    pub fn error_output<W: std::io::Write + Send + 'static>(
        mut self,
        make: impl Fn() -> W + Send + Sync + 'static,
    ) -> Builder<S, R> {
        self.error = Console::writer(make);
        self
    }

    /// Keeps what each isolate writes to its console output and error
    /// ports in them, for the host to take with `Cx::take_output` and
    /// `Cx::take_error_output`.
    pub fn buffered_output(mut self) -> Builder<S, R> {
        self.output = Console::Buffered;
        self.error = Console::Buffered;
        self
    }

    /// Makes isolates count fuel, so calls may be given a limit
    /// (`CallOptions::fuel`).
    pub fn metered(mut self) -> Builder<S, R> {
        self.heap.metered = true;
        self
    }

    /// Sets up each isolate's heap by `heap`. Isolates count fuel if it
    /// says so or [`metered`](Self::metered) does, in either order.
    pub fn heap(mut self, heap: HeapConfig) -> Builder<S, R> {
        let metered = self.heap.metered || heap.metered;
        self.heap = HeapConfig { metered, ..heap };
        self
    }

    /// Makes isolates with the memory strategy `S2` (ADR 0003).
    pub fn strategy<S2: Strategy>(self) -> Builder<S2, R> {
        Builder {
            loader: self.loader,
            cache: self.cache,
            heap: self.heap,
            prebuilt: self.prebuilt,
            output: self.output,
            error: self.error,
            types: PhantomData,
        }
    }

    /// Makes isolates whose async work runs on `R2` (ADR 0026 #2).
    pub fn runtime<R2: Runtime>(self) -> Builder<S, R2> {
        Builder {
            loader: self.loader,
            cache: self.cache,
            heap: self.heap,
            prebuilt: self.prebuilt,
            output: self.output,
            error: self.error,
            types: PhantomData,
        }
    }

    /// The engine. With the `prebuilt` feature, it loads Vali's own
    /// libraries from their artifacts, compiled when Vali was built.
    pub fn build(self) -> Engine<S, R> {
        #[cfg(feature = "prebuilt")]
        if self.prebuilt {
            vali_stdlib::install();
        }
        #[cfg(not(feature = "prebuilt"))]
        let _ = self.prebuilt;
        Engine {
            shared: Arc::new(Shared {
                loader: Arc::new(self.loader),
                cache: self.cache,
                heap: self.heap,
                output: self.output,
                error: self.error,
            }),
            types: PhantomData,
        }
    }
}

/// An isolate made by an [`Engine`]: a heap and the libraries loaded into
/// it (ADR 0008), a handle its clones share across threads. It derefs to
/// the runtime's isolate, for what it offers beyond this.
pub struct Isolate<S: Strategy = DefaultStrategy, R: Runtime = Smol> {
    isolate: vali_runtime::Isolate<S, R>,
    loader: Arc<Chain>,
}

impl<S: Strategy, R: Runtime> Clone for Isolate<S, R> {
    fn clone(&self) -> Isolate<S, R> {
        Isolate {
            isolate: self.isolate.clone(),
            loader: Arc::clone(&self.loader),
        }
    }
}

impl<S: Strategy, R: Runtime> std::fmt::Debug for Isolate<S, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Isolate").finish_non_exhaustive()
    }
}

impl<S: Strategy, R: Runtime> std::ops::Deref for Isolate<S, R> {
    type Target = vali_runtime::Isolate<S, R>;

    fn deref(&self) -> &vali_runtime::Isolate<S, R> {
        &self.isolate
    }
}

impl<S: Strategy, R: Runtime> Isolate<S, R> {
    /// The call that runs `program`, as every way into Scheme is a call
    /// (ADR 0026 #4, ADR 0028 #6): the bodies of the libraries it needs
    /// that the isolate has not loaded, in order, then its own body, so all
    /// of them are metered and may pause and await. A library whose body
    /// does not return, as the call fails or is dropped, is not kept: a
    /// later program loads it afresh. A library another call is
    /// instantiating is waited for, then linked to or loaded afresh, as
    /// `eval` waits (ADR 0026 #29), so concurrent first runs do not race.
    pub fn run(&self, program: Program) -> Result<Call<R>, Error> {
        self.run_with(program, CallOptions::default())
    }

    /// As [`Isolate::run`], with `options`: a fuel limit, say, which the
    /// libraries' bodies spend from too.
    pub fn run_with(&self, program: Program, options: CallOptions) -> Result<Call<R>, Error> {
        let loader = Arc::clone(&self.loader);
        let (runner, pending) = self
            .isolate
            .with(|cx| vali_compiler::prepare_run(cx, program, loader))?;
        Ok(self.isolate.callable(&runner).call_with([pending], options))
    }

    /// The procedure `library` exports as `name`, with Rust types for its
    /// arguments, a tuple, and its result. `library` is `"(app main)"` or
    /// `&["app", "main"]`. A library a paused run is still instantiating
    /// is refused, as one not loaded is: its exports may not hold what its
    /// body will set.
    pub fn function<Args: IntoArgs, Ret: FromScheme>(
        &self,
        library: impl LibraryRef,
        name: &str,
    ) -> Result<SchemeFn<Args, Ret, R>, Error> {
        let parts = library.parts()?;
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        self.isolate.function(&parts, name)
    }

    /// The procedure `library` exports as `name`, untyped.
    pub fn callable_named(
        &self,
        library: impl LibraryRef,
        name: &str,
    ) -> Result<Callable<R>, Error> {
        let parts = library.parts()?;
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
        self.isolate.callable_named(&parts, name)
    }
}

/// A library's name, as a host writes it: its Scheme text, `"(app main)"`,
/// or its parts, `&["app", "main"]`.
pub trait LibraryRef {
    /// The name's parts, numbers written as numbers.
    fn parts(&self) -> Result<Vec<String>, Error>;
}

impl LibraryRef for &str {
    fn parts(&self) -> Result<Vec<String>, Error> {
        LibraryName::parse(self)
            .map(|name| name.parts())
            .ok_or_else(|| Error::scheme(format!("{self:?} is not a library name")))
    }
}

impl LibraryRef for &String {
    fn parts(&self) -> Result<Vec<String>, Error> {
        self.as_str().parts()
    }
}

impl LibraryRef for String {
    fn parts(&self) -> Result<Vec<String>, Error> {
        self.as_str().parts()
    }
}

impl LibraryRef for &[&str] {
    fn parts(&self) -> Result<Vec<String>, Error> {
        Ok(self.iter().map(|s| (*s).to_owned()).collect())
    }
}

impl<const N: usize> LibraryRef for &[&str; N] {
    fn parts(&self) -> Result<Vec<String>, Error> {
        Ok(self.iter().map(|s| (*s).to_owned()).collect())
    }
}
