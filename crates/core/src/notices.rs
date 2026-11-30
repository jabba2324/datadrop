//! Messages a server sends while a statement runs, besides its results:
//! PostgreSQL's notices and warnings (`RAISE NOTICE`, "already exists, skipping"),
//! SQL Server's informational messages (`PRINT`).
//!
//! SQL Server's driver hands them over directly. sqlx only logs PostgreSQL's, as
//! `tracing` events with the target `sqlx::postgres::notice`, so [`layer`] catches
//! those and files each under the [`Collector`] whose span it was logged in.
//! Front-ends install the layer; without it there are no PostgreSQL notices.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::{Context, Filter};
use tracing_subscriber::registry::LookupSpan;

/// One message from the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerMessage {
    /// The statement it came with (its position in the script, from 0).
    pub statement: usize,
    /// `NOTICE`, `WARNING`, `INFO`...
    pub severity: String,
    pub text: String,
}

const TARGET: &str = "sqlx::postgres::notice";
const SPAN: &str = "datadrop_collect";

static NEXT: AtomicU64 = AtomicU64::new(1);
/// Each collector's notices so far, as (severity, text).
type Sinks = HashMap<u64, Vec<(String, String)>>;

static SINKS: LazyLock<Mutex<Sinks>> = LazyLock::new(Default::default);

/// Collects the PostgreSQL notices logged inside its [`span`](Self::span).
pub struct Collector {
    id: u64,
}

impl Collector {
    pub fn new() -> Self {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        SINKS.lock().expect("notice sinks").insert(id, vec![]);
        Self { id }
    }

    /// Run the statement in this span.
    pub fn span(&self) -> tracing::Span {
        tracing::info_span!(target: "datadrop::notices", SPAN, collector = self.id)
    }

    /// The notices so far, as (severity, text).
    pub fn take(&self) -> Vec<(String, String)> {
        SINKS
            .lock()
            .expect("notice sinks")
            .get_mut(&self.id)
            .map(std::mem::take)
            .unwrap_or_default()
    }
}

impl Default for Collector {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        SINKS.lock().expect("notice sinks").remove(&self.id);
    }
}

/// The `tracing` layer that catches PostgreSQL's notices. It sees only those and
/// the collectors' spans, so it costs nothing elsewhere.
pub fn layer<S>() -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    NoticeLayer.with_filter(Only)
}

struct Only;

impl<S> Filter<S> for Only {
    fn enabled(&self, meta: &tracing::Metadata<'_>, _: &Context<'_, S>) -> bool {
        meta.target() == TARGET || meta.name() == SPAN
    }

    fn callsite_enabled(
        &self,
        meta: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        if meta.target() == TARGET || meta.name() == SPAN {
            tracing::subscriber::Interest::always()
        } else {
            tracing::subscriber::Interest::never()
        }
    }
}

struct NoticeLayer;

/// The collector a span was made for.
struct CollectorId(u64);

impl<S> Layer<S> for NoticeLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if attrs.metadata().name() != SPAN {
            return;
        }
        let mut v = Fields::default();
        attrs.record(&mut v);
        if let (Some(c), Some(span)) = (v.collector, ctx.span(id)) {
            span.extensions_mut().insert(CollectorId(c));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if event.metadata().target() != TARGET {
            return;
        }
        let Some(scope) = ctx.event_scope(event) else {
            return;
        };
        let Some(collector) = scope
            .into_iter()
            .find_map(|s| s.extensions().get::<CollectorId>().map(|c| c.0))
        else {
            return;
        };
        let mut v = Fields::default();
        event.record(&mut v);
        let severity = match *event.metadata().level() {
            tracing::Level::ERROR => "ERROR",
            tracing::Level::WARN => "WARNING",
            tracing::Level::INFO => "NOTICE",
            tracing::Level::DEBUG => "DEBUG",
            tracing::Level::TRACE => "INFO",
        };
        if let Some(sink) = SINKS.lock().expect("notice sinks").get_mut(&collector) {
            sink.push((severity.to_owned(), v.message.unwrap_or_default()));
        }
    }
}

#[derive(Default)]
struct Fields {
    collector: Option<u64>,
    message: Option<String>,
}

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "collector" {
            self.collector = Some(value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::Instrument;
    use tracing_subscriber::layer::SubscriberExt;

    #[tokio::test]
    async fn files_notices_under_their_collector() {
        let subscriber = tracing_subscriber::registry().with(layer());
        let _guard = tracing::subscriber::set_default(subscriber);
        let a = Collector::new();
        let b = Collector::new();
        async {
            tracing::info!(target: "sqlx::postgres::notice", message = "table \"t\" already exists, skipping");
            tracing::warn!(target: "sqlx::postgres::notice", message = "careful");
            tracing::info!(target: "elsewhere", message = "not a notice");
        }
        .instrument(a.span())
        .await;
        tracing::info!(target: "sqlx::postgres::notice", message = "outside");
        assert_eq!(
            a.take(),
            [
                (
                    "NOTICE".into(),
                    "table \"t\" already exists, skipping".into()
                ),
                ("WARNING".into(), "careful".into())
            ]
        );
        assert!(a.take().is_empty());
        assert!(b.take().is_empty());
    }
}
