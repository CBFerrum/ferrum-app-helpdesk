//! Voicemail and missed calls on Mail's phone (S14-18, `FERRUM_HELPDESK_TEST_DATABASE_URL`, reset first): with the
//! connector `helpdesk_phone` and a support line in Support Settings, an inbound call on that line that ended in voicemail
//! or rang unanswered opens one ticket with the caller's number. A call's end is simulated as Mail tells it: a `PhoneCall`
//! row made as the system and an outbox event of the payload's shape (`comms.call_finished`), as `forms_it` simulates Forms.

mod common;
use common::*;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, EventSink};
use serde_json::{Value, json};
use uuid::Uuid;

const CALLER: &str = "+447700900123";

#[test]
fn phone() {
    run(scenario());
}

async fn system(e: &Env) -> Ctx {
    Ctx::system(e.tenant, e.k.registry.schema(e.tenant).await.unwrap())
}

/// A phone line of Mail's (with its trunk), as the system makes one.
async fn line(e: &Env, number: &str) -> Uuid {
    let sys = system(e).await;
    let trunk = e.k.insert(&sys, "PhoneTrunk", obj(json!({"trunk_name": format!("trunk {number}"), "address": "sip.provider.test"}))).await.expect("a trunk");
    let line = e.k.insert(&sys, "PhoneLine", obj(json!({"number": number, "label": "Support", "trunk": trunk["id"]}))).await.expect("a line");
    uid(&line)
}

/// A call on `line` as Mail keeps it when it ends.
async fn call(e: &Env, line: Uuid, direction: &str, state: &str) -> Uuid {
    let v = json!({"line": line.to_string(), "direction": direction, "other_number": CALLER, "state": state, "started_at": "2026-12-04T09:00:00Z"});
    uid(&e.k.insert(&system(e).await, "PhoneCall", obj(v)).await.expect("a call"))
}

/// Mail tells a call's end: the event `comms.call_finished` (no number), handled by the dispatcher.
async fn finished(e: &Env, tenant: Uuid, call: Uuid, line: Uuid, direction: &str, state: &str) {
    let mut tx = e.k.db.tenant_tx(tenant).await.unwrap();
    let payload = json!({"call": call, "line": line, "direction": direction, "state": state, "recording": state == "Voicemail"});
    ferrum_kernel::outbox::enqueue(&mut tx, tenant, "comms.call_finished", Some("PhoneCall"), Some(call), payload).await.unwrap();
    tx.commit().await.unwrap();
    drain(&e.k).await;
}

async fn tickets_of(e: &Env, call: Uuid) -> Vec<Doc> {
    e.list("Ticket", json!({"hdp_call": call.to_string()})).await
}

async fn scenario() {
    let e = boot_with("phone", true, vec![], &["helpdesk_phone"]).await;
    let support = line(&e, "+442071230000").await;
    let other = line(&e, "+442071239999").await;
    e.settings(json!({"hdp_line": support.to_string()})).await;
    voicemail_makes_ticket_once(&e, support).await;
    answered_call_makes_none(&e, support, other).await;
    without_comms_nothing(&e, support).await;
}

/// A voicemail on the support line: one ticket with the caller's number and the call; the same event handled again, and a
/// second event about the same call, make no second.
async fn voicemail_makes_ticket_once(e: &Env, support: Uuid) {
    let c = call(e, support, "Inbound", "Voicemail").await;
    finished(e, e.tenant, c, support, "Inbound", "Voicemail").await;
    let made = tickets_of(e, c).await;
    assert_eq!(made.len(), 1, "one ticket");
    let t = &made[0];
    assert_eq!(
        (t["subject"].clone(), t["channel"].clone(), t["contact_phone"].as_str().map(|p| p.replace(' ', ""))),
        (json!("Voicemail"), json!("Phone"), Some(CALLER.to_string()))
    );
    assert!(t["description"].as_str().unwrap().contains(&format!("/open/PhoneCall/{c}")), "the ticket links the call: {}", t["description"]);
    // The same event again: taken once (its receipt), nothing more made.
    let handled: Event = {
        let mut tx = e.k.db.system_tx().await.unwrap();
        let ev = sqlx::query_as("select * from outbox where tenant_id = $1 and topic = 'comms.call_finished' order by id desc limit 1")
            .bind(e.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        ev
    };
    for _ in 0..2 {
        ferrum_app_helpdesk::phone::PhoneSink.on_event(&e.k, &handled).await.expect("handled again");
    }
    let receipts: Option<i64> = {
        let mut tx = e.k.db.tenant_tx(e.tenant).await.unwrap();
        let n = sqlx::query_scalar("select count(*) from event_receipt where tenant_id = $1 and consumer = 'helpdesk.phone.ticket' and event_id = $2")
            .bind(e.tenant)
            .bind(handled.id)
            .fetch_optional(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        n
    };
    assert_eq!(receipts, Some(1), "the event is taken once (outbox::first_time)");
    assert_eq!(tickets_of(e, c).await.len(), 1, "the same event again makes none");
    // A second event about the same call (Mail told it twice): the key `phone-call:{call}` makes it once.
    finished(e, e.tenant, c, support, "Inbound", "Voicemail").await;
    assert_eq!(tickets_of(e, c).await.len(), 1, "a second event for the same call makes none");
}

/// An answered call, a missed call where the settings say missed calls make none, a call on another line and an outgoing
/// call make no ticket; a missed call makes one by default.
async fn answered_call_makes_none(e: &Env, support: Uuid, other: Uuid) {
    let before = e.list("Ticket", json!({})).await.len();
    let ended = call(e, support, "Inbound", "Ended").await;
    finished(e, e.tenant, ended, support, "Inbound", "Ended").await;
    let elsewhere = call(e, other, "Inbound", "Voicemail").await;
    finished(e, e.tenant, elsewhere, other, "Inbound", "Voicemail").await;
    let outgoing = call(e, support, "Outbound", "Missed").await;
    finished(e, e.tenant, outgoing, support, "Outbound", "Missed").await;
    assert_eq!(e.list("Ticket", json!({})).await.len(), before, "answered, another line, outgoing: none");
    let missed = call(e, support, "Inbound", "Missed").await;
    finished(e, e.tenant, missed, support, "Inbound", "Missed").await;
    let made = tickets_of(e, missed).await;
    assert_eq!((made.len(), made.first().map(|t| t["subject"].clone())), (1, Some(json!("Missed call"))), "a missed call opens one by default");
    e.settings(json!({"hdp_missed_calls": false})).await;
    let quiet = call(e, support, "Inbound", "Missed").await;
    finished(e, e.tenant, quiet, support, "Inbound", "Missed").await;
    assert!(tickets_of(e, quiet).await.is_empty(), "missed calls switched off: none");
}

/// A workspace without the connector: the event changes nothing, and tickets work.
async fn without_comms_nothing(e: &Env, support: Uuid) {
    let tenant = e
        .k
        .create_tenant(ferrum_kernel::tenant::NewTenant {
            slug: "nophone".into(),
            name: "No Phone".into(),
            admin_email: "admin@nophone.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["helpdesk".into(), "comms".into()],
            settings: None,
        })
        .await
        .expect("a workspace without the connector");
    let session = e.k.login("nophone", "admin@nophone.test", PASSWORD).await.expect("login");
    let admin = e.k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    assert!(admin.schema.entity("Ticket").unwrap().field("hdp_call").is_none());
    finished(e, tenant, Uuid::now_v7(), support, "Inbound", "Voicemail").await;
    let q = ferrum_kernel::ListQuery::default();
    assert!(e.k.list(&admin, "Ticket", &q).await.unwrap().rows.is_empty(), "the event made nothing");
    let t = e.k.insert(&admin, "Ticket", obj(json!({"subject": "By hand", "contact_email": "mo@cust.test"}))).await.expect("tickets work");
    assert_eq!(t["status"], Value::String("Open".into()));
}
