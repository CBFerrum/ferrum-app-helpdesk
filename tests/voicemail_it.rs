//! Voicemail through Telecom (HD-VOICE, `FERRUM_HELPDESK_TEST_DATABASE_URL`, reset first): with the connector and a
//! voicemail number in Support Settings, a recording left on a call to that number is one ticket with the recording on
//! it. The calls are Telecom's simulator's (it is open here: a sandbox installation), played on its own clock.

mod common;
use common::*;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::outbox::Event;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Doc, EventSink};
use ferrum_testkit::{at_screen, run_jobs};
use serde_json::{Value, json};
use std::collections::HashMap;
use uuid::Uuid;

#[test]
fn voicemail() {
    run(scenario());
}

/// The simulator's account with its simulated sender, a Telecom Manager, and the clock held still.
async fn telecom(e: &Env) -> (Ctx, Doc) {
    ferrum_app_telecom::maintenance(&e.k, e.tenant).await.expect("upkeep");
    run_jobs(&e.k).await;
    let account = e.list("TelecomAccount", json!({})).await[0].clone();
    let screen = at_screen(&e.k, &e.admin).await;
    e.k.run_action(&screen, "TelecomAccount", uid(&account), "connect_channels", json!({"kinds": "text"})).await.expect("connect");
    run_jobs(&e.k).await;
    let manager = e.user(&format!("mgr-{}@voicemail.test", Uuid::now_v7().simple()), &["Telecom Manager"]).await;
    e.k.run_action(&manager, "TelecomAccount", uid(&account), "freeze_clock", Value::Null).await.expect("freeze");
    (manager, e.get("TelecomAccount", uid(&account)).await)
}

/// The simulated number takes calls with a greeting and a recording (the script is the administrator's, set at a screen).
async fn answering(e: &Env, account: &Doc) -> Uuid {
    let steps = json!([{"name": "greet", "say": {"text": "Please leave a message"}}, {"name": "message", "record": {"transcribe": true}}]);
    let script = e.insert("TelecomScript", json!({"script_name": "voicemail", "steps": steps})).await;
    let sender = account["default_voice_sender"].as_str().and_then(|s| s.parse().ok()).expect("the simulated voice sender");
    let screen = at_screen(&e.k, &e.admin).await;
    e.k.update(&screen, "TelecomSender", sender, obj(json!({"inbound_script": script["id"]})), None).await.expect("its script");
    sender
}

/// A caller leaves a voicemail: the number 215 of the simulator rings back and the script records, and the clock is moved
/// until the recording is on the call. The events are Telecom's, not yet handled.
async fn leave_a_voicemail(e: &Env, manager: &Ctx, account: &Doc) {
    let place = json!({"values": {"to_address": "+447700900215", "steps": [{"name": "hi", "say": {"text": "Hi"}}]}});
    e.k.invoke(manager, Invocation::new("telecom.telecom_call.create", place).key(format!("call-{}", Uuid::now_v7()))).await.expect("placed");
    run_jobs(&e.k).await;
    for seconds in [60, 120] {
        e.k.run_action(manager, "TelecomAccount", uid(account), "advance_clock", json!({"seconds": seconds})).await.expect("advance");
        run_jobs(&e.k).await;
    }
}

async fn tickets(e: &Env) -> Vec<Doc> {
    e.list("Ticket", json!({})).await
}

async fn files_on(e: &Env, ticket: Uuid) -> Vec<String> {
    let mut tx = e.k.db.system_tx().await.unwrap();
    let names = sqlx::query_scalar("select file_name from file_object where tenant_id = $1 and entity = 'Ticket' and record_id = $2")
        .bind(e.tenant)
        .bind(ticket)
        .fetch_all(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    names
}

async fn scenario() {
    ferrum_kernel::env::set(HashMap::from([("FERRUM_TELECOM_SIMULATOR_OPEN".to_string(), Some("true".to_string()))]));
    let e = boot_with("voicemail", false, vec![], &["helpdesk_telecom"]).await;
    let (manager, account) = telecom(&e).await;
    let sender = answering(&e, &account).await;
    assert!(e.k.registry.schema(e.tenant).await.unwrap().entity("SupportSettings").unwrap().field("sup_voicemail_sender").is_some(), "the connector's field");

    // ── no voicemail number named: a recording makes no ticket ──
    leave_a_voicemail(&e, &manager, &account).await;
    drain(&e.k).await;
    assert!(tickets(&e).await.is_empty(), "no number named in Support Settings");

    // ── a voicemail on the named number is one ticket with its recording ──
    e.settings(json!({"sup_voicemail_sender": sender.to_string()})).await;
    leave_a_voicemail(&e, &manager, &account).await;
    drain(&e.k).await;
    let made = tickets(&e).await;
    assert_eq!(made.len(), 1, "a_voicemail_makes_one_ticket_with_its_recording: {made:?}");
    let ticket = uid(&made[0]);
    assert_eq!(
        (made[0]["channel"].as_str(), made[0]["status"].as_str(), made[0]["contact_name"].as_str(), made[0]["subject"].as_str()),
        (Some("Phone"), Some("Open"), Some("Caller"), Some("Voicemail, 20 seconds"))
    );
    assert!(made[0]["sup_contact_phone"].as_str().is_some_and(|n| n.starts_with('+')), "the caller's number is on it: {:?}", made[0]["sup_contact_phone"]);
    assert_eq!(files_on(&e, ticket).await, ["recording.wav"], "the recording is on the ticket as a file of its own");

    // The same event handled again (at least once is all the platform promises) opens nothing more.
    let handled = {
        let mut tx = e.k.db.system_tx().await.unwrap();
        let event: Event = sqlx::query_as("select * from outbox where tenant_id = $1 and topic = 'telecom.recording_ready' order by id desc limit 1")
            .bind(e.tenant)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        event
    };
    for _ in 0..2 {
        ferrum_app_helpdesk::voicemail::VoicemailSink.on_event(&e.k, &handled).await.expect("handled again");
    }
    assert_eq!(tickets(&e).await.len(), 1, "once, however often the event comes");

    // ── a simulated voicemail on a workspace that is no sandbox makes none ──
    leave_a_voicemail(&e, &manager, &account).await;
    e.exec("update outbox set payload = jsonb_set(payload, '{sandbox}', 'false') where tenant_id = $1 and topic = 'telecom.recording_ready' and processed_at is null", &[]).await;
    drain(&e.k).await;
    assert_eq!(tickets(&e).await.len(), 1, "a_simulated_voicemail_in_production_makes_no_ticket");

    // ── a recording on a call the desk placed itself is no voicemail ──
    let place = json!({"values": {"sender": sender.to_string(), "to_address": "+447700900214", "steps": [{"name": "message", "record": {"max_seconds": 60, "transcribe": false}}]}});
    e.k.invoke(&manager, Invocation::new("telecom.telecom_call.create", place).key(format!("call-{}", Uuid::now_v7()))).await.expect("placed");
    run_jobs(&e.k).await;
    e.k.run_action(&manager, "TelecomAccount", uid(&account), "advance_clock", json!({"seconds": 120})).await.expect("advance");
    run_jobs(&e.k).await;
    let said: i64 =
        e.sql("select count(*) from outbox where tenant_id = $1 and topic = 'telecom.recording_ready' and processed_at is null", &[]).await.unwrap();
    assert_eq!(said, 1, "Telecom reported the desk's own recording");
    drain(&e.k).await;
    assert_eq!(tickets(&e).await.len(), 1, "an outgoing call's recording makes no ticket");

    // ── another number's voicemail, or the number taken away: none ──
    let (offer, acc) = (json!({"country": "GB", "kind": "Long Code", "contains": ""}), uid(&account));
    e.k.run_action(&manager, "TelecomAccount", acc, "refresh_numbers", offer.clone()).await.expect("refresh");
    run_jobs(&e.k).await;
    let address = e.k.run_action(&manager, "TelecomAccount", acc, "search_numbers", offer).await.expect("search")["offers"][0]["address"].clone();
    let bought = json!({"values": {"address": address, "kind": "Long Code", "country": "GB"}});
    let other =
        e.k.invoke(&manager, Invocation::new("telecom.telecom_sender.create", bought).key(format!("n-{}", Uuid::now_v7())))
            .await
            .expect("another number")
            .result["id"]
            .clone();
    e.k.run_action(&manager, "TelecomAccount", acc, "advance_clock", json!({"seconds": 2})).await.expect("advance");
    run_jobs(&e.k).await;
    e.settings(json!({"sup_voicemail_sender": other})).await;
    leave_a_voicemail(&e, &manager, &account).await;
    drain(&e.k).await;
    assert_eq!(tickets(&e).await.len(), 1, "a call to a number that is not the voicemail number");

    // ── without the connector in the workspace nothing happens, though Telecom reports the same ──
    e.settings(json!({"sup_voicemail_sender": sender.to_string()})).await;
    let plain =
        e.k.create_tenant(NewTenant {
            slug: "plain".into(),
            name: "Plain Desk".into(),
            admin_email: "admin@plain.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["helpdesk".into(), "telecom".into()],
            settings: Some(json!({"timezone": "UTC", "messages": {"calling_code": "+44", "trunk_prefix": "0"}})),
        })
        .await
        .expect("a workspace without the connector");
    let session = e.k.login("plain", "admin@plain.test", PASSWORD).await.expect("login");
    let admin = e.k.load_ctx(plain, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let p = Env { k: e.k.clone(), admin, tenant: plain, webhook: String::new() };
    let (pm, pa) = telecom(&p).await;
    answering(&p, &pa).await;
    leave_a_voicemail(&p, &pm, &pa).await;
    drain(&p.k).await;
    assert!(tickets(&p).await.is_empty(), "without_telecom_nothing_happens: no connector, no ticket");
    assert_eq!(tickets(&e).await.len(), 1, "and the workspace with it is as it was");
}
