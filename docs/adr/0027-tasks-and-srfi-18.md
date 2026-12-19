# 0027. Tasks and SRFI 18 threads

- **Status:** Accepted, partly built (#1 to #3, #5, #9)
- **Date:** 2026-12-17
- **Related:** 0004 (frames and continuations), 0008 (threading model), 0009 (capabilities), 0023 (resource limits), 0026 (async integration)

## Context

ADR 0026 built step one of async integration: every way into Scheme is a `Call`, a run pauses at an async bridge or when its fuel runs out, and `(vali async)` futures are lazy, each running in a task of its own only while something awaits it, driven inside the awaiting task's poll. Its item 33 sketches step two, eager tasks and preemption with SRFI 18 on top, and its Left open lists what step two must settle. ADR 0008 #3 makes SRFI 18 threads tasks of one isolate: concurrent, never parallel.

What step one already gives step two:

- **Tasks.** A `Task` owns its stack segments, its `%catch`es, the continuation below it and its dynamic state, and parks in the isolate's table while it waits (0026 #19, #21). Parked tasks are roots and count against the stack limit.
- **A call's account.** Every task a call starts charges its fuel and poll budget, and is cancelled when the call completes or is dropped (0026 #9, #23).
- **A preemption point.** The fuel counter already stops a run at the soonest of several deadlines, at function entries and backward jumps (0026 #12); a task's time slice is one more deadline.
- **Futures.** A future is a record with an outcome and a Rust cell of shared state; awaiting one that is running elsewhere waits on its waker (0026 #24, #25).
- **Library marks.** A library `eval` is instantiating is visible only to the call evaluating it, and other calls wait for it (0026 #29).

SRFI 18, read for this record:

- `make-thread` makes a thread that is not runnable until `thread-start!`. It "inherits the dynamic environment from the current thread", but its `dynamic-wind` stack is empty and its exception handler is the initial one.
- "All threads are terminated when the primordial thread terminates (normally or not)."
- `thread-join!` raises an `uncaught-exception` whose reason is what the thread raised, or a `terminated-thread-exception` for a thread `thread-terminate!` ended, or a `join-timeout-exception` when it times out with no timeout value given.
- A mutex whose owner terminates becomes unlocked and abandoned; the next `mutex-lock!` takes it and raises an `abandoned-mutex-exception`.
- It defines no priorities ("no fairness constraints") and no deadlock detection.
- Invoking a continuation another thread made is defined, and switching threads runs no `dynamic-wind` thunk.
- A timeout is an absolute time object, relative seconds as a real number, or `#f`; only absolute times need a clock.

## Decision

1. **Spawned tasks run in a scheduler in the call's poll.** The call's account keeps its spawned tasks, each a call made in the root's context (0026 #15) with a waker of its own that queues it to run, so one waiting costs nothing, however many there are. While the root's own run waits, its poll runs each ready task, in the order they became ready, until it pauses, blocks or uses its slice, polling the bridge futures of awaiting tasks with their own wakers; it returns `Pending` when no task can run. A task that runs out of fuel waits, as any call in the root's context does, and the root stops for the host to refuel it. An error no handler sees in a spawned task, an exit or a poisoned isolate, ends the call; an ordinary one raised before the task's handler is in place, such as the stack limit reached as it starts, is kept on its future (#6). Under a poll budget smaller than a slice, the call's own task and the spawned ones take turns at spending it. `R::spawn` stays what bridges use for work outside the isolate.
2. **`(spawn thunk)` starts a task and returns a future,** of the same kind as `(future thunk)`, which `await`, `await-all` and `await-any` take as they are, and which the task settles as it ends. A synchronous call runs no tasks, so `spawn` in one raises. SRFI 18 is Scheme over it: a thread is a record holding its thunk, name, specific field and future; `make-thread` makes one unstarted, `thread-start!` spawns it, and `thread-join!` awaits it. A task holds the record of the thread it runs, which `current-thread` gives; a task no `thread-start!` started, a call's own, a bare `spawn`'s or a lazy future's, gets one when it first asks. Not built yet: SRFI 18.
3. **A call's other tasks are cancelled when its own task returns or fails,** as SRFI 18 ends every thread with the primordial one, and as a dropped call's are (0026 #23): no `dynamic-wind` after-thunk runs, and the mutexes they own become abandoned. A program that wants them finished joins them. Closing the account, as the root returns, fails or is dropped, cancels the tasks left.
4. **When a call's every task is blocked for good, a deadlock condition is raised in the call's own task,** where a `guard` can recover. A task waiting on a future, a thread, a mutex or a library being instantiated (#9) waits on the task that would settle it, in whichever call that is, and is blocked for good if it cannot go on without one that is, or if its wait closes a cycle. A task that is running, ready or out of fuel is not, nor is one waiting on a bridge's future or a timer, which Rust settles, nor one waiting on a condition variable, which any call on the isolate may signal, even a later one. Nor is another call's task while that call's own task is not, since its return cancels them (#3). So the waits are kept for the isolate, not by call: a call waiting for a mutex another call holds is not deadlocked while that call can go on, and calls that wait on each other, for mutexes or for libraries whose bodies `eval` each other's, are found, the condition going, of the calls wholly blocked, to the one whose wait closed the cycle. Not built yet: until it is, only `await` finds a cycle, by following the chain of futures it extends, so it costs the chain's length, and a pipeline of n tasks, each awaiting the last, costs n² steps. The wait graph kept here is to replace that walk. A call whose own task has returned has no tasks left (#3).
5. **A task's slice is 1,024 units, counted while the call has spawned tasks that have not ended,** ready or not, which is simpler to know than readiness and costs a lone busy task a switch to nothing every slice; about 20 µs at the calibrated unit (0026 #8). `CallOptions` gains `slice: Option<u64>`: `None` for the default, `DEFAULT_SLICE`, and `Some(u64::MAX)` turns preemption off. The slice is one more deadline of the fuel counter (0026 #12), so the VM's checks do not change, and a call with no spawned tasks runs as it did. A task spawned during a run that counts fuel brings the run's deadline in at once; one that does not, in an isolate that is not metered and a call with no deadline, pauses once at `spawn`, so its next poll counts, unless the slice is off. `thread-yield!` is `(yield)` within the call, which returns from the poll after the spawned tasks have run. It does not go on to the next ready task in the same poll: tasks that only yield to each other would then never let the host's executor run, and a trip to the executor costs about a microsecond.
6. **A spawned task inherits as SRFI 18 says:** the creator's parameterization, an empty `dynamic-wind` stack, and the initial exception handler. What it does not catch ends it and is kept on its future: `await` re-raises it as it is, as for a lazy future; `thread-join!` raises an `uncaught-exception` with it as the reason, or a `terminated-thread-exception` for a task `thread-terminate!` ended.
7. **Mutexes and condition variables are records with a queue of waiting tasks, and calls on one isolate may share them,** so a library's top-level mutex can guard its state between calls. A waiter, and a mutex's owner, is named by its call and its task, since every call's own task has the number 0. Blocking parks the task, as awaiting does, until a `mutex-unlock!` or `condition-variable-signal!` makes it ready. The queue holds each waiter's waker, as a bridge's future does, and making it ready wakes it, so a call is polled again whichever call unlocked or signalled. A mutex whose owner ends is abandoned, and the next `mutex-lock!` takes it and raises an `abandoned-mutex-exception`, as SRFI 18 says.
8. **Continuations stay refused across tasks** (0026 #25). Lifting the refusal is its own change, once a continuation carries what a task now holds for it.
9. **Libraries `eval` is instantiating are marked by task,** not by call (0026 #29), so preemption never shows a task a library half-instantiated. A callback a bridge makes with `call_in` works for the task the bridge runs in, and links to what that one may. A body that waits on a task importing its own library is reported by #4.
10. **Relative waits need the timer capability; absolute times need the clock.** They are two grants (0009 #5 and #15), so a host can let a sandbox sleep without giving it the time. `thread-sleep!` and the timeouts of `thread-join!`, `mutex-lock!` and `mutex-unlock!` given in seconds await `R::sleep` through the timer; `current-time` needs the clock, and a time object as a timeout needs both. Without its grant, each raises, naming it. Code with a timer can still measure time, by counting short sleeps as it works, so a host that must keep time from a sandbox grants neither. Tasks themselves need no grant: they run inside the call's poll, and their slices count fuel (#5), which tells no time.
11. **Futures stay with the call that made them** (0026 #25): calls exchange values through the host, or later through channels (0008, Left open).
12. **No priorities.** Gambit's `thread-base-priority` and its kin are not provided; the scheduler is round-robin over ready tasks in the order they became ready, as SRFI 18 asks an implementation to document.

## Consequences

- A program's interleaving repeats from run to run for the same fuel counts, with bridge answers and timers ready at the same polls, which makes concurrency bugs reproducible in tests; one that waits on the outside world interleaves as its answers arrive.
- Vali gains a scheduler, grown from `(vali async primitives)`' driver: a run queue in place of a list of futures polled in turn.
- Tasks progress only while their call is driven, and cost nothing after it completes.
- A call with one ready task pays nothing new; with several, the counting copy of `interpret` runs, as it does under a poll budget.
- SRFI 18 programs run unchanged unless they pass continuations between threads, use priorities, or let threads run after the primordial one returns.
- A program that blocks every task learns so in its own task, not from the host's timeout, unless one waits on a condition variable nothing signals.

## Alternatives considered

- **Spawned tasks as runtime tasks through `R::spawn`,** as 0026 #33 first sketched: no scheduler of Vali's, but an interleaving that changes between runs and runtimes, polls from several threads contending for the isolate's lock, nothing to spawn on under `Smol` and `pollster`, and spawned tasks outside the call's poll that ending the call must reach out to cancel.
- **Waiting for a call's tasks before it completes,** as a Trio nursery does: a forgotten background loop hangs the call. **Keeping them running after it returns** needs an account that outlives its call, which 0026 rejected.
- **A deadlock raised in every blocked task:** several conditions for one cause, in an order the program cannot control. **No detection,** SRFI 18's by omission: a deadlocked sandbox costs its host the whole timeout and reports nothing.
- **A slice of the poll budget's 4,096 units:** coarser fairness for fewer switches. **No preemption by default:** one busy task starves the rest.
- **Inheriting the creator's handlers too:** a handler of one task would run in another, which 0026 #24's futures avoid the same way.
- **Allowing continuations across tasks now,** as SRFI 18 defines them: the VM keeps a task's `%catch`es and `below` in the task, not the continuation, and every task-local assumption about continuations would need checking first.
- **Marking instantiating libraries by call:** with preemption, a task could see a library's variables before its body sets them.
- **Every wait needing the clock:** a sandbox could not sleep without also being given the time. **Relative waits needing no grant:** one that counts short sleeps has a clock its host never gave it. **Every wait ambient:** `current-time` would leak the host's clock.
- **Futures shared between calls:** a future's fuel in two accounts, and cancelling one call cancels another's work.
- **Mutexes kept to the call that first uses them,** as futures are to theirs: a library's top-level mutex would serve one call and raise in every later one. **Counting a wait on a condition variable as blocked for good:** a call that waits for a later call's signal would be told it is deadlocked.

## Left open

- **Continuations across tasks** (#8), and channels between calls (#11).
- **A lazy future whose driver is cancelled** (0026 #25): its other awaiters are told it was cancelled. It could pass to one of them, or to the scheduler, instead.
- **The slice's value,** to be measured once preemption runs, as 0026's poll budget is.

## References

- SRFI 18, *Multithreading support*.
- The Gambit manual: threads, priorities and the deadlock exception.
- Nathaniel J. Smith, *Notes on structured concurrency, or: Go statement considered harmful*, 2018, on Trio's nurseries.
- R. Kent Dybvig and Robert Hieb, *Engines from Continuations*, Computer Languages 1989.
