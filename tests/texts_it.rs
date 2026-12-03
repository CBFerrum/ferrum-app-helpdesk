//! Texts and chat messages on tickets (S2-H2, `FERRUM_HELPDESK_TEST_DATABASE_URL`, reset first): a text route of Mail's
//! opens a ticket from a customer's first text; the agent answers by text; the customer's next text joins the ticket's
//! conversation once. Telecom's simulator is the text channel (open: a sandbox installation). A message arriving from a
//! number is simulated as the platform records one (an inbound row of the message log and its event), as `forms_it`
//! simulates Forms.

mod common;
use common::*;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::{Ctx, Doc, EventSink};
use ferrum_testkit::{at_screen, run_jobs};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

const NUMBER: &str = "+15550100";

#[test]
fn texts() {
    run(scenario());
}

/// Telecom's simulated account with its text channel connected, as `voicemail_it` sets it up.
async fn text_channel(e: &Env) {
    ferrum_app_telecom::maintenance(&e.k, e.tenant).await.expect("upkeep");
    run_jobs(&e.k).await;
    let account = e.list("TelecomAccount", json!({})).await[0].clone();
    let screen = at_screen(&e.k, &e.admin).await;
    e.k.run_action(&screen, "TelecomAccount", uid(&account), "connect_channels", json!({"kinds": "text"})).await.expect("connect");
    run_jobs(&e.k).await;
}

/// A text from `from` as the platform records one: an inbound row of the message log, filed on `on` when the platform
/// matched it to a send, and the event `ferrum.message.received` committed with it. The row's id.
async fn text_in(e: &Env, from: &str, words: &str, on: Option<(&str, Uuid)>) -> Uuid {
    let id = Uuid::now_v7();
    let mut tx = e.k.db.tenant_tx(e.tenant).await.unwrap();
    sqlx::query(
        "insert into message_send (tenant_id, id, channel, recipient, entity, record_id, state, content, direction, simulated) \
         values ($1, $2, 'text', $3, $4, $5, 'received', jsonb_build_object('text', $6::text), 'in', true)",
    )
    .bind(e.tenant)
    .bind(id)
    .bind(from)
    .bind(on.map(|(entity, _)| entity))
    .bind(on.map(|(_, record)| record))
    .bind(words)
    .execute(&mut *tx)
    .await
    .unwrap();
    let event = json!({"send": id, "channel": "text", "thread": null, "sent_by": null, "simulated": true});
    ferrum_kernel::outbox::enqueue(&mut tx, e.tenant, ferrum_kernel::messages::RECEIVED_TOPIC, on.map(|(entity, _)| entity), on.map(|(_, r)| r), event)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    drain(&e.k).await;
    id
}

async fn filed(e: &Env, send: Uuid) -> (Option<String>, Option<Uuid>) {
    let mut tx = e.k.db.tenant_tx(e.tenant).await.unwrap();
    let r = sqlx::query_as("select entity, record_id from message_send where tenant_id = $1 and id = $2")
        .bind(e.tenant)
        .bind(send)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    r
}

fn said(d: &Doc) -> Vec<Value> {
    d.get("conversation").and_then(Value::as_array).cloned().unwrap_or_default()
}

async fn scenario() {
    ferrum_kernel::env::set(HashMap::from([("FERRUM_TELECOM_SIMULATOR_OPEN".to_string(), Some("true".to_string()))]));
    let e = boot_with("texts", true, vec![], &["helpdesk_telecom"]).await;
    text_channel(&e).await;
    let agent = e.user("sam@texts.test", &["Support Agent"]).await;
    let ticket = a_text_route_opens_a_ticket(&e).await;
    an_agent_reply_goes_by_text(&e, &agent, ticket).await;
    a_reply_lands_on_the_ticket_thread_once(&e, ticket).await;
    a_text_on_another_entitys_record_is_not_ours(&e, ticket).await;
}

/// A Comms Manager's text route (no code of Helpdesk's): a text from a number opens one ticket of channel Text with the
/// number and the words, and the message is filed on it.
async fn a_text_route_opens_a_ticket(e: &Env) -> Uuid {
    let mapping = json!({"subject": "=Text message", "description": "text_content", "contact_phone": "sender", "channel": "=Text", "contact_name": "sender"});
    e.insert("InboundRoute", json!({"channel": "Text", "target_entity": "Ticket", "operation": "create", "mapping": mapping})).await;
    let send = text_in(e, NUMBER, "My router is down", None).await;
    let made = e.list("Ticket", json!({"channel": "Text"})).await;
    assert_eq!(made.len(), 1, "one ticket");
    let t = &made[0];
    assert_eq!(
        (t["contact_phone"].as_str().map(|p| p.replace(' ', "")), t["description"].clone()),
        (Some(NUMBER.to_string()), json!("My router is down")),
        "the number and the words"
    );
    let ticket = uid(t);
    assert_eq!(filed(e, send).await, (Some("Ticket".to_string()), Some(ticket)), "the message is filed on it");
    assert!(said(&e.get("Ticket", ticket).await).is_empty(), "the words are the description, not a second message");
    ticket
}

/// The agent's public reply on a text ticket is a text to the number (a send of the platform's on channel text), not a
/// Communication; a ticket of channel Email still mails.
async fn an_agent_reply_goes_by_text(e: &Env, agent: &Ctx, ticket: Uuid) {
    let mut conv = said(&e.get("Ticket", ticket).await);
    conv.push(json!({"author_kind": "Agent", "body": "Restart it, please.", "is_internal": false}));
    let saved = e.k.update(agent, "Ticket", ticket, obj(json!({"conversation": conv})), None).await.expect("answered by text");
    assert_eq!(said(&saved).last().unwrap()["emailed"], json!(false), "not by mail");
    let out: Vec<(String, String)> = {
        let mut tx = e.k.db.tenant_tx(e.tenant).await.unwrap();
        let r = sqlx::query_as(
            "select channel, recipient from message_send where tenant_id = $1 and direction = 'out' and template = 'helpdesk.text_reply' and record_id = $2",
        )
        .bind(e.tenant)
        .bind(ticket)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        tx.commit().await.unwrap();
        r
    };
    assert_eq!(out.len(), 1, "one text: {out:?}");
    assert_eq!((out[0].0.as_str(), out[0].1.replace(' ', "")), ("text", NUMBER.to_string()));
    assert!(e.list("Communication", json!({"direction": "Sent", "reference_id": ticket.to_string()})).await.is_empty(), "no Communication");
    // A ticket of channel Email still mails.
    let mailed = uid(&e.insert("Ticket", json!({"subject": "By mail", "contact_email": "ada@cust.test", "contact_phone": NUMBER, "channel": "Email"})).await);
    let conv = json!([{"author_kind": "Agent", "body": "By mail.", "is_internal": false}]);
    e.k.update(agent, "Ticket", mailed, obj(json!({"conversation": conv})), None).await.unwrap();
    assert_eq!(e.list("Communication", json!({"direction": "Sent", "reference_id": mailed.to_string()})).await.len(), 1, "an Email ticket mails");
}

/// The customer texts again: the platform files it on the ticket the answer was sent from, and it joins the conversation as
/// the customer's, once, however often its event is handled.
async fn a_reply_lands_on_the_ticket_thread_once(e: &Env, ticket: Uuid) {
    let before = said(&e.get("Ticket", ticket).await).len();
    text_in(e, NUMBER, "Still down after a restart", Some(("Ticket", ticket))).await;
    let t = e.get("Ticket", ticket).await;
    let rows = said(&t);
    assert_eq!(rows.len(), before + 1, "one new row");
    let last = rows.last().unwrap();
    assert_eq!((last["author_kind"].clone(), last["body"].clone()), (json!("Customer"), json!("Still down after a restart")));
    assert!(t["cc"].is_null(), "a number is no copy of a mail: {}", t["cc"]);
    assert_eq!(t["status"], json!("Open"), "the customer's words reopened it");
    let handled = {
        let mut tx = e.k.db.system_tx().await.unwrap();
        let event: Event = sqlx::query_as("select * from outbox where tenant_id = $1 and topic = 'ferrum.message.received' order by id desc limit 1")
            .bind(e.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        event
    };
    for _ in 0..2 {
        ferrum_app_helpdesk::texts::TextSink.on_event(&e.k, &handled).await.expect("handled again");
    }
    assert_eq!(said(&e.get("Ticket", ticket).await).len(), before + 1, "still one, however often the event comes");
}

/// A message the platform filed on another entity's record (a Lead) adds nothing to any ticket.
async fn a_text_on_another_entitys_record_is_not_ours(e: &Env, ticket: Uuid) {
    let before = said(&e.get("Ticket", ticket).await).len();
    let tickets = e.list("Ticket", json!({})).await.len();
    text_in(e, NUMBER, "About my lead", Some(("Lead", Uuid::now_v7()))).await;
    assert_eq!((said(&e.get("Ticket", ticket).await).len(), e.list("Ticket", json!({})).await.len()), (before, tickets));
}
