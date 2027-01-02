use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Local;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

#[derive(Debug, Clone)]
pub struct SseEvent {
    pub event_type: String,
    pub data: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogEntry {
    pub id: u64,
    pub timestamp: String,
    pub epoch: f64,
    pub level: String,
    pub logger: String,
    pub message: String,
}

pub struct EventHub {
    tx: broadcast::Sender<SseEvent>,
}

impl EventHub {
    pub fn new(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(capacity.max(16));
        Self { tx }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SseEvent> {
        self.tx.subscribe()
    }

    pub fn publish_json(&self, event_type: &str, payload: &Value) {
        if self.tx.receiver_count() == 0 {
            return;
        }
        if let Ok(data) = serde_json::to_string(payload) {
            let _ = self.tx.send(SseEvent {
                event_type: event_type.to_string(),
                data,
            });
        }
    }

    pub fn publish<T: Serialize>(&self, event_type: &str, payload: &T) {
        if self.tx.receiver_count() == 0 {
            return;
        }
        if let Ok(data) = serde_json::to_string(payload) {
            let _ = self.tx.send(SseEvent {
                event_type: event_type.to_string(),
                data,
            });
        }
    }
}

pub struct LogRingBuffer {
    entries: Mutex<VecDeque<LogEntry>>,
    capacity: usize,
    seq: AtomicU64,
    hub: Arc<EventHub>,
}

impl LogRingBuffer {
    pub fn new(hub: Arc<EventHub>, capacity: usize) -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(capacity)),
            capacity,
            seq: AtomicU64::new(0),
            hub,
        }
    }

    pub fn push(&self, level: &str, logger: &str, message: String) {
        let id = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Local::now();
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| (d.as_secs_f64() * 1000.0).round() / 1000.0)
            .unwrap_or(0.0);
        let bounded_msg = if message.chars().count() > 1024 {
            let mut s: String = message.chars().take(1024).collect();
            s.push_str("…[truncated]");
            s
        } else {
            message
        };
        let entry = LogEntry {
            id,
            timestamp: now.format("%Y-%m-%d %H:%M:%S").to_string(),
            epoch,
            level: level.to_ascii_uppercase(),
            logger: logger.to_string(),
            message: bounded_msg,
        };
        if let Ok(mut buf) = self.entries.lock() {
            if buf.len() >= self.capacity {
                buf.pop_front();
            }
            buf.push_back(entry.clone());
        }
        self.hub.publish("log", &entry);
    }

    pub fn recent(&self, limit: usize, level: Option<&str>) -> Vec<LogEntry> {
        let min_rank = level
            .map(|l| l.trim().to_ascii_uppercase())
            .filter(|l| !l.is_empty() && l != "ALL")
            .map(|l| level_rank(&l))
            .unwrap_or(0);

        let Ok(buf) = self.entries.lock() else {
            return Vec::new();
        };
        let filtered: Vec<LogEntry> = buf
            .iter()
            .filter(|e| level_rank(&e.level) >= min_rank)
            .cloned()
            .collect();
        let take = limit.clamp(1, self.capacity);
        let start = filtered.len().saturating_sub(take);
        filtered[start..].to_vec()
    }
}

fn level_rank(level: &str) -> u8 {
    match level {
        "DEBUG" | "TRACE" => 10,
        "INFO" => 20,
        "WARN" | "WARNING" => 30,
        "ERROR" => 40,
        "CRITICAL" => 50,
        _ => 0,
    }
}

pub struct RingBufferLogLayer {
    buffer: Arc<LogRingBuffer>,
}

impl RingBufferLogLayer {
    pub fn new(buffer: Arc<LogRingBuffer>) -> Self {
        Self { buffer }
    }
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: Vec<String>,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

impl<S: Subscriber> Layer<S> for RingBufferLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let msg = if visitor.fields.is_empty() {
            visitor.message
        } else if visitor.message.is_empty() {
            visitor.fields.join(" ")
        } else {
            format!("{} ({})", visitor.message, visitor.fields.join(", "))
        };
        let level = match meta.level().as_str() {
            "WARN" => "WARNING",
            other => other,
        };
        self.buffer.push(level, meta.target(), msg);
    }
}
