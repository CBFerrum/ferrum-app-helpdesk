//! Surveys through Forms (S11-C5, `design/S11-S12-forms-sign.md`): when a ticket is solved, its customer is asked for a Net
//! Promoter or Customer Effort score by the published survey Support Settings name, and the score Forms reports is kept on
//! the ticket. Forms is asked through its own operation (`uses` in the connector `helpdesk_forms`, `Kernel::call_tx`, in the
//! ticket's transaction); there is no Rust dependency on it. Without the connector, or while no survey is named, a ticket
//! is solved as before, and a survey Forms refuses (not published, cooling, absent) never stops the ticket being solved.
//!
//! One invitation per resolution: the key is the ticket and how many times it was reopened, so a ticket reopened and
//! solved again is asked again, and the same save asked twice is asked once (Forms answers a repeat under a key as it did).

use crate::keys;
use async_trait::async_trait;
use ferrum_domain::util::{id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, Error, EventSink, HookCtx, Kernel, Result};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::str::FromStr;
use uuid::Uuid;

const CONNECTOR: &str = "helpdesk_forms";
const SEND: &str = "forms.form.send_survey";

/// Asks the customer of `ticket` for a score when this save solved it: from any stage but Resolved or Closed to Resolved.
pub(crate) async fn ask(hc: &mut HookCtx<'_>, ticket: &Doc, old: Option<&Doc>) -> Result<()> {
    let solved = s(ticket, "status") == Some("Resolved") && old.is_none_or(|o| !matches!(s(o, "status"), Some("Resolved" | "Closed")));
    if !solved || !hc.ctx.schema.packages.iter().any(|p| p == CONNECTOR) {
        return Ok(());
    }
    let (Some(number), Some(email)) = (id(ticket, "id"), s(ticket, "contact_email")) else { return Ok(()) };
    let sctx = sys(hc.ctx);
    let settings = hc.kernel.find_tx(&sctx, hc.tx, "SupportSettings", &[], None, 1).await?;
    let Some(form) = settings.first().and_then(|d| id(d, "hdf_survey_form")) else { return Ok(()) };
    let round = ticket.get("reopen_count").and_then(Value::as_i64).unwrap_or(0);
    let key = format!("nps:{number}:{round}");
    let params = json!({"event_key": key, "recipient_email": email, "recipient_name": s(ticket, "contact_name"),
                        "subject_entity": "Ticket", "subject_id": number.to_string()});
    let ask = Invocation::new(SEND, json!({"id": form.to_string(), "params": params})).key(key);
    match hc.kernel.call_tx(&keys::handle()?, &sctx, hc.tx, &ask).await {
        Ok(_) => Ok(()),
        // A refusal (Forms absent or older, the survey not published, no right granted) leaves the call's own writes out and
        // the ticket solved; the log says why.
        Err(e) if !e.is_retryable() => {
            tracing::warn!(%number, "the survey for a solved ticket was not sent: {e}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Keeps the score of an answered survey about a ticket on it: the metric's field, once per revision of the answer (a later
/// revision replaces an earlier one, an older or repeated one changes nothing).
pub struct ScoreSink;

#[async_trait]
impl EventSink for ScoreSink {
    fn name(&self) -> &'static str {
        "survey_score"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != "forms.survey_answered" || ev.payload["subject_entity"] != "Ticket" {
            return Ok(());
        }
        let (field, seen) = match ev.payload["metric"].as_str() {
            Some("NPS") => ("hdf_nps", "hdf_nps_revision"),
            Some("CES") => ("hdf_ces", "hdf_ces_revision"),
            _ => return Ok(()),
        };
        let (Some(ticket), Some(score), Some(revision)) = (
            ev.payload["subject_id"].as_str().and_then(|v| v.parse::<Uuid>().ok()),
            ev.payload["metric_score"].as_str().and_then(|v| Decimal::from_str(v).ok()).and_then(|d| d.round().to_i64()),
            ev.payload["revision"].as_i64(),
        ) else {
            return Ok(());
        };
        let schema = k.registry.schema(ev.tenant_id).await?;
        if schema.entity("Ticket").is_none_or(|t| t.field(field).is_none() || t.field(seen).is_none()) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        // The ticket, its row locked: two revisions arriving together are applied in order of their number. The fields are the
        // connector's, kept as the platform keeps an added field, so the ticket is read through the kernel, not by column.
        let held = match k.get_tx(&ctx, &mut tx, "Ticket", ticket, true).await {
            Ok(t) => t.get(seen).and_then(Value::as_i64),
            Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        if held.is_some_and(|h| h >= revision) {
            return Ok(());
        }
        let mut v = Doc::new();
        v.insert(field.into(), json!(score));
        v.insert(seen.into(), json!(revision));
        k.set_values_tx(&ctx, &mut tx, "Ticket", ticket, v).await?;
        tx.commit().await?;
        Ok(())
    }
}
