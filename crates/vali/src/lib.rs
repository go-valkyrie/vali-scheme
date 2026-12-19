//! Vali, an embeddable Scheme.
//!
//! Hosts depend on this crate alone (ADR 0028). An [`Engine`] holds what
//! compiling needs: the loaders that serve the host's libraries
//! ([`load::Libraries`], [`load::Directory`], [`load::Chain`], or any
//! [`load::Loader`]), the cache, and how isolates are set up. Each
//! [`Isolate`] it makes is a heap and the libraries loaded into it (ADR
//! 0008), ready to run programs the engine compiles, a handle its clones
//! share across threads.
//!
//! Every call into Scheme is a [`Call`], a future: running a program, and
//! calling a procedure a library exports. Compiling is async too, as it
//! awaits the loaders. Async hosts await both, and a synchronous host
//! drives them with any executor's `block_on`, such as `pollster`'s. On
//! [`Smol`], the default runtime, nothing else is needed.
//! [`Isolate::function`] gives a [`SchemeFn`], which takes and returns
//! Rust types.
//!
//! ```
//! use vali::Engine;
//! use vali::bridge::NativeLibrary;
//! use vali::load::Libraries;
//!
//! let host = NativeLibrary::new(&["host"]).function("shout", |s: String| s.to_uppercase());
//! let engine = Engine::builder()
//!     .loader(Libraries::new()
//!         .native(host)
//!         .scheme("(app main)", "
//!             (define-library (app main)
//!               (import (scheme base) (host))
//!               (export greet)
//!               (begin (define (greet name) (string-append (shout \"hello, \") name))))"))
//!     .build();
//! let isolate = engine.isolate()?;
//! let program = pollster::block_on(engine.compile("(import (app main))"))?;
//! pollster::block_on(isolate.run(program)?)?;
//! let greet = isolate.function::<(String,), String>("(app main)", "greet")?;
//! assert_eq!(pollster::block_on(greet.call(("world".to_owned(),)))?, "HELLO, world");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! Rust types and functions are exposed to Scheme with [`object`] and
//! [`bridge`](macro@bridge) (ADR 0016), which work through this crate;
//! the [`bridge`](mod@bridge) module holds the conversions they use.
//!
//! Features: `eval` (on by default) brings the compiler, and with it the
//! engine, loaders, `eval` and the [`Repl`]; `prebuilt` (on by default)
//! embeds the standard libraries compiled ahead of time, which engines
//! load instead of compiling them from source. Without `eval`, a host runs
//! what is already compiled, in a [`raw::Isolate`] it sets up itself.

pub use vali_macros::{bridge, object};
pub use vali_num::{Complex, Integer, Number, Rational};
pub use vali_runtime::{
    Call, CallContext, CallOptions, Callable, Cx, DEFAULT_SLICE, DefaultStrategy, Error, Frame,
    Handle, HeapConfig, IntoArgs, Limit, OutOfMemory, Position, Runtime, SchemeError, SchemeFn,
    Smol, Stopped, Value,
};

#[cfg(feature = "eval")]
mod engine;

#[cfg(feature = "eval")]
pub use engine::{Builder, Engine, Isolate, LibraryRef};

/// The runtime's isolate: without the `eval` feature there is no engine,
/// and a host makes isolates itself.
#[cfg(not(feature = "eval"))]
pub use vali_runtime::Isolate;

/// The isolate of the runtime, which [`Isolate`] derefs to: for tools that
/// set an isolate up themselves.
pub mod raw {
    pub use vali_runtime::Isolate;
}

/// The Tokio runtime, with the `tokio` feature (ADR 0026 #2).
#[cfg(feature = "tokio")]
pub use vali_runtime::Tokio;

/// Runtimes, and what they supply (ADR 0026 #2).
pub mod runtime {
    pub use vali_runtime::runtime::*;
}

#[cfg(feature = "counters")]
pub use vali_runtime::Counters;

/// The numeric tower (ADR 0007).
pub use vali_num as num;

/// Exposing Rust to Scheme (ADR 0016): native libraries, the conversions
/// between Scheme values and Rust types, and Rust objects Scheme holds.
pub mod bridge {
    pub use vali_runtime::bridge::{
        Answer, BadArg, BorrowError, Bytes, Context, Eof, FromScheme, IntoFunction, IntoMethod,
        IntoScheme, NativeFunction, NativeLibrary, Obj, Param, ParamKind, Rest, Resume, Vector,
    };
    pub use vali_runtime::{NativeFn, RustObject};
}

/// Memory strategies (ADR 0003): the [`Strategy`](strategy::Strategy)
/// trait and the strategies Vali provides.
pub mod strategy {
    pub use vali_runtime::{
        Allocate, Bump, BumpHeap, Counting, CountingHeap, DeferredHeadered, DeferredSideCounts,
        NoCollection, PageSource, PreciseHeadered, PreciseSideCounts, References, Space, Strategy,
    };
}

/// Ports: the console and the port types bridges take and return.
pub mod ports {
    pub use vali_runtime::ports::*;
}

/// Where source text comes from, for errors and tools (ADR 0014).
pub mod diag {
    pub use vali_syntax::{Diagnostic, Location, SourceId, Sources, Span};
}

/// Loading libraries (ADR 0009): the loaders a host gives the compiler,
/// and the names and identities of what they serve.
#[cfg(feature = "eval")]
pub mod load {
    pub use vali_compiler::{
        Chain, Directory, Identity, Libraries, LibraryName, LoadError, Loader, NamePart, Source,
    };
}

/// Compiling programs and loading them into an isolate.
#[cfg(feature = "eval")]
pub mod compile {
    pub use vali_compiler::{
        Artifacts, Program, compile_program, compile_program_cached, compile_program_with, load,
        load_with, standard_libraries,
    };
}

/// A directory of compiled libraries a host may reuse between runs, which
/// [`compile::compile_program_cached`] reads and fills. Off unless the host
/// makes one (ADR 0001 #10).
#[cfg(feature = "eval")]
pub mod cache {
    pub use vali_compiler::{Cache, CacheReport, CacheStats};
}

#[cfg(feature = "eval")]
pub use vali_compiler::Repl;

/// Vali's standard libraries, compiled when Vali was built.
#[cfg(feature = "prebuilt")]
pub mod stdlib {
    /// Makes the compiler load the standard libraries from their embedded
    /// artifacts instead of expanding them from source. Call it once,
    /// before compiling or starting a [`Repl`](crate::Repl).
    pub use vali_stdlib::install;
}

/// The runtime, for the code `#[bridge]` and `#[object]` generate.
#[doc(hidden)]
pub use vali_runtime as __runtime;
