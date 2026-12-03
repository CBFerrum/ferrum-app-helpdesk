//! The sign-in-free request form (S4-H1, `design/S4-public-side.md` 2.8 and Helpdesk's row): anyone asks for help from
//! the public page `/helpdesk/request` and follows the ticket by a link mailed to the address they typed. The page gets a
//! challenge of the platform's guard (`Kernel::guard_challenge`, scope `helpdesk.request`) and solves it; the request is
//! checked by the guard (`Kernel::guard_check`: a spent, foreign, unsolved or too-quick token, the hourly limits per
//! network and per address) before anything is made. A request that filled the honeypot is answered exactly as one that
//! was taken, and makes nothing.
//!
//! The typed address is the contact's, never a proof of who it is: no customer is matched by it, and no portal person
//! sees the ticket for it (A11 D5). The mailed link opens the ticket's own page (its number, subject and status) for 30
//! days and 100 uses.

use ferrum_domain::util::{b, id, s, set};
use ferrum_kernel::action_link::LinkSpec;
use ferrum_kernel::guard::{Submission, Verdict};
use ferrum_kernel::messages::{self, Message, Recipient};
use ferrum_kernel::{Ctx, Doc, Error, Filter, Kernel, Result, SiteRequest, Tx, with_retry};
use serde_json::{Map, Value, json};
use uuid::Uuid;

/// The guard's scope of this form.
pub(crate) const SCOPE: &str = "helpdesk.request";

/// The workspace's address in public paths (`/_brand/{slug}/…`).
pub(crate) async fn slug_of(k: &Kernel, tenant: Uuid) -> Result<String> {
    let mut tx = k.db.system_tx().await?;
    let slug: String = sqlx::query_scalar("select slug from tenant where id = $1").bind(tenant).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(slug)
}

/// The support brand a page names (`?brand=` its brand name), as the system reads it; none when there is no such brand.
async fn support_brand(k: &Kernel, sctx: &Ctx, tx: &mut Tx, name: Option<&str>) -> Result<Option<Doc>> {
    let Some(name) = name.map(str::trim).filter(|n| !n.is_empty() && n.chars().count() <= 80) else { return Ok(None) };
    Ok(k.find_tx(sctx, tx, "SupportBrand", &[Filter::eq("brand_name", name.to_string())], None, 1).await?.into_iter().next())
}

/// The look a support brand carries (its workspace brand), as a public page shows it: `{name, logo, accent}`.
pub(crate) async fn look(k: &Kernel, tenant: Uuid, brand: &Doc) -> Result<Option<Value>> {
    let Some(look) = id(brand, "brand") else { return Ok(None) };
    let Some(shown) = k.public_brand(tenant, Some(look), None).await? else { return Ok(None) };
    let slug = slug_of(k, tenant).await?;
    Ok(Some(json!({"name": s(brand, "display_name").unwrap_or(&shown.name), "logo": shown.file_href(&slug, "logo"), "accent": shown.tokens.light})))
}

/// `GET request` (no session): a challenge for the page, and the brand it is drawn in.
pub(crate) async fn page(k: &Kernel, req: &SiteRequest) -> Result<Value> {
    let tenant = req.tenant;
    let sctx = Ctx::system(tenant, k.registry.schema(tenant).await?);
    if sctx.schema.entity("Ticket").is_none() {
        return Err(Error::NotFound("helpdesk".into()));
    }
    let mut tx = k.db.tenant_tx(tenant).await?;
    let brand = support_brand(k, &sctx, &mut tx, req.query.get("brand").and_then(Value::as_str)).await?;
    tx.commit().await?;
    let shown = match &brand {
        Some(b) => look(k, tenant, b).await?,
        None => None,
    };
    let challenge = k.guard_challenge(tenant, SCOPE).await?;
    Ok(json!({"token": challenge.token, "bits": challenge.bits, "brand": shown}))
}

/// A piece of text the form sends: trimmed, 1 to `max` characters.
fn text(body: &Map<String, Value>, key: &str, max: usize) -> Result<String> {
    let v = body.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if v.is_empty() {
        return Err(Error::field(key, "is required"));
    }
    if v.chars().count() > max {
        return Err(Error::field(key, format!("at most {max} characters")));
    }
    Ok(v.to_string())
}

/// An address mail can go to: `local@domain.tld`, no space or control character, at most 320 characters.
fn address(v: &str) -> bool {
    let Some((local, domain)) = v.rsplit_once('@') else { return false };
    v.len() <= 320
        && !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !v.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | ',' | ';' | '"'))
}

/// `POST requests` (no session) `{name, email, subject, message, website, token, nonce, brand}`: a ticket and a mailed link
/// to follow it, when the guard lets it through. Answered `{received: true}` whether it was taken or kept as spam.
pub(crate) async fn take(k: &Kernel, req: &SiteRequest, body: &Map<String, Value>) -> Result<Value> {
    let name = text(body, "name", 120)?;
    let email = body.get("email").and_then(Value::as_str).map(|e| e.trim().to_lowercase()).unwrap_or_default();
    if !address(&email) {
        return Err(Error::field("email", "an email address we can write to"));
    }
    let subject = text(body, "subject", 200)?;
    let message = text(body, "message", 10_000)?;
    let field = |key: &str| body.get(key).and_then(Value::as_str).unwrap_or_default();
    let submission = Submission {
        token: field("token"),
        nonce: field("nonce"),
        honeypot: body.get("website").and_then(Value::as_str),
        client_ip: &req.client_ip,
        address: Some(&email),
    };
    // The guard's refusals pass through as it words them.
    if k.guard_check(req.tenant, SCOPE, &submission).await? == Verdict::Spam {
        return Ok(json!({"received": true}));
    }
    let tenant = req.tenant;
    let sctx = Ctx::system(tenant, k.registry.schema(tenant).await?);
    with_retry(|| async {
        let mut tx = k.db.tenant_tx(tenant).await?;
        let brand = support_brand(k, &sctx, &mut tx, body.get("brand").and_then(Value::as_str)).await?;
        // A ticket's brand is its support address's: the first enabled address of the brand named.
        let channel_address = match brand.as_ref().and_then(|b| id(b, "id")) {
            Some(brand) => k
                .find_tx(&sctx, &mut tx, "SupportAddress", &[Filter::eq("brand", brand.to_string()), Filter::eq("enabled", true)], Some("address asc"), 1)
                .await?
                .into_iter()
                .next()
                .filter(|a| b(a, "enabled"))
                .and_then(|a| id(&a, "id")),
            None => None,
        };
        let mut t = Doc::new();
        set(&mut t, "subject", subject.clone());
        set(&mut t, "description", message.clone());
        set(&mut t, "priority", "Medium");
        set(&mut t, "channel", "Web Form");
        set(&mut t, "contact_email", email.clone());
        set(&mut t, "contact_name", name.clone());
        if let Some(a) = channel_address {
            set(&mut t, "channel_address", a.to_string());
        }
        let saved = k.insert_tx(&sctx, &mut tx, "Ticket", t).await?;
        let ticket = id(&saved, "id").ok_or_else(|| Error::internal("a ticket without an id"))?;
        let spec = LinkSpec {
            actions: vec!["view".into()],
            show: vec!["number".into(), "subject".into(), "status".into()],
            expires_at: Some(chrono::Utc::now() + chrono::Duration::days(30)),
            uses: Some(100),
            recipient: Some(email.clone()),
            ..Default::default()
        };
        let link = k.issue_link(&sctx, &mut tx, "Ticket", ticket, &spec).await?;
        let mut values = Map::new();
        values.insert("url".into(), json!(link.url));
        values.insert("brand".into(), json!(brand.as_ref().and_then(|b| s(b, "display_name").or(s(b, "brand_name")))));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_one_mail_can_go_to() {
        assert!(address("ada@shop.test"));
        for bad in ["", "ada", "ada@", "@shop.test", "ada@shop", "a da@shop.test", "ada@shop.test\r\nBcc: x@y.test", "<ada@shop.test>", "a@.test"] {
            assert!(!address(bad), "{bad:?}");
        }
        assert!(!address(&format!("{}@shop.test", "a".repeat(320))));
    }
}
