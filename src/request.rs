//! The request form anyone may use without signing in (S4-H1, design S4 section 2.8): a page at `helpdesk/request/{workspace}`
//! asks for a name, an address, a subject and a message, and `POST /api/site/{workspace}/helpdesk/requests` makes the ticket.
//! What stands between a stranger and a ticket is the platform's guard (`Kernel::guard_challenge` and `guard_check`, scope
//! `helpdesk.request`): a challenge the page was given and spent once, its proof of work, a honeypot, and hourly limits per
//! network and per address. A write that fills the honeypot is answered as if it had worked and makes nothing.
//!
//! The ticket is made as the system, from a Web Form, with no customer: an address typed by a stranger is not proof of who
//! it is, so it never attaches the ticket to someone's account or entitlements. The person is mailed a link (`view`, 30
//! days) to follow the ticket; the answer says only that the request was received, never a ticket number.

use crate::site::{MAX_TEXT, body, text};
use ferrum_domain::util::{id, set};
use ferrum_kernel::action_link::LinkSpec;
use ferrum_kernel::guard::{Submission, Verdict};
use ferrum_kernel::messages::{self, Message, Recipient};
use ferrum_kernel::{Ctx, Doc, Error, Kernel, Result, SiteRequest, with_retry};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const SCOPE: &str = "helpdesk.request";
const LINK_DAYS: i64 = 30;

/// `GET request/challenge`: what the page solves while the person types.
pub(crate) async fn challenge(k: &Kernel, tenant: Uuid) -> Result<Value> {
    let c = k.guard_challenge(tenant, SCOPE).await?;
    Ok(json!({"token": c.token, "bits": c.bits}))
}

/// An address as a person types it: one `@` with something either side, a dot in the domain, no spaces, at most 254.
fn address(raw: &str) -> Result<String> {
    let a = raw.trim().to_lowercase();
    let ok = a.len() <= 254
        && !a.contains(char::is_whitespace)
        && a.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty() && !domain.contains('@') && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
        });
    if ok { Ok(a) } else { Err(Error::field("email", "is not an email address")) }
}

/// `POST requests` `{name, email, subject, message, guard: {token, nonce, website?}}`.
pub(crate) async fn submit(k: &Kernel, req: &SiteRequest) -> Result<Value> {
    let tenant = req.tenant;
    let b = body(req)?;
    // What is wrong with the form is said before the challenge is spent.
    let name = text(&b, "name", 140)?;
    let email = address(b.get("email").and_then(Value::as_str).unwrap_or_default())?;
    let subject = text(&b, "subject", 300)?;
    let message = text(&b, "message", MAX_TEXT)?;
    let given = b.get("guard").and_then(Value::as_object).ok_or_else(|| Error::field("guard", "is required"))?;
    let part = |m: &Map<String, Value>, n: &str| m.get(n).and_then(Value::as_str).map(str::to_string);
    let (token, nonce, website) = (part(given, "token").unwrap_or_default(), part(given, "nonce").unwrap_or_default(), part(given, "website"));
    let submission = Submission { token: &token, nonce: &nonce, honeypot: website.as_deref(), client_ip: &req.client_ip, address: Some(&email) };
    if k.guard_check(tenant, SCOPE, &submission).await? == Verdict::Spam {
        return Ok(json!({"received": true}));
    }
    let sctx = Ctx::system(tenant, k.registry.schema(tenant).await?);
    with_retry(|| async {
        let mut tx = k.db.tenant_tx(tenant).await?;
        let mut t = Doc::new();
        set(&mut t, "subject", subject.clone());
        set(&mut t, "description", message.clone());
        set(&mut t, "priority", "Medium");
        set(&mut t, "channel", "Web Form");
        set(&mut t, "contact_email", email.clone());
        set(&mut t, "contact_name", name.clone());
        let saved = k.insert_tx(&sctx, &mut tx, "Ticket", t).await?;
        let ticket = id(&saved, "id").ok_or_else(|| Error::internal("a ticket without an id"))?;
        let spec = LinkSpec {
            actions: vec!["view".into()],
            show: vec!["number".into(), "subject".into(), "status".into()],
            uses: Some(100),
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(LINK_DAYS)),
            recipient: Some(email.clone()),
            ..Default::default()
        };
        let link = k.issue_link(&sctx, &mut tx, "Ticket", ticket, &spec).await?;
        let mut values = Map::new();
        values.insert("url".into(), json!(link.url));
        let m = Message {
            template: "helpdesk.request_received".into(),
            entity: Some("Ticket".into()),
            record: Some(ticket),
            to: vec![Recipient::address(&email)],
            values,
            secret: vec!["url".into()],
            ..Default::default()
        };
        messages::send(k, &mut tx, &sctx, &m).await?;
        tx.commit().await?;
        Ok(json!({"received": true}))
    })
    .await
}
