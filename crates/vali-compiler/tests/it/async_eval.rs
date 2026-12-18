//! `eval` with an asynchronous loader (ADR 0026 #28): it fetches what the
//! code imports first, awaiting the loader, then expands with everything
//! in memory.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use vali_compiler::{AsyncLoader, Identity, LibraryName, LoadError, Loader, Source};
use vali_runtime::{Error, Handle, HeapConfig, Isolate, PreciseHeadered, Stopped};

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

/// Serves `(test slow)`, which includes `two.scm`, `(test spin)` and
/// `(test probing)`, each after a pause,
/// counting the loads it was asked for.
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
            _ => None,
        };
        if found.is_some() {
            self.loads.fetch_add(1, Ordering::Relaxed);
        }
        async move {
            yield_once().await;
            Ok(found.map(|(identity, text)| Source::scheme(Identity::new(identity), text)))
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
