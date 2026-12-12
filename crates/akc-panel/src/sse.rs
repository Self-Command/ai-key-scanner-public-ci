//! Server-Sent Events (Task 5.8, first phase).
//!
//! Two streams with deliberately different bytes (`DESIGN.md` 5.6):
//!
//! * `GET /api/events/stream` 閳?first frame is
//!   `event: ready\ndata: {"status":"connected"}`, every later frame is
//!   data-only `data: {"topic":..,"data":..,"ts":..}`, with `: heartbeat`
//!   after 15 idle seconds.  There is no history and no `id:` field.
//! * `GET /api/runs/{run_id}/events/stream` 閳?`id:`/`event:`/`data:` frames,
//!   replayed from the `runevent` table after `?after_id=`, followed by live
//!   `run.event`/`run.status` wake-ups, and closed once the run is terminal and
//!   no event remains.
//!
//! Both use the same in-process [`Realtime`] broker: a bounded broadcast
//! channel of capacity 500, so a slow consumer drops its oldest message instead
//! of blocking a publisher (`realtime.py`).

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use futures::stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::app::{ApiError, ApiQuery, ApiResult, AppState};
use crate::auth::CurrentUser;
use crate::store::{RunEventRecord, RunStore, is_terminal_status};

/// Messages a slow subscriber may fall behind before the oldest is dropped.
pub const REALTIME_CAPACITY: usize = 500;

/// First frame of `/api/events/stream`, byte for byte
/// (`fixtures/api/sse/events-stream.txt`).
pub const PANEL_READY_FRAME: &str = "event: ready\ndata: {\"status\":\"connected\"}\n\n";

/// Idle frame sent by both streams after 15 seconds without a message.
pub const HEARTBEAT_FRAME: &str = ": heartbeat\n\n";

/// Maximum `runevent` rows fetched per replay batch inside the run stream.
const RUN_EVENT_BATCH: i64 = 200;

/// One broker message.
///
/// Serialized as `{"topic": ..., "data": ..., "ts": <unix seconds>}`, which is
/// the 0.3.0 `RealtimeBroker.publish` shape.  Whitespace differs from Python's
/// `json.dumps` (compact here); the JSON value is identical.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Event topic, e.g. `run.status`.
    pub topic: String,
    /// Topic payload.
    pub data: Value,
    /// Publication instant as Unix seconds with sub-second precision.
    pub ts: f64,
}

/// Fan-out broker shared by both SSE endpoints.
#[derive(Debug, Clone)]
pub struct Realtime {
    sender: broadcast::Sender<Message>,
}

impl Default for Realtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Realtime {
    /// Create a broker with a 500-message buffer per subscriber.
    #[must_use]
    pub fn new() -> Self {
        let (sender, _receiver) = broadcast::channel(REALTIME_CAPACITY);
        Self { sender }
    }

    /// Subscribe to every topic; the broker has no topic filtering
    /// (`DESIGN.md` 5.6).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<Message> {
        self.sender.subscribe()
    }

    /// Publish one message; returns the number of live subscribers.
    ///
    /// Publishing with no subscriber is not an error.
    pub fn publish(&self, topic: &str, data: Value) -> usize {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64());
        self.sender
            .send(Message {
                topic: topic.to_owned(),
                data,
                ts,
            })
            .unwrap_or(0)
    }

    /// Number of open subscriptions (tests and metrics).
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

/// `GET /api/events/stream`: ready frame, then data-only frames.
pub async fn panel_stream(State(state): State<AppState>, _user: CurrentUser) -> Response {
    let cursor = PanelCursor {
        receiver: state.realtime.subscribe(),
        heartbeat: state.config.heartbeat,
        ready: false,
    };
    let stream = stream::unfold(cursor, |mut cursor| async move {
        if !cursor.ready {
            cursor.ready = true;
            return Some((
                Ok::<Bytes, Infallible>(Bytes::from_static(PANEL_READY_FRAME.as_bytes())),
                cursor,
            ));
        }
        loop {
            match tokio::time::timeout(cursor.heartbeat, cursor.receiver.recv()).await {
                Ok(Ok(message)) => {
                    let payload =
                        serde_json::to_string(&message).unwrap_or_else(|_| "null".to_owned());
                    let frame = format!("data: {payload}\n\n");
                    return Some((Ok(Bytes::from(frame)), cursor));
                }
                // Dropped oldest message on a slow consumer: keep streaming.
                Ok(Err(RecvError::Lagged(_))) => continue,
                Ok(Err(RecvError::Closed)) => return None,
                Err(_) => {
                    return Some((Ok(Bytes::from_static(HEARTBEAT_FRAME.as_bytes())), cursor));
                }
            }
        }
    });
    sse_response(Body::from_stream(stream))
}

struct PanelCursor {
    receiver: broadcast::Receiver<Message>,
    heartbeat: Duration,
    ready: bool,
}

/// Query of `GET /api/runs/{run_id}/events/stream`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AfterIdQuery {
    /// Replay events with a larger database id.
    pub after_id: Option<i64>,
}

/// `GET /api/runs/{run_id}/events/stream`.
///
/// # Errors
///
/// `404 {"detail":"run not found"}` before the stream is established, `422`
/// for a negative cursor.
pub async fn run_events_stream(
    State(state): State<AppState>,
    _user: CurrentUser,
    Path(run_id): Path<String>,
    ApiQuery(query): ApiQuery<AfterIdQuery>,
) -> ApiResult<Response> {
    let after_id = query.after_id.unwrap_or(0);
    if after_id < 0 {
        return Err(ApiError::validation_field(
            "after_id",
            "Input should be greater than or equal to 0",
        ));
    }
    if state
        .run_store
        .get_run(&run_id)
        .await
        .map_err(|error| ApiError::from_store(&error, "sse.get_run"))?
        .is_none()
    {
        return Err(ApiError::not_found("run not found"));
    }
    let cursor = RunCursor {
        store: Arc::clone(&state.run_store),
        receiver: state.realtime.subscribe(),
        heartbeat: state.config.heartbeat,
        run_id,
        last_id: after_id,
        pending: VecDeque::new(),
        finished: false,
    };
    let stream = stream::unfold(cursor, |mut cursor| async move {
        loop {
            if cursor.finished {
                return None;
            }
            if let Some(event) = cursor.pending.pop_front() {
                return Some((Ok::<Bytes, Infallible>(event_frame(&event)), cursor));
            }
            match cursor
                .store
                .list_events(&cursor.run_id, cursor.last_id, RUN_EVENT_BATCH)
                .await
            {
                Ok(events) if !events.is_empty() => {
                    cursor.last_id = events[events.len() - 1].id;
                    cursor.pending.extend(events);
                    continue;
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, run_id = %cursor.run_id, "run event replay failed");
                    return None;
                }
            }
            match cursor.store.run_status(&cursor.run_id).await {
                Ok(Some(status)) if is_terminal_status(&status) => {
                    return None;
                }
                Ok(None) => {
                    return None;
                }
                Ok(Some(_)) => {}
                Err(error) => {
                    tracing::warn!(%error, run_id = %cursor.run_id, "run status read failed");
                    return None;
                }
            }
            match tokio::time::timeout(cursor.heartbeat, cursor.receiver.recv()).await {
                Ok(Ok(message)) => {
                    if matches!(message.topic.as_str(), "run.event" | "run.status")
                        && message.data.get("run_id").and_then(Value::as_str)
                            == Some(cursor.run_id.as_str())
                    {
                        continue;
                    }
                    continue;
                }
                Ok(Err(RecvError::Lagged(_))) => continue,
                Ok(Err(RecvError::Closed)) => {
                    return None;
                }
                Err(_) => {
                    return Some((Ok(Bytes::from_static(HEARTBEAT_FRAME.as_bytes())), cursor));
                }
            }
        }
    });
    Ok(sse_response(Body::from_stream(stream)))
}

struct RunCursor {
    store: Arc<dyn RunStore>,
    receiver: broadcast::Receiver<Message>,
    heartbeat: Duration,
    run_id: String,
    last_id: i64,
    pending: VecDeque<RunEventRecord>,
    finished: bool,
}

fn event_frame(event: &RunEventRecord) -> Bytes {
    let payload = serde_json::to_string(&event.payload).unwrap_or_else(|_| "null".to_owned());
    Bytes::from(format!(
        "id: {}\nevent: {}\ndata: {payload}\n\n",
        event.id, event.event
    ))
}

fn sse_response(body: Body) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(
            CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        )
        .header(CACHE_CONTROL, HeaderValue::from_static("no-cache"))
        .header(CONNECTION, HeaderValue::from_static("keep-alive"))
        .header("x-accel-buffering", HeaderValue::from_static("no"))
        .body(body)
        .expect("the static SSE response is always valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    #[test]
    fn panel_messages_serialize_as_topic_data_ts() {
        let message = Message {
            topic: "run.status".to_owned(),
            data: json!({"run_id": "abc", "status": "running"}),
            ts: 1.1,
        };
        let serialized = serde_json::to_string(&message).expect("message serializes");
        assert_eq!(
            serialized,
            r#"{"topic":"run.status","data":{"run_id":"abc","status":"running"},"ts":1.1}"#
        );
    }

    #[test]
    fn ready_and_heartbeat_frames_are_byte_exact() {
        assert_eq!(
            PANEL_READY_FRAME,
            "event: ready\ndata: {\"status\":\"connected\"}\n\n"
        );
        assert_eq!(HEARTBEAT_FRAME, ": heartbeat\n\n");
    }

    #[test]
    fn run_event_frames_are_id_event_data() {
        let event = RunEventRecord {
            id: 3,
            seq: 3,
            event: "finding".to_owned(),
            payload: json!({"event": "finding", "provider": "openai"}),
            created_at: Utc::now(),
        };
        let frame = event_frame(&event);
        let rendered = String::from_utf8(frame.to_vec()).expect("frames are UTF-8");
        assert_eq!(
            rendered,
            "id: 3\nevent: finding\ndata: {\"event\":\"finding\",\"provider\":\"openai\"}\n\n"
        );
        assert!(!rendered.contains("retry:"));
    }

    #[tokio::test]
    async fn broker_drops_the_oldest_message_for_a_slow_consumer() {
        let realtime = Realtime::new();
        let mut receiver = realtime.subscribe();
        // tokio rounds the requested capacity up to the next power of two.
        for index in 0..(REALTIME_CAPACITY.next_power_of_two() + 10) {
            realtime.publish("run.event", json!({"index": index}));
        }
        assert!(matches!(
            receiver.recv().await,
            Err(RecvError::Lagged(dropped)) if dropped > 0
        ));
    }

    #[test]
    fn broker_publishes_without_subscribers() {
        let realtime = Realtime::new();
        assert_eq!(realtime.publish("run.status", json!({})), 0);
        assert_eq!(realtime.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn broker_timestamps_are_unix_seconds_and_advance() {
        let realtime = Realtime::new();
        let mut receiver = realtime.subscribe();
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs_f64();
        realtime.publish("run.event", json!({"n": 1}));
        let first = receiver.recv().await.expect("first message");
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs_f64();
        assert!(first.ts >= before && first.ts <= after);

        std::thread::sleep(Duration::from_millis(5));
        realtime.publish("run.event", json!({"n": 2}));
        let second = receiver.recv().await.expect("second message");
        assert!(second.ts > first.ts);
    }
}
