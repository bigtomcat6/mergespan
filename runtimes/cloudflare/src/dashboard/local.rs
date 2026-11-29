// SPDX-License-Identifier: AGPL-3.0-only
//! A `Send` bridge for the single-threaded Workers futures.
//!
//! The engine's [`mergespan_engine::dashboard::GitHubGateway`] requires its
//! boxed futures to be `Send`, but Workers WebCrypto and fetch resolve through
//! `JsFuture`, which is intentionally `!Send`. All dashboard work already
//! happens on the Worker's single thread, so the gateway runs the real future
//! with `wasm_bindgen_futures::spawn_local` and awaits a channel whose
//! `Receiver` is `Send`.
//!
//! This is safe code: the channel is protected by a mutex and carries only
//! `Send` values. A dropped receiver simply detaches the task; it cannot
//! observe torn state.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

/// Future returned by [`spawn`]. It is `Send` whenever the result is `Send`.
pub struct LocalFuture<T> {
    slot: Arc<Mutex<Slot<T>>>,
}

struct Slot<T> {
    value: Option<T>,
    waker: Option<Waker>,
}

impl<T> Future for LocalFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let mut slot = self.slot.lock().expect("dashboard future channel poisoned");
        if let Some(value) = slot.value.take() {
            return Poll::Ready(value);
        }
        slot.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

/// Spawn a `!Send` future on the Worker's local executor and return a `Send`
/// future for its result.
pub fn spawn<T: Send + 'static>(future: impl Future<Output = T> + 'static) -> LocalFuture<T> {
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        waker: None,
    }));
    let task_slot = Arc::clone(&slot);
    wasm_bindgen_futures::spawn_local(async move {
        let value = future.await;
        let waker = {
            let mut slot = task_slot.lock().expect("dashboard future channel poisoned");
            slot.value = Some(value);
            slot.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    });
    LocalFuture { slot }
}
