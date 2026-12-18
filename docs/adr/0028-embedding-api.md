# 0028. The embedding API

- **Status:** Accepted, partly built (#2 to #7)
- **Date:** 2026-12-18
- **Related:** 0001 (artifacts and the cache), 0008 (threading model), 0009 (capabilities and loaders), 0014 (diagnostics), 0016 (bridges), 0026 (async integration)

## Context

`docs/architecture.md` makes the `vali` crate re-exports only: hosts depend on it, and it hands them the types of `vali-runtime`, `vali-compiler` and `vali-stdlib` as they are. Those types were each designed for their own crate, and a host that puts them together goes through every seam. The smallest host that loads a library of its own and calls into it, `crates/example`, does this:

```rust
vali_stdlib::install();                                    // 1
let program = compile_program("(import (app main))",       // 2
    &Identity::new("main"), &AppLoader)?;
let isolate: Isolate = Isolate::new(&HeapConfig {          // 3
    metered: true, ..HeapConfig::default() });
isolate.with(|cx| {
    cx.install_primitives()?;                              // 4
    let id = vali_compiler::load(cx, program)?;            // 5
    cx.run(id)                                             // 6
})?;
let greet = isolate.function::<(String,), String>(&["app", "main"], "greet")?;
```

and `AppLoader` is a struct of its own, matching `name.to_string()` against `"(app main)"` and `"(host)"`. Each step is a seam:

1. **`install` is a process-wide switch** that nothing reminds a host to throw. Without it everything works, only slower, as every standard library is compiled from source; and the first call wins for the whole process. It exists because `vali-stdlib`'s build script runs the compiler, so the compiler cannot depend on it.
2. **A loader is a trait to implement,** even to serve nothing, or a library already in memory. Serving a native library means making up an identity for it. The one loader that searches directories, with includes resolved beside the library, is the CLI's (`vali-cli/src/host.rs`), as are the file, process and clock libraries that ADR 0009 #5 makes capabilities.
3. **`Isolate` is generic over a strategy and a runtime,** both defaulted, but `Isolate::new` is generic too, so a host must write the type to get the defaults. Fuel needs `metered` at creation; forgetting it fails the first call with `NotMetered`.
4. **`install_primitives` is required,** and nothing works without it.
5. **Two loads,** `load` and `load_with`: only the second keeps the loader for `eval`, so a host that picks the first finds `eval` cannot import its own libraries.
6. **Two ways to run:** `Cx::run`, synchronous, under the lock, without fuel or pauses, so an async bridge in a library body fails; or `module_body` and a `Call`, as the CLI does.

And past setup:

7. **Two error types.** Compiling fails with `CompileError`, running with `Error`, and they share no type, so a host's `?` needs `Box<dyn Error>` or its own enum.
8. **Output is buffered in the isolate** and the host drains it with `take_output` and `take_error_output`, or it is lost.
9. **A result that is not converted to a Rust type** can only be looked at inside `with`.

None of this is wrong for the crate each piece lives in. It is what the facade is for.

## Decision

1. **`vali` is an API of its own** over its re-exports: a few types that do what every host does. The lower crates stay public, documented as for tools, not hosts.
2. **An `Engine` holds what compiling needs, and makes isolates.** It holds the loader chain, the prebuilt libraries, the cache, and later the import policy and the capabilities granted by default; it is `Clone + Send + Sync`. Building one installs the prebuilt libraries when the `prebuilt` feature is on. An isolate it makes has its primitives installed and keeps the engine's loaders for `eval`. A library is named by its Scheme text, `"(app main)"`, as well as by `&["app", "main"]`.
3. **`vali::load` gains the loaders every host writes:** `Libraries`, a map from name to Scheme text or to a native library, whose identity it derives from the name; `Directory`, the CLI's search path with includes read beside the library, moved into `vali`; and chaining, the first answer winning. The `Loader` trait stays for anything else.
4. **One error.** `CompileError` moves to `vali-syntax` as `Diagnostic`, which `vali::diag` planned, and the runtime's `Error` gains `Compile(Diagnostic)`, so hosts and bridges share one type and `?` works across compiling and running.
5. **The defaults need no annotation:** `Engine::new` and what it makes use the default strategy and runtime; `Engine::builder().strategy::<S>().runtime::<R>()` chooses others.
6. **Running is a `Call`:** `isolate.run(&program)` loads a program and gives the call that runs its body, as every other way into Scheme does (ADR 0026 #4), metered, able to pause and to await. `Cx::run` stays in `vali-runtime`, for tools and the test harness, out of the facade.
7. **Output goes to ports the engine is given,** a writer for output and one for errors, the process's own by default; a host that wants the text gives a buffer.
8. **Capabilities and import policies come in a later step,** designed on their own: the CLI's file, process and clock libraries move into `vali::cap`, granted on the engine or one isolate (ADR 0009 #5 to #7 and #20).

The example becomes:

```rust
let engine = Engine::builder()
    .loader(Libraries::new()
        .scheme("(app main)", APP)
        .native(host_library()))
    .metered()
    .build()?;
let isolate = engine.isolate()?;
pollster::block_on(isolate.run(&engine.compile("(import (app main))")?))?;
let greet = isolate.function::<(String,), String>("(app main)", "greet")?;
```

The work goes in this order: the engine and loaders, the error, then output.

*As built (#2, #3, #5 and #6):* `vali::Engine` and its `Builder`, with `loader`, `shared_loader`, `cache`, `metered`, `heap`, `strategy`, `runtime` and `prebuilt(bool)`, for a host such as the CLI that honours `VALI_NO_PREBUILT`; the prebuilt libraries stay a process-wide choice, the first engine built with them installing them. `Engine::compile` and `compile_as` compile with the engine's loaders and cache; `Engine::isolate` makes a `vali::Isolate`, which derefs to the runtime's, now `vali::raw::Isolate`. `Isolate::run` and `run_with` give the `Call` that runs a program: `vali_compiler::prepare_run` gives the isolate what the program needs besides its modules and returns a runner, loaded once per isolate, with the program's modules held as a Rust object. In the call, the runner's `%program-prepare` loads the libraries the isolate does not have, each registered instantiating by the call as `eval` registers them (ADR 0026 #29), then the runner runs each body and marks it instantiated, and runs the program's body in tail position. A library body is metered and may pause and await; one that does not return is abandoned, and the next program loads it afresh. A library another call is instantiating is refused, not waited for. `function` and `callable_named` take a `LibraryRef`: `"(app main)"`, parsed with the new `LibraryName::parse`, or its parts. `Libraries`, `Directory` and `Chain` are in `vali-compiler`, re-exported from `vali::load`; `Directory` is the CLI's search path, which the CLI now uses, and its `run` command goes through an engine. `Engine::repl` starts a REPL in an isolate set up as `Engine::isolate` sets one up, through the new `Repl::in_isolate`, which takes an isolate the host has set up; the CLI's REPL goes through an engine too.

*As built (#4):* `vali_syntax::Diagnostic` holds what `CompileError` did, a message, a span and a location, with `located` and the same `Display`; the compiler returns it, re-exported as `vali_compiler::Diagnostic` and `vali::diag::Diagnostic`. The runtime's `Error` gains `Compile(Box<Diagnostic>)`, boxed as `Scheme` is, and `From<Diagnostic>`, so `Engine::compile` returns `Error`. The lint framework's diagnostics (ADR 0022 #4), with a lint name, a level, several spans and a fix, are this type grown, not another. `eval` still raises what does not compile as a Scheme error with its message, as before.

*As built (#7):* an output port can write through to any `Write`, `Port::output_writer`, which the file port now is, and `flush-output-port` flushes it. `Cx::set_console_output` and `set_console_error` make the console ports such ports. An isolate an engine makes writes to the process's standard output and error by default; `Builder::output` and `error_output` take a function that makes a writer for each isolate, and `buffered_output` keeps the old behaviour, for `Cx::take_output`. Each write reaches its writer under the isolate's lock. The CLI's `run` no longer copies buffered output out after the program ends. An isolate the runtime makes alone still buffers.

## Consequences

- A host's setup is an engine, an isolate and a run; no step can be forgotten without the compiler saying so.
- The prebuilt libraries' global stays, behind the engine, until the compiler takes artifacts as a value; hosts no longer see it.
- `CompileError` becomes `vali_syntax::Diagnostic`, a rename across the compiler, the CLI and the tests.
- `vali-cli` becomes a host of the facade like any other, its directory loader moved out of it; its capability libraries follow in the later step.
- `docs/architecture.md`'s "re-exports only" for `vali` changes, and its namespace table gains `vali::Engine`.

## Alternatives considered

- **Re-exports only, as planned,** each seam fixed in its own crate: the compiler cannot reach the prebuilt libraries, and the runtime cannot name a compile error, so two seams would stay.
- **A builder per isolate** in place of an engine: each isolate repeats the configuration, and a host with an isolate per request builds it again each time.
- **Only the `Loader` trait:** every host writes the same map and search-path loaders.
- **A facade error wrapping the runtime's `Error` and `CompileError`:** the error hosts see differs from the one bridges return, and converting between them is the host's.
- **A synchronous run in the facade as well:** it cannot be metered or pause, so an async bridge in a library body fails.
- **Output buffered in the isolate, as now:** a host that forgets to drain it loses it.
- **Capabilities in the same step:** they need a design of their own (ADR 0009 #5 to #7), and the engine does not wait for it.
- **Naming the type `Vali` or `Runtime`:** `Runtime` is already the trait for async executors.

## References

- Wasmtime's `Engine`, `Store` and `Linker`, which separate configuration, instances and imports.
- mlua and Rhai, embedding APIs with one entry type.
