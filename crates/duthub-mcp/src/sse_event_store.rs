//! Bounded in-memory SSE event store backing Streamable HTTP session resume.
//!
//! rmcp's `LocalSessionManager` routes every request response through a
//! request-wise SSE channel and evicts the completed channel cache shortly
//! after the response is handed to the HTTP layer. When a client abandons the
//! POST connection before fully consuming the stream — the observed failure
//! mode for large IO-tool responses (`log_segment_read`, `resources/read`,
//! `log_export`) — the channel send fails silently and the response survives
//! only in that short-lived cache. A client that reconnects with
//! `Last-Event-ID` (SEP-1699) afterwards finds nothing to replay and can only
//! wait out its own request timeout.
//!
//! Attaching this store to the session manager makes every SSE event (the
//! `retry` priming and JSON-RPC response alike) persist in memory for a
//! retention window, so a reconnecting client replays the missed response
//! instead of hanging. The store is bounded by total bytes and per-event age
//! and is shared per HTTP listener.
//!
//! # Security property
//!
//! Event IDs are unguessable v4 UUIDs. rmcp's resume path replays purely by
//! `Last-Event-ID` — `LocalSessionManager::resume` never binds the id to the
//! caller's session, and the tower layer only requires *a* live session, so
//! any valid credential could self-initialize a session and replay another
//! credential's retained responses if ids were enumerable. Random ids turn
//! each event id into a bearer-style secret that is only visible on the SSE
//! connection of the session that produced it.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rmcp::transport::streamable_http_server::session::ServerSseMessage;
use rmcp::transport::streamable_http_server::session::store::{
    EventId, EventStore, EventStoreError, EventStream, StreamId,
};

/// A single retained SSE event with its assigned globally-unique event ID.
struct StoredEvent {
    event_id: EventId,
    message: ServerSseMessage,
}

/// Retained events for one SSE stream, oldest first.
struct StreamRecord {
    events: VecDeque<StoredEvent>,
    total_bytes: usize,
    last_store_at: Instant,
}

#[derive(Default)]
struct StoreInner {
    streams: HashMap<StreamId, StreamRecord>,
    /// Index from event ID to its stream, so a resume request can locate the
    /// stream without the client knowing the stream ID.
    event_streams: HashMap<EventId, StreamId>,
    total_bytes: usize,
}

/// Bounded in-memory [`EventStore`] for SEP-1699 `Last-Event-ID` resume.
///
/// Every stored event gets a unique opaque ID; replays locate the owning
/// stream from that ID and yield only strictly later events of the same
/// stream. Retention is bounded two ways: streams whose newest event aged out
/// of `max_event_age` are dropped lazily, and once `max_total_bytes` is
/// exceeded whole streams are dropped oldest-first. The stream receiving the
/// current event is never evicted by that insert, so the most recent response
/// stays recoverable even under budget pressure.
pub(crate) struct BoundedSseEventStore {
    inner: Mutex<StoreInner>,
    max_event_age: Duration,
    max_total_bytes: usize,
}

impl BoundedSseEventStore {
    pub(crate) fn new(max_event_age: Duration, max_total_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(StoreInner::default()),
            max_event_age,
            max_total_bytes,
        }
    }

    /// Approximate the retained size of an event: the JSON-RPC payload
    /// dominates, plus a fixed allowance for the SSE frame around it.
    fn event_bytes(event: &ServerSseMessage) -> usize {
        let payload = event.message.as_ref().map_or(0, |message| {
            serde_json::to_vec(message.as_ref()).map_or(64, |encoded| encoded.len())
        });
        payload + 64
    }

    /// Evict streams whose newest event aged out of the retention window,
    /// then drop whole oldest streams until the byte budget holds again.
    /// `protected` names a stream that must survive this call (the one the
    /// caller just inserted into).
    fn evict(
        inner: &mut StoreInner,
        now: Instant,
        max_age: Duration,
        budget: usize,
        protected: Option<&str>,
    ) {
        let expired: Vec<StreamId> = inner
            .streams
            .iter()
            .filter(|(id, record)| {
                Some(id.as_str()) != protected
                    && now.duration_since(record.last_store_at) >= max_age
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            remove_stream(inner, &id);
        }
        while inner.total_bytes > budget {
            let oldest = inner
                .streams
                .iter()
                .filter(|(id, _)| Some(id.as_str()) != protected)
                .min_by_key(|(_, record)| record.last_store_at)
                .map(|(id, _)| id.clone());
            let Some(oldest) = oldest else {
                break;
            };
            remove_stream(inner, &oldest);
        }
    }
}

fn remove_stream(inner: &mut StoreInner, stream_id: &StreamId) {
    let Some(record) = inner.streams.remove(stream_id) else {
        return;
    };
    inner.total_bytes -= record.total_bytes;
    for event in &record.events {
        inner.event_streams.remove(&event.event_id);
    }
}

impl fmt::Debug for BoundedSseEventStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Event payloads can be large responses; never dump them in Debug.
        let snapshot = self.inner.lock().expect("sse event store lock poisoned");
        f.debug_struct("BoundedSseEventStore")
            .field("streams", &snapshot.streams.len())
            .field("total_bytes", &snapshot.total_bytes)
            .field("max_event_age_secs", &self.max_event_age.as_secs())
            .field("max_total_bytes", &self.max_total_bytes)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl EventStore for BoundedSseEventStore {
    async fn store_event(
        &self,
        stream_id: &str,
        event: &ServerSseMessage,
    ) -> Result<EventId, EventStoreError> {
        // The lock is held across no await points: everything here is
        // in-memory and the rmcp caller commits the returned event ID to the
        // wire right after this call resolves.
        let mut inner = self.inner.lock().expect("sse event store lock poisoned");
        let bytes = Self::event_bytes(event);
        // Event IDs must be unguessable: rmcp replays purely by Last-Event-ID
        // without binding it to the caller's session (see
        // `LocalSessionManager::resume`), so an enumerable id would let any
        // valid credential on this listener replay other credentials' session
        // responses. A v4 UUID (122 bits of randomness) makes each id a
        // bearer-style secret visible only on the owning SSE connection.
        let event_id = format!("duthub-{}", uuid::Uuid::new_v4().simple());
        inner.total_bytes += bytes;
        let record = inner
            .streams
            .entry(stream_id.to_owned())
            .or_insert_with(|| StreamRecord {
                events: VecDeque::new(),
                total_bytes: 0,
                last_store_at: Instant::now(),
            });
        record.events.push_back(StoredEvent {
            event_id: event_id.clone(),
            message: event.clone(),
        });
        record.total_bytes += bytes;
        record.last_store_at = Instant::now();
        inner
            .event_streams
            .insert(event_id.clone(), stream_id.to_owned());
        Self::evict(
            &mut inner,
            Instant::now(),
            self.max_event_age,
            self.max_total_bytes,
            Some(stream_id),
        );
        Ok(event_id)
    }

    async fn replay_events_after(
        &self,
        last_event_id: &str,
    ) -> Result<EventStream, EventStoreError> {
        let snapshot = {
            let inner = self.inner.lock().expect("sse event store lock poisoned");
            let Some(stream_id) = inner.event_streams.get(last_event_id) else {
                // Unknown or already-evicted event: report that nothing is
                // replayable instead of returning a silently empty stream.
                return Err(
                    format!("resume event id {last_event_id} is no longer retained").into(),
                );
            };
            let Some(record) = inner.streams.get(stream_id) else {
                return Err(
                    format!("resume event id {last_event_id} points at a dropped stream").into(),
                );
            };
            let Some(seen) = record
                .events
                .iter()
                .position(|event| event.event_id == last_event_id)
            else {
                return Err(
                    format!("resume event id {last_event_id} is no longer retained").into(),
                );
            };
            record
                .events
                .iter()
                .skip(seen + 1)
                .map(|event| event.message.clone())
                .collect::<Vec<_>>()
        };
        if !snapshot.is_empty() {
            // A non-empty replay means the client disconnected before fully
            // consuming a stream whose events were already generated; log it
            // so silent response drops become observable in the field.
            eprintln!(
                "[mcp] SSE resume after {last_event_id}: replaying {} buffered event(s)",
                snapshot.len()
            );
        }
        // A finite replay stream: once drained, the client's reconnect
        // completes and it can issue its next POST.
        Ok(Box::pin(futures::stream::iter(snapshot)) as EventStream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use rmcp::model::{RequestId, ServerJsonRpcMessage, ServerResult};

    fn response_event(id: i64) -> ServerSseMessage {
        ServerSseMessage::from_message(ServerJsonRpcMessage::response(
            ServerResult::empty(()),
            RequestId::Number(id),
        ))
    }

    async fn store_dummy(store: &BoundedSseEventStore, stream: &str, id: i64) -> EventId {
        store
            .store_event(stream, &response_event(id))
            .await
            .expect("store event")
    }

    async fn replay(store: &BoundedSseEventStore, last: &str) -> Result<Vec<String>, String> {
        let stream = store
            .replay_events_after(last)
            .await
            .map_err(|e| e.to_string())?;
        Ok(stream
            .map(|message| message.event_id.unwrap_or_default())
            .collect()
            .await)
    }

    #[tokio::test]
    async fn replay_returns_only_later_events_of_the_same_stream() {
        let store = BoundedSseEventStore::new(Duration::from_secs(600), 64 * 1024 * 1024);
        let first = store_dummy(&store, "stream-a", 1).await;
        let _second = store_dummy(&store, "stream-a", 2).await;
        let _other = store_dummy(&store, "stream-b", 3).await;

        let replayed = replay(&store, &first).await.expect("replay");
        assert_eq!(replayed.len(), 1, "only stream-a's later event replays");
    }

    #[tokio::test]
    async fn unknown_event_id_is_an_error_not_an_empty_stream() {
        let store = BoundedSseEventStore::new(Duration::from_secs(600), 64 * 1024 * 1024);
        assert!(
            replay(&store, "duthub-0123456789abcdef0123456789abcdef")
                .await
                .is_err(),
            "evicted or unknown ids must not silently replay nothing"
        );
    }

    #[tokio::test]
    async fn event_ids_are_unguessable_and_never_sequential() {
        // Regression for the cross-credential replay vector: rmcp replays by
        // Last-Event-ID without session binding, so ids must not be
        // enumerable (`duthub-1`, `duthub-2`, ...).
        let store = BoundedSseEventStore::new(Duration::from_secs(600), 64 * 1024 * 1024);
        let mut ids = Vec::new();
        for seq in 0..8 {
            ids.push(store_dummy(&store, "stream-a", seq).await);
        }
        let unique = ids.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), ids.len(), "event ids must be unique");
        for id in &ids {
            let Some(random_part) = id.strip_prefix("duthub-") else {
                panic!("event id keeps the duthub- prefix: {id}");
            };
            assert_eq!(
                random_part.len(),
                32,
                "random part must be a full v4-uuid simple form: {id}"
            );
            assert!(
                random_part.chars().all(|ch| ch.is_ascii_hexdigit()),
                "random part must be hex, not a decimal counter: {id}"
            );
            assert!(
                !random_part.chars().all(|ch| ch.is_ascii_digit()),
                "an all-decimal id would be enumerable: {id}"
            );
        }
    }

    #[tokio::test]
    async fn byte_budget_drops_oldest_stream_but_keeps_the_current_one() {
        let store = BoundedSseEventStore::new(Duration::from_secs(600), 1024);
        let first_of_a = store_dummy(&store, "stream-a", 1).await;
        for seq in 2..20 {
            let _ = store_dummy(&store, "stream-a", seq).await;
        }
        // The budget is exceeded by stream-a alone (single-stream inserts
        // protect it); the next insert into stream-b evicts stream-a entirely.
        let stored_b = store_dummy(&store, "stream-b", 1).await;
        assert!(
            store.inner.lock().unwrap().total_bytes <= 1024,
            "budget must hold after eviction"
        );
        assert!(
            replay(&store, &first_of_a).await.is_err(),
            "evicted stream must no longer replay"
        );
        let replayed = replay(&store, &stored_b).await.expect("replay");
        assert!(replayed.is_empty(), "no events exist after the newest one");
    }

    #[tokio::test]
    async fn aged_out_streams_are_removed() {
        let store = BoundedSseEventStore::new(Duration::from_millis(1), 64 * 1024 * 1024);
        let first = store_dummy(&store, "stream-a", 1).await;
        std::thread::sleep(Duration::from_millis(5));
        // The next store triggers eviction of the aged-out stream-a; stream-b
        // is protected, so stream-a disappears entirely.
        let _ = store_dummy(&store, "stream-b", 2).await;
        assert!(replay(&store, &first).await.is_err());
    }
}
