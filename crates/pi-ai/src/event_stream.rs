//! Generic `EventStream<T, R>` and `AssistantMessageEventStream` matching `pi-mono/packages/ai/src/utils/event-stream.ts`.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use futures_util::Stream;
use tokio::sync::{oneshot, watch};

use crate::types::{now_millis, AssistantMessage, AssistantMessageEvent};

struct EventStreamState<T, R> {
    queue: VecDeque<T>,
    waiters: VecDeque<oneshot::Sender<Option<T>>>,
    done: bool,
    result_tx: watch::Sender<Option<R>>,
}

/// Generic async event stream with FIFO buffering, FIFO waiter wakeup, and terminal result resolution.
pub struct EventStream<T, R = T> {
    state: Arc<Mutex<EventStreamState<T, R>>>,
    result_rx: watch::Receiver<Option<R>>,
    is_complete: Arc<dyn Fn(&T) -> bool + Send + Sync>,
    extract_result: Arc<dyn Fn(&T) -> R + Send + Sync>,
    pending_next: Option<oneshot::Receiver<Option<T>>>,
}

impl<T, R> Clone for EventStream<T, R> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            result_rx: self.result_rx.clone(),
            is_complete: Arc::clone(&self.is_complete),
            extract_result: Arc::clone(&self.extract_result),
            pending_next: None,
        }
    }
}

impl<T: Send + 'static, R: Clone + Send + Sync + 'static> EventStream<T, R> {
    pub fn new(
        is_complete: impl Fn(&T) -> bool + Send + Sync + 'static,
        extract_result: impl Fn(&T) -> R + Send + Sync + 'static,
    ) -> Self {
        let (result_tx, result_rx) = watch::channel(None);
        Self {
            state: Arc::new(Mutex::new(EventStreamState {
                queue: VecDeque::new(),
                waiters: VecDeque::new(),
                done: false,
                result_tx,
            })),
            result_rx,
            is_complete: Arc::new(is_complete),
            extract_result: Arc::new(extract_result),
            pending_next: None,
        }
    }

    pub fn is_done(&self) -> bool {
        self.state.lock().expect("event stream lock").done
    }

    pub fn push(&self, event: T) {
        let mut state = self.state.lock().expect("event stream lock");
        if state.done {
            return;
        }

        if (self.is_complete)(&event) {
            state.done = true;
            let result = (self.extract_result)(&event);
            let _ = state.result_tx.send(Some(result));
        }

        let mut pending = Some(event);
        while let Some(waiter) = state.waiters.pop_front() {
            match waiter.send(pending.take()) {
                Ok(()) => break,
                Err(returned) => pending = returned,
            }
        }
        if let Some(ev) = pending {
            state.queue.push_back(ev);
        }

        if state.done {
            while let Some(waiter) = state.waiters.pop_front() {
                let _ = waiter.send(None);
            }
        }
    }

    pub fn end(&self, result: Option<R>) {
        let mut state = self.state.lock().expect("event stream lock");
        state.done = true;
        if let Some(res) = result {
            let _ = state.result_tx.send(Some(res));
        }
        while let Some(waiter) = state.waiters.pop_front() {
            let _ = waiter.send(None);
        }
    }

    pub async fn next_event(&self) -> Option<T> {
        let rx = {
            let mut state = self.state.lock().expect("event stream lock");
            if let Some(item) = state.queue.pop_front() {
                return Some(item);
            }
            if state.done {
                return None;
            }
            let (tx, rx) = oneshot::channel();
            state.waiters.push_back(tx);
            rx
        };
        rx.await.ok().flatten()
    }

    pub async fn result(&self) -> R {
        let mut rx = self.result_rx.clone();
        loop {
            if let Some(val) = rx.borrow().clone() {
                return val;
            }
            if rx.changed().await.is_err() {
                panic!("EventStream dropped before resolving final result");
            }
        }
    }

    pub async fn collect_all(&self) -> Vec<T> {
        let mut events = Vec::new();
        while let Some(event) = self.next_event().await {
            events.push(event);
        }
        events
    }
}

impl<T: Send + Unpin + 'static, R: Clone + Send + Sync + Unpin + 'static> Stream
    for EventStream<T, R>
{
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.pending_next.is_none() {
            let mut state = this.state.lock().expect("event stream lock");
            if let Some(item) = state.queue.pop_front() {
                return Poll::Ready(Some(item));
            }
            if state.done {
                return Poll::Ready(None);
            }
            let (tx, rx) = oneshot::channel();
            state.waiters.push_back(tx);
            this.pending_next = Some(rx);
        }

        let rx = this.pending_next.as_mut().expect("pending receiver");
        match Pin::new(rx).poll(cx) {
            Poll::Ready(Ok(val)) => {
                this.pending_next = None;
                Poll::Ready(val)
            }
            Poll::Ready(Err(_)) => {
                this.pending_next = None;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Event stream for one assistant response with monotonic response timing (`duration_ms`).
#[derive(Clone)]
pub struct AssistantMessageEventStream {
    inner: EventStream<AssistantMessageEvent, AssistantMessage>,
    started_at: u64,
    started_at_monotonic: Instant,
}

impl Default for AssistantMessageEventStream {
    fn default() -> Self {
        Self::new()
    }
}

impl AssistantMessageEventStream {
    pub fn new() -> Self {
        let inner = EventStream::new(
            |event: &AssistantMessageEvent| {
                matches!(
                    event,
                    AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. }
                )
            },
            |event: &AssistantMessageEvent| match event {
                AssistantMessageEvent::Done { message, .. } => message.clone(),
                AssistantMessageEvent::Error { error, .. } => error.clone(),
                _ => unreachable!("Unexpected event type for final result"),
            },
        );
        Self {
            inner,
            started_at: now_millis(),
            started_at_monotonic: Instant::now(),
        }
    }

    pub fn is_done(&self) -> bool {
        self.inner.is_done()
    }

    fn time_message(&self, message: &mut AssistantMessage) {
        if self.inner.is_done()
            || message.duration_ms.is_some()
            || message.timestamp < self.started_at
        {
            return;
        }
        message.duration_ms = Some(self.started_at_monotonic.elapsed().as_millis() as u64);
    }

    pub fn push(&self, mut event: AssistantMessageEvent) {
        match &mut event {
            AssistantMessageEvent::Done { message, .. } => self.time_message(message),
            AssistantMessageEvent::Error { error, .. } => self.time_message(error),
            _ => {}
        }
        self.inner.push(event);
    }

    pub fn end(&self, mut result: Option<AssistantMessage>) {
        if let Some(msg) = result.as_mut() {
            self.time_message(msg);
        }
        self.inner.end(result);
    }

    pub async fn next_event(&self) -> Option<AssistantMessageEvent> {
        self.inner.next_event().await
    }

    pub async fn result(&self) -> AssistantMessage {
        self.inner.result().await
    }

    pub async fn collect_all(&self) -> Vec<AssistantMessageEvent> {
        self.inner.collect_all().await
    }
}

impl Stream for AssistantMessageEventStream {
    type Item = AssistantMessageEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

pub fn create_assistant_message_event_stream() -> AssistantMessageEventStream {
    AssistantMessageEventStream::new()
}
