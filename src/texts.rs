//! Texts and chat messages on a ticket (S2-H2, `design/S2-S5-comms.md` 2.3.3). A customer's first text opens a ticket
//! through Mail's inbound route of the text channel (a Comms Manager's route making Tickets: no code of Helpdesk's); the
//! agent answers by text (`outgoing.rs`, the template `helpdesk.text_reply`), and the platform files the customer's next
//! message on the ticket the answer was sent from. That message reaches the ticket's conversation here: the platform's
//! event `ferrum.message.received` names the ticket and the message (never the words), the message is read as the
//! system, and it is added as the customer's, once, reopening the ticket as a mailed reply does.

use crate::inbound::{self, Inbound};
use async_trait::async_trait;
use ferrum_kernel::messages::RECEIVED_TOPIC;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, EventSink, Kernel, Result};
use serde_json::Value;
use uuid::Uuid;

pub struct TextSink;

#[async_trait]
impl EventSink for TextSink {
    fn name(&self) -> &'static str {
        "texts"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        let (true, Some("Ticket"), Some(ticket)) = (ev.topic == RECEIVED_TOPIC, ev.entity.as_deref(), ev.record_id) else { return Ok(()) };
        let Some(send) = ev.payload["send"].as_str().and_then(|s| s.parse::<Uuid>().ok()) else { return Ok(()) };
        let schema = k.registry.schema(ev.tenant_id).await?;
        if schema.entity("Ticket").is_none() {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        if !outbox::first_time(&mut tx, ev.tenant_id, "helpdesk.texts", ev.id).await? {
            return Ok(());
        }
        let Some(m) = k.received_message(&mut tx, ev.tenant_id, send).await? else {
            tx.commit().await?;
            return Ok(());
        };
        let (from, text) = (m["from"].as_str().unwrap_or_default().to_string(), m["text"].as_str().unwrap_or_default().to_string());
        // The ticket, its row locked: two messages arriving together are added one after the other.
        let held: Option<(Option<String>, i64)> = sqlx::query_as(
            "select t.description, (select count(*) from e_ticket__conversation c where c.tenant_id = t.tenant_id and c.parent_id = t.id) \
             from e_ticket t where t.tenant_id = $1 and t.id = $2 for update of t",
        )
        .bind(ev.tenant_id)
        .bind(ticket)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((description, rows)) = held else {
            tx.commit().await?;
            return Ok(());
        };
        // The route's new ticket, made from this very message: its words are the description already.
        if rows == 0 && description.as_deref().map(str::trim) == Some(text.trim()) {
            tx.commit().await?;
            return Ok(());
        }
        let message = Inbound { from: from.clone(), text, ..Default::default() };
        inbound::append_with(k, &ctx, &mut tx, ticket, &message, &[], &from, &[]).await?;
        tx.commit().await?;
        Ok(())
    }
}

/// Whether a ticket's replies go by text or chat, and on which: its channel is Text or Chat and it has a number.
pub(crate) fn channel_of(doc: &ferrum_kernel::Doc) -> Option<(&'static str, String)> {
    let phone = doc.get("contact_phone").and_then(Value::as_str).filter(|p| !p.trim().is_empty())?;
    match doc.get("channel").and_then(Value::as_str) {
        Some("Text") => Some(("text", phone.to_string())),
        Some("Chat") => Some(("chat", phone.to_string())),
        _ => None,
    }
}
