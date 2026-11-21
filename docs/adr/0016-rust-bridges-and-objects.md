# 0016. Rust bridges and objects

- **Status:** Accepted
- **Date:** 2026-11-17
- **Related:** 0002 (the Port and Rust-object heap types), 0003 (handles, freeing), 0004 (Rust never in the middle of a Scheme stack), 0007 #5 (bridges declare Rust types), 0008 (isolates are `Send` when their runtime is), 0009 (loaders, expansion-safe bridges), 0026 (async bridges, runtimes)

## Context

Vali is embedded in Rust programs, so how Rust code is exposed to Scheme is most of what an embedder sees. Several records already assume a bridge layer without designing it:

- ADR 0007 #5: bridges declare ordinary Rust parameter types, converted by exactness, with an error naming the argument.
- ADR 0004 #10: a bridge returns a value, asks for a tail call, or returns a future; Rust is never in the middle of a Scheme stack, except in a nested run behind a continuation barrier.
- ADR 0009 #15 to #18: a bridge's author marks it expansion-safe, with a version, where it is defined.
- ADR 0003: bridged Rust objects hold handles, not Scheme values the collector must trace.
- ADR 0002: the heap reserves types for ports and Rust objects.

R7RS ports are the first need: a port is Rust state (a buffer, later a file or a socket) that Scheme passes around. Vali's own ports should use the same mechanism a host would, so the mechanism is proven by its first user.

What makes an embedding API pleasant, judging by mlua, pyo3, rquickjs and wasmtime: authors write ordinary Rust structs and functions, with parameters such as `&str`, `i64`, `&T` and `&mut T`, and results such as `T` or `Result<T, E>`; no interpreter lifetimes leak into their signatures; errors name the procedure and the argument; and a macro removes the registration boilerplate without hiding what it generates.

## The choices

### Where a Rust object lives

- **Boxed, in a per-isolate table.** The heap object is a header and an index into the isolate's table of `Box<dyn RustObject>`. Any `'static + Send` type works, trait objects included; a moving collector can move the heap object while the struct stays put; freeing the heap object drops the box. One indirection per access. This is mlua's choice for `UserData`.
- **Inline in the heap object**, with a pointer to the type's vtable: one load per access, but every Rust object must be pinned in a non-moving space, and only sized types fit. This is pyo3's choice for `#[pyclass]`.

### How functions are exposed

- **A typed builder**, `lib.function("read-char", read_char)`, where `read_char` is an ordinary Rust function whose parameters convert through traits.
- **An attribute macro**, `#[vali::bridge]`, generating the builder calls and carrying ADR 0009's marks.
- Both, the macro expanding to the builder.

### How aliasing is ruled out

A bridge taking `&mut T` must not see the same object through another reference. Without threads (ADR 0008), two cases remain: one call passing the same object for a `&mut` parameter and another parameter, as `(copy-port! p p)` could; and a nested run (ADR 0004 #10), where Rust waiting on a Scheme callback holds `&mut T` while the callback reaches the same object. Async bridges cannot conflict, since their futures are `'static` and hold no borrow across an `await`.

- **A borrow flag per table entry**, set as arguments convert and cleared when the call ends, by a guard, on return, error and panic alike. A conflict raises a Scheme condition. A load and a store per object argument. This is what pyo3, mlua and wasmtime do.
- **A per-call alias check**, comparing a call's object arguments, plus a rule that a nested run cannot start while a bridge holds an object borrow. No per-object state, but the rule is coarse: holding a `&mut` across a nested run always fails, even when the callback never reaches the object, so authors must re-borrow through `Obj<T>` after it.

### How bindings reach the expander

The expander needs a library's export names at compile time; the isolate needs the functions at run time.

- **Through the loader:** a loader serves a native library as it serves source, and the compiled program carries what was served to the isolate, so the two cannot drift.
- **A separate registry** handed to both the compiler and each isolate, which must be kept in step.

## Decision

1. **A Rust object is a boxed Rust value in its isolate's table.** Its type implements `RustObject` (`'static + Send`), which gives its Scheme name, and optionally how `write` and `display` show it; by default it prints as `#<name>`, never with an address (ADR 0001). The heap object holds the table index; its type is in the table entry, so `eq?` is identity and a type predicate is one comparison.
2. **Freeing the heap object drops the Rust value:** at an epoch under the counting strategies, when a cycle collection frees it, or when the isolate drops. `Drop` runs with no access to the isolate, so it cannot call Scheme. Resources with a lifetime that matters, such as files, are closed explicitly (`close-port`), and `Drop` is the backstop.
3. **A Rust object holds handles, not raw values (ADR 0003).** A handle is a root, so a cycle that passes through a Rust object is never collected; a type that must hold Scheme values in cycles uses weak handles, left open below.
4. **Conversions are two traits.** `FromScheme` turns an argument into an owned Rust type: the numeric types by ADR 0007 #5's table, `bool`, `char`, `String`, `Bytes` for a bytevector, `Obj<T>` (a typed handle to a Rust object, to keep it beyond the call), `Handle` (any value), `Vec<T>` from a proper list and `Vector<T>` from a vector; a parameter can also be `Option<T>`, an optional trailing argument, or `Rest<T>`, the remaining ones. A method's receiver, `&T` or `&mut T` for a Rust object type, is borrowed from the table for the call. A builder cannot accept other borrowed parameters, such as `&str`: inferring a function's parameter types does not work for a function generic over their lifetimes, and a guard type that could outlive the call would let safe code keep a borrow past its isolate. The macro, which writes each conversion out, accepts `&str`, `&[u8]`, `&T` and `&mut T` anywhere, borrowed for the call only. `IntoScheme` turns a result into a value: the same types the other way (`Vec<T>` as a list), `()` as the unspecified value, `Option<T>` with `None` as `#f`, any `RustObject` moved into the table, and `Result<T, E>` raising `E` as a condition. A failed conversion names the procedure, the argument's position and what it got, as `write` prints it.

   **Raw values are unsafe to make and to hand over.** The VM and every primitive trust a `Value` without checking it, so safe Rust can neither forge one nor give one to the VM: `Value::from_raw` and `Value::from_address` are `unsafe`, and so are `IntoScheme` (an `unsafe trait`: its result is trusted), `Cx::define_native`, `Cx::tail_call` and the builder's `raw`, whose callers promise to return only valid values and keep none past the call. Bridges written with the builder's typed methods or `#[bridge]` need no `unsafe`: the macro's generated code makes the promise itself.
5. **The builder is the API; the macro writes it.** `NativeLibrary::new(&["vali", "ports"]).method("read-char", Port::read_char).predicate::<Port>("port?")` builds a library; a function's arity follows from its signature. `#[object]` on a struct or enum and `#[bridge]` on an inherent `impl` block, from a `vali-macros` crate that `vali_runtime` re-exports, write those calls: `#[bridge]` generates an associated `bridge(library)` that adds the block's functions and methods, named in kebab case unless a `#[scheme(name = "...")]` says, skipping those marked `#[scheme(skip)]`, and carrying ADR 0009's marks as `#[scheme(expansion_safe, version = N)]`. Everything the macro does, the builder can do by hand, through `.expansion_safe(version)` for the marks.
6. **Bridges see the isolate through an object-safe context, not `Cx<S>`.** A native library must not depend on the memory strategy, since the compiler sees it through the loader without knowing which strategy will run it. Conversions reach the isolate through a `dyn` context trait that `Cx<S>` implements: one dynamic call at the boundary. Vali's core primitives stay monomorphic `NativeFn<S>`, as now, where calls are hot.
7. **Borrows are checked per object.** Each table entry has a borrow flag, set as a receiver or another `&T` or `&mut T` parameter converts and cleared when the call ends, however it ends; host code borrowing through `Cx::with` checks it too. A conflicting borrow raises "*procedure*: *name* is already borrowed", never undefined behaviour.
8. **Native libraries come through the loader.** A loader serves a library either as source or as a native library, `Arc<NativeLibrary>`. The compiler turns a native library into a module whose variables link to its functions, each by the library's identity and the function's name, and exports them, so expansion, imports and linking treat it as any other library. The compiled program keeps the `Arc`, and loading it registers the library with the isolate, where the module's links find exactly those functions as it loads, so the export list and the bindings cannot disagree. No procedure turns a string into a native function, so code can reach a native library only by importing it. The expander's isolate registers the program's native libraries too, but there a function not marked expansion-safe is a stub that fails when called (ADR 0009 #17). Vali's own native libraries, such as `(vali ports)`, are deterministic and marked so; every isolate registers them as it installs the primitives.
9. **A panic poisons the isolate (not built yet: today a bridge's panic is a catchable condition, and only a core primitive's poisons),** in a bridge, sync or async, and in a core primitive alike. It is a programmer error, not a condition (ADR 0026 #18). Primitives work on raw heap words, so one that panics partway through an update may leave an object Scheme can still reach half-written, and a bridge's panic is treated the same, for one rule. The VM catches the panic so it never unwinds through frames, records it, and re-raises it as a panic from the host call that hit it. No `guard`, handler or `dynamic-wind` after thunk runs, since that is Scheme code on a suspect heap. Every later call returns `Error::Poisoned`, naming the procedure and what the panic said, and the host drops the isolate. An error a bridge or primitive returns is unchanged and stays catchable, and a bridge author who wants resilience catches the panic inside the bridge and returns `Err`. Poisoning the isolate rather than only the task is deliberate: tasks share one heap.
10. **Ports are Vali's first Rust objects.** One `Port` type, with an input or output direction, textual or binary, its procedures bridges in the native library `(vali ports)` that `(scheme base)` wraps to supply the current ports. Its data is a string or a bytevector for now; each isolate's console ports are string ports the host gives input to and takes output from. Files and sockets, and backends a host adds, come with capabilities, through a backend trait. `port?` is a type check on `Port`.

11. **Async bridges** (`async fn`, ADR 0008 #8) convert through the same traits and are declared as functions that return a future, which must be `MaybeSend<R>` (`Send` on `Tokio`) and `'static` and holds no Scheme value and no borrow across an await. ADR 0026 #3 and #13 to #17 settle them: a bridge may be generic over the runtime, `#[bridge] impl<R: Runtime> ...`, with `NativeLibrary<R>` generic, so a runtime-specific bridge is a `NativeLibrary<Tokio>` and registering it on `Local` is a compile error; a bridge returns a future whose synchronous part does the borrowing; `Resume<T>` serves callback-style APIs; and `SchemeFn<Args, Ret, R>`, a typed `Callable<R>` that is also a parameter type, lets a bridge call a Scheme procedure with `call_in(&ctx, args)` under the call context `cx.call_context()` supplies, or `call_with(args, opts)` for a new root call. A bridge may also declare a fuel cost, fixed or computed from its arguments (ADR 0026 #8). Not built yet.

## Consequences

- An embedder's API is ordinary Rust: plain structs, plain functions, and either a macro or a builder, with no Vali lifetimes in signatures.
- Every object access through a bridge costs a table lookup and a borrow-flag check: a few loads, small beside a call through the bridge boundary, but measurable for tiny methods. Hot procedures can still be written as monomorphic primitives inside Vali.
- The strategies gain a notice when they free an object that owns Rust state, which the cycle collector and the epoch both use.
- Hosts serve native libraries through the same loader trait as source, so import policies (ADR 0009 #20) cover them too.
- Rust objects that hold handles to each other in a cycle leak until their isolate drops.

## Alternatives considered

The per-call alias check was rejected for the borrow flag: the flag costs about the same, is local to the conversion code, and does not fail code that keeps a borrow across a nested run that never reaches the object. A separate registry for native libraries was rejected for the loader, so the export list and the bindings cannot disagree. Inline objects were rejected for boxed ones, which work for any type and need no pinned space.

## Left open

- The macro's spelling of async and generic bridges, and how a result that may be a value or a future is typed (ADR 0026 #3 and #13 to #16).
- Weak handles, for Rust objects that must refer to Scheme values in cycles.

## References

- mlua, `UserData` and `UserDataRef`/`UserDataRefMut`: boxed values with per-object borrow checking.
- PyO3, `#[pyclass]` and `PyRef`/`PyRefMut`: inline objects with a borrow flag.
- rquickjs, `#[rquickjs::class]` and `#[rquickjs::methods]`: attribute macros over a class builder.
- wasmtime, `Linker::func_wrap`: typed host functions whose arity comes from their Rust signature.
