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

/// Serves `(test slow)`, which includes `two.scm`, and `(test probing)`,
/// each after a pause,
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
        let name = name.to_string();
        if name == "(test slow)" {
            self.loads.fetch_add(1, Ordering::Relaxed);
        }
        async move {
            yield_once().await;
            Ok(match name.as_str() {
                "(test slow)" => Some(Source::scheme(Identity::new("test:slow"), SLOW)),
                "(test probing)" => Some(Source::scheme(Identity::new("test:probing"), PROBING)),
                _ => None,
            })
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
    struct Nothing;
    impl Loader for Nothing {
        fn load(&self, _: &LibraryName, _: Option<&Identity>) -> Result<Option<Source>, LoadError> {
            Ok(None)
        }
    }
    let program = vali_compiler::compile_program(PROGRAM, &Identity::new("host"), &Nothing)
        .unwrap_or_else(|e| panic!("{}", e.message));
    let isolate = Isolate::<PreciseHeadered>::new(&HeapConfig::default());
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
