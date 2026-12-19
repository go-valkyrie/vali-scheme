//! Libraries `eval` registered whose bodies have not returned, and the
//! calls waiting for them (ADR 0026 #29).
//!
//! `eval` registers a library before its body runs, so the libraries loaded
//! after it can link to it, and the body may pause, out of fuel or at an
//! async bridge. Until it returns, only the task evaluating it links to it:
//! another task that imports it, of another call or of the same one, waits
//! for its mark to clear, as the body returns or the run that ran it ends,
//! then links to it or loads it afresh (ADR 0027 #9). A callback a bridge
//! makes with `call_in` works for the task the bridge runs in, so links to
//! what that one does. So a task never sees a library half-defined, however
//! its call's tasks interleave; a body that awaits a task importing its own
//! library waits on itself.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};

use crate::call::Account;
use crate::cx::Cx;
use crate::strategy::Strategy;
use crate::task::Closed;

/// A library marked instantiating: the task evaluating it, and the tasks
/// waiting for it.
pub(crate) struct Instantiating {
    /// The account of the call whose run registered it, `None` outside any
    /// call.
    owner: Option<Weak<Account>>,
    /// The task of that call it was registered for (`Task::works_for`).
    task: u64,
    waiting: Vec<Arc<Settled>>,
}

/// Whether a library's mark has cleared, and the waker of the call waiting
/// for it.
#[derive(Default)]
struct Settled {
    done: AtomicBool,
    waker: Mutex<Option<Waker>>,
    /// Whether the paused run instantiating it was dropped, if one is:
    /// the waiting call then wakes, and resuming tears that run down,
    /// which abandons the library.
    owner: Option<Arc<Closed>>,
}

impl Settled {
    fn settled(&self) -> bool {
        self.done.load(Ordering::Acquire)
            || self
                .owner
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Acquire))
    }
}

/// A future that resolves once a library no longer instantiates: its body
/// returned, or the run that ran it ended without it, leaving it abandoned,
/// or that run's call was dropped, which the isolate learns at its next
/// entry ([`Cx::library_settled`]).
#[derive(Clone)]
pub struct LibrarySettled(Arc<Settled>);

impl std::fmt::Debug for LibrarySettled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibrarySettled")
            .field("done", &self.0.done.load(Ordering::Acquire))
            .finish()
    }
}

impl Future for LibrarySettled {
    type Output = ();

    fn poll(self: Pin<&mut Self>, task: &mut Context<'_>) -> Poll<()> {
        if self.0.settled() {
            return Poll::Ready(());
        }
        *self.0.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(task.waker().clone());
        if let Some(owner) = &self.0.owner {
            owner.wake_when_closed(task.waker());
        }
        // It may have settled before the wakers were stored.
        if self.0.settled() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl<S: Strategy> Cx<S> {
    /// Marks the library `identity` instantiating, by the running task.
    pub(crate) fn mark_instantiating(&mut self, identity: &str) {
        let owner = self.account.as_ref().map(Arc::downgrade);
        let task = self.task.works_for;
        self.instantiating
            .entry(identity.into())
            .and_modify(|i| {
                i.owner = owner.clone();
                i.task = task;
            })
            .or_insert(Instantiating {
                owner,
                task,
                waiting: Vec::new(),
            });
    }

    /// Clears the library `identity`'s mark, waking the calls waiting for
    /// it.
    pub(crate) fn settle(&mut self, identity: &str) {
        if let Some(instantiating) = self.instantiating.remove(identity) {
            for settled in instantiating.waiting {
                settled.done.store(true, Ordering::Release);
                let waker = settled
                    .waker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
        }
    }

    /// Whether the library `identity` is instantiating in another task
    /// than the one running, of this call or another, which must not link
    /// to it yet: it waits for it with
    /// [`library_settled`](Cx::library_settled) (ADR 0026 #29, ADR 0027
    /// #9).
    pub fn instantiating_elsewhere(&self, identity: &str) -> bool {
        let Some(instantiating) = self.instantiating.get(identity) else {
            return false;
        };
        let same_call = match (&instantiating.owner, &self.account) {
            (None, None) => true,
            (Some(owner), Some(account)) => std::ptr::eq(owner.as_ptr(), Arc::as_ptr(account)),
            _ => false,
        };
        !same_call || instantiating.task != self.task.works_for
    }

    /// A future that resolves once the library `identity` no longer
    /// instantiates; at once if it does not now. It is woken under the
    /// isolate's lock, as the body returns or the run ends, which a run
    /// whose `Call` was dropped does at the isolate's next entry.
    pub fn library_settled(&mut self, identity: &str) -> LibrarySettled {
        // The paused run instantiating it, if one is: its call may be
        // dropped, which the isolate learns only at its next entry.
        let owner = self
            .parked
            .iter()
            .flatten()
            .find(|p| p.task.instantiating.iter().any(|(i, _)| &**i == identity))
            .map(|p| Arc::clone(&p.closed));
        let settled = Arc::new(Settled {
            owner,
            ..Settled::default()
        });
        match self.instantiating.get_mut(identity) {
            Some(instantiating) => instantiating.waiting.push(Arc::clone(&settled)),
            None => settled.done.store(true, Ordering::Release),
        }
        LibrarySettled(settled)
    }
}
