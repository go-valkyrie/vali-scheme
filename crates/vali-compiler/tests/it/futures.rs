//! `(vali async)` (ADR 0026 #24 to #26): futures that run when awaited,
//! each in a task of its own, driven inside the awaiting call's poll.

use std::future::Future;
use std::sync::Arc;

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::bridge::Answer;
use vali_runtime::{
    CallOptions, DeferredHeadered, DeferredSideCounts, Error, Handle, HeapConfig, Isolate,
    NativeLibrary, NoCollection, PreciseHeadered, PreciseSideCounts, Stopped, Strategy,
};

/// Serves `(test later)`, whose `later` answers after one pending poll, and
/// whose `never` never does.
struct Later;

impl Loader for Later {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        let library = NativeLibrary::new(&["test", "later"]).function("later", |x: i64| {
            Answer::later(async move {
                let mut yielded = false;
                std::future::poll_fn(|task| {
                    if yielded {
                        std::task::Poll::Ready(x)
                    } else {
                        yielded = true;
                        task.waker().wake_by_ref();
                        std::task::Poll::Pending
                    }
                })
                .await
            })
        });
        let library = library.function("never", || Answer::later(std::future::pending::<i64>()));
        Ok((name.to_string() == "(test later)")
            .then(|| Source::native(Identity::new("native:test/later"), Arc::new(library))))
    }
}

/// An isolate, metered, with `definitions` loaded, and its procedure `go`.
fn load<S: Strategy>(definitions: &str) -> (Isolate<S>, Handle, vali_runtime::ModuleId) {
    load_with(definitions, true)
}

/// An isolate, metered or not, with `definitions` loaded, and `go`.
fn load_with<S: Strategy>(
    definitions: &str,
    metered: bool,
) -> (Isolate<S>, Handle, vali_runtime::ModuleId) {
    let source =
        format!("(import (scheme base) (scheme write) (vali async) (test later))\n{definitions}");
    let program = pollster::block_on(compile_program(&source, &Identity::new("futures"), &Later))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<S>::new(&HeapConfig {
        metered,
        ..HeapConfig::default()
    });
    let (go, id) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            cx.run(id)?;
            Ok((cx.variable(id, "go").expect("go is defined"), id))
        })
        .unwrap();
    (isolate, go, id)
}

/// `go`'s result, written, or the error it raised.
fn go<S: Strategy>(definitions: &str) -> Result<String, String> {
    let (isolate, go, _) = load::<S>(definitions);
    let value = pollster::block_on(isolate.callable(&go).call([])).map_err(|e| e.to_string())?;
    Ok(isolate.with(|cx| cx.write_string(&value)).unwrap())
}

/// The same answer under every strategy.
fn run(definitions: &str) -> Result<String, String> {
    let answer = go::<NoCollection>(definitions);
    assert_eq!(go::<DeferredHeadered>(definitions), answer, "{definitions}");
    assert_eq!(
        go::<DeferredSideCounts>(definitions),
        answer,
        "{definitions}"
    );
    assert_eq!(go::<PreciseHeadered>(definitions), answer, "{definitions}");
    assert_eq!(
        go::<PreciseSideCounts>(definitions),
        answer,
        "{definitions}"
    );
    answer
}

/// A future runs only when awaited, once; every await gives its value.
#[test]
fn a_future_runs_when_awaited() {
    let answer = run("(define n 0)
         (define (go)
           (let* ((f (future (lambda () (set! n (+ n 1)) (+ 40 (later 2)))))
                  (before n)
                  (first (await f))
                  (second (await f)))
             (list before (future-done? f) first second n (future? f) (future? 1))))");
    assert_eq!(answer.as_deref(), Ok("(0 #t 42 42 1 #t #f)"));
}

/// A future's values are given whole; what it raises raises at each await.
#[test]
fn a_future_keeps_what_it_raised() {
    let answer = run("(define (go)
           (let ((f (future (lambda () (later 0) (raise 'oops))))
                 (g (future (lambda () (values 1 2)))))
             (list (guard (e (#t (list 'caught e))) (await f))
                   (guard (e (#t (list 'again e))) (await f))
                   (call-with-values (lambda () (await g)) list))))");
    assert_eq!(answer.as_deref(), Ok("((caught oops) (again oops) (1 2))"));
}

/// A future starts with its maker's parameterization, not its awaiter's.
#[test]
fn a_future_starts_with_its_makers_parameters() {
    let answer = run("(define p (make-parameter 1))
         (define (go)
           (let ((f (parameterize ((p 2)) (future (lambda () (later 0) (p))))))
             (parameterize ((p 3)) (list (await f) (p)))))");
    assert_eq!(answer.as_deref(), Ok("(2 3)"));
}

/// `await-all` takes turns between its futures at their pauses, `yield`
/// and async bridges alike.
#[test]
fn await_all_interleaves() {
    let answer = run("(define log '())
         (define (note x) (set! log (cons x log)))
         (define (go)
           (let ((a (future (lambda () (note 'a1) (yield) (note 'a2) (later 1))))
                 (b (future (lambda () (note 'b1) (later 0) (note 'b2) 2))))
             (let ((values (await-all a b)))
               (list values (reverse log)))))");
    assert_eq!(answer.as_deref(), Ok("((1 2) (a1 b1 a2 b2))"));
}

/// `await-all` raises the first error, in order, once all have settled.
#[test]
fn await_all_raises_the_first_error() {
    let answer = run("(define done '())
         (define (go)
           (let ((a (future (lambda () (later 0) (set! done (cons 'a done)) 1)))
                 (b (future (lambda () (raise 'b))))
                 (c (future (lambda () (raise 'c)))))
             (list (guard (e (#t e)) (await-all a b c)) done (await-all) (await a))))");
    assert_eq!(answer.as_deref(), Ok("(b (a) () 1)"));
}

/// `await-any` gives the first to settle and cancels the rest it started.
#[test]
fn await_any_cancels_the_rest() {
    let answer = run("(define (go)
           (let* ((slow (future (lambda () (yield) (yield) 'slow)))
                  (fast (future (lambda () 'fast)))
                  (first (await-any slow fast)))
             (list first (future-done? slow)
                   (guard (e ((error-object? e) (error-object-message e)))
                     (await slow)))))");
    assert_eq!(
        answer.as_deref(),
        Ok("(fast #t \"await: the future was cancelled\")")
    );
}

/// Of two tasks awaiting one future, one runs it and the other waits.
#[test]
fn a_shared_future_runs_once() {
    let answer = run("(define n 0)
         (define (go)
           (let* ((shared (future (lambda () (set! n (+ n 1)) (yield) (later 5))))
                  (a (future (lambda () (+ 1 (await shared)))))
                  (b (future (lambda () (+ 2 (await shared))))))
             (list (await-all a b) n)))");
    assert_eq!(answer.as_deref(), Ok("((6 7) 1)"));
}

/// Awaiting a future from its own task, or through a chain back to it, is
/// refused.
#[test]
fn awaiting_a_cycle_is_refused() {
    let answer = run("(define (message e) (error-object-message e))
         (define f (future (lambda () (await f))))
         (define a #f)
         (define b (future (lambda () (yield) (await a))))
         (set! a (future (lambda () (await b))))
         (define (go)
           (list (guard (e (#t (message e))) (await f))
                 (guard (e (#t (message e))) (await a))))");
    assert_eq!(
        answer.as_deref(),
        Ok("(\"await: awaiting this future would wait on itself\" \
            \"await: awaiting this future would wait on itself\")")
    );
}

/// A future belongs to the call that made it: another call cannot await it.
#[test]
fn a_future_belongs_to_its_call() {
    let (isolate, go, id) = load::<PreciseHeadered>(
        "(define kept #f)
         (define (keep) (set! kept (future (lambda () 1))) (await kept))
         (define (go)
           (guard (e ((error-object? e) (error-object-message e))) (await kept)))",
    );
    let keep = isolate
        .with(|cx| Ok(cx.variable(id, "keep").unwrap()))
        .unwrap();
    pollster::block_on(isolate.callable(&keep).call([])).unwrap();
    let value = pollster::block_on(isolate.callable(&go).call([])).unwrap();
    assert_eq!(
        isolate.with(|cx| cx.write_string(&value)).unwrap(),
        "\"await: this future belongs to another call\""
    );
}

/// `future-cancel` cancels a future not started, and one another task
/// runs, as its driver next runs; one settled stays so.
#[test]
fn future_cancel_cancels() {
    let answer = run("(define (message e) (error-object-message e))
         (define (go)
           (let* ((idle (future (lambda () 'idle)))
                  (done (future (lambda () 'done)))
                  (busy (future (lambda () (yield) (yield) 'busy)))
                  (canceller (future (lambda () (future-cancel busy)))))
             (await done)
             (list (future-cancel idle)
                   (guard (e (#t (message e))) (await idle))
                   (future-cancel done)
                   (await done)
                   (guard (e (#t (message e))) (await-all busy canceller))
                   (await canceller))))");
    assert_eq!(
        answer.as_deref(),
        Ok("(#t \"await: the future was cancelled\" #f done \
            \"await-all: the future was cancelled\" #t)")
    );
}

/// `future-cancel` answers `#t` only for a future that ends cancelled: one
/// that cancels itself, or that a future it awaits cancels, does even if
/// its run then returns without pausing.
#[test]
fn a_future_cancelled_by_its_own_run_is_cancelled() {
    let answer = run("(define (message thunk)
           (guard (e ((error-object? e) (error-object-message e))) (thunk)))
         (define answer #f)
         (define f #f)
         (define g #f)
         (define (go)
           (set! f (future (lambda () (set! answer (future-cancel f)) 'ran)))
           (let ((own (message (lambda () (await f)))))
             (set! g (future (lambda ()
                               (await (future (lambda () (future-cancel g))))
                               'ran)))
             (list answer own (message (lambda () (await g))))))");
    assert_eq!(
        answer.as_deref(),
        Ok("(#t \"await: the future was cancelled\" \
            \"await: the future was cancelled\")")
    );
}

/// One of `await-all`'s futures cancelled lets the others run to their
/// end, as one that raises does.
#[test]
fn await_all_finishes_the_rest_when_one_is_cancelled() {
    let answer = run("(define (go)
           (let* ((busy (future (lambda () (yield) (yield) 'busy)))
                  (other (future (lambda () (yield) (yield) (yield) 'other)))
                  (canceller (future (lambda () (future-cancel busy)))))
             (list (guard (e ((error-object? e) (error-object-message e)))
                     (await-all busy other canceller))
                   (future-done? other)
                   (await other))))");
    assert_eq!(
        answer.as_deref(),
        Ok("(\"await-all: the future was cancelled\" #t other)")
    );
}

/// The futures' fuel is the call's: out of fuel, the call stops, and
/// refuelled, it goes on where its futures were.
#[test]
fn futures_spend_the_calls_fuel() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
         (define (go)
           (apply + (await-all (future (lambda () (spin 3000)))
                               (future (lambda () (yield) (spin 3000))))))",
    );
    let options = CallOptions {
        fuel: Some(1000),
        ..CallOptions::default()
    };
    let mut call = isolate.callable(&go).call_with([], options);
    let mut stops = 0;
    let value = loop {
        match pollster::block_on(call) {
            Ok(value) => break value,
            Err(Stopped::OutOfFuel(mut more)) => {
                stops += 1;
                more.add_fuel(1000);
                call = more;
            }
            Err(Stopped::Failed(e)) => panic!("{e}"),
        }
    };
    assert!(stops >= 5, "{stops}");
    assert_eq!(isolate.with(|cx| cx.write_string(&value)).unwrap(), "6000");
}

/// Futures driven in one poll share its budget: four spinning at once
/// yield as often as one spinning as long (ADR 0026 #12).
#[test]
fn futures_share_the_poll_budget() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
         (define (go)
           (apply + (await-all (future (lambda () (spin 5000)))
                               (future (lambda () (spin 5000)))
                               (future (lambda () (spin 5000)))
                               (future (lambda () (spin 5000))))))",
    );
    let options = CallOptions {
        poll_budget: Some(1000),
        ..CallOptions::default()
    };
    let mut call = isolate.callable(&go).call_with([], options);
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    let mut pending = 0;
    let value = loop {
        match std::pin::Pin::new(&mut call).poll(&mut task) {
            std::task::Poll::Ready(value) => break value.unwrap(),
            std::task::Poll::Pending => pending += 1,
        }
    };
    assert_eq!(isolate.with(|cx| cx.write_string(&value)).unwrap(), "20000");
    // A unit or so an iteration, 20,000 in all: one poll for every
    // thousand, where a budget each would make it a quarter of that.
    assert!(pending >= 15, "{pending}");
}

/// A waker that counts its wakes, and whose copies `Arc::strong_count`
/// counts.
#[derive(Default)]
struct Counted(std::sync::atomic::AtomicUsize);

impl std::task::Wake for Counted {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Polls `go`'s call `polls` times, or until it returns; how many copies
/// of the poll's waker are kept then, and whether it returned.
fn wakers_kept_after(definitions: &str, polls: usize) -> (usize, bool) {
    let (isolate, go, _) = load::<PreciseHeadered>(definitions);
    let counted = Arc::new(Counted::default());
    let waker = std::task::Waker::from(Arc::clone(&counted));
    let mut task = std::task::Context::from_waker(&waker);
    let mut call = isolate.callable(&go).call([]);
    for _ in 0..polls {
        if std::pin::Pin::new(&mut call).poll(&mut task).is_ready() {
            return (Arc::strong_count(&counted) - 2, true);
        }
    }
    (Arc::strong_count(&counted) - 2, false)
}

/// How many copies of the poll's waker `go`'s call keeps, polled
/// without returning: the same after 1,000 polls and after 3,000, and a
/// few.
fn wakers_kept(definitions: &str) {
    let (early, done) = wakers_kept_after(definitions, 1000);
    assert!(!done);
    let (late, done) = wakers_kept_after(definitions, 3000);
    assert!(!done);
    assert_eq!(early, late, "the wakers kept grow with the polls");
    assert!(late <= 8, "{late} wakers kept");
}

/// A task waiting on a future another task drives keeps one waker, however
/// often it is polled: the waiters stay outside the heap, where the memory
/// limit does not see them.
#[test]
fn waiting_keeps_one_waker() {
    wakers_kept(
        "(define (spin k) (if (> k 0) (begin (yield) (spin (- k 1))) 'done))
         (define (go)
           (let* ((f (future (lambda () (spin 100000))))
                  (g (future (lambda () (await f)))))
             (await-all f g)))",
    );
}

/// A wait that ends without the future settling, as `await-any`'s losers'
/// do, takes its waker back.
#[test]
fn a_wait_given_up_takes_its_waker_back() {
    wakers_kept(
        "(define (spin k) (if (> k 0) (begin (yield) (spin (- k 1))) 'done))
         (define (go)
           (let* ((f (future (lambda () (spin 100000))))
                  (g (future (lambda ()
                               (let loop ()
                                 (await-any f (future (lambda () (yield) 'soon)))
                                 (loop))))))
             (await-all f g)))",
    );
}

/// Dropping the call cancels its futures: nothing of theirs runs again.
#[test]
fn dropping_the_call_cancels_its_futures() {
    let (isolate, go, id) = load::<PreciseHeadered>(
        "(define steps 0)
         (define (go)
           (await (future (lambda () (let loop () (set! steps (+ steps 1)) (yield) (loop))))))",
    );
    let mut call = isolate.callable(&go).call([]);
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    for _ in 0..3 {
        assert!(std::pin::Pin::new(&mut call).poll(&mut task).is_pending());
    }
    drop(call);
    let steps = || {
        isolate
            .with(|cx| {
                let steps = cx.variable(id, "steps").unwrap();
                cx.write_string(&steps)
            })
            .unwrap()
    };
    let before = steps();
    assert_eq!(before, "3");
    assert_eq!(steps(), before);
}

/// Awaiting needs a call: a synchronous one refuses, as for any async
/// bridge.
#[test]
fn a_synchronous_call_cannot_await() {
    let (isolate, go, _) = load::<PreciseHeadered>("(define (go) (await (future (lambda () 1))))");
    let error: Error = isolate.with(|cx| cx.call(&go, &[])).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("await: a synchronous call runs no futures"),
        "{error}"
    );
    let (isolate, go, _) = load::<PreciseHeadered>("(define (go) (spawn (lambda () 1)))");
    let error: Error = isolate.with(|cx| cx.call(&go, &[])).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("spawn: a synchronous call runs no futures"),
        "{error}"
    );
}

/// A continuation captured in one task and invoked in another is refused,
/// either way (ADR 0026 #25).
#[test]
fn continuations_stay_in_their_task() {
    let answer = run(
        "(define (message e) (if (error-object? e) (error-object-message e) e))
         (define (go)
           (list (guard (e (#t (message e)))
                   (call/cc (lambda (k) (await (future (lambda () (k 5)))))))
                 (guard (e (#t (message e)))
                   (let ((k (await (future (lambda () (call/cc (lambda (k) k)))))))
                     (if (procedure? k) (k 6) k)))))",
    );
    assert_eq!(
        answer.as_deref(),
        Ok(
            "(\"a continuation captured in the call's own task cannot be invoked in future task 1\" \
            \"a continuation captured in future task 2 cannot be invoked in the call's own task\")"
        )
    );
}

/// A call after one whose futures ran is the call's own task again: a
/// continuation it captures runs in it (ADR 0026 #25).
#[test]
fn each_call_starts_in_its_own_task() {
    let (isolate, go, id) = load::<DeferredHeadered>(
        "(define (go) (await (future (lambda () 1))))
         (define (again)
           (guard (e (#t (error-object-message e)))
             (call/cc (lambda (k) (await (future (lambda () (k 5))))))))",
    );
    let first = pollster::block_on(isolate.callable(&go).call([])).unwrap();
    assert_eq!(first.as_fixnum(), Some(1));
    let again = isolate
        .with(|cx| Ok(cx.variable(id, "again").unwrap()))
        .unwrap();
    let second = pollster::block_on(isolate.callable(&again).call([])).unwrap();
    let message = isolate.with(|cx| cx.write_string(&second)).unwrap();
    assert!(
        message.contains("captured in the call's own task"),
        "{message}"
    );
}

/// `exit` in a future's task ends the call, as anywhere else.
#[test]
fn exit_in_a_future_ends_the_call() {
    let answer = run("(import (only (vali exit) exit))
         (define (go) (guard (e (#t 'caught)) (await (future (lambda () (later 0) (exit 3))))))");
    assert_eq!(answer, Err("the program exited with code 3".to_owned()));
}

/// A spawned future runs at once, while the call's own task waits, whether
/// or not anything awaits it (ADR 0027 #1 and #2).
#[test]
fn a_spawned_future_runs_unawaited() {
    let answer = run("(define log '())
         (define (note x) (set! log (cons x log)))
         (define (go)
           (let ((f (spawn (lambda () (note 'spawned) (later 0) (note 'resumed) 7))))
             (note 'made)
             (later 0)
             (later 0)
             (list (reverse log) (future-done? f) (await f) (future? f))))");
    assert_eq!(answer.as_deref(), Ok("((made spawned resumed) #t 7 #t)"));
}

/// Spawned tasks interleave with each other and the call's own task at
/// their pauses, in the order they became ready.
#[test]
fn spawned_tasks_interleave() {
    let answer = run("(define log '())
         (define (worker name)
           (lambda ()
             (let loop ((i 0))
               (when (< i 3) (set! log (cons (list name i) log)) (yield) (loop (+ i 1))))
             name))
         (define (go)
           (let* ((a (spawn (worker 'a))) (b (spawn (worker 'b))))
             (list (await-all a b) (reverse log))))");
    assert_eq!(
        answer.as_deref(),
        Ok("((a b) ((a 0) (b 0) (a 1) (b 1) (a 2) (b 2)))")
    );
}

/// Tasks that were waiting run in the order they became ready, not the one
/// they were spawned in (ADR 0027 #1).
#[test]
fn spawned_tasks_run_in_the_order_they_wake() {
    let answer = run("(define log '())
         (define (go)
           (let* ((gate-a #f) (gate-b #f)
                  (waiter (lambda (name gate)
                            (spawn (lambda () (await (gate)) (set! log (cons name log))))))
                  (a (waiter 'a (lambda () gate-a)))
                  (b (waiter 'b (lambda () gate-b))))
             (set! gate-b (spawn (lambda () (yield) 'open)))
             (set! gate-a (spawn (lambda () (yield) 'open)))
             (await-all a b)
             (reverse log)))");
    assert_eq!(answer.as_deref(), Ok("(b a)"));
}

/// A task that is waiting costs a busy call nothing: each pause takes as
/// long with thousands of them as with one (#79).
#[test]
fn waiting_tasks_cost_nothing() {
    let pauses = |waiting: usize| {
        let (isolate, go, id) = load::<PreciseHeadered>(&format!(
            "(define started 0)
             (define steady #f)
             (define (go)
               (let loop ((i 0))
                 (when (< i {waiting})
                   (spawn (lambda () (set! started (+ started 1)) (never)))
                   (loop (+ i 1))))
               (let loop ()
                 (when (= started {waiting}) (set! steady #t))
                 (yield)
                 (loop)))"
        ));
        let mut call = Box::pin(isolate.callable(&go).call([]));
        let mut poll = || {
            let mut task = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(call.as_mut().poll(&mut task).is_pending());
        };
        let steady = || {
            isolate
                .with(|cx| {
                    let steady = cx.variable(id, "steady").expect("defined");
                    cx.write_string(&steady)
                })
                .unwrap()
                == "#t"
        };
        while !steady() {
            poll();
        }
        // The tasks that started last pause.
        poll();
        (0..5)
            .map(|_| {
                let start = std::time::Instant::now();
                (0..200).for_each(|_| poll());
                start.elapsed()
            })
            .min()
            .expect("five runs")
    };
    let (one, many) = (pauses(1), pauses(4000));
    assert!(
        many < one * 10,
        "200 pauses took {many:?} with 4,000 tasks waiting, {one:?} with one"
    );
}

/// What a spawned task raises and does not handle is kept on its future,
/// for each await to raise; it does not end the call.
#[test]
fn a_spawned_future_keeps_what_it_raised() {
    let answer = run("(define (go)
           (let ((f (spawn (lambda () (raise 'oops)))))
             (later 0)
             (list (future-done? f)
                   (guard (e (#t (list 'caught e))) (await f)))))");
    assert_eq!(answer.as_deref(), Ok("(#t (caught oops))"));
}

/// When the call's own task returns, its spawned tasks are cancelled:
/// nothing of theirs runs again (ADR 0027 #3).
#[test]
fn returning_cancels_spawned_tasks() {
    let (isolate, go, id) = load::<PreciseHeadered>(
        "(define steps 0)
         (define f #f)
         (define (done?) (future-done? f))
         (define (go)
           (set! f (spawn (lambda () (let loop () (set! steps (+ steps 1)) (yield) (loop)))))
           (yield)
           (yield)
           'done)",
    );
    let value = pollster::block_on(isolate.callable(&go).call([])).unwrap();
    let read = |what: &str| {
        isolate
            .with(|cx| {
                let v = cx.variable(id, what).unwrap();
                cx.write_string(&v)
            })
            .unwrap()
    };
    assert_eq!(isolate.with(|cx| cx.write_string(&value)).unwrap(), "done");
    let steps = read("steps");
    assert_eq!(steps, "2");
    let done = isolate
        .with(|cx| {
            let done = cx.variable(id, "done?").unwrap();
            let v = cx.call(&done, &[])?;
            cx.write_string(&v)
        })
        .unwrap();
    assert_eq!(done, "#t");
    assert_eq!(read("steps"), steps);
}

/// `exit` in a spawned task ends the call, awaited or not.
#[test]
fn exit_in_a_spawned_task_ends_the_call() {
    let answer = run("(import (only (vali exit) exit))
         (define (go) (spawn (lambda () (exit 4))) (later 0) (later 0) 'survived)");
    assert_eq!(answer, Err("the program exited with code 4".to_owned()));
}

/// Spawned tasks spend the call's fuel; out of it, the call stops for the
/// host to refuel, and goes on.
#[test]
fn spawned_tasks_spend_the_calls_fuel() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
         (define (go)
           (let ((a (spawn (lambda () (spin 3000))))
                 (b (spawn (lambda () (spin 3000)))))
             (+ (await a) (await b))))",
    );
    let options = CallOptions {
        fuel: Some(1000),
        ..CallOptions::default()
    };
    let mut call = isolate.callable(&go).call_with([], options);
    let mut stops = 0;
    let value = loop {
        match pollster::block_on(call) {
            Ok(value) => break value,
            Err(Stopped::OutOfFuel(mut more)) => {
                stops += 1;
                more.add_fuel(1000);
                call = more;
            }
            Err(Stopped::Failed(e)) => panic!("{e}"),
        }
    };
    assert!(stops >= 5, "{stops}");
    assert_eq!(isolate.with(|cx| cx.write_string(&value)).unwrap(), "6000");
}

/// A spawned task that cancels itself ends cancelled, as a lazy future does.
#[test]
fn a_spawned_task_that_cancels_itself_is_cancelled() {
    let answer = run("(define f #f)
         (define answer #f)
         (define (go)
           (set! f (spawn (lambda () (set! answer (future-cancel f)) 'ran)))
           (list (guard (e ((error-object? e) (error-object-message e))) (await f))
                 answer))");
    assert_eq!(
        answer.as_deref(),
        Ok("(\"await: the future was cancelled\" #t)")
    );
}

/// A spawned task that fails before any handler is in place, the stack's
/// limit reached as it starts here, keeps the error on its future, as a
/// lazy future's awaiter sees it: the call goes on. It awaits
/// them as they were spawned, so the first has ended, and freed its stack,
/// before the call's own task needs any.
#[test]
fn a_task_that_cannot_start_fails_its_future() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define (try f) (guard (e ((error-object? e) (error-object-message e))) (await f)))
         (define (go)
           (let loop ((i 0) (tasks '()))
             (if (< i 200)
                 (loop (+ i 1) (cons (spawn (lambda () (later 0))) tasks))
                 (let count ((tasks (reverse tasks)) (failed 0))
                   (cond ((null? tasks) failed)
                         ((eqv? 0 (try (car tasks))) (count (cdr tasks) failed))
                         (else (count (cdr tasks) (+ failed 1))))))))",
    );
    isolate
        .with(|cx| {
            cx.set_max_stack_bytes(1 << 20);
            Ok(())
        })
        .unwrap();
    let failed = pollster::block_on(isolate.callable(&go).call([])).unwrap();
    let failed = failed.as_fixnum().unwrap();
    assert!((1..200).contains(&failed), "{failed}");
}

/// Spawned tasks, run while the call's own task waits, share its poll's
/// budget: four spinning at once yield as often as one spinning as long
/// (ADR 0026 #12, ADR 0027 #1).
#[test]
fn spawned_tasks_share_the_poll_budget() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
         (define (go)
           (let ((tasks (list (spawn (lambda () (spin 5000)))
                              (spawn (lambda () (spin 5000)))
                              (spawn (lambda () (spin 5000)))
                              (spawn (lambda () (spin 5000))))))
             (later 0)
             (apply + (apply await-all tasks))))",
    );
    let options = CallOptions {
        poll_budget: Some(1000),
        ..CallOptions::default()
    };
    let mut call = isolate.callable(&go).call_with([], options);
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    let mut pending = 0;
    let value = loop {
        match std::pin::Pin::new(&mut call).poll(&mut task) {
            std::task::Poll::Ready(value) => break value.unwrap(),
            std::task::Poll::Pending => pending += 1,
        }
    };
    assert_eq!(isolate.with(|cx| cx.write_string(&value)).unwrap(), "20000");
    assert!(pending >= 15, "{pending}");
}

/// Busy tasks that never pause take turns all the same, each for its slice
/// (ADR 0027 #5); with the slice turned off, each runs to its end.
#[test]
fn busy_tasks_take_turns() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define log '())
         (define (worker name)
           (lambda ()
             (let loop ((i 0))
               (when (< i 20000)
                 (if (= 0 (remainder i 5000)) (set! log (cons name log)))
                 (loop (+ i 1))))))
         (define (go)
           (set! log '())
           (let* ((a (spawn (worker 'a))) (b (spawn (worker 'b))))
             (await-all a b)
             (reverse log)))",
    );
    let log = |slice| {
        let options = CallOptions {
            slice,
            ..CallOptions::default()
        };
        let value = pollster::block_on(isolate.callable(&go).call_with([], options)).unwrap();
        isolate.with(|cx| cx.write_string(&value)).unwrap()
    };
    assert_eq!(log(None), "(a b a b a b a b)");
    assert_eq!(log(Some(u64::MAX)), "(a a a a b b b b)");
}

/// A call gives back the slice it was set, the default one included.
#[test]
fn a_call_keeps_the_slice_it_was_given() {
    let (isolate, go, _) = load::<PreciseHeadered>("(define (go) 1)");
    for slice in [
        None,
        Some(vali_runtime::DEFAULT_SLICE),
        Some(10),
        Some(u64::MAX),
    ] {
        let options = CallOptions {
            slice,
            ..CallOptions::default()
        };
        let call = isolate.callable(&go).call_with([], options);
        assert_eq!(call.options().slice, slice);
    }
}

/// The call's own task is preempted too, so a task it spawned progresses
/// while it is busy.
#[test]
fn the_calls_own_task_is_preempted() {
    let answer = run("(define seen #f)
         (define (go)
           (let ((f (spawn (lambda () (set! seen #t)))))
             (let loop ((i 0)) (if (and (not seen) (< i 1000000)) (loop (+ i 1)) i))))");
    let turns: u64 = answer.unwrap().parse().unwrap();
    assert!(turns < 10_000, "{turns}");
}

/// In an isolate that is not metered, a run that counts no fuel pauses
/// once at `spawn`, and counts from then on, so it is preempted all the
/// same.
#[test]
fn preemption_needs_no_metering() {
    let (isolate, go, _) = load_with::<PreciseHeadered>(
        "(define seen #f)
         (define (go)
           (let ((f (spawn (lambda () (set! seen #t)))))
             (let loop ((i 0)) (if (and (not seen) (< i 1000000)) (loop (+ i 1)) i))))",
        false,
    );
    let value = pollster::block_on(isolate.callable(&go).call([])).unwrap();
    let turns: u64 = isolate
        .with(|cx| cx.write_string(&value))
        .unwrap()
        .parse()
        .unwrap();
    assert!(turns < 10_000, "{turns}");
}

/// With the slice off there is nothing to count for, so `spawn` does not
/// pause, metered or not: the spawner goes on, and the new task, which
/// nothing would preempt, sees what it did next.
#[test]
fn spawn_does_not_pause_with_the_slice_off() {
    for metered in [true, false] {
        let (isolate, go, _) = load_with::<PreciseHeadered>(
            "(define stop #f)
             (define (go)
               (set! stop #f)
               (let ((f (spawn (lambda ()
                                 (let loop ((i 0))
                                   (if (or stop (= i 1000000)) i (loop (+ i 1))))))))
                 (set! stop #t)
                 (await f)))",
            metered,
        );
        let options = CallOptions {
            slice: Some(u64::MAX),
            ..CallOptions::default()
        };
        let value = pollster::block_on(isolate.callable(&go).call_with([], options)).unwrap();
        assert_eq!(value.as_fixnum(), Some(0), "metered: {metered}");
    }
}

/// A poll budget smaller than a slice does not keep spawned tasks from
/// running: after a poll whose budget the call's own task spent, they go
/// first.
#[test]
fn a_small_poll_budget_still_runs_spawned_tasks() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define done #f)
         (define (go)
           (spawn (lambda () (set! done #t)))
           (let loop ((i 0)) (if done i (loop (+ i 1)))))",
    );
    let options = CallOptions {
        poll_budget: Some(100),
        ..CallOptions::default()
    };
    let mut call = isolate.callable(&go).call_with([], options);
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    let mut pending = 0;
    let value = loop {
        match std::pin::Pin::new(&mut call).poll(&mut task) {
            std::task::Poll::Ready(value) => break value.unwrap(),
            std::task::Poll::Pending => pending += 1,
        }
    };
    assert!(value.as_fixnum().is_some());
    assert!(pending <= 3, "{pending}");
}

/// Nor does a busy spawned task keep the call's own from running: under a
/// budget smaller than a slice, or with the slice off, they take turns, so
/// the call takes a few times the polls it would alone, not one for each
/// turn of its loop.
#[test]
fn a_small_poll_budget_still_runs_the_calls_own_task() {
    let (isolate, go, _) = load::<PreciseHeadered>(
        "(define stop #f)
         (define (go)
           (set! stop #f)
           (let ((f (spawn (lambda () (let loop () (if (not stop) (loop)))))))
             (let loop ((i 0)) (if (< i 10000) (loop (+ i 1))))
             (set! stop #t)
             (await f)
             1))",
    );
    for slice in [None, Some(u64::MAX)] {
        for budget in [100, 500, 1000, 2000] {
            let options = CallOptions {
                poll_budget: Some(budget),
                slice,
                ..CallOptions::default()
            };
            let mut call = isolate.callable(&go).call_with([], options);
            let mut task = std::task::Context::from_waker(std::task::Waker::noop());
            let mut pending = 0;
            while std::pin::Pin::new(&mut call).poll(&mut task).is_pending() {
                pending += 1;
            }
            let alone = 10_000 / budget;
            assert!(
                pending <= 3 * alone + 5,
                "budget {budget}, slice {slice:?}: {pending} polls, {alone} alone"
            );
        }
    }
}
