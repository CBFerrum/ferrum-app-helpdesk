//! Voicemail and missed calls on Mail's phone (S14-18, `design/S14-S15-S16.md` C2.9): where the connector `helpdesk_phone`
//! is installed and Support Settings name a support line, an inbound call on that line that ended in voicemail, or rang
//! unanswered (unless the settings say missed calls do not), opens one ticket with the caller's number. Mail's event
//! `comms.call_finished` carries ids and the call's end (never the number); the call is read through Mail's own operation
//! (`comms.phone_call.read`, `uses` in the connector, `Kernel::call_tx`), and the ticket is made through Helpdesk's own
//! operation under the key `phone-call:{call}`, so it is made once however often or by however many events the call is
//! told. The recording stays Mail's (its retention, its rights): the ticket links the call and copies nothing.

use crate::keys;
use async_trait::async_trait;
use ferrum_domain::util::{b, id, s};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Error, EventSink, Kernel, Result};
use serde_json::json;
use uuid::Uuid;

pub struct PhoneSink;

#[async_trait]
impl EventSink for PhoneSink {
    fn name(&self) -> &'static str {
        "phone"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != "comms.call_finished" || ev.payload["direction"] != "Inbound" {
            return Ok(());
        }
        let state = match ev.payload["state"].as_str() {
            Some(st @ ("Voicemail" | "Missed")) => st,
            _ => return Ok(()),
        };
        let uuid = |name: &str| ev.payload[name].as_str().and_then(|v| v.parse::<Uuid>().ok());
        let (Some(call), Some(line)) = (uuid("call"), uuid("line")) else { return Ok(()) };
        let schema = k.registry.schema(ev.tenant_id).await?;
        if schema.entity("Ticket").is_none_or(|t| t.field("hdp_call").is_none()) {
            return Ok(());
        }
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        if !outbox::first_time(&mut tx, ev.tenant_id, "helpdesk.phone.ticket", ev.id).await? {
            return Ok(());
        }
        let settings = k.find_tx(&ctx, &mut tx, "SupportSettings", &[], None, 1).await?;
        let settings = settings.first();
        let missed_too = settings.is_none_or(|d| d.get("hdp_missed_calls").is_none_or(|v| v.is_null()) || b(d, "hdp_missed_calls"));
        if settings.and_then(|d| id(d, "hdp_line")) != Some(line) || (state == "Missed" && !missed_too) {
            tx.commit().await?;
            return Ok(());
        }
        let read = Invocation::new("comms.phone_call.read", json!({"id": call}));
        let answer = k.call_tx(&keys::handle()?, &ctx, &mut tx, &read).await?.result;
        let number = answer.as_object().and_then(|c| s(c, "other_number")).map(str::to_string);
        let (subject, description) = if state == "Voicemail" {
            ("Voicemail", format!("A caller left a voicemail on the support line. Open the call to hear it: /open/PhoneCall/{call}"))
        } else {
            ("Missed call", "A caller rang the support line and nobody answered.".to_string())
        };
        let values = json!({"subject": subject, "description": description, "priority": "Medium", "channel": "Phone",
                            "contact_name": "Caller", "contact_phone": number, "hdp_call": call.to_string()});
        let make = Invocation::new("helpdesk.ticket.create", json!({"values": values})).key(format!("phone-call:{call}"));
        match k.invoke_tx(&ctx, &mut tx, &make).await {
            // Made before (by another event of the same call): the same ticket.
            Ok(_) | Err(Error::Refused { code: "input_changed", .. }) => {}
            Err(e) => return Err(e),
        }
        tx.commit().await?;
        Ok(())
    }
}
