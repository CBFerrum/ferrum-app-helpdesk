//! The request form anyone may use without signing in (S4-H1, `FERRUM_HELPDESK_TEST_DATABASE_URL`, reset first): a
//! solved, unspent challenge makes one ticket from a Web Form and mails its writer a link to follow it; a filled honeypot
//! is answered alike and makes nothing; a spent, unsolved or too hasty challenge is refused; a wrong form does not burn
//! the challenge; the address is limited by the hour; what needs a signed-in person still needs one.

mod common;
use common::*;
use ferrum_kernel::guard::work_done;
use ferrum_kernel::{Error, SiteRequest};
use serde_json::{Value, json};
use std::time::Duration;

#[test]
fn requests() {
    run(scenario());
}

async fn call(e: &Env, method: &str, path: &str, body: Value) -> ferrum_kernel::Result<(u16, Value)> {
    let site = e.k.hooks.site("helpdesk").expect("helpdesk's endpoints").clone();
    let req = SiteRequest {
        tenant: e.tenant,
        user: None,
        method: method.into(),
        path: format!("/{path}"),
        query: Default::default(),
        headers: Default::default(),
        body: if body.is_null() { vec![] } else { body.to_string().into_bytes() },
        client_ip: "203.0.113.7".into(),
    };
    let r = site.handle(&e.k, req).await?;
    Ok((r.status, serde_json::from_slice(&r.body).unwrap_or(Value::Null)))
}

/// A challenge and a nonce that solves it.
async fn challenge(e: &Env) -> (String, String) {
    let (status, c) = call(e, "GET", "request/challenge", Value::Null).await.expect("a challenge");
    assert_eq!(status, 200);
    let (token, bits) = (c["token"].as_str().unwrap().to_string(), c["bits"].as_u64().unwrap() as u32);
    let nonce = (0u64..).map(|n| n.to_string()).find(|n| work_done(&token, n, bits)).unwrap();
    (token, nonce)
}

fn form(who: &str, guard: &(String, String), website: &str) -> Value {
    json!({"name": "Ada", "email": who, "subject": "Printer jam", "message": "It jams on page two.", "guard": {"token": guard.0, "nonce": guard.1, "website": website}})
}

async fn tickets(e: &Env) -> Vec<ferrum_kernel::Doc> {
    e.list("Ticket", json!({})).await
}

async fn scenario() {
    let e = boot("request", false, vec![]).await;
    let mut patch = serde_json::Map::new();
    patch.insert("public_guard".into(), json!({"bits": 8, "per_network_hour": 100, "per_address_hour": 2}));
    e.k.update_tenant_settings(&e.admin, &patch).await.expect("light work for the test");
    let ok = challenge(&e).await;
    let spam = challenge(&e).await;
    let burn = challenge(&e).await;
    let second = challenge(&e).await;
    let third = challenge(&e).await;
    let hasty = challenge(&e).await;
    // ── too_hasty_refused: the challenge is a few seconds old at least ──
    let early = call(&e, "POST", "requests", form("hasty@cust.test", &hasty, "")).await;
    assert!(matches!(&early, Err(Error::Invalid(m)) if m.contains("too quickly")), "{early:?}");
    tokio::time::sleep(Duration::from_millis(3200)).await;

    // ── guarded_request_makes_ticket_and_link ──
    let (status, out) = call(&e, "POST", "requests", form("Ada@Cust.test", &ok, "")).await.expect("received");
    assert_eq!((status, out), (202, json!({"received": true})), "the answer says nothing of the ticket");
    let made = tickets(&e).await;
    assert_eq!(made.len(), 1, "one ticket: {made:?}");
    assert_eq!(
        (
            made[0]["channel"].as_str(),
            made[0]["contact_email"].as_str(),
            made[0]["contact_name"].as_str(),
            made[0]["subject"].as_str(),
            made[0]["customer"].is_null()
        ),
        (Some("Web Form"), Some("ada@cust.test"), Some("Ada"), Some("Printer jam"), true),
        "from a Web Form, to the address as typed in lower case, tied to no customer"
    );
    drain(&e.k).await;
    let mails = sent_to("ada@cust.test");
    assert_eq!(mails.len(), 1, "the writer is mailed once: {mails:?}");
    assert!(mails[0].2.contains("/links/"), "with a link to follow the ticket: {}", mails[0].2);

    // ── spent_challenge_refused ──
    let again = call(&e, "POST", "requests", form("ada@cust.test", &ok, "")).await;
    assert!(matches!(again, Err(Error::Conflict(_))), "spent: {again:?}");
    assert_eq!(tickets(&e).await.len(), 1);
    // An unsolved one is refused.
    let unsolved = (spam.0.clone(), (0u64..).map(|n| n.to_string()).find(|n| !work_done(&spam.0, n, 8)).unwrap());
    assert!(matches!(call(&e, "POST", "requests", form("bo@cust.test", &unsolved, "")).await, Err(Error::Invalid(_))), "unsolved");

    // ── honeypot_makes_no_ticket ──
    let (status, out) = call(&e, "POST", "requests", form("bot@cust.test", &spam, "http://spam.test")).await.expect("answered as if it had worked");
    assert_eq!((status, out), (202, json!({"received": true})));
    drain(&e.k).await;
    assert_eq!((tickets(&e).await.len(), sent_to("bot@cust.test").len()), (1, 0), "nothing made, nobody mailed");

    // ── a wrong form does not burn the challenge ──
    let mut bad = form("not an address", &burn, "");
    assert!(matches!(call(&e, "POST", "requests", bad.clone()).await, Err(Error::Validation(_) | Error::Invalid(_))), "the address is checked");
    bad["email"] = json!("cy@cust.test");
    call(&e, "POST", "requests", bad).await.expect("the same challenge still works");
    assert_eq!(tickets(&e).await.len(), 2);

    // ── per_address_limit: two an hour, the third is refused ──
    call(&e, "POST", "requests", form("ada@cust.test", &second, "")).await.expect("the address's second");
    let third = call(&e, "POST", "requests", form("ada@cust.test", &third, "")).await;
    assert!(matches!(third, Err(Error::TooManyRequests(_))), "{third:?}");
    assert_eq!(tickets(&e).await.len(), 3);

    // ── what needs a signed-in person still does ──
    assert!(matches!(call(&e, "GET", "work", Value::Null).await, Err(Error::Unauthorized(_))));
    assert!(matches!(call(&e, "GET", "portal/tickets", Value::Null).await, Err(Error::Unauthorized(_))));
}
