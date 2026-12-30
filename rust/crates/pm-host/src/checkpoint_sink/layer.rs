use super::*;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

struct RequestIdExtension(String);

#[derive(Default)]
struct RequestIdVisitor {
    request_id: Option<String>,
}

impl Visit for RequestIdVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "request_id" && !value.is_empty() {
            self.request_id = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "request_id" && self.request_id.is_none() {
            let formatted = format!("{value:?}");
            let trimmed = formatted.trim_matches('"');
            if !trimmed.is_empty() {
                self.request_id = Some(trimmed.to_string());
            }
        }
    }
}

#[derive(Default)]
struct CheckpointJsonVisitor {
    json: Option<String>,
}

impl Visit for CheckpointJsonVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "checkpoint_json" {
            self.json = Some(value.to_string());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "checkpoint_json" && self.json.is_none() {
            self.json = Some(format!("{value:?}"));
        }
    }
}

impl<S> Layer<S> for CheckpointLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let mut visitor = RequestIdVisitor::default();
        attrs.record(&mut visitor);
        if let Some(rid) = visitor.request_id {
            if let Some(span) = ctx.span(id) {
                span.extensions_mut().insert(RequestIdExtension(rid));
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if !self.enabled.load(Ordering::Relaxed) || event.metadata().target() != CHECKPOINT_TARGET {
            return;
        }
        let mut visitor = CheckpointJsonVisitor::default();
        event.record(&mut visitor);
        let Some(raw) = visitor.json else {
            return;
        };

        let span_rid = ctx.event_scope(event).and_then(|scope| {
            for span in scope {
                if let Some(ext) = span.extensions().get::<RequestIdExtension>() {
                    return Some(ext.0.clone());
                }
            }
            None
        });

        let line = self.enrich_line(&raw, span_rid.as_deref());
        if let Some(writer) = &self.writer {
            if let Ok(mut guard) = writer.lock() {
                guard.write_line(&line);
            }
        }
        #[cfg(unix)]
        if let Some(channel) = &self.archive_channel {
            if let Ok(guard) = channel.tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    if tx.try_send(line).is_err() {
                        let count = channel.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                        if count == 1 || count.is_multiple_of(1000) {
                            eprintln!("pm_archive diagnostic_queue_dropped count={count}");
                        }
                    }
                }
            }
        }
    }
}
