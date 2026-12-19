//! A host that depends on `vali` alone: it bridges a Rust type with the
//! attribute macros, serves libraries through the engine's loaders, and
//! runs a program in an isolate the engine made (ADR 0028).

use vali::bridge::NativeLibrary;
use vali::load::{Chain, Directory, Identity, Libraries};
use vali::{CallOptions, Engine, Error, Stopped};

#[vali::object]
struct Counter {
    n: i64,
}

#[vali::bridge]
impl Counter {
    #[scheme(name = "make-counter")]
    fn new(start: i64) -> Counter {
        Counter { n: start }
    }

    #[scheme(name = "counter-add!")]
    fn add(&mut self, by: Option<i64>) -> i64 {
        self.n += by.unwrap_or(1);
        self.n
    }
}

fn counters() -> NativeLibrary {
    Counter::bridge(NativeLibrary::new(&["host", "counters"]))
}

#[test]
fn a_host_runs_a_program_that_uses_its_bridges() {
    let engine = Engine::builder()
        .loader(Libraries::new().native(counters()))
        .build();
    let isolate = engine.isolate().unwrap();
    let program = pollster::block_on(engine.compile(
        "(import (scheme base) (host counters))
             (let ((c (make-counter 40)))
               (counter-add! c)
               (counter-add! c 1))",
    ))
    .unwrap();
    let result = pollster::block_on(isolate.run(program).unwrap()).unwrap();
    let result = isolate.with(|cx| cx.write_string(&result)).unwrap();
    assert_eq!(result, "42");
}

/// A library in Scheme, and a native one it imports, called from Rust by
/// the name the library's source gives it, or by its parts.
#[test]
fn a_host_calls_a_library_by_name() {
    let engine = Engine::builder()
        .loader(
            Libraries::new()
                .scheme(
                    "(app main)",
                    "(define-library (app main)
                       (import (scheme base) (host counters))
                       (export count)
                       (begin
                         (define (count n)
                           (let ((c (make-counter 0)))
                             (let loop ((i 0))
                               (when (< i n) (counter-add! c 2) (loop (+ i 1))))
                             (counter-add! c 0)))))",
                )
                .native(counters()),
        )
        .metered()
        .build();
    let isolate = engine.isolate().unwrap();
    pollster::block_on(
        isolate
            .run(pollster::block_on(engine.compile("(import (app main))")).unwrap())
            .unwrap(),
    )
    .unwrap();
    let count = isolate
        .function::<(i64,), i64>("(app main)", "count")
        .unwrap();
    assert_eq!(pollster::block_on(count.call((10,))).unwrap(), 20);
    let by_parts = isolate
        .function::<(i64,), i64>(&["app", "main"], "count")
        .unwrap();
    assert_eq!(pollster::block_on(by_parts.call((3,))).unwrap(), 6);
    // Metered, so a call can be limited.
    let options = CallOptions {
        fuel: Some(10),
        ..CallOptions::default()
    };
    assert!(matches!(
        pollster::block_on(count.call_with((1000,), options)),
        Err(Stopped::OutOfFuel(_))
    ));
    let error = isolate
        .function::<(i64,), i64>("app main", "count")
        .unwrap_err();
    assert!(error.to_string().contains("not a library name"), "{error}");
}

/// A directory of libraries, chained after libraries in memory, which
/// come first; includes are read beside the library, and `eval` finds the
/// engine's libraries too.
#[test]
fn loaders_chain() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("host-loaders");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::write(
        dir.join("app/util.sld"),
        "(define-library (app util) (import (scheme base)) (export twice)
           (include \"util-body.scm\"))",
    )
    .unwrap();
    std::fs::write(dir.join("app/util-body.scm"), "(define (twice x) (* 2 x))").unwrap();
    std::fs::write(
        dir.join("app/shadowed.sld"),
        "(define-library (app shadowed) (import (scheme base)) (export which)
           (begin (define which 'directory)))",
    )
    .unwrap();
    let engine = Engine::builder()
        .loader(
            Chain::new()
                .with(Libraries::new().scheme(
                    "(app shadowed)",
                    "(define-library (app shadowed) (import (scheme base)) (export which)
                       (begin (define which 'memory)))",
                ))
                .with(Directory::new(&dir)),
        )
        .build();
    let isolate = engine.isolate().unwrap();
    let program = pollster::block_on(engine.compile_as(
        "(import (scheme base) (scheme eval) (app util) (app shadowed))
             (list (twice 21) which
                   (eval '(twice 5) (environment '(app util))))",
        &Identity::new("loaders"),
    ))
    .unwrap();
    let result = pollster::block_on(isolate.run(program).unwrap()).unwrap();
    let result = isolate.with(|cx| cx.write_string(&result)).unwrap();
    assert_eq!(result, "(42 memory 10)");
}

/// The builder's `metered` holds whether the heap is set up before or
/// after it, and a library may be named by a `String`.
#[test]
fn metering_outlasts_the_heaps_configuration() {
    let heap = vali::HeapConfig::default;
    for (builder, metered) in [
        (Engine::builder().metered().heap(heap()), true),
        (Engine::builder().heap(heap()).metered(), true),
        (Engine::builder().heap(heap()), false),
    ] {
        let isolate = builder.build().isolate().unwrap();
        assert_eq!(isolate.fuel_used().is_some(), metered);
        let name = format!("({} base)", "scheme");
        let error = isolate.callable_named(&name, "car").unwrap_err();
        let owned = isolate.callable_named(name, "car").unwrap_err();
        assert!(error.to_string().contains("(scheme base)"), "{error}");
        assert_eq!(error.to_string(), owned.to_string());
    }
}

/// Compiling and running fail with one error type, so `?` covers both; a
/// compile error is `Error::Compile`, located in the source.
#[test]
fn one_error_for_compiling_and_running() {
    fn go(engine: &Engine, source: &str) -> Result<(), vali::Error> {
        let isolate = engine.isolate()?;
        pollster::block_on(isolate.run(pollster::block_on(engine.compile(source))?)?)?;
        Ok(())
    }
    let engine = Engine::new();
    let error = go(&engine, "(import (scheme base)) (if)").unwrap_err();
    assert!(matches!(error, vali::Error::Compile(_)), "{error:?}");
    assert!(error.to_string().starts_with("program:1:"), "{error}");
    let error = go(&engine, "(import (scheme base)) (car 1)").unwrap_err();
    assert!(matches!(error, vali::Error::Scheme(_)), "{error:?}");
}

/// A writer that keeps what is written, shared with the test.
#[derive(Clone, Default)]
struct Shared(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Shared {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Output goes to the writers the engine is given as it is written, so it
/// is there before the call ends; or, asked for, it waits in the isolate.
#[test]
fn output_goes_where_the_engine_says() {
    let (out, err) = (Shared::default(), Shared::default());
    let engine = Engine::builder()
        .output({
            let out = out.clone();
            move || out.clone()
        })
        .error_output({
            let err = err.clone();
            move || err.clone()
        })
        .build();
    let isolate = engine.isolate().unwrap();
    let program = pollster::block_on(engine.compile(
        "(import (scheme base) (scheme write))
             (display \"hello\")
             (write-string \"oops\" (current-error-port))
             (newline)",
    ))
    .unwrap();
    pollster::block_on(isolate.run(program).unwrap()).unwrap();
    assert_eq!(out.text(), "hello\n");
    assert_eq!(err.text(), "oops");
    assert_eq!(isolate.with(|cx| Ok(cx.take_output())).unwrap(), "");

    let engine = Engine::builder().buffered_output().build();
    let isolate = engine.isolate().unwrap();
    let program =
        pollster::block_on(engine.compile("(import (scheme base) (scheme write)) (display 42)"))
            .unwrap();
    pollster::block_on(isolate.run(program).unwrap()).unwrap();
    assert_eq!(isolate.with(|cx| Ok(cx.take_output())).unwrap(), "42");
}

/// A writer that fails, to write or only to flush.
struct Failing {
    write: bool,
}

impl std::io::Write for Failing {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.write {
            return Err(std::io::Error::other("write failed"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(std::io::Error::other("flush failed"))
    }
}

/// A writer's failure is an error where the code wrote, or flushed.
#[test]
fn a_writers_failure_is_a_scheme_error() {
    for (write, code, message) in [
        (true, "(write-string \"x\")", "write-string: write failed"),
        (false, "(write-string \"x\") 1", ""),
        (
            false,
            "(write-string \"x\") (flush-output-port)",
            "flush-output-port: flush failed",
        ),
    ] {
        let engine = Engine::builder().output(move || Failing { write }).build();
        let isolate = engine.isolate().unwrap();
        let program =
            pollster::block_on(engine.compile(&format!("(import (scheme base)) {code}"))).unwrap();
        let said = match pollster::block_on(isolate.run(program).unwrap()).map_err(Error::from) {
            Ok(_) => String::new(),
            Err(Error::Scheme(e)) => e.message.clone(),
            Err(e) => panic!("{e}"),
        };
        assert_eq!(said, message, "{code}");
    }
}

/// The engine's REPL imports the engine's libraries, and writes where its
/// isolates write.
#[test]
fn the_repl_uses_the_engine() {
    let out = Shared::default();
    let engine = Engine::builder()
        .loader(Libraries::new().native(counters()))
        .output({
            let out = out.clone();
            move || out.clone()
        })
        .build();
    let repl = pollster::block_on(engine.repl()).unwrap();
    let shown = pollster::block_on(repl.eval(
        "(import (host counters))
         (define c (make-counter 1))
         (display (counter-add! c 2))
         (counter-add! c)",
    ))
    .unwrap();
    assert_eq!(shown, ["4"]);
    assert_eq!(out.text(), "3");
}

/// `(host later)`: `later` answers its argument after one pending poll,
/// and `ok?` says whether the host has set `OK`.
fn later_library(ok: std::sync::Arc<std::sync::atomic::AtomicBool>) -> NativeLibrary {
    NativeLibrary::new(&["host", "later"])
        .function("later", |x: i64| {
            vali::bridge::Answer::later(async move {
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
        })
        .function("ok?", move || ok.load(std::sync::atomic::Ordering::SeqCst))
}

/// `(app slow)`: a library whose body awaits a bridge and spins, so it
/// can pause, and fails unless the host says it may go on.
const SLOW: &str = "
(define-library (app slow)
  (import (scheme base) (host later))
  (export value)
  (begin
    (define value (later 21))
    (let loop ((i 0)) (if (< i 20000) (loop (+ i 1))))
    (unless (ok?) (error \"not yet\"))))";

/// A library's body runs in the program's call: it may await an async
/// bridge, it spends the call's fuel, and one that fails is not kept, so
/// the next program loads it afresh (ADR 0028 #6).
#[test]
fn library_bodies_run_in_the_call() {
    let ok = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let engine = Engine::builder()
        .loader(
            Libraries::new()
                .native(later_library(ok.clone()))
                .scheme("(app slow)", SLOW),
        )
        .metered()
        .build();
    let isolate = engine.isolate().unwrap();
    let source = "(import (scheme base) (app slow)) (* value 2)";

    // It fails: nothing of it is kept.
    let error = pollster::block_on(
        isolate
            .run(pollster::block_on(engine.compile(source)).unwrap())
            .unwrap(),
    )
    .map(|_| ())
    .unwrap_err();
    assert!(error.to_string().contains("not yet"), "{error}");

    // Allowed to go on, it is loaded and run again, out of fuel on the way.
    ok.store(true, std::sync::atomic::Ordering::SeqCst);
    let options = CallOptions {
        fuel: Some(5_000),
        ..CallOptions::default()
    };
    let mut call = isolate
        .run_with(pollster::block_on(engine.compile(source)).unwrap(), options)
        .unwrap();
    let mut refuels = 0;
    let value = loop {
        match pollster::block_on(call) {
            Ok(value) => break value,
            Err(Stopped::OutOfFuel(mut more)) => {
                refuels += 1;
                more.add_fuel(5_000);
                call = more;
            }
            Err(Stopped::Failed(e)) => panic!("{e}"),
        }
    };
    assert!(refuels >= 2, "{refuels}");
    assert_eq!(isolate.with(|cx| cx.write_string(&value)).unwrap(), "42");
}

/// `(host gate)`: `wait` answers once the host opens the gate.
fn gate_library(open: std::sync::Arc<std::sync::atomic::AtomicBool>) -> NativeLibrary {
    NativeLibrary::new(&["host", "gate"]).function("wait", move || {
        let open = open.clone();
        vali::bridge::Answer::later(std::future::poll_fn(move |task| {
            if open.load(std::sync::atomic::Ordering::SeqCst) {
                std::task::Poll::Ready(())
            } else {
                task.waker().wake_by_ref();
                std::task::Poll::Pending
            }
        }))
    })
}

/// `(app half)`: a library whose body waits at the gate between setting
/// `g` to 0 and to 1.
const HALF: &str = "
(define-library (app half)
  (import (scheme base) (host gate))
  (export f)
  (begin
    (define g 0)
    (define (f) (list 'g g))
    (wait)
    (set! g 1)))";

/// An engine serving `(app half)`, an isolate, and the gate.
fn half() -> (
    Engine,
    vali::Isolate,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let open = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let engine = Engine::builder()
        .loader(
            Libraries::new()
                .native(gate_library(open.clone()))
                .scheme("(app half)", HALF),
        )
        .build();
    let isolate = engine.isolate().unwrap();
    (engine, isolate, open)
}

fn poll_once<F: std::future::Future + Unpin>(future: &mut F) -> std::task::Poll<F::Output> {
    std::pin::Pin::new(future).poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
}

/// The host cannot reach a library a paused run is still instantiating:
/// its exports would show what the body has set so far (ADR 0026 #29).
#[test]
fn a_half_built_library_is_out_of_the_hosts_reach() {
    let (engine, isolate, _) = half();
    let source = "(import (scheme base) (app half)) (f)";
    let mut run = isolate
        .run(pollster::block_on(engine.compile(source)).unwrap())
        .unwrap();
    assert!(poll_once(&mut run).is_pending());
    let error = isolate
        .function::<(), vali::Handle>("(app half)", "f")
        .map(|_| ())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("library (app half) is still being instantiated"),
        "{error}"
    );
    // Dropped, the run abandons the library, which is then not loaded.
    drop(run);
    let error = isolate
        .function::<(), vali::Handle>("(app half)", "f")
        .map(|_| ())
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no library (app half) is loaded"),
        "{error}"
    );
}

/// A run that needs a library another run is instantiating waits for it,
/// then links to it: two first runs on a fresh isolate do not race.
#[test]
fn a_run_waits_for_a_library_another_run_instantiates() {
    let (engine, isolate, open) = half();
    let source = "(import (scheme base) (app half)) (f)";
    let mut first = isolate
        .run(pollster::block_on(engine.compile(source)).unwrap())
        .unwrap();
    assert!(poll_once(&mut first).is_pending());
    let mut second = isolate
        .run(pollster::block_on(engine.compile(source)).unwrap())
        .unwrap();
    assert!(poll_once(&mut second).is_pending());
    open.store(true, std::sync::atomic::Ordering::SeqCst);
    for run in [first, second] {
        let value = pollster::block_on(run).unwrap();
        assert_eq!(isolate.with(|cx| cx.write_string(&value)).unwrap(), "(g 1)");
    }
}

/// Serves `(app NAME)` for any name, after one pending poll, as a loader
/// that fetches over the network would.
struct Remote;

impl vali::load::Loader for Remote {
    async fn load(
        &self,
        name: &vali::load::LibraryName,
        _importer: Option<&Identity>,
    ) -> Result<Option<vali::load::Source>, vali::load::LoadError> {
        let mut waited = false;
        std::future::poll_fn(|task| {
            if waited {
                return std::task::Poll::Ready(());
            }
            waited = true;
            task.waker().wake_by_ref();
            std::task::Poll::Pending
        })
        .await;
        let name = name.to_string();
        Ok(name.starts_with("(app ").then(|| {
            let text = format!(
                "(define-library {name} (import (scheme base)) (export name)
                   (begin (define name '{name})))"
            );
            vali::load::Source::scheme(Identity::new(&name), text)
        }))
    }
}

/// Compiling awaits the engine's loaders, and so does `eval`, in a program
/// and in a REPL. The future can move between threads.
#[test]
fn the_engine_awaits_its_loaders() {
    fn sendable<T: Send>(future: T) -> T {
        future
    }
    let remote = std::sync::Arc::new(Remote);
    let engine = Engine::builder()
        .loader(Libraries::new())
        .loader(std::sync::Arc::clone(&remote))
        .build();
    let isolate = engine.isolate().unwrap();
    let program = pollster::block_on(sendable(engine.compile(
        "(import (scheme base) (scheme eval) (prefix (app one) one:))
         (list one:name (eval 'name (environment '(app two))))",
    )))
    .unwrap();
    let value = pollster::block_on(isolate.run(program).unwrap()).unwrap();
    assert_eq!(
        isolate.with(|cx| cx.write_string(&value)).unwrap(),
        "((app one) (app two))"
    );
    let repl = pollster::block_on(engine.repl()).unwrap();
    let shown = pollster::block_on(repl.eval("(import (app three)) name")).unwrap();
    assert_eq!(shown, ["(app three)"]);
}
