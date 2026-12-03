//! The sign-in-free request form (S4-H1, `FERRUM_HELPDESK_TEST_DATABASE_URL`, reset first), through Helpdesk's site as
//! the server mounts it, with no session: a solved challenge makes a ticket and mails a link that opens it; a spent, an
//! unsolved or a foreign challenge is refused; the honeypot makes nothing while answering alike; an address is limited
//! to five requests an hour.

mod common;
use common::*;
use ferrum_kernel::{Error, Result, SiteRequest};
use serde_json::{Value, json};

#[test]
fn requests() {
    run(scenario());
}

/// A public call to Helpdesk's site: (status, body).
async fn public(e: &Env, method: &str, path: &str, body: Value) -> Result<(u16, Value)> {
    let site = e.k.hooks.site("helpdesk").expect("helpdesk's endpoints").clone();
    let req = SiteRequest {
        tenant: e.tenant,
        user: None,
        method: method.into(),
        path: format!("/{path}"),
        query: Default::default(),
        headers: Default::default(),
        body: if body.is_null() { vec![] } else { body.to_string().into_bytes() },
        client_ip: "203.0.113.9".into(),
    };
    let r = site.handle(&e.k, req).await?;
    Ok((r.status, serde_json::from_slice(&r.body).unwrap_or(Value::Null)))
}

/// A challenge from the page, solved: (token, nonce).
async fn challenge(e: &Env) -> (String, String) {
    let (status, page) = public(e, "GET", "request", Value::Null).await.expect("the page");
    assert_eq!(status, 200);
    let token = page["token"].as_str().unwrap().to_string();
    let nonce = solve(&token, page["bits"].as_u64().unwrap() as u8);
    (token, nonce)
}

fn request(email: &str, subject: &str, (token, nonce): &(String, String)) -> Value {
    json!({"name": "Ada Lovelace", "email": email, "subject": subject, "message": "My order has not come.", "website": "", "token": token, "nonce": nonce})
}

fn code(r: &Result<(u16, Value)>) -> &'static str {
    match r {
        Err(e) => e.code(),
        Ok(_) => "ok",
    }
}

async fn web_tickets(e: &Env) -> Vec<ferrum_kernel::Doc> {
    e.list("Ticket", json!({"channel": "Web Form"})).await
}

fn token_in(html: &str) -> String {
    let after = html.split("/links/").nth(1).unwrap_or_else(|| panic!("no link in {html}"));
    after.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect()
}

async fn scenario() {
    let e = boot("request", false, vec![]).await;
    // A light proof of work for the tests; the limits stay the defaults (30 a network, 5 an address, an hour).
    {
        let mut tx = e.k.db.system_tx().await.unwrap();
        sqlx::query("update tenant set settings = coalesce(settings, '{}'::jsonb) || '{\"public_guard\": {\"bits\": 8}}'::jsonb where id = $1")
            .bind(e.tenant)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    // Every challenge first, then the guard's minimum wait once.
    let mut challenges = Vec::new();
    for _ in 0..11 {
        challenges.push(challenge(&e).await);
    }
    wait_out_the_guard().await;
    let mut next = challenges.into_iter();
    guarded_request_makes_ticket_and_link(&e, next.next().unwrap()).await;
    honeypot_makes_no_ticket(&e, next.next().unwrap()).await;
    an_unsolved_or_foreign_token_is_refused(&e, next.next().unwrap()).await;
    per_address_limit(&e, (0..6).map(|_| next.next().unwrap()).collect()).await;
}

/// A solved challenge: 201, one ticket of channel Web Form, and one mail to the address whose link opens the ticket's page.
/// The same token and nonce again: refused `conflict`, still one ticket (`spent_challenge_refused`).
async fn guarded_request_makes_ticket_and_link(e: &Env, solved: (String, String)) {
    let r = public(e, "POST", "requests", request("Ada@Shop.test", "Where is my order", &solved)).await.expect("taken");
    assert_eq!(r, (201, json!({"received": true})));
    let made = web_tickets(e).await;
    assert_eq!(made.len(), 1);
    assert_eq!(
        (made[0]["contact_email"].clone(), made[0]["contact_name"].clone(), made[0]["customer"].clone()),
        (json!("ada@shop.test"), json!("Ada Lovelace"), Value::Null),
        "the typed address is the contact's, and matches no customer"
    );
    drain(&e.k).await;
    let mails = sent_to("ada@shop.test");
    assert_eq!(mails.len(), 1, "one mail");
    let page = e.k.link_page("request", &token_in(&mails[0].2)).await.unwrap().expect("the link opens the ticket's page");
    assert!(format!("{page:?}").contains(made[0]["number"].as_str().unwrap()), "{page:?}");
    spent_challenge_refused(e, solved).await;
}

async fn spent_challenge_refused(e: &Env, solved: (String, String)) {
    let again = public(e, "POST", "requests", request("ada@shop.test", "Where is my order", &solved)).await;
    assert_eq!(code(&again), "conflict", "{again:?}");
    assert_eq!(web_tickets(e).await.len(), 1, "still one ticket");
}

/// The honeypot filled: answered as if taken, and nothing made or mailed.
async fn honeypot_makes_no_ticket(e: &Env, solved: (String, String)) {
    let mut body = request("bot@spam.test", "Cheap pills", &solved);
    body["website"] = json!("x");
    assert_eq!(public(e, "POST", "requests", body).await.expect("answered"), (201, json!({"received": true})));
    drain(&e.k).await;
    assert!(e.list("Ticket", json!({"contact_email": "bot@spam.test"})).await.is_empty(), "no ticket");
    assert!(sent_to("bot@spam.test").is_empty(), "no mail");
}

/// A token of another scope (`portal.sign_up`), and a wrong nonce: `invalid`, no ticket.
async fn an_unsolved_or_foreign_token_is_refused(e: &Env, solved: (String, String)) {
    let before = web_tickets(e).await.len();
    let foreign = e.k.guard_challenge(e.tenant, "portal.sign_up").await.unwrap();
    let foreign = (foreign.token.clone(), solve(&foreign.token, foreign.bits));
    wait_out_the_guard().await;
    let r = public(e, "POST", "requests", request("cy@shop.test", "Foreign", &foreign)).await;
    assert_eq!(code(&r), "invalid", "a challenge of another scope: {r:?}");
    let wrong = (solved.0.clone(), "not-the-answer".to_string());
    let r = public(e, "POST", "requests", request("cy@shop.test", "Unsolved", &wrong)).await;
    assert_eq!(code(&r), "invalid", "an unsolved challenge: {r:?}");
    assert_eq!(web_tickets(e).await.len(), before, "no ticket");
    assert!(matches!(r, Err(Error::Invalid(_))));
}

/// Six requests for one address in the hour (the default is five): the sixth is `too many`; five tickets.
async fn per_address_limit(e: &Env, solved: Vec<(String, String)>) {
    let before = web_tickets(e).await.len();
    let mut codes = Vec::new();
    for (n, s) in solved.iter().enumerate() {
        codes.push(code(&public(e, "POST", "requests", request("dee@shop.test", &format!("Request {n}"), s)).await));
    }
    assert_eq!(codes, ["ok", "ok", "ok", "ok", "ok", "too_many_requests"], "{codes:?}");
    assert_eq!(web_tickets(e).await.len(), before + 5, "five tickets");
}
