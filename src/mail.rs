//! Where Helpdesk meets the Mail app (connector `helpdesk_mail`). Mail receives and stores every message; each support
//! address has one inbound route of Mail's for its whole life, made, changed and taken away through Mail's own operations
//! (`comms.inbound_route.*`, declared under `uses`, asked with `Kernel::call_tx` as the system, so the route is `managed`).
//! The route runs the support address's hidden action `take_mail` with the message's parts as parameters, once, in the
//! transaction that stores it (Mail's key `inbound:{route}:{message_id}`); the action answers the ticket the mail became or
//! was added to, and Mail files its message there. Nothing of Mail's is read or written by Helpdesk: the message arrives
//! as parameters and goes through [`crate::inbound`].
//!
//! The route of an address registers the address itself, which also takes `support+<anything>@`: the tag is the
//! ticket's secret in the Reply-To of what Helpdesk sends, so an answer finds its ticket by the address it was written to.
//!
//! A failure in the pipeline is the mail's own, not Mail's: the work is undone to a savepoint and an entry in the Inbound
//! Mail Log says what went wrong, and Mail goes on storing the message.

use crate::inbound::{self, Outcome};
use crate::keys;
use ferrum_domain::util::{b, id, s, sys};
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Doc, Error, HookCtx, Kernel, Result, Tx};
use serde_json::{Value, json};
use uuid::Uuid;

/// The connector that carries the routes and the action.
const CONNECTOR: &str = "helpdesk_mail";

/// The action Mail's route runs.
pub const TAKE: &str = "take_mail";

/// The address a customer's answer to a ticket is written to: the support address with the ticket's secret in it
/// (`support+<secret>@acme.test`; for a registered pattern, the secret where its `*` is).
pub fn tagged(address: &str, token: &str) -> Option<String> {
    let (local, domain) = address.trim().split_once('@')?;
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(if local.contains('*') { format!("{}@{domain}", local.replacen('*', token, 1)) } else { format!("{local}+{token}@{domain}") })
}

/// The action `take_mail` of a support address, as Mail's route runs it: the mail becomes a ticket of this address, a
/// message on the ticket it answers, or waits in the log for staff. Answers `{entity, id}` of the ticket (Mail files the
/// message there), or nulls when it became none. People never press it.
pub(crate) async fn take(hc: &mut HookCtx<'_>, params: &Value) -> Result<Value> {
    if !hc.ctx.is_system {
        return Err(Error::Forbidden("mail is handed over by Mail".into()));
    }
    let mail = inbound::from_params(params);
    sqlx::query("savepoint helpdesk_inbound").execute(&mut **hc.tx).await?;
    match inbound::receive(hc.kernel, hc.ctx, hc.tx, &mail).await {
        Ok(Outcome::Created(t) | Outcome::Added(t)) => {
            sqlx::query("release savepoint helpdesk_inbound").execute(&mut **hc.tx).await?;
            Ok(json!({"entity": "Ticket", "id": t}))
        }
        Ok(_) => {
            sqlx::query("release savepoint helpdesk_inbound").execute(&mut **hc.tx).await?;
            Ok(json!({"entity": null, "id": null}))
        }
        Err(e) => {
            sqlx::query("rollback to savepoint helpdesk_inbound").execute(&mut **hc.tx).await?;
            tracing::warn!("inbound mail {:?} was not taken in: {e}", mail.message_id);
            inbound::log_failure(hc.kernel, hc.ctx, hc.tx, &mail, &e.to_string()).await?;
            Ok(json!({"entity": null, "id": null}))
        }
    }
}

/// Whether the routes are Mail's to keep here: the connector is installed, and Mail with its inbound routes.
fn available(ctx: &Ctx) -> bool {
    ctx.schema.packages.iter().any(|p| p == CONNECTOR) && ctx.schema.entity("InboundRoute").is_some()
}

/// One of Mail's operations, as the system, behind a savepoint: a refusal leaves nothing of the call and is answered as
/// its words (at most 500 characters); an error of the store itself stops the save.
async fn ask(k: &Kernel, sctx: &Ctx, tx: &mut Tx, inv: Invocation) -> Result<std::result::Result<Value, String>> {
    sqlx::query("savepoint helpdesk_register").execute(&mut **tx).await?;
    match k.call_tx(&keys::handle()?, sctx, tx, &inv).await {
        Ok(receipt) => {
            sqlx::query("release savepoint helpdesk_register").execute(&mut **tx).await?;
            Ok(Ok(receipt.result))
        }
        // The key was used with other words: what it asked for was done before.
        Err(Error::Refused { code: "input_changed", .. }) => {
            sqlx::query("rollback to savepoint helpdesk_register").execute(&mut **tx).await?;
            Ok(Ok(Value::Null))
        }
        Err(e) if !e.is_retryable() => {
            sqlx::query("rollback to savepoint helpdesk_register").execute(&mut **tx).await?;
            Ok(Err(e.to_string().chars().take(500).collect()))
        }
        Err(e) => Err(e),
    }
}

/// The route of the support address `address` (one for its whole life), as Mail lists it.
async fn route_of(k: &Kernel, sctx: &Ctx, tx: &mut Tx, address: Uuid) -> Result<Option<Doc>> {
    let input = json!({"filters": [["target_entity", "=", "SupportAddress"], ["record", "=", address.to_string()]], "limit": 1});
    let found = k.call_tx(&keys::handle()?, sctx, tx, &Invocation::new("comms.inbound_route.list", input)).await?.result;
    Ok(found.as_array().and_then(|a| a.first()).and_then(Value::as_object).cloned())
}

async fn note(k: &Kernel, sctx: &Ctx, tx: &mut Tx, address: Uuid, current: &Doc, registered: bool, why: Option<String>) -> Result<()> {
    let mut v = Doc::new();
    if b(current, "mail_registered") != registered {
        v.insert("mail_registered".into(), json!(registered));
    }
    if s(current, "registration_note").map(str::to_string) != why {
        v.insert("registration_note".into(), json!(why));
    }
    if !v.is_empty() {
        k.set_values_tx(sctx, tx, "SupportAddress", address, v).await?;
    }
    Ok(())
}

/// Brings the route of the support address `doc` in step with it: made when it is enabled and has none, changed when its
/// address or its being enabled differs. What Mail refused is said on the address. Whether anything changed at Mail.
async fn reconcile(k: &Kernel, sctx: &Ctx, tx: &mut Tx, doc: &Doc) -> Result<bool> {
    let (Some(row), Some(address)) = (id(doc, "id"), s(doc, "address").map(inbound::norm)) else { return Ok(false) };
    let enabled = b(doc, "enabled");
    let (asked, changed) = match route_of(k, sctx, tx, row).await? {
        None if !enabled => (Ok(Value::Null), false),
        None => {
            let values = json!({"channel": "Email", "address": address, "target_entity": "SupportAddress", "operation": TAKE,
                                "record": row.to_string(), "keep_in_mailbox": true, "enabled": true});
            let inv = Invocation::new("comms.inbound_route.create", json!({"values": values})).key(format!("support-address:{row}:{address}"));
            (ask(k, sctx, tx, inv).await?, true)
        }
        Some(route) if s(&route, "address").map(inbound::norm).as_deref() != Some(address.as_str()) || b(&route, "enabled") != enabled => {
            let route_id = s(&route, "id").unwrap_or_default().to_string();
            let version = doc.get("version").and_then(Value::as_i64).unwrap_or(0);
            let inv = Invocation::new("comms.inbound_route.update", json!({"id": route_id, "values": {"address": address, "enabled": enabled}}))
                .key(format!("support-address:{row}:{address}:v{version}"));
            (ask(k, sctx, tx, inv).await?, true)
        }
        Some(_) => (Ok(Value::Null), false),
    };
    match asked {
        Ok(_) => note(k, sctx, tx, row, doc, enabled, None).await?,
        Err(why) => note(k, sctx, tx, row, doc, false, Some(why)).await?,
    }
    Ok(changed)
}

/// Takes the route of a deleted support address away. Whether there was one.
async fn remove(k: &Kernel, sctx: &Ctx, tx: &mut Tx, address: Uuid, route: Option<Doc>) -> Result<bool> {
    let route = match route {
        Some(r) => r,
        None => match route_of(k, sctx, tx, address).await? {
            Some(r) => r,
            None => return Ok(false),
        },
    };
    let inv = Invocation::new("comms.inbound_route.delete", json!({"id": s(&route, "id").unwrap_or_default()})).key(format!("support-address:{address}:gone"));
    if let Err(why) = ask(k, sctx, tx, inv).await? {
        tracing::warn!(%address, "the route of a deleted support address could not be taken away: {why}");
    }
    Ok(true)
}

/// Keeps Mail's route in step with a support address that was saved (`new`) or deleted (`new` none, `old` what it was).
pub async fn sync(k: &Kernel, ctx: &Ctx, tx: &mut Tx, old: Option<&Doc>, new: Option<&Doc>) -> Result<()> {
    if !available(ctx) {
        return Ok(());
    }
    let sctx = sys(ctx);
    match (new, old.and_then(|d| id(d, "id"))) {
        (Some(doc), _) => reconcile(k, &sctx, tx, doc).await.map(|_| ()),
        (None, Some(gone)) => remove(k, &sctx, tx, gone, None).await.map(|_| ()),
        (None, None) => Ok(()),
    }
}

/// For the upkeep: every support address's route in step with it, and every route of Helpdesk's whose support address is
/// gone taken away. Changes only what differs, under a lock, so it is safe on every replica at once. Returns how many it
/// changed.
pub async fn sync_all(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    if ctx.schema.entity("SupportAddress").is_none() || !available(ctx) {
        return Ok(0);
    }
    let sctx = sys(ctx);
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    sqlx::query("select pg_advisory_xact_lock(hashtext($1))").bind(format!("helpdesk-upkeep|mail|{}", ctx.tenant)).execute(&mut *tx).await?;
    let addresses = k.find_tx(&sctx, &mut tx, "SupportAddress", &[], Some("address asc"), 1000).await?;
    let mut changed = 0;
    for a in &addresses {
        changed += usize::from(reconcile(k, &sctx, &mut tx, a).await?);
    }
    let ours: Vec<String> = addresses.iter().filter_map(|a| id(a, "id")).map(|i| i.to_string()).collect();
    let input = json!({"filters": [["target_entity", "=", "SupportAddress"], ["managed", "=", true]], "limit": 1000});
    let routes = k.call_tx(&keys::handle()?, &sctx, &mut tx, &Invocation::new("comms.inbound_route.list", input)).await?.result;
    for route in routes.as_array().into_iter().flatten().filter_map(Value::as_object) {
        let Some(record) = s(route, "record").and_then(|r| r.parse::<Uuid>().ok()) else { continue };
        if !ours.contains(&record.to_string()) {
            changed += usize::from(remove(k, &sctx, &mut tx, record, Some(route.clone())).await?);
        }
    }
    tx.commit().await?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tag_is_the_tickets_secret_in_the_address_it_is_answered_at() {
        assert_eq!(tagged("support@acme.test", "k3j9x2m1q7aa8888").as_deref(), Some("support+k3j9x2m1q7aa8888@acme.test"));
        assert_eq!(tagged("ticket-*@acme.test", "k3j9x2").as_deref(), Some("ticket-k3j9x2@acme.test"), "a pattern takes it where its star is");
        assert_eq!(tagged("support@acme.test", ""), None);
        assert_eq!(tagged("support@acme.test", "a b"), None, "never anything but letters and digits");
        assert_eq!(tagged("nonsense", "abc"), None);
    }
}
