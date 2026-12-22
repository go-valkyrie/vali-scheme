//! Callbacks in their call's continuation (ADR 0004 #10): a callback a
//! bridge makes with `call_in` runs in the dynamic state its bridge was
//! called in, and escapes to the run it is nested in, by continuation or
//! by raise, dropping the bridges in between. One that does not wait runs
//! inline, and a synchronous bridge blocks on one that does.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use vali_compiler::{Identity, LibraryName, LoadError, Loader, Source, compile_program};
use vali_runtime::bridge::Answer;
use vali_runtime::{
    CallContext, CallOptions, Callable, DeferredHeadered, DeferredSideCounts, Error, HeapConfig,
    Isolate, NativeLibrary, NoCollection, PreciseHeadered, PreciseSideCounts, Runtime, SchemeFn,
    Strategy, Tokio,
};

/// A future that is pending once, waking itself, then ready.
async fn yield_once() {
    let mut yielded = false;
    std::future::poll_fn(|task| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            task.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// Waits until `done`, looking again each millisecond.
async fn until(done: impl Fn() -> bool) {
    std::future::poll_fn(|task| {
        if done() {
            return Poll::Ready(());
        }
        let waker = task.waker().clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1));
            waker.wake();
        });
        Poll::Pending
    })
    .await
}

/// Whether `release` was called, and the waker of the future waiting for
/// it, and whether it is waiting.
static RELEASED: AtomicBool = AtomicBool::new(false);
static RELEASE: Mutex<Option<Waker>> = Mutex::new(None);
static WAITING: AtomicBool = AtomicBool::new(false);

/// Gates a future can wait at until another call opens it.
struct Gate {
    open: AtomicBool,
    waiting: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

static GATES: [Gate; 3] = [const {
    Gate {
        open: AtomicBool::new(false),
        waiting: AtomicBool::new(false),
        waker: Mutex::new(None),
    }
}; 3];

thread_local! {
    /// How many bridges' futures were dropped before they finished, on
    /// this thread, which drives the test's calls: tests run side by side.
    static DROPPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts a drop in `DROPPED` unless the future finished.
struct Unfinished(bool);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.0 {
            DROPPED.set(DROPPED.get() + 1);
        }
    }
}

/// A queued callback, and what it ends with.
type Queued = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

thread_local! {
    /// The callbacks `later` queued, on the thread that drives the call.
    static QUEUE: std::cell::RefCell<std::collections::VecDeque<Queued>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

fn queue(f: &Callable, context: &CallContext) {
    let call = f.call_in(context, []);
    QUEUE.with_borrow_mut(|q| {
        q.push_back(Box::pin(async move {
            call.await
                .map(|_| ())
                .map_err(|e| Error::from(e).to_string())
        }));
    });
}

/// Counts its wakes.
#[derive(Default)]
struct Woken(AtomicUsize);

impl std::task::Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

fn library() -> NativeLibrary {
    NativeLibrary::new(&["test", "chain"])
        .function("call-later", |f: Callable, context: CallContext| {
            Answer::later(async move {
                let mut unfinished = Unfinished(false);
                yield_once().await;
                let result = f.call_in(&context, []).await.map_err(Error::from);
                yield_once().await;
                unfinished.0 = true;
                result
            })
        })
        .function("call-now", |f: Callable, context: CallContext| {
            Answer::later(async move { f.call_in(&context, []).await.map_err(Error::from) })
        })
        // Calls its callback `n` times, one after another.
        .function("call-times", |n: i64, f: Callable, context: CallContext| {
            Answer::later(async move {
                for _ in 0..n {
                    f.call_in(&context, []).await.map_err(Error::from)?;
                }
                Ok::<_, Error>(n)
            })
        })
        .function(
            "call-times-blocking",
            |n: i64, f: Callable, context: CallContext| {
                for _ in 0..n {
                    f.call_in(&context, []).block()?;
                }
                Ok::<_, Error>(n)
            },
        )
        // Joins a future that yields once, waking itself, with its callback.
        .function("join-yield", |f: Callable, context: CallContext| {
            Answer::later(async move {
                let mut call = std::pin::pin!(f.call_in(&context, []));
                let mut yielded = std::pin::pin!(yield_once());
                let (mut a, mut b) = (false, false);
                std::future::poll_fn(|task| {
                    a = a || yielded.as_mut().poll(task).is_ready();
                    b = b || call.as_mut().poll(task).is_ready();
                    if a && b {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                "joined".to_owned()
            })
        })
        // Awaits the procedure of another isolate that `CROSS_B` holds,
        // keeping its callback for that isolate's `hook`.
        .function("cross", |f: Callable, context: CallContext| {
            *CROSS_A.lock().unwrap() = Some((f, context));
            let b = CROSS_B.lock().unwrap().clone().expect("set");
            Answer::later(async move {
                // The value is the other isolate's.
                b.call([]).await.map_err(Error::from)?;
                Ok::<_, Error>("crossed".to_owned())
            })
        })
        // In the other isolate: awaits the callback `cross` kept.
        .function("hook", || {
            let (f, context) = CROSS_A.lock().unwrap().take().expect("set");
            Answer::later(async move {
                f.call_in(&context, []).await.map_err(Error::from)?;
                Ok::<_, Error>("hooked".to_owned())
            })
        })
        // Synchronous bridges that call back, blocking on the call.
        .function("call-blocking", |f: Callable, context: CallContext| {
            f.call_in(&context, []).block()
        })
        .function(
            "call-blocking-catching",
            |f: Callable, context: CallContext| match f.call_in(&context, []).block() {
                Ok(_) => "returned".to_owned(),
                Err(e) => format!("failed: {e}"),
            },
        )
        // Blocks on `f`, ignores what it gives, then blocks on a root call
        // of `g`, and ignores that too.
        .function(
            "swallow-then-fresh",
            |f: Callable, g: Callable, context: CallContext| {
                let _ = f.call_in(&context, []).block();
                let _ = g.call([]).block();
                "bridge-result".to_owned()
            },
        )
        .function("boom", || -> i64 { panic!("boom") })
        .function(
            "sort-by",
            |items: Vec<i64>, less: SchemeFn<(i64, i64), bool>, context: CallContext| {
                let mut items = items;
                let mut failed = None;
                items.sort_by(|&a, &b| {
                    if failed.is_some() {
                        return std::cmp::Ordering::Equal;
                    }
                    match less.call_in(&context, (a, b)).block() {
                        Ok(true) => std::cmp::Ordering::Less,
                        Ok(false) => std::cmp::Ordering::Greater,
                        Err(e) => {
                            failed = Some(e);
                            std::cmp::Ordering::Equal
                        }
                    }
                });
                match failed {
                    Some(e) => Err(e),
                    None => Ok(items),
                }
            },
        )
        // A future that waits until `release` is called, from another call.
        .function("wait-for-release", || {
            Answer::later(async {
                std::future::poll_fn(|task| {
                    if RELEASED.load(Ordering::SeqCst) {
                        return Poll::Ready(Ok::<_, Error>(1));
                    }
                    *RELEASE.lock().unwrap() = Some(task.waker().clone());
                    WAITING.store(true, Ordering::SeqCst);
                    if RELEASED.load(Ordering::SeqCst) {
                        Poll::Ready(Ok(1))
                    } else {
                        Poll::Pending
                    }
                })
                .await
            })
        })
        .function("release", || {
            RELEASED.store(true, Ordering::SeqCst);
            if let Some(waker) = RELEASE.lock().unwrap().take() {
                waker.wake();
            }
            2
        })
        // A future that waits until `open-gate` opens gate `n`.
        .function("wait-gate", |n: usize| {
            Answer::later(async move {
                let gate = &GATES[n];
                std::future::poll_fn(|task| {
                    *gate.waker.lock().unwrap() = Some(task.waker().clone());
                    gate.waiting.store(true, Ordering::SeqCst);
                    if gate.open.load(Ordering::SeqCst) {
                        Poll::Ready(Ok::<_, Error>(1))
                    } else {
                        Poll::Pending
                    }
                })
                .await
            })
        })
        .function("open-gate", |n: usize| {
            let gate = &GATES[n];
            gate.open.store(true, Ordering::SeqCst);
            if let Some(waker) = gate.waker.lock().unwrap().take() {
                waker.wake();
            }
        })
        .function("tick", || {
            Answer::later(async {
                yield_once().await;
                Ok::<_, Error>("tick".to_owned())
            })
        })
        // Polls its callback once, and returns whatever it did, as a race
        // with a timeout can.
        .function("race", |f: Callable, context: CallContext| {
            Answer::later(async move {
                let mut call = std::pin::pin!(f.call_in(&context, []));
                std::future::poll_fn(|task| {
                    let _ = call.as_mut().poll(task);
                    Poll::Ready(())
                })
                .await;
                "raced".to_owned()
            })
        })
        // Polls two callbacks together, as a join does.
        .function("both", |f: Callable, g: Callable, context: CallContext| {
            Answer::later(async move {
                let mut first = std::pin::pin!(f.call_in(&context, []));
                let mut second = std::pin::pin!(g.call_in(&context, []));
                let (mut a, mut b) = (false, false);
                std::future::poll_fn(|task| {
                    a = a || first.as_mut().poll(task).is_ready();
                    b = b || second.as_mut().poll(task).is_ready();
                    if a && b {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
                "both".to_owned()
            })
        })
        // Drives its callback on a thread of its own, and waits for it
        // through a waker, as a bridge that spawns it on an executor does.
        .function("on-thread", |f: Callable, context: CallContext| {
            Answer::later(async move {
                let slot = Arc::new(Mutex::new((None::<String>, None::<Waker>)));
                let theirs = Arc::clone(&slot);
                ON_THREAD.fetch_add(1, Ordering::AcqRel);
                std::thread::spawn(move || {
                    // `block_on` sleeps until the call is woken.
                    let result = pollster::block_on(f.call_in(&context, []));
                    ON_THREAD.fetch_sub(1, Ordering::AcqRel);
                    let written = match result {
                        Ok(_) => "returned".to_owned(),
                        Err(e) => format!("failed: {}", Error::from(e)),
                    };
                    let mut slot = theirs.lock().unwrap();
                    slot.0 = Some(written);
                    if let Some(waker) = slot.1.take() {
                        waker.wake();
                    }
                });
                std::future::poll_fn(|task| {
                    let mut slot = slot.lock().unwrap();
                    match slot.0.take() {
                        Some(written) => Poll::Ready(written),
                        None => {
                            slot.1 = Some(task.waker().clone());
                            Poll::Pending
                        }
                    }
                })
                .await
            })
        })
        // Drives its callback on a thread, and returns at once, as a bridge
        // that registers a timer or a listener does.
        .function("detach", |f: Callable, context: CallContext| {
            Answer::later(async move {
                std::thread::spawn(move || {
                    let written = match pollster::block_on(f.call_in(&context, [])) {
                        Ok(_) => "returned".to_owned(),
                        Err(e) => format!("failed: {}", Error::from(e)),
                    };
                    *DETACHED.lock().unwrap() = Some(written);
                });
                "started".to_owned()
            })
        })
        // Waits until the run that called `detach` has gone on, to `sleepy`.
        .function("gone-on", || {
            Answer::later(async {
                until(|| GONE_ON.load(Ordering::Acquire)).await;
                "gone on".to_owned()
            })
        })
        // Waits until the callback `detach` drove has ended.
        .function("sleepy", || {
            Answer::later(async {
                GONE_ON.store(true, Ordering::Release);
                until(|| DETACHED.lock().unwrap().is_some()).await;
                Ok::<_, Error>("slept".to_owned())
            })
        })
        // Queues its callback for `drain` to drive, and returns at once, as a
        // timer does.
        .function("later", |f: Callable, context: CallContext| {
            queue(&f, &context);
            "queued".to_owned()
        })
        // As `later`, but polls its callback once before it returns, so the
        // callback's own bridge call is made while this one still waits.
        .function("later-started", |f: Callable, context: CallContext| {
            Answer::later(async move {
                yield_once().await;
                queue(&f, &context);
                let mut call = QUEUE.with_borrow_mut(|q| q.pop_back()).expect("queued");
                let ended =
                    std::future::poll_fn(|task| Poll::Ready(call.as_mut().poll(task).is_ready()))
                        .await;
                if !ended {
                    QUEUE.with_borrow_mut(|q| q.push_back(call));
                }
                "started".to_owned()
            })
        })
        // Drives what `later` queued until none is left.
        .function("drain", || {
            Answer::later(async {
                std::future::poll_fn(|task| {
                    while let Some(mut call) = QUEUE.with_borrow_mut(|q| q.pop_front()) {
                        if call.as_mut().poll(task).is_pending() {
                            QUEUE.with_borrow_mut(|q| q.push_back(call));
                        }
                    }
                    Poll::Ready(())
                })
                .await;
                "drained".to_owned()
            })
        })
        // Queues its callback and never answers.
        .function("queue-and-hang", |f: Callable, context: CallContext| {
            Answer::later(async move {
                queue(&f, &context);
                std::future::pending::<()>().await;
                "never".to_owned()
            })
        })
        // Drives its callback until it hangs, drops it, and drives what it
        // queued, first before the drop if `early`: what that ended with,
        // or that it is still pending.
        .function(
            "abandon",
            |f: Callable, early: bool, context: CallContext| {
                Answer::later(async move {
                    let mut call = Box::pin(f.call_in(&context, []));
                    std::future::poll_fn(|task| {
                        assert!(call.as_mut().poll(task).is_pending());
                        Poll::Ready(())
                    })
                    .await;
                    let mut inner = QUEUE.with_borrow_mut(|q| q.pop_front()).expect("queued");
                    let woken = Arc::new(Woken::default());
                    let waker = Waker::from(Arc::clone(&woken));
                    let mut task = Context::from_waker(&waker);
                    if early {
                        assert!(inner.as_mut().poll(&mut task).is_pending());
                        woken.0.store(0, Ordering::Release);
                    }
                    drop(call);
                    if early && woken.0.load(Ordering::Acquire) == 0 {
                        return "not woken".to_owned();
                    }
                    match inner.as_mut().poll(&mut task) {
                        Poll::Ready(Ok(())) => "returned".to_owned(),
                        Poll::Ready(Err(e)) => format!("failed: {e}"),
                        Poll::Pending => "pending".to_owned(),
                    }
                })
            },
        )
        .function("call-catching", |f: Callable, context: CallContext| {
            Answer::later(async move {
                match f.call_in(&context, []).await {
                    Ok(_) => "returned".to_owned(),
                    Err(e) => format!("failed: {}", Error::from(e)),
                }
            })
        })
}

/// How many threads `on-thread` drives a callback on.
static ON_THREAD: AtomicUsize = AtomicUsize::new(0);

/// What the callback `detach` drove ended with.
static DETACHED: Mutex<Option<String>> = Mutex::new(None);

/// Whether the run that called `detach` has gone on from it.
static GONE_ON: AtomicBool = AtomicBool::new(false);

/// For `cross`: the other isolate's procedure, and the callback `hook`
/// calls back.
static CROSS_B: Mutex<Option<Callable>> = Mutex::new(None);
static CROSS_A: Mutex<Option<(Callable, CallContext)>> = Mutex::new(None);

struct Chain;

impl Loader for Chain {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test chain)")
            .then(|| Source::native(Identity::new("native:test/chain"), Arc::new(library()))))
    }
}

const PROGRAM: &str = r#"(import (scheme base) (vali async) (vali exit) (test chain))
(define p (make-parameter 1))
(define (inherits-parameter) (parameterize ((p 2)) (call-later (lambda () (p)))))
(define (inherits-handler)
  (with-exception-handler
    (lambda (e) 10)
    (lambda () (+ 1 (call-later (lambda () (raise-continuable 'x)))))))
(define (escapes)
  (let ((n 0))
    (let ((r (call/cc (lambda (k) (call-later (lambda () (k 'out)))))))
      (set! n (+ n 1))
      (list r n))))
(define (escapes-deep)
  (call/cc (lambda (k) (call-later (lambda () (call-later (lambda () (k 'deep))))))))
(define (unwinds)
  (let ((log '()))
    (define (note x) (set! log (cons x log)))
    (call/cc
      (lambda (k)
        (dynamic-wind
          (lambda () (note 'in))
          (lambda ()
            (call-later
              (lambda ()
                (dynamic-wind
                  (lambda () (note 'cb-in))
                  (lambda () (k 0))
                  (lambda () (note 'cb-out))))))
          (lambda () (note 'out)))))
    (reverse log)))
(define (guarded-raise)
  (guard (e ((symbol? e) (list 'caught e))) (call-later (lambda () (raise 'boom)))))
(define (guarded-error)
  (guard (e ((error-object? e) (error-object-message e)))
    (call-later (lambda () (error "bad")))))
(define (guarded-deep)
  (guard (e (#t (list 'caught e)))
    (call-later (lambda () (call-later (lambda () (raise 'deep)))))))
(define (guard-in-callback)
  (call-later (lambda () (guard (e (#t (list 'inner e))) (raise 'x)))))
(define (uncaught) (call-catching (lambda () (raise 'nobody))))
(define (uncaught-error) (call-catching (lambda () (car '()))))
(define saved #f)
(define (save) (call-later (lambda () (call/cc (lambda (k) (set! saved k) 1)))))
(define (reenter) (saved 2))
(define (plain) (call-later (lambda () 7)))
(define (inline-sum) (+ 1 (call-now (lambda () (+ 40 (call-now (lambda () 1)))))))
(define (inline-heavy)
  (let ((keep (list (make-vector 2 (quote kept)) (string-copy "outer"))))
    (call-now
      (lambda ()
        (let loop ((i 0) (acc (quote ())))
          (if (< i 20000)
              (loop (+ i 1) (cons (make-vector 3 i) acc))
              (length acc)))))
    keep))
(define (inline-escape) (call/cc (lambda (k) (call-now (lambda () (k (quote out)))))))
(define (inline-guard)
  (guard (e ((symbol? e) (list (quote caught) e))) (call-now (lambda () (raise (quote boom))))))
(define (inline-then-wait) (call-now (lambda () (+ 1 (call-later (lambda () 2))))))
(define (sorted) (sort-by (list 5 3 4 1 2) (lambda (a b) (< a b))))
(define (sorted-waits) (sort-by (list 3 1 2) (lambda (a b) (call-later (lambda () (< a b))))))
(define (sorted-fails) (guard (e (#t (list (quote caught) e))) (sort-by (list 2 1) (lambda (a b) (raise (quote cmp))))))
(define (sync-sum) (+ 1 (call-blocking (lambda () (+ 40 (call-blocking (lambda () 1)))))))
(define (sync-waits) (call-blocking (lambda () (+ 1 (call-later (lambda () 4))))))
(define (sync-parameter) (parameterize ((p 3)) (call-blocking (lambda () (p)))))
(define (sync-heavy)
  (let ((keep (list (make-vector 2 (quote kept)) (string-copy "outer"))))
    (call-blocking
      (lambda ()
        (call-later (lambda () 0))
        (let loop ((i 0) (acc (quote ())))
          (if (< i 20000)
              (loop (+ i 1) (cons (make-vector 3 i) acc))
              (length acc)))))
    keep))
(define (sync-escape)
  (let ((n 0))
    (let ((r (call/cc (lambda (k) (call-blocking (lambda () (k (quote out))))))))
      (set! n (+ n 1))
      (list r n))))
(define (sync-escape-waits)
  (call/cc (lambda (k) (call-blocking (lambda () (call-later (lambda () 0)) (k (quote late)))))))
(define (sync-escape-deep)
  (call/cc (lambda (k) (call-blocking (lambda () (call-blocking (lambda () (k (quote deep)))))))))
(define (sync-escape-mixed)
  (call/cc (lambda (k) (call-later (lambda () (call-blocking (lambda () (k (quote mixed)))))))))
(define (sync-escape-swallowed)
  (call/cc (lambda (k) (call-blocking-catching (lambda () (k (quote kept)))))))
(define (sync-guard)
  (guard (e ((symbol? e) (list (quote caught) e))) (call-blocking (lambda () (raise (quote boom))))))
(define (sync-guard-waits)
  (guard (e ((symbol? e) (list (quote caught) e)))
    (call-blocking (lambda () (call-later (lambda () 0)) (raise (quote late-boom))))))
(define (blocked) (call-blocking (lambda () (+ 10 (wait-for-release)))))
(define (releaser) (release))
(define (blocked-first) (call-blocking (lambda () (+ 10 (wait-gate 0)))))
(define (blocked-second) (call-blocking (lambda () (+ 20 (wait-gate 1)))))
(define (open-first) (open-gate 0))
(define (open-second) (open-gate 1))
(define (deep-block) (call-blocking deep-block))
(define (deep-mixed) (call-blocking (lambda () (call-now deep-mixed))))
(define (count-down n)
  (if (= n 0) 0 (+ 1 (call-blocking (lambda () (count-down (- n 1)))))))
(define (count-1000) (count-down 1000))
(define (count-10) (count-down 10))
(define fresh-done #f)
(define (swallow)
  (call/cc
    (lambda (k)
      (swallow-then-fresh
        (lambda () (k (quote escaped)))
        (lambda () (call-blocking (lambda () 1)) (set! fresh-done #t) 1)))))
(define (swallowed) (list (swallow) fresh-done))
(define (poisoned-meanwhile)
  (let ((r (call-blocking-catching (lambda () (wait-gate 2) (vector-map + #(1 2))))))
    (+ 4 5)))
(define (boom-now) (boom))
(define (guard-no-match)
  (list 'rest
    (with-exception-handler
      (lambda (e) 10)
      (lambda ()
        (guard (e ((string? e) e))
          (+ 1 (call-later (lambda () (raise-continuable 'boom)))))))))
(define (guard-nested-no-match)
  (guard (o (#t (list 'outer o)))
    (guard (e ((string? e) e))
      (call-later (lambda () (raise 'boom))))))
(define (escape-and-finish)
  (let ((n 0))
    (let* ((r (call/cc (lambda (k) (race (lambda () (k 'escaped))))))
           (t (begin (set! n (+ n 1)) (tick)))
           (u (tick)))
      (list r t u n))))
(define (two-escapes)
  (let ((log '()))
    (let* ((r (call/cc
                (lambda (k) (both (lambda () (k 'first)) (lambda () (k 'second))))))
           (t (begin (set! log (cons r log)) (tick))))
      (list r t (reverse log)))))
(define (two-raises)
  (let* ((r (guard (e (#t (list 'caught e)))
              (both (lambda () (raise 'a)) (lambda () (raise 'b)))))
         (t (tick)))
    (list r t)))
(define (one-of-two x)
  (future
    (lambda ()
      (guard (e (#t (list 'caught e)))
        (call-later (lambda () (raise x)))))))
(define (escapes-in-two-futures) (await-all (one-of-two 'a) (one-of-two 'b)))
(define (escapes-in-a-future) (await (one-of-two 'a)))
(define (cancelled) (guard (e (#t (list 'caught e))) (call-later (lambda () (raise 'cancelled)))))
(define (after-cancelled) (guard (e (#t (list 'caught e))) (tick)))
(define (escapes-elsewhere) (guard (e (#t (list 'caught e))) (on-thread (lambda () (raise 'a)))))
(define (returns-elsewhere) (on-thread (lambda () 1)))
(define log '())
(define (note x) (set! log (cons x log)))
(define (logged thunk)
  (set! log '())
  (let ((r (thunk)))
    (list r (reverse log))))
(define (wind-two)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'in))
            (lambda () (both (lambda () (k 1)) (lambda () (k 2))))
            (lambda () (note 'out))))))))
(define (wind-race)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'in))
            (lambda () (race (lambda () (k 1))))
            (lambda () (note 'out) (tick) (note 'out-done))))))))
(define (wind-own)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'in))
            (lambda ()
              (call-later
                (lambda ()
                  (dynamic-wind
                    (lambda () (note 'cb-in))
                    (lambda () (k 1))
                    (lambda () (note 'cb-out) (tick) (note 'cb-out-done))))))
            (lambda () (note 'out))))))))
(define (wind-exit)
  (logged
    (lambda ()
      (dynamic-wind
        (lambda () (note 'in))
        (lambda () (call-catching (lambda () (exit 3))))
        (lambda () (note 'out))))))
(define (wind-middle)
  (logged
    (lambda ()
      (call/cc
        (lambda (k)
          (dynamic-wind
            (lambda () (note 'a-in))
            (lambda ()
              (call-later
                (lambda ()
                  (dynamic-wind
                    (lambda () (note 'b-in))
                    (lambda ()
                      (call-later
                        (lambda ()
                          (dynamic-wind
                            (lambda () (note 'c-in))
                            (lambda () (k 1))
                            (lambda () (note 'c-out))))))
                    (lambda () (note 'b-out))))))
            (lambda () (note 'a-out))))))))
(define (exit-through how)
  (set! log '())
  (dynamic-wind
    (lambda () (note 'a-in))
    (lambda ()
      (call-later
        (lambda ()
          (dynamic-wind
            (lambda () (note 'b-in))
            (lambda () (how 3))
            (lambda () (note 'b-out))))))
    (lambda () (note 'a-out))))
(define (wind-exit-on) (exit-through exit))
(define (wind-emergency) (exit-through emergency-exit))
(define (logged-now) (reverse log))
(define (burn n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
(define (fifty) (call-times 50 (lambda () (burn 8000))))
(define (fifty-blocking) (call-times-blocking 50 (lambda () (burn 8000))))
(define (deep) (call-now deep))
(define (block-spawn) (call-blocking (lambda () (await (spawn (lambda () 7))))))
(define (lost-wake)
  (call-blocking
    (lambda ()
      (tick)
      (join-yield (lambda () (call-blocking (lambda () (tick) (tick) 1)))))))
(define (blocked-race)
  (let* ((n 0)
         (r (call/cc (lambda (k) (call-blocking (lambda () (race (lambda () (k 'esc)))))))))
    (set! n (+ n 1))
    (let ((r2 (call-now (lambda () 5))))
      (list r r2 n))))
(define (crossing) (cross (lambda () 1)))
(define (outlived)
  (list (guard (e (#t (list 'g1 e))) (detach (lambda () (gone-on) (raise 'late))))
        (guard (e (#t (list 'g2 e))) (sleepy))
        'end))
(define seen '())
(define (outlived-deeper)
  (guard (e (#t (list 'g1 e)))
    (detach (lambda ()
      (gone-on)
      (set! seen (list 'bridge-got (call-catching (lambda () (raise 'x))))))))
  (sleepy))
(define (seen-now) seen)
(define (timer n) (if (> n 0) (later (lambda () (timer (- n 1)))) 'end))
(define (long-timer) (timer 100000) (drain))
(define (timer-started n)
  (if (> n 0) (later-started (lambda () (timer-started (- n 1)))) 'end))
(define (long-timer-started) (timer-started 100000) (drain))
(define (hangs) (guard (e (#t (list 'c e))) (queue-and-hang (lambda () (raise 'lost)))))
(define (abandoned) (abandon hangs #f))
(define (abandoned-escaping) (abandon hangs #t))
"#;

fn program<S: Strategy>() -> (Isolate<S>, vali_runtime::ModuleId) {
    program_in(&HeapConfig::default())
}

fn program_in<S: Strategy>(config: &HeapConfig) -> (Isolate<S>, vali_runtime::ModuleId) {
    let program = pollster::block_on(compile_program(PROGRAM, &Identity::new("chain"), &Chain))
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<S>::new(config);
    let (id, body) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            Ok((id, cx.module_body(id)?))
        })
        .unwrap();
    pollster::block_on(isolate.callable(&body).call([])).unwrap();
    (isolate, id)
}

/// Runs `name` to its value, written, or its error, collecting garbage
/// at every pause.
fn run<S: Strategy>(isolate: &Isolate<S>, id: vali_runtime::ModuleId, name: &str) -> String {
    run_with(isolate, id, name, CallOptions::default())
}

/// As `run`, under `options`, giving up after a million polls.
fn run_with<S: Strategy>(
    isolate: &Isolate<S>,
    id: vali_runtime::ModuleId,
    name: &str,
    options: CallOptions,
) -> String {
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, name).expect("defined")))
        .unwrap();
    let mut call = isolate.callable(&procedure).call_with([], options);
    let mut task = Context::from_waker(Waker::noop());
    let mut polls = 0;
    let result = loop {
        if let Poll::Ready(result) = Pin::new(&mut call).poll(&mut task) {
            break result;
        }
        polls += 1;
        assert!(polls < 1_000_000, "{name} is still pending");
        isolate
            .with(|cx| {
                cx.collect_garbage();
                Ok(())
            })
            .unwrap();
    };
    match result {
        Ok(value) => isolate.with(|cx| cx.write_string(&value)).unwrap(),
        Err(e) => format!("error: {}", Error::from(e)),
    }
}

macro_rules! under_every_strategy {
    ($f:ident) => {
        $f::<NoCollection>();
        $f::<DeferredHeadered>();
        $f::<DeferredSideCounts>();
        $f::<PreciseHeadered>();
        $f::<PreciseSideCounts>();
    };
}

fn inherits<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "inherits-parameter"), "2");
    assert_eq!(run(&isolate, id, "inherits-handler"), "11");
    assert_eq!(run(&isolate, id, "guard-in-callback"), "(inner x)");
}

#[test]
fn a_callback_runs_in_the_dynamic_state_of_its_bridge_call() {
    under_every_strategy!(inherits);
}

fn escapes<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let dropped = |name: &str| {
        let before = DROPPED.get();
        let written = run(&isolate, id, name);
        (written, DROPPED.get() - before)
    };
    assert_eq!(dropped("escapes"), ("(out 1)".to_owned(), 1));
    assert_eq!(dropped("escapes-deep"), ("deep".to_owned(), 2));
    assert_eq!(dropped("unwinds"), ("(in cb-in cb-out out)".to_owned(), 1));
    assert_eq!(dropped("guarded-raise"), ("(caught boom)".to_owned(), 1));
    assert_eq!(dropped("guarded-error"), ("\"bad\"".to_owned(), 1));
    assert_eq!(dropped("guarded-deep"), ("(caught deep)".to_owned(), 2));
    // The isolate is whole after the escapes: the dropped callbacks' runs
    // are torn down, and the next call runs.
    assert_eq!(run(&isolate, id, "plain"), "7");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_callback_escapes_to_the_run_it_is_nested_in() {
    under_every_strategy!(escapes);
}

fn uncaught<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let nobody = run(&isolate, id, "uncaught");
    assert!(
        nobody.contains("failed:") && nobody.contains("nobody"),
        "{nobody}"
    );
    let error = run(&isolate, id, "uncaught-error");
    assert!(error.starts_with("\"failed:"), "{error}");
}

#[test]
fn what_no_handler_takes_goes_to_the_bridge() {
    under_every_strategy!(uncaught);
}

/// Drives `name` to its value, written, and how many polls returned
/// `Pending`.
fn polls<S: Strategy>(
    isolate: &Isolate<S>,
    id: vali_runtime::ModuleId,
    name: &str,
) -> (String, usize) {
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, name).expect("defined")))
        .unwrap();
    let mut call = isolate.callable(&procedure).call([]);
    let mut task = Context::from_waker(Waker::noop());
    let mut pending = 0;
    let value = loop {
        if let Poll::Ready(result) = Pin::new(&mut call).poll(&mut task) {
            break result.unwrap_or_else(|e| panic!("{name}: {}", Error::from(e)));
        }
        pending += 1;
    };
    (isolate.with(|cx| cx.write_string(&value)).unwrap(), pending)
}

fn inline<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // A callback that does not wait runs inline: no pause, at any depth.
    assert_eq!(polls(&isolate, id, "inline-sum"), ("42".to_owned(), 0));
    // The outer run's frame keeps what it holds while the callback
    // allocates enough for the collector to run.
    assert_eq!(
        polls(&isolate, id, "inline-heavy"),
        ("(#(kept kept) \"outer\")".to_owned(), 0)
    );
    assert_eq!(polls(&isolate, id, "inline-escape").0, "out");
    assert_eq!(polls(&isolate, id, "inline-guard").0, "(caught boom)");
    // One that waits pauses the whole chain, and goes on.
    let (value, pending) = polls(&isolate, id, "inline-then-wait");
    assert_eq!(value, "3");
    assert!(pending > 0, "the inner bridge paused");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_callback_that_does_not_wait_runs_inline() {
    under_every_strategy!(inline);
}

fn barrier<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "save"), "1");
    let reentered = run(&isolate, id, "reenter");
    assert!(
        reentered.contains("captured in callback task")
            && reentered.contains("cannot be invoked in the call's own task"),
        "{reentered}"
    );
}

#[test]
fn a_continuation_from_a_finished_callback_cannot_be_reentered() {
    under_every_strategy!(barrier);
}

fn blocking<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // A comparator that does not wait runs inline, with no pause.
    assert_eq!(polls(&isolate, id, "sorted"), ("(1 2 3 4 5)".to_owned(), 0));
    assert_eq!(polls(&isolate, id, "sync-sum"), ("42".to_owned(), 0));
    assert_eq!(polls(&isolate, id, "sync-parameter").0, "3");
    // One that waits blocks the bridge's thread, not the outer call.
    assert_eq!(
        polls(&isolate, id, "sorted-waits"),
        ("(1 2 3)".to_owned(), 0)
    );
    assert_eq!(polls(&isolate, id, "sync-waits"), ("5".to_owned(), 0));
    // The outer run's frame keeps what it holds meanwhile.
    assert_eq!(run(&isolate, id, "sync-heavy"), "(#(kept kept) \"outer\")");
    assert_eq!(run(&isolate, id, "sorted-fails"), "(caught cmp)");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_synchronous_bridge_blocks_on_its_callback() {
    under_every_strategy!(blocking);
}

fn sync_escapes<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "sync-escape"), "(out 1)");
    assert_eq!(run(&isolate, id, "sync-escape-waits"), "late");
    assert_eq!(run(&isolate, id, "sync-escape-deep"), "deep");
    assert_eq!(run(&isolate, id, "sync-escape-mixed"), "mixed");
    // The bridge swallowed the error: the run takes the escape anyway.
    assert_eq!(run(&isolate, id, "sync-escape-swallowed"), "kept");
    assert_eq!(run(&isolate, id, "sync-guard"), "(caught boom)");
    assert_eq!(run(&isolate, id, "sync-guard-waits"), "(caught late-boom)");
    assert_eq!(run(&isolate, id, "plain"), "7");
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn a_blocked_callback_escapes_to_the_run_it_is_nested_in() {
    under_every_strategy!(sync_escapes);
}

/// The waiting callback needs another call to run to go on: without the
/// handover, that call would wait for the lock the blocked thread holds.
#[test]
fn a_blocked_bridge_hands_the_isolate_over() {
    let (isolate, id) = program::<PreciseHeadered>();
    let callable = |name: &str| {
        let procedure = isolate
            .with(|cx| Ok(cx.variable(id, name).expect("defined")))
            .unwrap();
        isolate.callable(&procedure)
    };
    let (blocked, releaser) = (callable("blocked"), callable("releaser"));
    let (done, finished) = std::sync::mpsc::channel();
    let blocking = isolate.clone();
    std::thread::spawn(move || {
        let value = pollster::block_on(blocked.call([])).map_err(Error::from);
        let written = value.and_then(|v| blocking.with(|cx| cx.write_string(&v)));
        let _ = done.send(written);
    });
    while !WAITING.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    let (released, release_finished) = std::sync::mpsc::channel();
    let releasing = isolate.clone();
    std::thread::spawn(move || {
        let value = pollster::block_on(releaser.call([])).map_err(Error::from);
        let written = value.and_then(|v| releasing.with(|cx| cx.write_string(&v)));
        let _ = released.send(written);
    });
    let timeout = std::time::Duration::from_secs(20);
    let released = release_finished
        .recv_timeout(timeout)
        .expect("the release ran while the bridge blocked");
    assert_eq!(released.unwrap(), "2");
    let blocked = finished
        .recv_timeout(timeout)
        .expect("the blocked call ended");
    assert_eq!(blocked.unwrap(), "11");
}

/// A library for Tokio isolates: a synchronous bridge that blocks on its
/// callback, and a nap on Tokio's timer, which really waits.
fn tokio_library() -> NativeLibrary {
    NativeLibrary::new(&["test", "tokio"])
        .for_runtime::<Tokio>()
        .function(
            "call-blocking",
            |f: Callable<Tokio>, context: CallContext| f.call_in(&context, []).block(),
        )
        // Blocks on its callback again and again, as a sort does on a
        // comparator.
        .function(
            "call-blocking-times",
            |f: Callable<Tokio>, n: u64, context: CallContext| {
                for _ in 0..n {
                    f.call_in(&context, []).block()?;
                }
                Ok::<_, Error>(n)
            },
        )
        .function("nap", |ms: u64| {
            Answer::later(async move {
                Tokio::sleep(std::time::Duration::from_millis(ms)).await;
                ms
            })
        })
}

struct TokioChain;

impl Loader for TokioChain {
    async fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<Source>, LoadError> {
        Ok((name.to_string() == "(test tokio)").then(|| {
            Source::native(
                Identity::new("native:test/tokio"),
                Arc::new(tokio_library()),
            )
        }))
    }
}

/// `waits` blocks on a callback that naps; `quick` on one that doesn't;
/// `busy` on one that only runs, for a while.
fn tokio_program() -> (
    Isolate<PreciseHeadered, Tokio>,
    Callable<Tokio>,
    Callable<Tokio>,
    Callable<Tokio>,
) {
    let source = "(import (scheme base) (test tokio))
        (define (waits) (call-blocking (lambda () (+ 1 (nap 2)))))
        (define (quick) (call-blocking (lambda () 5)))
        (define (busy)
          (call-blocking (lambda () (let loop ((i 0)) (if (< i 20000) (loop (+ i 1)) i)))))";
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("tokio"),
        &TokioChain,
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered, Tokio>::new(&HeapConfig {
        metered: true,
        ..HeapConfig::default()
    });
    let (waits, quick, busy) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            cx.run(id)?;
            Ok((
                cx.variable(id, "waits").expect("defined"),
                cx.variable(id, "quick").expect("defined"),
                cx.variable(id, "busy").expect("defined"),
            ))
        })
        .unwrap();
    (
        isolate.clone(),
        isolate.callable(&waits),
        isolate.callable(&quick),
        isolate.callable(&busy),
    )
}

/// On a multi-thread runtime, a blocked bridge's worker hands its other
/// tasks over with `block_in_place`: with one worker, the timer the
/// callback waits on still fires.
#[test]
fn on_tokio_a_blocked_bridge_hands_its_worker_over() {
    let (_isolate, waits, quick, _) = tokio_program();
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()
        .unwrap();
    let value = tokio
        .block_on(async { tokio::spawn(waits.call([])).await })
        .unwrap()
        .unwrap();
    assert_eq!(value.as_fixnum(), Some(3));
    let value = tokio
        .block_on(async { tokio::spawn(quick.call([])).await })
        .unwrap()
        .unwrap();
    assert_eq!(value.as_fixnum(), Some(5));
}

/// A current-thread runtime has no thread to hand its tasks to: a callback
/// that doesn't wait still runs, and one that waits is refused.
#[test]
fn on_a_current_thread_runtime_a_blocking_callback_may_not_wait() {
    let (_isolate, waits, quick, busy) = tokio_program();
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    let value = tokio.block_on(quick.call([])).unwrap();
    assert_eq!(value.as_fixnum(), Some(5));
    let error = Error::from(tokio.block_on(waits.call([])).unwrap_err());
    assert!(
        error
            .to_string()
            .contains("the callback waits, and this runtime cannot block the thread it runs on"),
        "{error}"
    );
    // One that spends its poll budget only yields, and runs on; one that
    // spends its fuel is out of fuel, which its bridge fails with.
    let budget = CallOptions {
        poll_budget: Some(1_000),
        ..Default::default()
    };
    let value = tokio.block_on(busy.call_with([], budget)).unwrap();
    assert_eq!(value.as_fixnum(), Some(20_000));
    let fuel = CallOptions {
        fuel: Some(1_000),
        ..Default::default()
    };
    let error = Error::from(tokio.block_on(busy.call_with([], fuel)).unwrap_err());
    assert!(error.to_string().contains("out of fuel"), "{error}");
}

/// In a `LocalSet`, Tokio cannot block the worker either: the callback
/// that waits fails, and the isolate goes on.
#[test]
fn in_a_local_set_a_blocking_callback_may_not_wait() {
    let (_isolate, waits, quick, _) = tokio_program();
    let tokio = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_time()
        .build()
        .unwrap();
    let local = tokio::task::LocalSet::new();
    let error = local
        .block_on(&tokio, async {
            tokio::task::spawn_local(waits.call([])).await
        })
        .unwrap()
        .unwrap_err();
    let error = Error::from(error);
    assert!(
        error
            .to_string()
            .contains("the callback waits, and this runtime cannot block the thread it runs on"),
        "{error}"
    );
    let value = tokio.block_on(quick.call([])).unwrap();
    assert_eq!(value.as_fixnum(), Some(5));
}

/// Bridges blocked on different threads take the isolate back in the
/// reverse of the order they blocked in: the second's thread holds borrows
/// taken from the first's, so the first goes on only once the second is
/// done, even if its own callback finished first.
#[test]
fn blocked_bridges_take_the_isolate_back_in_order() {
    let (isolate, id) = program::<PreciseHeadered>();
    let callable = |name: &str| {
        let procedure = isolate
            .with(|cx| Ok(cx.variable(id, name).expect("defined")))
            .unwrap();
        isolate.callable(&procedure)
    };
    let spawn = |call: Callable| {
        let (done, finished) = std::sync::mpsc::channel();
        let isolate = isolate.clone();
        std::thread::spawn(move || {
            let value = pollster::block_on(call.call([])).map_err(Error::from);
            let written = value.and_then(|v| isolate.with(|cx| cx.write_string(&v)));
            let _ = done.send(written);
        });
        finished
    };
    let run_here = |name: &str| pollster::block_on(callable(name).call([])).unwrap();
    let first = spawn(callable("blocked-first"));
    while !GATES[0].waiting.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    let second = spawn(callable("blocked-second"));
    while !GATES[1].waiting.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    run_here("open-first");
    // The first's callback is done, but the second still blocks.
    let short = std::time::Duration::from_millis(300);
    assert_eq!(
        first.recv_timeout(short),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    run_here("open-second");
    let long = std::time::Duration::from_secs(20);
    assert_eq!(second.recv_timeout(long).unwrap().unwrap(), "21");
    assert_eq!(first.recv_timeout(long).unwrap().unwrap(), "11");
}

fn guard_without_a_clause<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // Re-raised from the guard: the callback, and its handler's
    // continuation, ended with the escape.
    assert_eq!(run(&isolate, id, "guard-no-match"), "(rest 10)");
    assert_eq!(run(&isolate, id, "guard-nested-no-match"), "(outer boom)");
}

#[test]
fn a_guard_with_no_clause_for_a_callback_raise_raises_on() {
    under_every_strategy!(guard_without_a_clause);
}

fn several_escapes<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // The bridge finished in the poll its callback escaped in: the next
    // bridge call gets its own answer.
    assert_eq!(
        run(&isolate, id, "escape-and-finish"),
        "(escaped \"tick\" \"tick\" 1)"
    );
    // Two callbacks escape to one run: it takes the first, once.
    assert_eq!(run(&isolate, id, "two-escapes"), "(first \"tick\" (first))");
    assert_eq!(run(&isolate, id, "two-raises"), "((caught a) \"tick\")");
    // Two runs of one call each take their own.
    assert_eq!(
        run(&isolate, id, "escapes-in-two-futures"),
        "((caught a) (caught b))"
    );
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

#[test]
fn escapes_of_several_callbacks_each_reach_their_run_once() {
    under_every_strategy!(several_escapes);
}

fn cancelled<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, "cancelled").expect("defined")))
        .unwrap();
    for polls in 1..=4 {
        let mut call = isolate.callable(&procedure).call([]);
        let mut task = Context::from_waker(Waker::noop());
        for _ in 0..polls {
            if Pin::new(&mut call).poll(&mut task).is_ready() {
                break;
            }
        }
        drop(call);
        // Nothing of the dropped call's escape reaches the next.
        assert_eq!(run(&isolate, id, "after-cancelled"), "\"tick\"", "{polls}");
    }
}

#[test]
fn a_cancelled_calls_escape_goes_with_it() {
    under_every_strategy!(cancelled);
}

#[test]
fn a_future_escaped_to_before_it_marks_its_task_takes_the_escape() {
    let (isolate, id) = program_in::<DeferredHeadered>(&HeapConfig {
        metered: true,
        ..HeapConfig::default()
    });
    for budget in (1..80).chain([200, 1000]) {
        let options = CallOptions {
            poll_budget: Some(budget),
            ..Default::default()
        };
        assert_eq!(
            run_with(&isolate, id, "escapes-in-a-future", options),
            "(caught a)",
            "{budget}"
        );
    }
}

fn elsewhere<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let isolate = Arc::new(isolate);
    let (send, receive) = std::sync::mpsc::channel();
    let ours = Arc::clone(&isolate);
    std::thread::spawn(move || {
        let call = |name: &str| {
            let procedure = ours
                .with(|cx| Ok(cx.variable(id, name).expect("defined")))
                .unwrap();
            // `block_on` sleeps until the call is woken.
            let value = pollster::block_on(ours.callable(&procedure).call([])).unwrap();
            ours.with(|cx| cx.write_string(&value)).unwrap()
        };
        let _ = send.send((call("returns-elsewhere"), call("escapes-elsewhere")));
    });
    let written = receive
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the escape wakes its call");
    assert_eq!(
        written,
        ("\"returned\"".to_owned(), "(caught a)".to_owned())
    );
    // The escaped callback's call fails once its escape is taken, so the
    // thread driving it ends.
    let start = std::time::Instant::now();
    while ON_THREAD.load(Ordering::Acquire) > 0 {
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "a thread still drives an escaped callback"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[test]
fn an_escape_wakes_its_run_wherever_the_callback_ran() {
    under_every_strategy!(elsewhere);
}

fn winds<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // The run leaves its extent once, as it takes the first escape.
    assert_eq!(run(&isolate, id, "wind-two"), "(1 (in out))");
    // The bridge returned as its callback escaped: the run still leaves
    // its extent once, from the escape, though the after thunk pauses.
    assert_eq!(run(&isolate, id, "wind-race"), "(1 (in out out-done))");
    // The callback leaves its own extent, then the run its.
    assert_eq!(
        run(&isolate, id, "wind-own"),
        "(1 (in cb-in cb-out cb-out-done out))"
    );
    // `exit` in a callback leaves only the callback's extent: the error
    // goes to the bridge, and the run leaves its own as it returns.
    assert_eq!(
        run(&isolate, id, "wind-exit"),
        "(\"failed: the program exited with code 3\" (in out))"
    );
    // An escape past a callback between leaves that one's extent too.
    assert_eq!(
        run(&isolate, id, "wind-middle"),
        "(1 (a-in b-in c-in c-out b-out a-out))"
    );
    // An exit the bridge passes on leaves the run's extent too, as it
    // goes on to the host; an emergency exit leaves none.
    assert_eq!(
        run(&isolate, id, "wind-exit-on"),
        "error: the program exited with code 3"
    );
    assert_eq!(run(&isolate, id, "logged-now"), "(a-in b-in b-out a-out)");
    assert_eq!(
        run(&isolate, id, "wind-emergency"),
        "error: the program exited with code 3"
    );
    assert_eq!(run(&isolate, id, "logged-now"), "(a-in b-in)");
}

#[test]
fn a_continuation_escape_leaves_each_extent_once() {
    under_every_strategy!(winds);
}

#[test]
fn a_callback_that_outlives_its_bridge_call_cannot_escape_to_it() {
    let (isolate, id) = program::<PreciseHeadered>();
    let procedure = isolate
        .with(|cx| Ok(cx.variable(id, "outlived").expect("defined")))
        .unwrap();
    let value = pollster::block_on(isolate.callable(&procedure).call([])).unwrap();
    let written = isolate.with(|cx| cx.write_string(&value)).unwrap();
    assert_eq!(written, "(\"started\" \"slept\" end)");
    // The raise is the callback's error, which its bridge's call gets.
    let detached = DETACHED
        .lock()
        .unwrap()
        .clone()
        .expect("the callback ended");
    assert!(
        detached.starts_with("failed: uncaught exception: late"),
        "{detached}"
    );
    // A raise in a callback of the detached one is that callback's error:
    // the gone `guard` further out takes no part.
    *DETACHED.lock().unwrap() = None;
    GONE_ON.store(false, Ordering::Release);
    assert_eq!(run(&isolate, id, "outlived-deeper"), "\"slept\"");
    let seen = run(&isolate, id, "seen-now");
    assert!(
        seen.starts_with("(bridge-got \"failed: uncaught exception: x"),
        "{seen}"
    );
    assert_eq!(DETACHED.lock().unwrap().as_deref(), Some("returned"));
}

fn timers<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "long-timer"), "\"drained\"");
}

/// Each callback is made in the run of the one before, which has gone on:
/// the runs it is nested in don't add up, which would overflow the native
/// stack as they are dropped.
#[test]
fn a_callback_that_schedules_the_next_keeps_no_run_before_it() {
    under_every_strategy!(timers);
}

fn started_timers<S: Strategy>() {
    let (isolate, id) = program::<S>();
    assert_eq!(run(&isolate, id, "long-timer-started"), "\"drained\"");
}

/// The same, though each made its bridge call while the one before still
/// waited.
#[test]
fn a_callback_started_before_its_run_goes_on_keeps_no_run_before_it() {
    under_every_strategy!(started_timers);
}

fn abandoned<S: Strategy>() {
    let (isolate, id) = program::<S>();
    let error = run(&isolate, id, "abandoned");
    assert!(
        error.starts_with("\"failed: uncaught exception: lost"),
        "{error}"
    );
    // It escaped before the run was dropped, so nothing takes the escape.
    assert_eq!(
        run(&isolate, id, "abandoned-escaping"),
        "\"failed: the callback escaped to a run it is nested in\""
    );
}

#[test]
fn a_callback_ends_though_the_run_it_is_nested_in_was_dropped() {
    under_every_strategy!(abandoned);
}

/// Runs `name` on a thread of its own, sleeping until its call is woken,
/// and gives up after 20 seconds.
fn run_waking<S: Strategy>(isolate: &Isolate<S>, id: vali_runtime::ModuleId, name: &str) -> String {
    let isolate = isolate.clone();
    let name = name.to_owned();
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let procedure = isolate
            .with(|cx| Ok(cx.variable(id, &name).expect("defined")))
            .unwrap();
        let written = match pollster::block_on(isolate.callable(&procedure).call([])) {
            Ok(value) => isolate.with(|cx| cx.write_string(&value)).unwrap(),
            Err(e) => format!("error: {}", Error::from(e)),
        };
        let _ = send.send(written);
    });
    receive
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the call finishes")
}

#[test]
fn callbacks_cannot_escape_the_calls_fuel_limit() {
    let (isolate, id) = program_in::<DeferredHeadered>(&HeapConfig {
        metered: true,
        ..HeapConfig::default()
    });
    let limited = |fuel| CallOptions {
        fuel: Some(fuel),
        ..Default::default()
    };
    // The blocking bridge gets the error, and fails with it.
    for name in ["fifty", "fifty-blocking"] {
        let written = run_with(&isolate, id, name, limited(10_000));
        assert!(written.contains("out of fuel"), "{name}: {written}");
    }
    // Each nested run charges what it ran, so the limit stops recursion
    // through a bridge, where the native stack would not.
    let written = run_with(&isolate, id, "deep", limited(1_000));
    assert!(written.starts_with("error: out of fuel"), "{written}");
    assert_eq!(run_with(&isolate, id, "fifty", limited(1_000_000)), "50");
}

fn blocked_waits<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // The root's run is blocked, so the blocked thread runs the spawned
    // task.
    assert_eq!(run_waking(&isolate, id, "block-spawn"), "7");
    // A nested block parks the thread, which a wake meanwhile is not lost
    // to.
    assert_eq!(run_waking(&isolate, id, "lost-wake"), "\"joined\"");
    // The bridge's callback escaped as the call blocked on finished.
    assert_eq!(run(&isolate, id, "blocked-race"), "(esc 5 1)");
}

#[test]
fn a_blocked_bridge_sees_what_its_callback_waits_for() {
    under_every_strategy!(blocked_waits);
}

#[test]
fn a_callback_reaches_an_isolate_further_out_on_the_thread() {
    let (a, a_id) = program::<PreciseHeadered>();
    let (b, b_id) = program::<PreciseHeadered>();
    let hook = b
        .with(|cx| {
            let id = vali_compiler::load(
                cx,
                pollster::block_on(compile_program(
                    "(import (scheme base) (test chain)) (define (b) (hook))",
                    &Identity::new("cross"),
                    &Chain,
                ))
                .unwrap_or_else(|e| panic!("{}", e.message)),
            )?;
            cx.run(id)?;
            Ok(cx.variable(id, "b").expect("defined"))
        })
        .unwrap();
    let _ = b_id;
    *CROSS_B.lock().unwrap() = Some(b.callable(&hook));
    assert_eq!(run(&a, a_id, "crossing"), "\"crossed\"");
}

fn deep_blocks<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // Blocked calls cannot pause to give their native frames back, so they
    // nest only so deep, however the recursion goes.
    for name in ["deep-block", "deep-mixed", "count-1000"] {
        let written = run(&isolate, id, name);
        assert!(
            written.contains("nest more than 16 deep"),
            "{name}: {written}"
        );
    }
    assert_eq!(run(&isolate, id, "count-10"), "10");
}

#[test]
fn recursion_through_a_blocking_bridge_fails_before_the_stack_overflows() {
    under_every_strategy!(deep_blocks);
    // And under a fuel limit, which the recursion does not reach first.
    let (isolate, id) = program_in::<DeferredHeadered>(&HeapConfig {
        metered: true,
        ..HeapConfig::default()
    });
    let options = CallOptions {
        fuel: Some(1_000_000),
        ..Default::default()
    };
    let written = run_with(&isolate, id, "deep-block", options);
    assert!(written.contains("nest more than 16 deep"), "{written}");
}

fn swallowed<S: Strategy>() {
    let (isolate, id) = program::<S>();
    // The escape is the outer run's, whatever the bridge did after it: the
    // root call it blocked on next runs to its end.
    assert_eq!(run(&isolate, id, "swallowed"), "(escaped #t)");
}

#[test]
fn a_blocked_calls_escape_survives_the_bridges_next_call() {
    under_every_strategy!(swallowed);
}

/// A call poisons the isolate while a bridge blocks: the blocked run does
/// not go on in it, though its bridge turns the error into a value.
#[test]
fn a_blocked_run_stops_once_the_isolate_is_poisoned() {
    let (isolate, id) = program::<PreciseHeadered>();
    let callable = |name: &str| {
        let procedure = isolate
            .with(|cx| Ok(cx.variable(id, name).expect("defined")))
            .unwrap();
        isolate.callable(&procedure)
    };
    let (blocked, boom) = (callable("poisoned-meanwhile"), callable("boom-now"));
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let written = pollster::block_on(blocked.call([])).map(|_| ());
        let _ = done.send(written.map_err(|e| Error::from(e).to_string()));
    });
    while !GATES[2].waiting.load(Ordering::SeqCst) {
        std::thread::yield_now();
    }
    // The bridge's panic unwinds the call that made it (ADR 0026 #18).
    let boomed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = pollster::block_on(boom.call([]));
    }));
    assert!(boomed.is_err());
    // Opened from here: the isolate refuses every call now.
    GATES[2].open.store(true, Ordering::SeqCst);
    if let Some(waker) = GATES[2].waker.lock().unwrap().take() {
        waker.wake();
    }
    let blocked = finished
        .recv_timeout(std::time::Duration::from_secs(20))
        .expect("the blocked call ended");
    let error = blocked.expect_err("the run stopped");
    assert!(error.contains("poisoned"), "{error}");
}

/// Tokio lets one poll of a task take 128 cooperative steps, and a bridge
/// call is within one poll: the callbacks it blocks on, which can't yield,
/// don't spend them.
#[test]
fn on_tokio_a_bridge_blocks_on_any_number_of_callbacks() {
    use tokio::runtime::Builder;
    let source = "(import (scheme base) (test tokio))
        (define (many) (call-blocking-times (lambda () 5) 1000))
        (define (many-naps) (call-blocking-times (lambda () (nap 0)) 300))";
    let program = pollster::block_on(compile_program(
        source,
        &Identity::new("tokio"),
        &TokioChain,
    ))
    .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered, Tokio>::new(&HeapConfig::default());
    let id = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load(cx, program)?;
            cx.run(id)?;
            Ok(id)
        })
        .unwrap();
    let call = |name: &str| {
        let f = isolate.with(|cx| Ok(cx.variable(id, name).expect("defined")));
        isolate.callable(&f.unwrap()).call([])
    };
    let (many, local_many, threaded, naps) =
        (call("many"), call("many"), call("many"), call("many-naps"));
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let show = |result: Result<vali_runtime::Handle, Error>| match result {
            Ok(v) => format!("{:?}", v.as_fixnum()),
            Err(e) => e.to_string(),
        };
        let current = Builder::new_current_thread().enable_time().build().unwrap();
        let _ = send.send((
            "current-thread",
            show(current.block_on(many).map_err(Error::from)),
        ));
        let multi = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let done = multi.block_on(async { tokio::spawn(threaded).await.unwrap() });
        let _ = send.send(("multi-thread", show(done.map_err(Error::from))));
        let done = multi.block_on(async { tokio::spawn(naps).await.unwrap() });
        let _ = send.send(("naps", show(done.map_err(Error::from))));
        let local = tokio::task::LocalSet::new();
        let done = local.block_on(&multi, async {
            tokio::task::spawn_local(local_many).await.unwrap()
        });
        let _ = send.send(("local set", show(done.map_err(Error::from))));
    });
    for expected in ["current-thread", "multi-thread", "naps", "local set"] {
        let (on, value) = receive
            .recv_timeout(std::time::Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("{expected} never returned"));
        let n = if on == "naps" { 300 } else { 1000 };
        assert_eq!(value, format!("{:?}", Some(n)), "{on}");
    }
}

/// A host that uses the isolate as it unwinds from a panic of its own, in a
/// `Drop` say, doesn't poison it; one that panics inside it does.
#[test]
fn only_a_panic_inside_the_isolate_poisons_it() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    struct Guard(Isolate<PreciseHeadered>);
    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.with(|_| Ok(())).unwrap();
        }
    }
    let isolate = Isolate::<PreciseHeadered>::new(&HeapConfig::default());
    let guard = Guard(isolate.clone());
    let unwound = catch_unwind(AssertUnwindSafe(move || {
        let _guard = guard;
        panic!("a panic of the host's own");
    }));
    assert!(unwound.is_err());
    isolate.with(|_| Ok(())).unwrap();
    // A panic that begins inside does, caught or not by then.
    let inside = catch_unwind(AssertUnwindSafe(|| {
        let _ = isolate.with(|_| -> Result<(), Error> { panic!("inside") });
    }));
    assert!(inside.is_err());
    assert!(isolate.with(|_| Ok(())).is_err());
    // So does one that begins inside, in an entry made while unwinding.
    let isolate = Isolate::<PreciseHeadered>::new(&HeapConfig::default());
    struct Nested(Isolate<PreciseHeadered>);
    impl Drop for Nested {
        fn drop(&mut self) {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let _ = self
                    .0
                    .with(|_| -> Result<(), Error> { panic!("inside a drop") });
            }));
        }
    }
    let nested = Nested(isolate.clone());
    let unwound = catch_unwind(AssertUnwindSafe(move || {
        let _nested = nested;
        panic!("a panic of the host's own");
    }));
    assert!(unwound.is_err());
    assert!(isolate.with(|_| Ok(())).is_err());
}
