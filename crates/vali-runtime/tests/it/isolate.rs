//! Isolates as a host holds them (ADR 0008, ADR 0026 #2 to #7).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::task::{Context, Poll, Wake, Waker};

use pollster::block_on;
use vali_runtime::{CallOptions, Error, HeapConfig, Isolate, NoCollection, Stopped};

/// An isolate with the primitives, and `+` and the arguments `1 2 3`.
fn plus() -> (
    Isolate<NoCollection>,
    vali_runtime::Handle,
    Vec<vali_runtime::Handle>,
) {
    let isolate = Isolate::<NoCollection>::new(&HeapConfig::default());
    let (plus, args) = isolate
        .with(|cx| {
            cx.install_primitives()?;
            let plus = cx.primitive("+").expect("a primitive");
            Ok((plus, cx.read("1 2 3")?))
        })
        .unwrap();
    (isolate, plus, args)
}

#[test]
fn a_host_calls_into_an_isolate() {
    let (isolate, plus, args) = plus();
    let sum = block_on(isolate.callable(&plus).call(args)).unwrap();
    assert_eq!(isolate.with(|cx| cx.write_string(&sum)).unwrap(), "6");
}

#[test]
fn an_isolate_is_shared_between_threads() {
    let (isolate, plus, args) = plus();
    let callable = isolate.callable(&plus);
    let sums: Vec<_> = (0..4)
        .map(|_| {
            let callable = callable.clone();
            let args = args.clone();
            std::thread::spawn(move || block_on(callable.call(args)).unwrap())
        })
        .collect();
    for sum in sums {
        let sum = sum.join().unwrap();
        assert_eq!(isolate.with(|cx| cx.write_string(&sum)).unwrap(), "6");
    }
}

/// A `Call` and `Stopped` are `Sync`, so a host's `?` turns a `Stopped`
/// into `anyhow::Error` or a `Box<dyn Error + Send + Sync>` (ADR 0026 #2).
#[test]
fn a_stopped_call_is_a_send_sync_error() {
    fn error<T: std::error::Error + Send + Sync + 'static>() {}
    fn shared<T: Send + Sync>() {}
    error::<Stopped>();
    error::<Stopped<vali_runtime::Smol, i64>>();
    shared::<vali_runtime::Call>();
    shared::<vali_runtime::Call<vali_runtime::Smol, String>>();
}

/// Entering the isolate again on the thread already inside it is refused,
/// not a deadlock.
#[test]
fn entering_again_on_the_same_thread_is_refused() {
    let (isolate, _, _) = plus();
    let again = isolate.clone();
    let inner = isolate.with(|_| Ok(again.with(|_| Ok(())))).unwrap();
    assert_eq!(inner, Err(Error::Reentered));
}

/// Polling a call inside `with`, on the thread inside the isolate, is
/// refused too, not a poll that waits for itself.
#[test]
fn polling_a_call_inside_with_is_refused() {
    let (isolate, plus, args) = plus();
    let call = isolate.callable(&plus).call(args);
    let polled = isolate
        .with(|_| {
            let mut call = call;
            let mut task = Context::from_waker(Waker::noop());
            Ok(match std::pin::Pin::new(&mut call).poll(&mut task) {
                Poll::Ready(Err(Stopped::Failed(e))) => Some(e),
                _ => None,
            })
        })
        .unwrap();
    assert_eq!(polled, Some(Error::Reentered));
}

/// A future spawned on smol runs to its end though its handle is dropped,
/// as `Runtime::spawn` says.
#[test]
fn a_spawned_future_runs_unawaited() {
    use vali_runtime::{Runtime, Smol};
    let (send, receive) = mpsc::channel();
    drop(Smol::spawn(async move {
        smol::Timer::after(std::time::Duration::from_millis(5)).await;
        send.send(42).unwrap();
    }));
    let got = receive.recv_timeout(std::time::Duration::from_secs(5));
    assert_eq!(got, Ok(42));
}

/// Counts its wakes.
struct Wakes(AtomicUsize);

impl Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A poll that finds the isolate busy returns `Pending` without blocking,
/// and is woken when the isolate is free (ADR 0026 #6).
#[test]
fn a_busy_isolate_queues_the_poll() {
    let (isolate, plus, args) = plus();
    let (entered, wait) = (mpsc::channel(), mpsc::channel::<()>());
    let holder = {
        let isolate = isolate.clone();
        std::thread::spawn(move || {
            isolate
                .with(|_| {
                    entered.0.send(()).unwrap();
                    wait.1.recv().unwrap();
                    Ok(())
                })
                .unwrap()
        })
    };
    entered.1.recv().unwrap();
    let wakes = Arc::new(Wakes(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::clone(&wakes));
    let mut call = isolate.callable(&plus).call(args);
    let mut task = Context::from_waker(&waker);
    assert!(std::pin::Pin::new(&mut call).poll(&mut task).is_pending());
    assert_eq!(wakes.0.load(Ordering::SeqCst), 0);
    wait.0.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(wakes.0.load(Ordering::SeqCst), 1);
    match std::pin::Pin::new(&mut call).poll(&mut task) {
        Poll::Ready(Ok(sum)) => {
            assert_eq!(isolate.with(|cx| cx.write_string(&sum)).unwrap(), "6")
        }
        other => panic!("{other:?}"),
    }
}

/// A fuel limit on an isolate that does not count fuel fails the call,
/// rather than being ignored (ADR 0026 #8).
#[test]
fn an_unmetered_isolate_refuses_a_fuel_limit() {
    let (isolate, plus, args) = plus();
    let options = CallOptions {
        fuel: Some(10),
        ..Default::default()
    };
    match block_on(isolate.callable(&plus).call_with(args, options)) {
        Err(Stopped::Failed(Error::NotMetered)) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(isolate.fuel_used(), None);
    assert_eq!(isolate.set_fuel_limit(Some(10)), Err(Error::NotMetered));
}

/// A call can be spawned on the runtime's executor, and the result comes
/// back through its handle.
#[test]
fn a_call_can_be_spawned() {
    use vali_runtime::{Runtime, Smol};
    let (isolate, plus, args) = plus();
    let call = isolate.callable(&plus).call(args);
    let sum = block_on(Smol::spawn(call)).unwrap().unwrap();
    assert_eq!(isolate.with(|cx| cx.write_string(&sum)).unwrap(), "6");
}

/// Polling a completed call panics, as polling any completed future may.
#[test]
#[should_panic(expected = "after it completed")]
fn a_completed_call_is_not_polled_again() {
    let (isolate, plus, args) = plus();
    let mut call = isolate.callable(&plus).call(args);
    let waker = Waker::noop();
    let mut task = Context::from_waker(waker);
    assert!(std::pin::Pin::new(&mut call).poll(&mut task).is_ready());
    let _ = std::pin::Pin::new(&mut call).poll(&mut task);
}
