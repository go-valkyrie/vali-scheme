# 0008. Threading model

- **Status:** Accepted
- **Date:** 2026-11-16
- **Related:** 0002 (values), 0003 (memory management), 0004 (continuations, async), 0006 (shared code), 0009 (sandboxing, limits), 0026 (async integration)

## Context

Whether Scheme values can cross threads affects every runtime type. It decides whether counts and fields need atomic access, whether the collector must stop several threads at once, and what Rust code must prove before touching a value.

Hosts are async Rust programs, typically on Tokio's multi-threaded runtime. `tokio::spawn` requires a `Send` future, and the runtime moves tasks between worker threads at any `.await`. A future is polled by only one thread at a time.

What hosts and programs want from "threads" is mostly **concurrency**: many evaluations or requests in flight, each waiting on I/O. Async gives that without parallel access to memory. **Parallel computation** is the rarer need, and the people who need it are best served by message passing plus explicitly shared memory, as MPI programs are, not by unrestricted shared mutable state.

One heap per isolate shared by its parallel tasks, with every object local to a task until shared, as Lean 4 and Koka do, is the design this record sets aside. It costs:

- **In the memory contract:** a share operation that marks whole structures, a shared mark in every header, atomic exchange for stores into shared objects, concurrent cycle collection for shared cycles, and stop-the-world coordination across threads for tracing strategies (ADR 0003).
- **In the Rust API:** handles owned by a task, an error and a sharing protocol whenever another task of the same program used one, and a context per task.
- **At run time:** measured on a 2.1 GHz Xeon, an uncontended atomic increment and decrement costs about 18 ns against about 1.2 ns plain, and a contended one about 90 ns. Walking a list in cache, atomic counting costs 2 to 3 times as much as the walk. Avoiding atomic counts cut Swift programs' run time by 22.5% and 7.3% (Choi, Shull and Torrellas, PACT 2018), and scheme-rs spent 19–32% of main-thread time on them.

Precedent for the alternative is broad. Racket runs threads concurrently within a place and places in parallel, exchanging messages over place channels. Termite Scheme brings Erlang's processes and mailboxes to Gambit. Erlang collects each process's heap on its own, so nothing stops the world. Dart's isolates have their own heaps and share code and immutable objects. JavaScript pairs an event loop with workers, and Python 3.12 gives each subinterpreter its own lock (PEP 684, PEP 734).

## Decision

1. **An isolate is the unit of memory and of sandboxing:** a heap, its library instances (one per phase, ADR 0001), its table of symbols interned at run time, its capabilities, import policy and resource limits (ADR 0009). **One thread at a time uses an isolate's heap.**
2. **An isolate runs any number of tasks, concurrently but not in parallel.** A task is a green thread: a continuation the isolate schedules (ADR 0004). When a task awaits a host future, another task runs. Tasks share the isolate's memory freely, with no atomics and no locks.

   A task's own state is a `Task` in `vali-runtime`: its chain of stack segments and the spare, the continuation below its outermost frame, a tail call a Rust procedure left to be made, the `%catch`es in effect and the dynamic state (winders, handlers, parameterization). Everything else, the heap, roots, library instances, cells, symbols, limits, ports and host data, is the isolate's. The context, `Cx`, holds the current task by value, so the VM reaches its fields at no extra cost. Not built yet: ADR 0026 gives each host call a task of its own, parked in a table in `Cx` while it waits (#19 to #21), and, as a second step, eager `spawn`, preemption between tasks and SRFI 18 (#33). An isolate has one task today.
3. **SRFI 18 threads are tasks.** Mutexes, condition variables and thread-local state work as SRFI 18 specifies; they give concurrency, not parallel speed-up.
4. **An isolate is driven as a `Send` future** and may move between host threads between polls. Entering it is exclusive, as a lock per isolate would make it. Rust code holds values through handles owned by the isolate and uses them through its context (ADR 0003).

   A host holds an `Isolate<S>`, which is `Send`, checked at compile time. `Isolate::with` lends its context, `Cx<S>`, for the length of a closure, and `Isolate::call` calls a procedure; both take `&mut self`, which makes entering exclusive. Rust procedures are lent the same context, or `bridge::Context`, its object-safe view with the strategy erased. Hosts reach all of this through the `vali` crate alone. Not built yet: driving an isolate as a future. ADR 0026 settles it: an `Isolate<R: Runtime = Local>` is a cheap `Clone` handle, `Send` when its runtime's sharing is (`Arc` and a mutex on `Tokio`, `Rc` and a borrow flag on `Local`), and every way into Scheme is a `Call`, a future that a synchronous host drives with `call.run()`. A poll takes the lock for one poll at a time and never blocks on it. Dropping the `Call` discards its task and leaves the isolate usable.
5. **Parallelism comes from running several isolates.** They run on the host's worker threads at the same time and exchange values in two ways:
   - **Messages, copied.** Sending a value over a channel copies the graph of objects it reaches into the receiving isolate, keeping sharing and cycles. What can be sent, and how procedures and ports are treated, is settled with the Scheme API.
   - **Explicitly shared memory.** Objects created as shared live outside every isolate heap and can be reached from several isolates at once. Every access to them is atomic or synchronised, and their cost is paid only by programs that ask for them.
6. **Shared between isolates, read-only:** loaded artifacts and bytecode, JIT-compiled code (ADR 0006), the global table of symbols that appear in compiled code, and immutable literals. Not built yet: today every isolate builds its own pool of constants and interns its own symbols (ADR 0020), and nothing is shared. What would be shared is the pool: a literal is the same object in every isolate that shares it, which no program can observe, since isolates exchange only copies (#5). Sharing needs the table of compiled-in symbols below, with the load-time fallback ADR 0020 describes for an isolate that already has a symbol of the same name of its own, or a pool that holds nothing symbol-bearing. Symbols interned at run time go into the isolate's own table, which its collector can free and its memory limit counts; `string->symbol` looks in the global table first.
7. **Memory strategies are single-threaded per heap.** Count updates are plain, there is no shared mark, and collection is per isolate, never stopping another isolate. A collector may still run on a thread of its own beside its isolate, if a strategy is built that way (ADR 0003).
8. **Async bridges return futures that are `Send` when the isolate's runtime is:** `MaybeSend<R>`, which is every type on the single-threaded `Local` runtime and `Send` types on `Tokio` (ADR 0026 #3). The bridge API is ADR 0026 #13 to #17.
9. **Tier-up runs on a background compiler thread,** which reads shared bytecode and publishes code by atomically replacing a function's entry point (ADR 0002). Call counters may be approximate. Fuel stays exact across tiers (ADR 0026 #8): later tiers charge what the bytecode would. A library's function converts on its first call, on the thread that calls it (ADR 0017 #10); bytecode shared between isolates must publish that conversion the same way, by an atomic replacement of the entry, and a module is not shared until it does.

## Consequences

- Scheme code never pays for atomics, except on objects a program explicitly created as shared.
- Memory safety within an isolate needs no argument about races: only one thread touches its heap at a time.
- Collection pauses are per isolate. A long-running parallel program made of many isolates never stops all of them at once.
- Sending a large structure costs a copy proportional to its size. Programs that need parallel access to one large structure use shared memory, such as shared bytevectors.
- An isolate is heavier than a task: it instantiates its own libraries. Snapshotting a parent's initialised libraries could make spawning one cheap later.
- SRFI 18 programs keep their meaning but gain no parallel speed-up. Vali needs a second Scheme API, for isolates, channels and shared memory.
- Evaluations that must be isolated from each other run in separate isolates, as before.

## Alternatives considered

- **One heap per isolate shared by parallel tasks, objects local until shared** (Lean 4, Koka): no copying between tasks, but the costs listed under Context, in the memory contract, the Rust API and the run time.
- **One heap, every value shared** (scheme-rs): every count update atomic.
- **One heap, biased counting** (Choi, Shull and Torrellas; Python's free-threaded build): cheap until tasks migrate between threads, which under Tokio they do constantly.
- **A heap per task, as Erlang has:** the cheapest messages and the finest-grained collection, but Scheme libraries routinely hold mutable top-level state, so every task would need its own library instances, and spawning a task would cost as much as spawning an isolate.

## Left open

- **The Scheme API for parallelism:** spawning an isolate, channels between isolates (blocking, or Concurrent ML-style events as Racket's are), collective operations in the style of MPI (broadcast, scatter, gather, reduce), and what can be sent: data, records whose type both isolates know, and possibly procedures whose code is shared and which capture nothing mutable.
- **The shared-memory API:** shared bytevectors with atomic operations, as JavaScript's `SharedArrayBuffer` and `Atomics` provide, and possibly concurrent tables later.
- **The details of scheduling the tasks of an isolate.** Direction, from ADR 0026 #33: tasks switch where they await or block, and are also preempted by the same fuel counter that bounds a poll, at calls and backward jumps. What remains is listed in that record.
- **How resource limits are set when one program runs as several isolates:** a budget per isolate, or one shared by a group.

## References

- Kevin Tew, James Swaine, Matthew Flatt, Robert Bruce Findler and Peter Dinda, *Places: Adding Message-Passing Parallelism to Racket*, DLS 2011.
- Guillaume Germain, Marc Feeley and Stefan Monnier, *Concurrency Oriented Programming in Termite Scheme*, Scheme Workshop 2006.
- Joe Armstrong, *Making Reliable Distributed Systems in the Presence of Software Errors*, PhD thesis, 2003: Erlang's per-process heaps.
- The Dart documentation on isolates and isolate groups.
- PEP 684, *A Per-Interpreter GIL*, and PEP 734, *Multiple Interpreters in the Stdlib*.
- Jiho Choi, Thomas Shull and Josep Torrellas, *Biased Reference Counting: Minimizing Atomic Operations in Garbage Collection*, PACT 2018.
- SRFI 18, *Multithreading support*.
