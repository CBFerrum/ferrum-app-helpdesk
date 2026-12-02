//! Voicemail through Telecom (HD-VOICE, `design/S17-telecom.md` 7.4): a caller's recording on the support number makes a
//! ticket with the recording on it, once. Where the connector `helpdesk_telecom` is installed and Support Settings name a
//! voicemail number, Telecom's event `telecom.recording_ready` (ids and flags only: never the number, never the words) is
//! answered by reading the call through Telecom's own operation (`uses` in the connector, `Kernel::call_tx`) and, when it
//! came in on that number, opening a ticket: channel Phone, the caller's number on the ticket, the recording copied onto
//! it. There is no Rust dependency on Telecom, and without it (or the connector) nothing here runs.
//!
//! A call the simulator played reaches a ticket only where nothing it does can reach a person: the event says `sandbox`
//! (Telecom's simulator is open, or the workspace is a sandbox copy). A simulated voicemail on a production workspace
//! opens nothing.
//!
//! An event is handled at least once; the ticket is made once: `outbox::first_time` is asked in the transaction that
//! makes it.

use crate::keys;
use async_trait::async_trait;
use ferrum_domain::util::{id, s};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::{self, Event};
use ferrum_kernel::{Ctx, Doc, Error, EventSink, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

const CONNECTOR: &str = "helpdesk_telecom";
const READ_CALL: &str = "telecom.telecom_call.read";

pub struct VoicemailSink;

#[async_trait]
impl EventSink for VoicemailSink {
    fn name(&self) -> &'static str {
        "voicemail"
    }

    async fn on_event(&self, k: &Kernel, ev: &Event) -> Result<()> {
        if ev.topic != "telecom.recording_ready" {
            return Ok(());
        }
        let schema = k.registry.schema(ev.tenant_id).await?;
        if !schema.packages.iter().any(|p| p == CONNECTOR) {
            return Ok(());
        }
        let flag = |name: &str| ev.payload[name].as_bool().unwrap_or(false);
        if flag("simulated") && !flag("sandbox") {
            return Ok(());
        }
        let uuid = |name: &str| ev.payload[name].as_str().and_then(|v| v.parse::<Uuid>().ok());
        let (Some(call), Some(recording)) = (uuid("call"), uuid("recording")) else { return Ok(()) };
        let ctx = Ctx::system(ev.tenant_id, schema);
        let mut tx = k.db.tenant_tx(ev.tenant_id).await?;
        if !outbox::first_time(&mut tx, ev.tenant_id, "helpdesk.voicemail.ticket", ev.id).await? {
            return Ok(());
        }
        let mut copies = Vec::new();
        let done = match make(k, &ctx, &mut tx, call, recording, &mut copies).await {
            Ok(()) => tx.commit().await.map_err(Error::from),
            Err(e) => Err(e),
        };
        if done.is_err() {
            for copy in copies {
                if let Err(e) = k.remove_file(&ctx, copy).await {
                    tracing::warn!(%copy, "a copy of a voicemail was not removed: {e}");
                }
            }
        }
        done
    }
}

/// Opens the ticket for `recording` of `call` and puts a copy of the file on it, unless the call is no voicemail on the
/// voicemail number. The copy's id goes to `copies`, to take out of storage again if the transaction does not commit.
async fn make(k: &Kernel, ctx: &Ctx, tx: &mut Tx, call: Uuid, recording: Uuid, copies: &mut Vec<Uuid>) -> Result<()> {
    let settings = k.find_tx(ctx, tx, "SupportSettings", &[], None, 1).await?;
    let Some(number) = settings.first().and_then(|d| id(d, "sup_voicemail_sender")) else { return Ok(()) };
    let ask = Invocation::new(READ_CALL, json!({"id": call}));
    let answer = k.call_tx(&keys::handle()?, ctx, tx, &ask).await?.result;
    let Some(call) = answer.as_object() else { return Ok(()) };
    if s(call, "direction") != Some("Inbound") || id(call, "sender") != Some(number) {
        return Ok(());
    }
    let rows: &[Value] = call.get("recordings").and_then(Value::as_array).map_or(&[], Vec::as_slice);
    let Some(row) = rows.iter().filter_map(Value::as_object).find(|r| id(r, "id") == Some(recording)) else { return Ok(()) };
    let seconds = row.get("duration_seconds").and_then(Value::as_i64).unwrap_or(0);
    let mut t = Doc::new();
    for (f, v) in [
        ("subject", json!(format!("Voicemail, {seconds} seconds"))),
        ("description", json!("A caller left a voicemail. The recording is on this ticket.")),
        ("priority", json!("Medium")),
        ("channel", json!("Phone")),
        ("contact_name", json!("Caller")),
        ("sup_contact_phone", call.get("from_address").cloned().unwrap_or(Value::Null)),
        ("sup_voicemail", json!(recording.to_string())),
    ] {
        t.insert(f.into(), v);
    }
    let ticket = id(&k.insert_tx(ctx, tx, "Ticket", t).await?, "id").ok_or_else(|| Error::internal("a ticket without an id"))?;
    // The recording is Telecom's, kept on its call under Telecom's retention: the ticket has a copy of its own. A file that
    // cannot be copied leaves the ticket without it, and is said in the log: the voicemail is not lost for it.
    let file = row.get("file").and_then(Value::as_str).and_then(|url| url.split(['/', '?']).find_map(|part| part.parse::<Uuid>().ok()));
    if let Some(file) = file {
        match k.copy_file(ctx, file, None).await {
            Ok(copy) => {
                let copy = copy
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|c| c.parse::<Uuid>().ok())
                    .ok_or_else(|| Error::internal("a copied file without an id"))?;
                copies.push(copy);
                k.attach_file_tx(ctx, tx, copy, "Ticket", ticket).await?;
            }
            Err(e) => tracing::warn!(%recording, "a voicemail's recording was not copied to its ticket: {e}"),
        }
    }
    Ok(())
}
