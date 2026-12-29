//! Follows the engine's `tracing` spans.

use tracing::span::{Attributes, Id, Record};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use super::sink_of;
use super::span::{Recorded, Slot, State, started};
use crate::js::object;

pub(super) struct JsLayer;

impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for JsLayer {
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let parent = span.scope().skip(1).find_map(|p| started(&p));
        if parent.as_ref().is_some_and(|(sink, _)| !sink.wants(span.name())) {
            return;
        }

        let mut recorded = Recorded::default();
        attributes.record(&mut recorded);

        let (sink, parent) = match parent {
            Some(parent) => parent,
            None => {
                let instance = recorded.instance.as_deref();
                let Some(sink) = instance.and_then(sink_of) else { return };
                (sink, None)
            }
        };

        if sink.wants(span.name()) {
            let name = recorded.name.take().unwrap_or_else(|| span.name().to_owned());
            span.extensions_mut().insert(Slot::new(State::Waiting { sink, parent, name, recorded }));
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };

        let (otel, attributes) = {
            let mut ext = span.extensions_mut();
            let Some(slot) = ext.get_mut::<Slot>() else { return };

            match &mut *slot.0 {
                State::Waiting { name, recorded, .. } => {
                    values.record(recorded);
                    if let Some(n) = recorded.name.take() {
                        *name = n;
                    }

                    return;
                }
                State::Running(running) => {
                    let before = running.recorded.attributes.len();
                    values.record(&mut running.recorded);
                    (running.span.clone(), running.recorded.attributes[before..].to_vec())
                }
            }
        };

        if let Some(otel) = otel.filter(|_| !attributes.is_empty()) {
            let _ = otel.set_attributes(&object(&attributes));
        }
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            started(&span);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else { return };
        started(&span);

        let slot = span.extensions_mut().remove::<Slot>();
        if let Some(Slot(state)) = slot
            && let State::Running(running) = state.take()
        {
            running.end(span.name());
        }
    }
}
