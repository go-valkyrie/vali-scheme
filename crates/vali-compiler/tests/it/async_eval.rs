//! `eval` with an asynchronous loader (ADR 0026 #28): it fetches what the
//! code imports first, awaiting the loader, then expands with everything
//! in memory.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use vali_compiler::{AsyncLoader, Identity, LibraryName, LoadError, Loader, Source};
use vali_runtime::bridge::Answer;
use vali_runtime::{
    CallContext, Callable, Error, Handle, HeapConfig, Isolate, NativeLibrary, PreciseHeadered,
    Stopped,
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

const SLOW: &str = "(define-library (test slow)
  (import (scheme base))
  (export slow-value fail)
  (begin (define (slow-value) (+ 40 (included)))
         (define (fail) (car (quote nope)))
         (include \"two.scm\")))";

/// A library whose body tests a library in a `cond-expand` only a macro
/// writes, so no fetch sees it.
const PROBING: &str = "(define-library (test probing)
  (import (scheme base))
  (export probed-value)
  (begin
    (define-syntax probe
      (syntax-rules ()
        ((_ name) (cond-expand ((library (test name)) (quote found)) (else (quote missing))))))
    (define x (list (probe slow) (probe absent)))
    (define (probed-value) x)))";

/// A library whose body takes a while: a call with little fuel pauses in
/// it, the library registered and instantiating.
const SPIN: &str = "(define-library (test spin)
  (import (scheme base))
  (export spun)
  (begin (define (spin n) (let loop ((i 0)) (if (< i n) (loop (+ i 1)) i)))
         (define spun (list (spin 5000)))))";

/// A library whose body yields between its definitions: the task
/// instantiating it pauses with it half-defined.
const HALVES: &str = "(define-library (test halves)
  (import (scheme base) (vali async))
  (export get)
  (begin (define x 1)
         (let loop ((i 0)) (if (< i 100) (begin (yield) (loop (+ i 1)))))
         (define y 2)
         (define (get) (list x y))))";

/// A library whose body runs long enough between its definitions to be
/// preempted there.
const BUSY: &str = "(define-library (test busy)
  (import (scheme base))
  (export get)
  (begin (define x 1)
         (let loop ((i 0)) (if (< i 200000) (loop (+ i 1))))
         (define y 2)
         (define (get) (list x y))))";

/// A library whose body calls back, through a bridge, into code that
/// imports the library itself.
const BACK: &str = "(define-library (test back)
  (import (scheme base) (scheme eval) (test callback))
  (export x get)
  (begin (define x 1)
         (define y (call-back (lambda () (eval 'x (environment '(test back))))))
         (define (get) (list x y))))";

/// A library whose body spawns a task that calls back, through a bridge,
/// into code that imports the library, and yields before it is whole.
const LEAK: &str = "(define-library (test leak)
  (import (scheme base) (scheme eval) (vali async) (test callback))
  (export get f)
  (begin (define x 1)
         (define f
           (spawn (lambda ()
                    (call-back (lambda ()
                                 (eval '(get) (environment '(scheme base) '(test leak))))))))
         (let loop ((i 0)) (if (< i 100) (begin (yield) (loop (+ i 1)))))
         (define y 2)
         (define (get) (list x y))))";

/// Serves `(test slow)`, which includes `two.scm`, `(test spin)`,
/// `(test probing)`, `(test halves)`, `(test busy)`, `(test back)` and
/// `(test leak)`, each after a pause, counting the loads it was asked for,
/// and the native `(test callback)`.
#[derive(Default)]
struct Slow {
    loads: AtomicUsize,
}

impl AsyncLoader for Slow {
    fn load(
        &self,
        name: &LibraryName,
        _importer: Option<&Identity>,
    ) -> impl Future<Output = Result<Option<Source>, LoadError>> + Send {
        let found = match name.to_string().as_str() {
            "(test slow)" => Some(("test:slow", SLOW)),
            "(test spin)" => Some(("test:spin", SPIN)),
            "(test probing)" => Some(("test:probing", PROBING)),
            "(test halves)" => Some(("test:halves", HALVES)),
            "(test busy)" => Some(("test:busy", BUSY)),
            "(test back)" => Some(("test:back", BACK)),
            "(test leak)" => Some(("test:leak", LEAK)),
            _ => None,
        };
        let native = (name.to_string() == "(test callback)").then(|| {
            let library = NativeLibrary::new(&["test", "callback"]).function(
                "call-back",
                |f: Callable, context: CallContext| {
                    Answer::later(async move { f.call_in(&context, []).await.map_err(Error::from) })
                },
            );
            Source::native(Identity::new("native:test/callback"), Arc::new(library))
        });
        if found.is_some() {
            self.loads.fetch_add(1, Ordering::Relaxed);
        }
        async move {
            yield_once().await;
            Ok(found
                .map(|(identity, text)| Source::scheme(Identity::new(identity), text))
                .or(native))
        }
    }

    fn include(
        &self,
        path: &str,
        _from: &Identity,
    ) -> impl Future<Output = Result<Option<String>, LoadError>> + Send {
        let text = (path == "two.scm").then(|| "(define (included) 2)".to_owned());
        async move {
            yield_once().await;
            Ok(text)
        }
    }
}

/// The program, the host's own: it never imports `(test slow)` itself.
const PROGRAM: &str = "(import (scheme base) (scheme eval) (vali async))
(define (slow) (eval '(slow-value) (environment '(scheme base) '(test slow))))
(define (failing) (eval (quote (fail)) (environment (quote (scheme base)) (quote (test slow)))))
(define (spun) (eval (quote spun) (environment (quote (scheme base)) (quote (test spin)))))
(define (both)
  (await-all (future slow) (future slow)))
(define (probing)
  (eval '(probed-value) (environment '(scheme base) '(test probing))))
(define (halves) (eval '(get) (environment '(scheme base) '(test halves))))
(define (race)
  (let ((f (spawn halves)))
    (let loop ((i 0)) (if (< i 50) (begin (yield) (loop (+ i 1)))))
    (list (halves) (await f))))
(define (busy) (eval '(get) (environment '(scheme base) '(test busy))))
(define (busy-race)
  (let ((f (spawn busy)))
    (list (busy) (await f))))
(define (back) (eval '(get) (environment '(scheme base) '(test back))))
(define (back-in-future) (await (future back)))
(define (back-in-task) (await (spawn back)))
(define (leak)
  (eval '(list (get) (await f)) (environment '(scheme base) '(vali async) '(test leak))))
(define-syntax probe
  (syntax-rules ()
    ((_ name) (cond-expand ((library (test name)) 'found) (else 'missing)))))
(define (probed)
  (eval '(begin
           (define-syntax probe
             (syntax-rules ()
               ((_ name) (cond-expand ((library (test name)) 'found) (else 'missing)))))
           (list (probe slow) (probe absent)))
        (environment '(scheme base))))";

/// An isolate with `PROGRAM` loaded, with `Slow` for `eval`.
fn isolate(loader: Arc<Slow>) -> (Isolate<PreciseHeadered>, vali_runtime::ModuleId) {
    isolate_with(loader, false)
}

/// As `isolate`, metered if `metered`.
fn isolate_with(
    loader: Arc<Slow>,
    metered: bool,
) -> (Isolate<PreciseHeadered>, vali_runtime::ModuleId) {
    struct Nothing;
    impl Loader for Nothing {
        fn load(&self, _: &LibraryName, _: Option<&Identity>) -> Result<Option<Source>, LoadError> {
            Ok(None)
        }
    }
    let program = vali_compiler::compile_program(PROGRAM, &Identity::new("host"), &Nothing)
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered>::new(&HeapConfig {
        metered,
        ..Default::default()
    });
    let id = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let id = vali_compiler::load_with_async(cx, program, Shared(loader))?;
            cx.run(id)?;
            Ok(id)
        })
        .unwrap();
    (isolate, id)
}

/// The loader, shared with the test that counts its loads.
struct Shared(Arc<Slow>);

impl AsyncLoader for Shared {
    fn load(
        &self,
        name: &LibraryName,
        importer: Option<&Identity>,
    ) -> impl Future<Output = Result<Option<Source>, LoadError>> + Send {
        self.0.load(name, importer)
    }

    fn include(
        &self,
        path: &str,
        from: &Identity,
    ) -> impl Future<Output = Result<Option<String>, LoadError>> + Send {
        self.0.include(path, from)
    }
}

fn call(isolate: &Isolate<PreciseHeadered>, id: vali_runtime::ModuleId, name: &str) -> String {
    let procedure: Handle = isolate
        .with(|cx| Ok(cx.variable(id, name).unwrap()))
        .unwrap();
    let value = pollster::block_on(isolate.callable(&procedure).call([]))
        .unwrap_or_else(|e| panic!("{name}: {e}"));
    isolate.with(|cx| cx.write_string(&value)).unwrap()
}

/// `eval` awaits the loader for a library and what it includes, then
/// compiles them; a second `eval` finds the library loaded.
#[test]
fn eval_awaits_its_loader() {
    let loader = Arc::new(Slow::default());
    let (isolate, id) = isolate(Arc::clone(&loader));
    assert_eq!(call(&isolate, id, "slow"), "42");
    assert_eq!(call(&isolate, id, "slow"), "42");
    assert_eq!(loader.loads.load(Ordering::Relaxed), 1);
}

/// Two evaluations interleaved at their fetches: each finds the library,
/// which is compiled once.
#[test]
fn interleaved_evaluations_share_a_library() {
    let loader = Arc::new(Slow::default());
    let (isolate, id) = isolate(Arc::clone(&loader));
    assert_eq!(call(&isolate, id, "both"), "(42 42)");
}

/// A `cond-expand` that tests a library a macro named, which no fetch saw,
/// is answered by fetching again.
#[test]
fn a_test_no_fetch_saw_fetches_again() {
    let (isolate, id) = isolate(Arc::new(Slow::default()));
    assert_eq!(call(&isolate, id, "probed"), "(found missing)");
}

/// A library the fetch read, whose body tests a library only through a
/// macro, gets its answer by fetching again too.
#[test]
fn a_fetched_library_tests_a_library_through_a_macro() {
    let (isolate, id) = isolate(Arc::new(Slow::default()));
    assert_eq!(call(&isolate, id, "probing"), "(found missing)");
}

/// Where nothing can await, `eval` cannot wait on a slow loader.
#[test]
fn a_synchronous_call_cannot_wait_for_the_loader() {
    let (isolate, id) = isolate(Arc::new(Slow::default()));
    let error: Error = isolate
        .with(|cx| {
            let slow = cx.variable(id, "slow").unwrap();
            cx.call(&slow, &[])
        })
        .unwrap_err();
    assert!(error.to_string().contains("%eval-fetch"), "{error}");
}

/// The library the fetch read keeps its locations: an error in it names
/// its line.
#[test]
fn a_fetched_library_keeps_its_locations() {
    let (isolate, id) = isolate(Arc::new(Slow::default()));
    let failing: Handle = isolate
        .with(|cx| Ok(cx.variable(id, "failing").unwrap()))
        .unwrap();
    let error = pollster::block_on(isolate.callable(&failing).call([])).unwrap_err();
    let Stopped::Failed(Error::Scheme(error)) = error else {
        panic!("{error}")
    };
    let frame = &error.backtrace[0];
    assert_eq!(frame.name, "fail");
    let position = frame.position.as_ref().expect("a position");
    assert_eq!(
        (&*position.source, position.line, position.column),
        ("test:slow", 5, 24)
    );
}

type Call = vali_runtime::Call<vali_runtime::Smol, Handle>;

/// Whether a waker was woken.
#[derive(Default)]
struct Flag(std::sync::atomic::AtomicBool);

impl std::task::Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

/// Starts `spun` with little fuel, so it pauses in `(test spin)`'s body
/// with the library instantiating, then starts it again in another call,
/// which waits for the library: it does not link to a library whose
/// variables are not set yet. Gives the first call and the second, polled
/// once, and whether the second was woken.
fn paused_instantiating(
    isolate: &Isolate<PreciseHeadered>,
    id: vali_runtime::ModuleId,
) -> (Call, std::pin::Pin<Box<Call>>, Arc<Flag>) {
    let spun: Handle = isolate
        .with(|cx| Ok(cx.variable(id, "spun").unwrap()))
        .unwrap();
    let callable = isolate.callable(&spun);
    let options = vali_runtime::CallOptions {
        fuel: Some(3000),
        ..Default::default()
    };
    let first = match pollster::block_on(callable.call_with([], options)) {
        Err(Stopped::OutOfFuel(call)) => call,
        other => panic!("{other:?}"),
    };
    let mut second = Box::pin(callable.call([]));
    let flag = Arc::new(Flag::default());
    let waker = std::task::Waker::from(Arc::clone(&flag));
    let polled = second
        .as_mut()
        .poll(&mut std::task::Context::from_waker(&waker));
    assert!(polled.is_pending(), "{polled:?}");
    assert!(!flag.0.load(Ordering::Acquire));
    (first, second, flag)
}

/// A library another call is instantiating is linked to once its body
/// returns, run once.
#[test]
fn a_call_waits_for_a_library_another_instantiates() {
    let loader = Arc::new(Slow::default());
    let (isolate, id) = isolate_with(Arc::clone(&loader), true);
    let (mut first, second, flag) = paused_instantiating(&isolate, id);
    first.add_fuel(1_000_000);
    let value = pollster::block_on(first).unwrap();
    assert_eq!(
        isolate.with(|cx| cx.write_string(&value)).unwrap(),
        "(5000)"
    );
    assert!(flag.0.load(Ordering::Acquire), "the waiting call was woken");
    // One instance, whose body ran once: the waiting call linked to it, not
    // loading its own, whose list would be another.
    let second = pollster::block_on(second).unwrap();
    assert!(
        isolate
            .with(|cx| Ok(cx.get(&value)? == cx.get(&second)?))
            .unwrap()
    );
    assert_eq!(isolate.with(|cx| Ok(cx.paused_runs())).unwrap(), 0);
}

/// A task of a call waits for a library another task of the same call is
/// instantiating, as another call's would: it never sees the library
/// half-defined (ADR 0027 #9).
#[test]
fn a_task_waits_for_a_library_its_sibling_instantiates() {
    let (isolate, id) = isolate(Arc::new(Slow::default()));
    assert_eq!(call(&isolate, id, "race"), "((1 2) (1 2))");
}

/// A callback a bridge makes in its call's context works for the task the
/// bridge runs in: it links to the library that task is instantiating,
/// which waits for it, whichever task that is.
#[test]
fn a_callback_links_to_the_library_its_task_instantiates() {
    for name in ["back", "back-in-future", "back-in-task"] {
        let (isolate, id) = isolate(Arc::new(Slow::default()));
        assert_eq!(finishes(&isolate, id, name), "(1 1)", "{name}");
    }
}

/// And waits for one another task is instantiating, the call's own here.
#[test]
fn a_callback_waits_for_a_library_another_task_instantiates() {
    let (isolate, id) = isolate(Arc::new(Slow::default()));
    assert_eq!(finishes(&isolate, id, "leak"), "((1 2) (1 2))");
}

/// As `call`, failing instead of hanging if the call never ends.
fn finishes(isolate: &Isolate<PreciseHeadered>, id: vali_runtime::ModuleId, name: &str) -> String {
    let procedure: Handle = isolate
        .with(|cx| Ok(cx.variable(id, name).unwrap()))
        .unwrap();
    let mut call = isolate.callable(&procedure).call([]);
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    let value = (0..20_000)
        .find_map(|_| match std::pin::Pin::new(&mut call).poll(&mut task) {
            Poll::Ready(value) => Some(value.unwrap_or_else(|e| panic!("{name}: {e}"))),
            Poll::Pending => None,
        })
        .unwrap_or_else(|| panic!("{name} never ends"));
    isolate.with(|cx| cx.write_string(&value)).unwrap()
}

/// The same when the sibling is preempted in the library's body, which
/// never pauses of itself.
#[test]
fn a_task_waits_for_a_library_its_preempted_sibling_instantiates() {
    let (isolate, id) = isolate(Arc::new(Slow::default()));
    assert_eq!(call(&isolate, id, "busy-race"), "((1 2) (1 2))");
}

/// A library whose call is dropped while instantiating it is loaded
/// afresh by the call waiting for it.
#[test]
fn a_waiting_call_loads_an_abandoned_library_afresh() {
    let (isolate, id) = isolate_with(Arc::new(Slow::default()), true);
    let (first, second, _) = paused_instantiating(&isolate, id);
    drop(first);
    let value = pollster::block_on(second).unwrap();
    assert_eq!(
        isolate.with(|cx| cx.write_string(&value)).unwrap(),
        "(5000)"
    );
}

/// A call that pauses again in the library's body, then is dropped, still
/// wakes the call waiting for it: the run keeps one flag for being dropped
/// from its first pause to its end.
#[test]
fn a_waiting_call_wakes_when_a_call_paused_twice_is_dropped() {
    let (isolate, id) = isolate_with(Arc::new(Slow::default()), true);
    let (mut first, mut second, flag) = paused_instantiating(&isolate, id);
    first.add_fuel(500);
    let first = match pollster::block_on(first) {
        Err(Stopped::OutOfFuel(call)) => call,
        other => panic!("{other:?}"),
    };
    drop(first);
    assert!(flag.0.load(Ordering::Acquire), "the waiting call was woken");
    // Polled alone, nothing else entering the isolate.
    let waker = std::task::Waker::from(Arc::clone(&flag));
    let mut task = std::task::Context::from_waker(&waker);
    let value = (0..1000)
        .find_map(|_| match second.as_mut().poll(&mut task) {
            std::task::Poll::Ready(value) => Some(value.unwrap()),
            std::task::Poll::Pending => None,
        })
        .expect("the waiting call finishes");
    assert_eq!(
        isolate.with(|cx| cx.write_string(&value)).unwrap(),
        "(5000)"
    );
}
