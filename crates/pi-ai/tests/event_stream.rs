use std::time::Duration;

use pi_ai::{
    now_millis, AssistantMessage, AssistantMessageEvent, AssistantMessageEventStream, EventStream,
    StopReason, Usage,
};

fn make_message(timestamp: u64, duration_ms: Option<u64>) -> AssistantMessage {
    AssistantMessage {
        content: Vec::new(),
        api: "openai-responses".to_string(),
        provider: "openai".to_string(),
        model: "m".to_string(),
        response_model: None,
        response_id: None,
        provider_thinking_level: None,
        thinking_level: None,
        diagnostics: None,
        usage: Usage::default(),
        stop_reason: StopReason::Stop,
        deferred: None,
        error_message: None,
        raw_stop_reason: None,
        end_turn: None,
        timestamp,
        duration_ms,
    }
}

#[tokio::test]
async fn drains_buffered_events_in_order_and_ignores_events_pushed_after_completion() {
    let stream = EventStream::<i32, i32>::new(|event| *event == 3, |event| *event);
    stream.push(1);
    stream.push(2);
    stream.push(3);
    stream.push(4);

    assert_eq!(stream.result().await, 3);
    let events = stream.collect_all().await;
    assert_eq!(events, vec![1, 2, 3]);
}

#[tokio::test]
async fn preserves_order_when_events_arrive_after_buffered_draining_starts() {
    let stream = EventStream::<i32, i32>::new(|_| false, |event| *event);
    stream.push(1);
    stream.push(2);

    assert_eq!(stream.next_event().await, Some(1));

    stream.push(3);
    assert_eq!(stream.next_event().await, Some(2));
    assert_eq!(stream.next_event().await, Some(3));

    stream.end(Some(3));
    assert_eq!(stream.next_event().await, None);
}

#[tokio::test]
async fn delivers_events_to_waiting_consumers_in_registration_order() {
    let stream = EventStream::<i32, i32>::new(|_| false, |event| *event);
    let s1 = stream.clone();
    let s2 = stream.clone();

    let first_fut = tokio::spawn(async move { s1.next_event().await });
    tokio::task::yield_now().await;
    let second_fut = tokio::spawn(async move { s2.next_event().await });
    tokio::task::yield_now().await;

    stream.push(1);
    stream.push(2);

    assert_eq!(first_fut.await.unwrap(), Some(1));
    assert_eq!(second_fut.await.unwrap(), Some(2));
}

#[tokio::test]
async fn drains_buffered_events_after_end_and_resolves_explicit_result() {
    let stream = EventStream::<i32, String>::new(|_| false, |event| event.to_string());
    stream.push(1);
    stream.push(2);
    stream.end(Some("complete".to_string()));

    assert_eq!(stream.result().await, "complete");
    let events = stream.collect_all().await;
    assert_eq!(events, vec![1, 2]);
}

#[tokio::test]
async fn wakes_all_waiting_consumers_when_ended_without_result() {
    let stream = EventStream::<i32, i32>::new(|_| false, |event| *event);
    let s1 = stream.clone();
    let s2 = stream.clone();

    let first_fut = tokio::spawn(async move { s1.next_event().await });
    let second_fut = tokio::spawn(async move { s2.next_event().await });
    tokio::task::yield_now().await;

    stream.end(None);

    assert_eq!(first_fut.await.unwrap(), None);
    assert_eq!(second_fut.await.unwrap(), None);
}

#[tokio::test]
async fn sets_duration_ms_on_final_done_error_or_end_message() {
    let done = AssistantMessageEventStream::new();
    let answer = make_message(now_millis(), None);
    tokio::time::sleep(Duration::from_millis(20)).await;
    done.push(AssistantMessageEvent::Done {
        reason: StopReason::Stop,
        message: answer,
    });
    let done_result = done.result().await;
    assert!(done_result.duration_ms.unwrap() >= 15);
    let events = done.collect_all().await;
    match &events[0] {
        AssistantMessageEvent::Done { message, .. } => {
            assert_eq!(message.duration_ms, done_result.duration_ms);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let failed = AssistantMessageEventStream::new();
    let mut error = make_message(now_millis(), None);
    error.stop_reason = StopReason::Error;
    failed.push(AssistantMessageEvent::Error {
        reason: StopReason::Error,
        error,
    });
    assert!(failed.result().await.duration_ms.is_some());

    let ended = AssistantMessageEventStream::new();
    let result = make_message(now_millis(), None);
    ended.end(Some(result));
    assert!(ended.result().await.duration_ms.is_some());
}

#[tokio::test]
async fn keeps_existing_duration_so_forwarding_stream_preserves_inner_measurement() {
    let outer = AssistantMessageEventStream::new();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let inner = AssistantMessageEventStream::new();
    let answer = make_message(now_millis(), None);
    inner.push(AssistantMessageEvent::Done {
        reason: StopReason::Stop,
        message: answer,
    });
    let measured = inner.result().await;
    let measured_ms = measured.duration_ms.unwrap();
    outer.push(AssistantMessageEvent::Done {
        reason: StopReason::Stop,
        message: measured,
    });
    assert_eq!(outer.result().await.duration_ms, Some(measured_ms));
    assert!(measured_ms < 20);

    let preset = make_message(now_millis(), Some(1234));
    let preset_stream = AssistantMessageEventStream::new();
    preset_stream.push(AssistantMessageEvent::Done {
        reason: StopReason::Stop,
        message: preset,
    });
    assert_eq!(preset_stream.result().await.duration_ms, Some(1234));
}

#[tokio::test]
async fn leaves_message_untimed_when_started_before_stream() {
    let fetched = make_message(now_millis().saturating_sub(60_000), None);
    let stream = AssistantMessageEventStream::new();
    stream.push(AssistantMessageEvent::Done {
        reason: StopReason::Stop,
        message: fetched,
    });
    assert_eq!(stream.result().await.duration_ms, None);
}

#[tokio::test]
async fn does_not_time_message_pushed_after_stream_completed() {
    let stream = AssistantMessageEventStream::new();
    stream.push(AssistantMessageEvent::Done {
        reason: StopReason::Stop,
        message: make_message(now_millis(), None),
    });
    let late = make_message(now_millis(), None);
    stream.push(AssistantMessageEvent::Done {
        reason: StopReason::Stop,
        message: late,
    });
    let events = stream.collect_all().await;
    assert_eq!(events.len(), 1);
}
