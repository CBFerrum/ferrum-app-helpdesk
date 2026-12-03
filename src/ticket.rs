//! Tickets: the conversation, the status flow, automatic assignment and the SLA clock, plus the
//! masters that drive them (agreements, teams, assignment rules) and the periodic SLA refresh and
//! auto-close.
//!
//! The SLA fields are recomputed from scratch on every save (and by maintenance) from the
//! ticket's status timeline, so a priority change, a pause, a reopening or an edited holiday list
//! always yields the same deadlines as if they had been known from the start.

use crate::{int, linked, outgoing};
use async_trait::async_trait;
use chrono::{Duration, SecondsFormat, Utc};
use ferrum_domain::flow::create_for_user;
use ferrum_domain::flow::created;
use ferrum_domain::util::{b, d, get, id, rows, s, set, sys};
use ferrum_kernel::value::parse_datetime;
use ferrum_kernel::{Ctx, Doc, DocHook, Error, FieldError, Filter, HookCtx, Kernel, Result, Tx, notify, outbox, store};
use ferrum_meta::{Expr, Scope};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

type Ts = chrono::DateTime<Utc>;

/// Statuses of a ticket that is still being worked on.
pub const OPEN: [&str; 3] = ["Open", "Replied", "On Hold"];

fn ts(doc: &Doc, k: &str) -> Option<Ts> {
    s(doc, k).and_then(|v| parse_datetime(v).ok())
}

fn ts_value(t: Ts) -> Value {
    json!(t.to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// The status timeline `[{status, at}]` kept on the ticket, oldest first.
fn timeline(doc: &Doc) -> Vec<(String, Ts)> {
    let mut out: Vec<(String, Ts)> = doc
        .get("status_history")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|e| Some((e.get("status")?.as_str()?.to_string(), parse_datetime(e.get("at")?.as_str()?).ok()?))).collect())
        .unwrap_or_default();
    out.sort_by_key(|(_, at)| *at);
    out
}

fn timeline_value(tl: &[(String, Ts)]) -> Value {
    Value::Array(tl.iter().map(|(status, at)| json!({"status": status, "at": ts_value(*at)})).collect())
}

// ───────────────────────────── agreements ─────────────────────────────

/// An enabled service level agreement, parsed for choosing: which tickets it covers and what it promises. The
/// clock itself is the platform's service target on the working calendar `helpdesk_hours` (`hours.rs`).
pub struct Sla {
    id: Uuid,
    name: String,
    customer: Option<Uuid>,
    customer_group: Option<Uuid>,
    team: Option<Uuid>,
    ticket_type: Option<Uuid>,
    pause_on_hold: bool,
    pause_on_replied: bool,
    /// The working calendar its targets count on, when it names one the workspace has.
    calendar: Option<String>,
    /// priority → what it promises, in seconds of working time.
    targets: HashMap<String, Promise>,
}

/// One priority's targets, in seconds of working time; the next reply and the customer update are optional.
#[derive(Clone, Copy)]
struct Promise {
    response: i64,
    resolution: i64,
    next_reply: Option<i64>,
    update: Option<i64>,
}

fn hours_to_secs(h: Decimal) -> i64 {
    (h * Decimal::from(3600)).round().to_i64().unwrap_or(i64::MAX)
}

impl Sla {
    fn from_doc(doc: &Doc, calendars: &std::collections::BTreeSet<String>) -> Option<Sla> {
        let targets = rows(doc, "priorities")
            .iter()
            .filter_map(|r| {
                let optional = |f: &str| r.get(f).filter(|v| !v.is_null()).map(|_| hours_to_secs(d(r, f)));
                let promise = Promise {
                    response: hours_to_secs(d(r, "response_hours")),
                    resolution: hours_to_secs(d(r, "resolution_hours")),
                    next_reply: optional("next_reply_hours"),
                    update: optional("update_hours"),
                };
                Some((s(r, "priority")?.to_string(), promise))
            })
            .collect();
        Some(Sla {
            id: id(doc, "id")?,
            name: s(doc, "sla_name").unwrap_or_default().to_string(),
            customer: id(doc, "customer"),
            customer_group: id(doc, "customer_group"),
            team: id(doc, "team"),
            ticket_type: id(doc, "ticket_type"),
            pause_on_hold: b(doc, "pause_on_hold"),
            pause_on_replied: b(doc, "pause_on_replied"),
            calendar: s(doc, "calendar").map(str::trim).filter(|c| calendars.contains(*c)).map(str::to_string),
            targets,
        })
    }

    /// How specifically the agreement fits (customer, then nearest customer group, then team, then ticket
    /// type; higher wins), or `None` when one of its criteria does not match.
    fn rank(&self, customer: Option<Uuid>, groups: &[Uuid], team: Option<Uuid>, ticket_type: Option<Uuid>) -> Option<(bool, usize, bool, bool)> {
        if self.customer.is_some_and(|c| Some(c) != customer)
            || self.ticket_type.is_some_and(|t| Some(t) != ticket_type)
            || self.team.is_some_and(|t| Some(t) != team)
        {
            return None;
        }
        let group = match self.customer_group {
            Some(g) => groups.len() - groups.iter().position(|x| *x == g)?,
            None => 0,
        };
        Some((self.customer.is_some(), group, self.team.is_some(), self.ticket_type.is_some()))
    }
}

/// Cheap pre-check on an agreement's header, before its tables are loaded.
fn applies(head: &Doc, customer: Option<Uuid>, groups: &[Uuid], team: Option<Uuid>, ticket_type: Option<Uuid>) -> bool {
    id(head, "customer").is_none_or(|c| Some(c) == customer)
        && id(head, "customer_group").is_none_or(|g| groups.contains(&g))
        && id(head, "team").is_none_or(|t| Some(t) == team)
        && id(head, "ticket_type").is_none_or(|t| Some(t) == ticket_type)
}

/// The most specific enabled agreement that sets targets for the ticket's priority (ties, which
/// validation prevents, go to the first name).
fn pick<'a>(slas: &'a [Sla], doc: &Doc, groups: &[Uuid]) -> Option<&'a Sla> {
    let priority = s(doc, "priority").unwrap_or("Medium");
    // What a contract promises comes first, if it covers this priority.
    if let Some(contracted) = id(doc, "contract_sla").and_then(|c| slas.iter().find(|x| x.id == c)).filter(|x| x.targets.contains_key(priority)) {
        return Some(contracted);
    }
    slas.iter()
        .filter(|x| x.targets.contains_key(priority))
        .filter_map(|x| x.rank(id(doc, "customer"), groups, id(doc, "team"), id(doc, "ticket_type")).map(|r| (r, x)))
        .min_by(|(ra, a), (rb, b)| rb.cmp(ra).then_with(|| a.name.cmp(&b.name)))
        .map(|(_, x)| x)
}

/// What the ticket's targets are told: the agreement that applies, the working seconds it gives for a response
/// and for a resolution at the ticket's priority, and whether waiting pauses the clock. The platform's targets
/// (`respond`, `resolve` on the Ticket) do the counting: start, pause, due moment, breach.
pub fn policy_fields(slas: &[Sla], groups: &[Uuid], doc: &Doc) -> Doc {
    let mut out = Doc::new();
    let priority = s(doc, "priority").unwrap_or("Medium");
    match pick(slas, doc, groups).and_then(|x| x.targets.get(priority).map(|t| (x, *t))) {
        Some((x, p)) => {
            out.insert("service_level_agreement".into(), json!(x.id.to_string()));
            out.insert("response_secs".into(), json!(p.response));
            out.insert("resolution_secs".into(), json!(p.resolution));
            out.insert("next_reply_secs".into(), json!(p.next_reply));
            out.insert("update_secs".into(), json!(p.update));
            out.insert("sla_pause_hold".into(), json!(x.pause_on_hold));
            out.insert("sla_pause_replied".into(), json!(x.pause_on_replied));
            out.insert("sla_calendar".into(), x.calendar.as_ref().map_or(Value::Null, |c| json!(c)));
        }
        None => {
            out.insert("service_level_agreement".into(), Value::Null);
            out.insert("response_secs".into(), Value::Null);
            out.insert("resolution_secs".into(), Value::Null);
            out.insert("next_reply_secs".into(), Value::Null);
            out.insert("update_secs".into(), Value::Null);
            out.insert("sla_pause_hold".into(), json!(false));
            out.insert("sla_pause_replied".into(), json!(false));
            out.insert("sla_calendar".into(), Value::Null);
        }
    }
    out
}

/// Enabled agreements whose header passes `keep`, with their tables.
async fn load_slas(k: &Kernel, ctx: &Ctx, tx: &mut Tx, keep: impl Fn(&Doc) -> bool) -> Result<Vec<Sla>> {
    let sctx = sys(ctx);
    let heads = k.find_tx(&sctx, tx, "ServiceLevelAgreement", &[Filter::eq("enabled", true)], Some("sla_name asc"), 1000).await?;
    let calendars = crate::hours::names(tx, ctx.tenant).await?;
    let mut out = Vec::new();
    for head in heads.iter().filter(|h| keep(h)) {
        let Some(sla_id) = id(head, "id") else { continue };
        out.extend(Sla::from_doc(&k.get_tx(&sctx, tx, "ServiceLevelAgreement", sla_id, false).await?, &calendars));
    }
    Ok(out)
}

/// The customer (if it exists) and its customer group with the group's ancestors, nearest first.
async fn customer_and_groups(k: &Kernel, ctx: &Ctx, tx: &mut Tx, customer: Option<Uuid>) -> Result<(Option<Doc>, Vec<Uuid>)> {
    let doc = match customer {
        Some(c) => linked(k, ctx, tx, "Customer", c).await?,
        None => None,
    };
    let mut chain = Vec::new();
    let mut next = doc.as_ref().and_then(|c| id(c, "customer_group"));
    while let Some(g) = next {
        if chain.contains(&g) || chain.len() >= 50 {
            break;
        }
        chain.push(g);
        next = id(&get(k, ctx, tx, "CustomerGroup", g).await?, "parent_group");
    }
    Ok((doc, chain))
}

pub struct SlaHook;

#[async_trait]
impl DocHook for SlaHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let mut errors = Vec::new();
        let mut seen = HashSet::new();
        for (i, r) in rows(doc, "priorities").iter().enumerate() {
            if let Some(p) = s(r, "priority")
                && !seen.insert(p.to_string())
            {
                errors.push(FieldError::new("priority", "is listed twice").in_row("priorities", i));
            }
        }
        // A target that names a calendar the workspace lacks refuses every save of a ticket: the name must be one there is.
        if let Some(name) = s(doc, "calendar").map(str::trim).filter(|c| !c.is_empty()) {
            let there = crate::hours::names(hc.tx, hc.ctx.tenant).await?.contains(name);
            if !there {
                errors.push(FieldError::new("calendar", format!("the workspace has no working calendar {name:?} (Admin, Calendars)")));
            }
        }
        if !errors.is_empty() {
            return Err(Error::Validation(errors));
        }
        if b(doc, "enabled") {
            let mut filters = vec![Filter::eq("enabled", true)];
            filters.extend(["customer", "customer_group", "team", "ticket_type"].map(|f| Filter::eq(f, doc.get(f).cloned().unwrap_or(Value::Null))));
            let same = hc.kernel.find_tx(&sys(hc.ctx), hc.tx, "ServiceLevelAgreement", &filters, None, 2).await?;
            if let Some(other) = same.iter().find(|o| id(o, "id") != id(doc, "id")) {
                return Err(Error::invalid(format!(
                    "the enabled agreement '{}' already applies to the same customer, customer group, team and ticket type; disable it or change the criteria",
                    s(other, "sla_name").unwrap_or_default()
                )));
            }
        }
        Ok(())
    }
}

// ───────────────────────────── teams and assignment ─────────────────────────────

pub struct TeamHook;

#[async_trait]
impl DocHook for TeamHook {
    async fn before_validate(&self, _hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        // Rows added by an edit do not get the kernel's insert-time defaults: a new member is active.
        let members: Vec<Value> = rows(doc, "members")
            .into_iter()
            .map(|mut m| {
                if m.get("active").is_none_or(Value::is_null) {
                    m.insert("active".into(), json!(true));
                }
                Value::Object(m)
            })
            .collect();
        set(doc, "members", Value::Array(members));
        Ok(())
    }

    async fn validate(&self, _hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let mut seen = HashSet::new();
        let errors: Vec<FieldError> = rows(doc, "members")
            .iter()
            .enumerate()
            .filter(|(_, m)| s(m, "agent").is_some_and(|a| !seen.insert(a.to_string())))
            .map(|(i, _)| FieldError::new("agent", "is already a member").in_row("members", i))
            .collect();
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }
}

// ───────────────────────────── a workspace's own statuses ─────────────────────────────

/// A workspace status, read as the system (`None` when there is none).
async fn custom_status(hc: &mut HookCtx<'_>, status: Uuid) -> Result<Option<Doc>> {
    linked(hc.kernel, &sys(hc.ctx), hc.tx, "TicketStatus", status).await
}

/// A status keeps its stage while a ticket has it: the ticket's status would no longer be the status's stage.
pub struct StatusHook;

#[async_trait]
impl DocHook for StatusHook {
    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let (Some(old), Some(status)) = (stored(hc, doc).await?, id(doc, "id")) else { return Ok(()) };
        if s(&old, "category") == s(doc, "category") {
            return Ok(());
        }
        let used: bool = sqlx::query_scalar("select exists (select 1 from e_ticket where tenant_id = $1 and custom_status = $2)")
            .bind(hc.ctx.tenant)
            .bind(status)
            .fetch_one(&mut **hc.tx)
            .await?;
        if used { Err(Error::field("category", "tickets have this status: add a new status for the other stage")) } else { Ok(()) }
    }
}

pub struct RuleHook;

#[async_trait]
impl DocHook for RuleHook {
    async fn validate(&self, _hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        if let Some(c) = s(doc, "condition") {
            Expr::compile(c).map_err(|m| Error::field("condition", m))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Member {
    pub agent: String,
    pub active: bool,
    /// 0 = no limit.
    pub max_open: i64,
}

/// The next agent for a rule: active members under their open-ticket limit, taken in turn after
/// `last`; load balancing takes the one with the fewest open tickets (ties in that same turn order).
pub fn pick_member(members: &[Member], last: Option<&str>, open: &HashMap<String, i64>, balance: bool) -> Option<String> {
    let n = members.len();
    let start = last.and_then(|l| members.iter().position(|m| m.agent == l)).map_or(0, |i| i + 1);
    let load = |m: &Member| open.get(&m.agent).copied().unwrap_or(0);
    let mut eligible = (0..n).map(|k| &members[(start + k) % n]).filter(|m| m.active && (m.max_open <= 0 || load(m) < m.max_open));
    let chosen = if balance { eligible.min_by_key(|m| load(m)) } else { eligible.next() };
    chosen.map(|m| m.agent.clone())
}

// ───────────────────────────── tickets ─────────────────────────────

pub struct TicketHook;

/// The notification kinds app.yaml declares (`shell.notification`), each in the bar and by email
/// unless the person chose otherwise.
pub const ASSIGNED: &str = "helpdesk.assigned";
pub const REPLY: &str = "helpdesk.reply";
pub const SLA: &str = "helpdesk.sla";

/// A notification to the agent signed in with `email` that a customer rated their ticket (the reply kind).
pub async fn notify_agent_public(tx: &mut Tx, tenant: Uuid, email: &str, title: &str, ticket: Uuid) -> Result<()> {
    notify_agent(tx, tenant, email, REPLY, title, ticket).await
}

/// A notification of `kind` for the user signed in with `email`, if there is one.
async fn notify_agent(tx: &mut Tx, tenant: Uuid, email: &str, kind: &str, title: &str, ticket: Uuid) -> Result<()> {
    let user: Option<Uuid> = sqlx::query_scalar("select id from app_user where tenant_id = $1 and email = $2 and is_active")
        .bind(tenant)
        .bind(email)
        .fetch_optional(&mut **tx)
        .await?;
    if let Some(user) = user {
        notify::send_kind(tx, tenant, user, kind, notify::declared_default(&["inapp", "email"]), title, None, Some("Ticket"), Some(ticket)).await?;
    }
    Ok(())
}

/// What covers a new ticket: a customer's contract in force when it was opened, if any. Its
/// agreement applies, and a contract out of tickets or past its end says so. Nothing is refused:
/// an agent decides what to do with a customer who is not covered.
async fn entitlement(hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
    let Some(customer) = id(doc, "customer") else {
        set(doc, "entitlement", "None");
        return Ok(());
    };
    // The day it was opened where the workspace is: a contract runs on the workspace's days.
    let zone = hc.ctx.schema.timezone.parse().unwrap_or(chrono_tz::Tz::UTC);
    let day = ts(doc, "opened_at").unwrap_or_else(Utc::now).with_timezone(&zone).date_naive();
    let tenant = hc.ctx.tenant;
    #[allow(clippy::type_complexity)]
    let contracts: Vec<(Uuid, Option<chrono::NaiveDate>, Option<Uuid>, Option<i64>, chrono::NaiveDate)> = sqlx::query_as(
        "select id, end_date, service_level_agreement, included_tickets, start_date from e_support_contract \
         where tenant_id = $1 and customer = $2 and start_date <= $3 order by end_date desc nulls first, start_date desc",
    )
    .bind(tenant)
    .bind(customer)
    .bind(day)
    .fetch_all(&mut **hc.tx)
    .await?;
    let in_force = contracts.iter().find(|c| c.1.is_none_or(|end| end >= day));
    let Some((contract, _, sla, included, start)) = in_force else {
        set(doc, "entitlement", if contracts.is_empty() { "None" } else { "Expired" });
        return Ok(());
    };
    let used: i64 = sqlx::query_scalar("select count(*) from e_ticket where tenant_id = $1 and support_contract = $2 and opened_at >= $3")
        .bind(tenant)
        .bind(contract)
        .bind(start.and_hms_opt(0, 0, 0).map(|t| t.and_utc()))
        .fetch_one(&mut **hc.tx)
        .await?;
    set(doc, "support_contract", json!(contract.to_string()));
    set(doc, "entitlement", if included.is_some_and(|n| used >= n) { "Exhausted" } else { "Covered" });
    set(doc, "contract_sla", sla.map_or(Value::Null, |x| json!(x.to_string())));
    Ok(())
}

/// Whether the workspace holds tickets outside entitlement for a Support Manager's approval.
async fn holds_outside_entitlement(hc: &mut HookCtx<'_>) -> Result<bool> {
    let policy: Option<Option<String>> = sqlx::query_scalar("select outside_entitlement from e_support_settings where tenant_id = $1 limit 1")
        .bind(hc.ctx.tenant)
        .fetch_optional(&mut **hc.tx)
        .await?;
    Ok(policy.flatten().as_deref() == Some("Hold for Approval"))
}

/// A Support Manager approves working a ticket outside the customer's entitlement, or declines it,
/// saying why: it opens again, or is resolved with that reason. The decision is the action's audit entry.
async fn decide_outside_entitlement(hc: &mut HookCtx<'_>, doc: &Doc, approve: bool, params: &Value) -> Result<Value> {
    if !hc.ctx.is_admin && !hc.ctx.roles.iter().any(|r| r == "Support Manager") {
        return Err(Error::Forbidden("a Support Manager decides work outside a customer's entitlement".into()));
    }
    if s(doc, "entitlement_approval") != Some("Waiting") {
        return Err(Error::invalid("this ticket is not waiting for that decision"));
    }
    let reason = params.get("reason").and_then(Value::as_str).map(str::trim).unwrap_or_default();
    if reason.is_empty() || reason.chars().count() > 500 {
        return Err(Error::field("reason", "say why, in at most 500 characters"));
    }
    let ticket = id(doc, "id").ok_or_else(|| Error::internal("a ticket without an id"))?;
    let mut patch = Doc::new();
    patch.insert("entitlement_approval".into(), json!(if approve { "Approved" } else { "Declined" }));
    patch.insert("entitlement_decided_by".into(), json!(hc.ctx.email));
    patch.insert("entitlement_reason".into(), json!(reason));
    patch.insert("status".into(), json!(if approve { "Open" } else { "Resolved" }));
    if !approve {
        patch.insert("resolution_details".into(), json!(format!("Not worked: outside the customer's entitlement. {reason}")));
    }
    // Saved as the engine (these fields are no one's to type); the action's audit entry names who decided.
    let engine = ferrum_kernel::Ctx::system(hc.ctx.tenant, hc.ctx.schema.clone());
    let saved = hc.kernel.update_tx(&engine, hc.tx, "Ticket", ticket, patch, None).await?;
    Ok(json!({"status": saved.get("status"), "entitlement_approval": saved.get("entitlement_approval")}))
}

/// The start of a message on one line, for the inbox's list.
pub(crate) fn preview(text: &str) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let line = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= 140 { line } else { format!("{}…", line.chars().take(139).collect::<String>().trim_end()) }
}

/// Where the next-reply and customer-update targets start, from the conversation: `reply_owed_since`, the oldest public
/// customer message no public reply has followed (once the ticket has had its first response; a second message does not
/// move it), and `update_from`, the latest public message of either side, not before the first response or a reopening.
fn conversation_clocks(doc: &mut Doc, status: &str) {
    let public: Vec<(bool, Ts)> = rows(doc, "conversation")
        .iter()
        .filter(|m| !b(m, "is_internal"))
        .filter_map(|m| Some((s(m, "author_kind") == Some("Customer"), ts(m, "sent_at")?)))
        .collect();
    let first = ts(doc, "first_responded_at");
    let agent_last = public.iter().filter(|(c, _)| !c).map(|(_, t)| *t).max();
    let owed = match first {
        Some(f) if !matches!(status, "Resolved" | "Closed") => {
            let after = agent_last.map_or(f, |a| a.max(f));
            public.iter().filter(|(c, t)| *c && *t > after).map(|(_, t)| *t).min()
        }
        _ => None,
    };
    let from = first.map(|f| public.iter().map(|(_, t)| *t).chain([f]).chain(ts(doc, "sla_start")).max().unwrap_or(f));
    set(doc, "reply_owed_since", owed.map_or(Value::Null, ts_value));
    set(doc, "update_from", from.map_or(Value::Null, ts_value));
}

/// A ticket's parent, children and links. The parent is read under its row lock, and a parent's own save holds that lock
/// while it reads its children: a child is never put under a resolved parent, and a parent never resolved over an open child.
/// One level only (a child has no children), so there is no cycle to look for.
async fn related(hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>, errors: &mut Vec<FieldError>) -> Result<()> {
    let me = id(doc, "id");
    let status = s(doc, "status").unwrap_or("Open");
    if let Some(p) = id(doc, "parent_ticket")
        && old.is_none_or(|o| id(o, "parent_ticket") != Some(p))
    {
        let bad = |m: &str| FieldError::new("parent_ticket", m);
        // A ticket as its own parent is the platform's refusal ("a record cannot be its own parent").
        if me != Some(p) {
            match hc.kernel.get_tx(&sys(hc.ctx), hc.tx, "Ticket", p, true).await {
                Err(Error::NotFound(_)) => errors.push(bad("there is no such ticket")),
                Err(e) => return Err(e),
                Ok(parent) => {
                    let has_children = match me {
                        Some(me) => {
                            sqlx::query_scalar("select exists (select 1 from e_ticket where tenant_id = $1 and parent_ticket = $2)")
                                .bind(hc.ctx.tenant)
                                .bind(me)
                                .fetch_one(&mut **hc.tx)
                                .await?
                        }
                        None => false,
                    };
                    if id(&parent, "parent_ticket").is_some() {
                        errors.push(bad("is a child ticket itself: a child has no children"));
                    } else if has_children {
                        errors.push(bad("has child tickets: it cannot become a child"));
                    } else if OPEN.contains(&status) && matches!(s(&parent, "status"), Some("Resolved" | "Closed")) {
                        errors.push(bad("is resolved: reopen it first"));
                    }
                }
            }
        }
    }
    let finishing = |st: Option<&str>| matches!(st, Some("Resolved" | "Closed"));
    if let Some(me) = me
        && finishing(Some(status))
        && !old.is_some_and(|o| finishing(s(o, "status")))
    {
        let open: Vec<String> = sqlx::query_scalar(
            "select coalesce(number, id::text) from e_ticket where tenant_id = $1 and parent_ticket = $2 and status = any($3) order by number limit 5",
        )
        .bind(hc.ctx.tenant)
        .bind(me)
        .bind(&OPEN[..])
        .fetch_all(&mut **hc.tx)
        .await?;
        if !open.is_empty() {
            errors.push(FieldError::new("status", format!("waits for its child tickets: {}", open.join(", "))));
        }
    }
    let links = rows(doc, "links");
    if links.len() > 50 {
        errors.push(FieldError::new("links", "at most 50 linked tickets"));
    }
    let mut seen = HashSet::new();
    for (i, l) in links.iter().enumerate() {
        let Some(other) = id(l, "ticket") else { continue };
        if Some(other) == me {
            errors.push(FieldError::new("ticket", "a ticket is not linked to itself").in_row("links", i));
        } else if !seen.insert(other) {
            errors.push(FieldError::new("ticket", "is linked already").in_row("links", i));
        }
    }
    Ok(())
}

/// Whether the saver may log or change time for others: the system, or someone who may delete tickets.
fn may_log_for_others(hc: &HookCtx<'_>) -> bool {
    hc.ctx.is_system || hc.ctx.require("Ticket", ferrum_kernel::Action::Delete).is_ok()
}

/// The stored version of the document being saved (`None` while it is being created).
async fn stored(hc: &mut HookCtx<'_>, doc: &Doc) -> Result<Option<Doc>> {
    match id(doc, "id") {
        Some(i) => store::load(hc.tx, &hc.ctx.schema, hc.entity, hc.ctx.tenant, i, false).await,
        None => Ok(None),
    }
}

#[async_trait]
impl DocHook for TicketHook {
    async fn before_validate(&self, hc: &mut HookCtx<'_>, doc: &mut Doc) -> Result<()> {
        let now = Utc::now();
        let old = stored(hc, doc).await?;
        if let Some(o) = &old
            && s(o, "status") == Some("Closed")
        {
            // Final, checked before anything else so the refusal is the first thing said.
            let changed = hc
                .entity
                .def
                .fields
                .iter()
                .any(|f| !matches!(f.name.as_str(), "satisfaction_rating" | "feedback" | "rated_at") && o.get(&f.name) != doc.get(&f.name));
            return if changed {
                Err(Error::invalid("a closed ticket is final: only the satisfaction rating and feedback can still be recorded; open a new ticket instead"))
            } else {
                Ok(())
            };
        }

        // Time entries: a new one is the saver's unless they may log for others (the system, or whoever may delete tickets).
        let mine = hc.ctx.email.to_lowercase();
        let may_all = may_log_for_others(hc);
        let logged: HashSet<String> = old.as_ref().map(|o| rows(o, "time").iter().filter_map(|r| s(r, "id").map(str::to_string)).collect()).unwrap_or_default();
        let mut entries = rows(doc, "time");
        for (i, entry) in entries.iter_mut().enumerate().filter(|(_, r)| !s(r, "id").is_some_and(|i| logged.contains(i))) {
            match s(entry, "agent").map(str::to_lowercase) {
                None => set(entry, "agent", mine.clone()),
                Some(a) if a != mine && !may_all => return Err(Error::Validation(vec![FieldError::new("agent", "you log your own time").in_row("time", i)])),
                Some(a) => set(entry, "agent", a),
            }
        }
        if doc.contains_key("time") {
            set(doc, "time", Value::Array(entries.into_iter().map(Value::Object).collect()));
        }

        // A workspace's own status chosen in this save moves the ticket to its stage (it wins over a status sent with it).
        let mut chosen: Option<String> = None;
        if let Some(cs) = id(doc, "custom_status")
            && old.as_ref().is_none_or(|o| id(o, "custom_status") != Some(cs))
        {
            let st = custom_status(hc, cs).await?.ok_or_else(|| Error::field("custom_status", "there is no such status"))?;
            if !b(&st, "enabled") {
                return Err(Error::field("custom_status", "is switched off"));
            }
            let category = s(&st, "category").unwrap_or("Open").to_string();
            set(doc, "status", category.as_str());
            chosen = Some(category);
        }

        // (The secret in the mail sent about the ticket is kept nowhere: its hash is recorded when the ticket is made and
        // as mail goes, in helpdesk_mail_token.)

        // New messages: author and server time (replies to an existing ticket cannot be backdated).
        let known: HashSet<String> =
            old.as_ref().map(|o| rows(o, "conversation").iter().filter_map(|r| s(r, "id").map(str::to_string)).collect()).unwrap_or_default();
        let contact = s(doc, "contact_email").map(str::to_string);
        let (ticket, number, title) = (id(doc, "id"), s(doc, "number").unwrap_or("Ticket").to_string(), s(doc, "subject").unwrap_or_default().to_string());
        // Asked once, when a public reply needs it: whether the reply goes out by email.
        let mut emailed: Option<bool> = None;
        // What the new messages say: whether the customer wrote, and whether the team answered in public.
        let (mut new_customer, mut new_public_reply, mut any_new) = (false, false, false);
        let mut messages = rows(doc, "conversation");
        for m in messages.iter_mut().filter(|m| !s(m, "id").is_some_and(|i| known.contains(i))) {
            let kind = s(m, "author_kind").unwrap_or("Agent").to_string();
            if s(m, "author").is_none() {
                let author = if kind == "Customer" { contact.clone() } else { Some(hc.ctx.email.clone()) };
                set(m, "author", author.map_or(Value::Null, Value::String));
            }
            if old.is_some() || s(m, "sent_at").is_none() {
                set(m, "sent_at", ts_value(now));
            }
            // Files are described by what was stored, not by what the client says about them.
            let files = match (m.get("attachments").filter(|v| !v.is_null()), ticket) {
                (None, _) => Vec::new(),
                (Some(_), None) => return Err(Error::field("attachments", "can be added once the ticket exists")),
                (Some(wanted), Some(t)) => outgoing::check_files(hc, t, wanted).await?,
            };
            set(m, "attachments", Value::Array(files));
            if kind == "Agent" && !b(m, "is_internal") && s(doc, "entitlement_approval") == Some("Waiting") {
                return Err(Error::invalid(
                    "this ticket is outside the customer's entitlement and waits for a Support Manager's approval: no reply goes to them until then (an internal note can)",
                ));
            }
            if kind == "Agent" && !b(m, "is_internal") {
                if emailed.is_none() {
                    // A text or chat ticket is answered on its channel, not by mail (`outgoing::dispatch`).
                    let by_text = crate::texts::channel_of(doc).is_some();
                    emailed = Some(!by_text && outgoing::goes_by_email(hc, old.is_some(), contact.as_deref(), &number, &title).await?);
                }
                set(m, "emailed", emailed == Some(true));
            }
            any_new = true;
            new_customer |= kind == "Customer";
            new_public_reply |= kind == "Agent" && !b(m, "is_internal");
            set(m, "author_kind", kind);
        }
        set(doc, "conversation", Value::Array(messages.into_iter().map(Value::Object).collect()));

        // What the inbox shows of a ticket: who spoke last, and a line of what they said.
        let sent = rows(doc, "conversation");
        let latest = |customer: bool| {
            sent.iter().filter(|m| !b(m, "is_internal") && (s(m, "author_kind") == Some("Customer")) == customer).filter_map(|m| ts(m, "sent_at")).max()
        };
        set(doc, "last_customer_message_at", latest(true).map_or(Value::Null, ts_value));
        set(doc, "last_agent_message_at", latest(false).map_or(Value::Null, ts_value));
        let last = sent.iter().filter(|m| !b(m, "is_internal")).max_by_key(|m| ts(m, "sent_at")).and_then(|m| s(m, "body")).or(s(doc, "description"));
        let line = last.map(preview).filter(|p| !p.is_empty());
        set(doc, "last_message_preview", line.map_or(Value::Null, Value::String));
        // The customer's latest words, whole, for conditions (tag and escalation rules, the workspace's automations).
        let words = sent
            .iter()
            .filter(|m| !b(m, "is_internal") && s(m, "author_kind") == Some("Customer"))
            .max_by_key(|m| ts(m, "sent_at"))
            .and_then(|m| s(m, "body"))
            .or(s(doc, "description"))
            .map(str::to_string);
        set(doc, "last_customer_message", words.map_or(Value::Null, Value::String));

        // The status follows the conversation unless this save sets it: a customer reply reopens,
        // the first public agent reply on an open ticket marks it replied.
        let explicit = old.as_ref().is_some_and(|o| s(o, "status") != s(doc, "status"));
        // Waiting for approval outside entitlement, it stays On Hold whatever is said meanwhile.
        let waiting = s(doc, "entitlement_approval") == Some("Waiting");
        if !explicit && !waiting && any_new {
            let current = s(doc, "status").unwrap_or("Open").to_string();
            match (new_customer, new_public_reply, current.as_str()) {
                (true, _, "Replied" | "Resolved" | "On Hold") => set(doc, "status", "Open"),
                (false, true, "Open") => set(doc, "status", "Replied"),
                _ => {}
            }
        }

        if old.is_none() {
            entitlement(hc, doc).await?;
            // Held for a Support Manager's approval, where the workspace says so (FEO-030).
            if id(doc, "customer").is_some() && s(doc, "entitlement") != Some("Covered") && holds_outside_entitlement(hc).await? {
                set(doc, "status", "On Hold");
                set(doc, "entitlement_approval", "Waiting");
            }
        }
        // A workspace status belongs to the ticket's stage (or to Resolved once it is Closed): a stage it no longer fits takes it off.
        if let Some(cs) = id(doc, "custom_status") {
            let category = match chosen {
                Some(c) => Some(c),
                None => custom_status(hc, cs).await?.and_then(|st| s(&st, "category").map(str::to_string)),
            };
            let status = s(doc, "status").unwrap_or("Open");
            if !category.is_some_and(|c| c == status || (status == "Closed" && c == "Resolved")) {
                set(doc, "custom_status", Value::Null);
            }
        }
        let status = s(doc, "status").unwrap_or("Open").to_string();
        let reopened = status == "Open" && old.as_ref().is_some_and(|o| s(o, "status") == Some("Resolved"));
        if reopened {
            set(doc, "reopen_count", json!(int(doc, "reopen_count") + 1));
            crate::routing::reroute_reopened(hc, doc).await?;
        }
        let opened = ts(doc, "opened_at").unwrap_or(now);
        let at = now.max(opened);
        let mut tl = timeline(doc);
        if tl.is_empty() {
            tl.push(("Open".into(), opened));
        }
        if tl.last().is_some_and(|(st, _)| *st != status) {
            tl.push((status.clone(), at));
        }
        set(doc, "status_history", timeline_value(&tl));

        if ts(doc, "first_responded_at").is_none() {
            let first = rows(doc, "conversation")
                .iter()
                .filter(|m| s(m, "author_kind") == Some("Agent") && !b(m, "is_internal"))
                .filter_map(|m| ts(m, "sent_at"))
                .min();
            if let Some(t) = first {
                set(doc, "first_responded_at", ts_value(t.max(opened)));
            }
        }
        if matches!(status.as_str(), "Resolved" | "Closed") {
            let resolved = ts(doc, "resolved_at").unwrap_or(at);
            set(doc, "resolved_at", ts_value(resolved));
            // The resolution answers the customer too.
            if ts(doc, "first_responded_at").is_none() {
                set(doc, "first_responded_at", ts_value(resolved));
            }
            if status == "Closed" && ts(doc, "closed_at").is_none() {
                set(doc, "closed_at", ts_value(at));
            }
        } else {
            set(doc, "resolved_at", Value::Null);
        }

        let (customer, groups) = customer_and_groups(hc.kernel, hc.ctx, hc.tx, id(doc, "customer")).await?;
        if old.is_none() {
            if s(doc, "contact_email").is_none()
                && let Some(email) = customer.as_ref().and_then(|c| s(c, "email"))
            {
                set(doc, "contact_email", email.to_string());
            }
            crate::routing::assign(hc, doc).await?;
        }
        let (cust, team, ticket_type) = (id(doc, "customer"), id(doc, "team"), id(doc, "ticket_type"));
        let slas = load_slas(hc.kernel, hc.ctx, hc.tx, |h| applies(h, cust, &groups, team, ticket_type)).await?;
        let fields = policy_fields(&slas, &groups, doc);
        // The workspace's own calendar is the one a ticket falls back to when its agreement names none.
        if fields.get("response_secs").is_some_and(|v| !v.is_null()) && fields.get("sla_calendar").is_none_or(Value::is_null) {
            crate::hours::ensure(hc.kernel, hc.ctx, hc.tx).await?;
        }
        doc.extend(fields);
        // The targets' clocks start when the ticket was opened (a backdated or imported one is due by its own opening),
        // and again when a resolved ticket is reopened.
        if reopened || ts(doc, "sla_start").is_none() {
            set(doc, "sla_start", ts_value(if reopened { Utc::now().max(opened) } else { opened }));
        }
        conversation_clocks(doc, &status);
        Ok(())
    }

    /// Tells the agent in the app when a ticket becomes theirs or the customer writes back
    /// (automations cannot address the user behind an email field).
    async fn after_save(&self, hc: &mut HookCtx<'_>, doc: &Doc, old: Option<&Doc>) -> Result<()> {
        let Some(ticket) = id(doc, "id") else { return Ok(()) };
        // A new ticket is findable by its secret from the start: mail sent about it records the secret again (a newer one
        // after Helpdesk's key is rotated).
        if old.is_none()
            && let Some(token) = crate::inbound::ticket_token(hc.kernel, hc.ctx.tenant, ticket).await?
        {
            crate::inbound::sent_with(hc.tx, hc.ctx.tenant, ticket, &token).await?;
        }
        let known: HashSet<String> = old.map(|o| rows(o, "conversation").iter().filter_map(|r| s(r, "id").map(str::to_string)).collect()).unwrap_or_default();
        let fresh: Vec<Doc> = rows(doc, "conversation").into_iter().filter(|m| !s(m, "id").is_some_and(|i| known.contains(i))).collect();
        outgoing::dispatch(hc, doc, ticket, &fresh).await?;
        // The targets were kept just before this save: what the inbox reads of them follows at once.
        verdicts(hc.tx, hc.ctx.tenant, Some(ticket)).await?;
        crate::tags::apply(hc, doc, ticket).await?;
        crate::forms::ask(hc, doc, old).await?;
        let Some(agent) = s(doc, "assigned_to") else { return Ok(()) };
        let label = format!("{} {}", s(doc, "number").unwrap_or("Ticket"), s(doc, "subject").unwrap_or_default());
        if old.is_none_or(|o| s(o, "assigned_to") != Some(agent)) && agent != hc.ctx.email {
            notify_agent(hc.tx, hc.ctx.tenant, agent, ASSIGNED, &format!("{label} was assigned to you"), ticket).await?;
        }
        let replied = fresh.iter().any(|m| s(m, "author_kind") == Some("Customer"));
        if old.is_some() && replied {
            notify_agent(hc.tx, hc.ctx.tenant, agent, REPLY, &format!("The customer replied on {label}"), ticket).await?;
        }
        Ok(())
    }

    async fn validate(&self, hc: &mut HookCtx<'_>, doc: &Doc) -> Result<()> {
        let old = stored(hc, doc).await?;
        let mut errors = Vec::new();
        let opened = ts(doc, "opened_at");
        match &old {
            Some(o) if o.get("opened_at") != doc.get("opened_at") => errors.push(FieldError::new("opened_at", "cannot be changed once the ticket exists")),
            None if opened.is_some_and(|t| t > Utc::now() + Duration::minutes(5)) => errors.push(FieldError::new("opened_at", "cannot be in the future")),
            _ => {}
        }
        // The conversation is a record: what was sent stays as it was.
        let messages = rows(doc, "conversation");
        if let Some(o) = &old {
            let fields: Vec<String> = hc.ctx.schema.entity("TicketMessage").map(|e| e.value_fields().map(|f| f.name.clone()).collect()).unwrap_or_default();
            for before in rows(o, "conversation") {
                match messages.iter().position(|m| s(m, "id") == s(&before, "id")) {
                    None => {
                        errors.push(FieldError::new("conversation", "sent messages cannot be removed"));
                        break;
                    }
                    Some(i) if fields.iter().any(|f| messages[i].get(f) != before.get(f)) => {
                        errors.push(FieldError::new("body", "sent messages cannot be edited").in_row("conversation", i))
                    }
                    _ => {}
                }
            }
        }
        for (i, m) in messages.iter().enumerate() {
            if s(m, "author_kind") == Some("Customer") && b(m, "is_internal") {
                errors.push(FieldError::new("is_internal", "customers cannot write internal notes").in_row("conversation", i));
            }
            if let (Some(sent), Some(o)) = (ts(m, "sent_at"), opened)
                && sent < o
            {
                errors.push(FieldError::new("sent_at", "is before the ticket was opened").in_row("conversation", i));
            }
        }
        // While it waits for approval outside entitlement, only that decision moves it (FEO-030).
        if let Some(o) = &old
            && s(o, "entitlement_approval") == Some("Waiting")
            && s(doc, "entitlement_approval") == Some("Waiting")
            && s(o, "status") != s(doc, "status")
        {
            errors.push(FieldError::new("status", "waits On Hold until a Support Manager approves or declines working it outside the customer's entitlement"));
        }
        let rating = doc.get("satisfaction_rating").filter(|v| !v.is_null());
        let rated = rating.is_some() && old.as_ref().is_none_or(|o| o.get("satisfaction_rating") != doc.get("satisfaction_rating"));
        if rated && !matches!(s(doc, "status"), Some("Resolved" | "Closed")) {
            errors.push(FieldError::new("satisfaction_rating", "can be given once the ticket is resolved"));
        }
        related(hc, doc, old.as_ref(), &mut errors).await?;
        // Someone else's time entry changes only by its author or someone who may delete tickets.
        let entries = rows(doc, "time");
        if entries.len() > 500 {
            errors.push(FieldError::new("time", "at most 500 time entries on a ticket"));
        }
        if let Some(o) = &old
            && !may_log_for_others(hc)
        {
            let mine = hc.ctx.email.to_lowercase();
            let fields: Vec<String> = hc.ctx.schema.entity("TicketTime").map(|e| e.value_fields().map(|f| f.name.clone()).collect()).unwrap_or_default();
            let touched = rows(o, "time").into_iter().any(|before| {
                let theirs = s(&before, "agent").is_some_and(|a| !a.eq_ignore_ascii_case(&mine));
                let now = entries.iter().find(|r| s(r, "id") == s(&before, "id"));
                theirs && now.is_none_or(|n| fields.iter().any(|f| n.get(f) != before.get(f)))
            });
            if touched {
                errors.push(FieldError::new("time", "only the person who logged an entry, or someone who may delete tickets, changes it"));
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(Error::Validation(errors)) }
    }

    async fn action(&self, hc: &mut HookCtx<'_>, name: &str, doc: &Doc, params: &Value) -> Result<Option<Value>> {
        if let Some(approve) = match name {
            "approve_outside_entitlement" => Some(true),
            "decline_outside_entitlement" => Some(false),
            _ => None,
        } {
            return decide_outside_entitlement(hc, doc, approve, params).await.map(Some);
        }
        if name == "rate" {
            return crate::survey::rate(hc, doc, params).await.map(Some);
        }
        if name == "suggest_articles" {
            return crate::help::suggest(hc, doc, params).await.map(Some);
        }
        if name == "apply_macro" {
            return crate::macros::apply(hc, doc, params).await.map(Some);
        }
        if name == "merge_tickets" {
            return crate::merge::merge(hc, doc, params).await.map(Some);
        }
        if name == "split_message" {
            return crate::split::split(hc, doc, params).await.map(Some);
        }
        if name != "make_warranty_claim" {
            return Ok(None);
        }
        let mut input = Doc::new();
        for f in ["customer", "item", "serial_no"] {
            input.insert(f.into(), doc.get(f).cloned().unwrap_or(Value::Null));
        }
        input.insert("complaint".into(), json!(s(doc, "description").or(s(doc, "subject")).unwrap_or_default()));
        input.insert("ticket".into(), doc.get("id").cloned().unwrap_or(Value::Null));
        // The back link is read-only: only the engine sets it, for a user allowed to create claims.
        let claim = create_for_user(hc, "WarrantyClaim", input).await?;
        Ok(Some(created("WarrantyClaim", &claim)))
    }
}

// ───────────────────────────── maintenance ─────────────────────────────

fn delta(doc: &Doc, fields: Doc) -> Doc {
    fields.into_iter().filter(|(k, v)| doc.get(k).unwrap_or(&Value::Null) != v).collect()
}

async fn groups_cached(k: &Kernel, ctx: &Ctx, tx: &mut Tx, cache: &mut HashMap<Option<Uuid>, Vec<Uuid>>, customer: Option<Uuid>) -> Result<Vec<Uuid>> {
    if let Some(g) = cache.get(&customer) {
        return Ok(g.clone());
    }
    let (_, groups) = customer_and_groups(k, ctx, tx, customer).await?;
    cache.insert(customer, groups.clone());
    Ok(groups)
}

/// Which agreement applies to every ticket still being worked on, again: a new or edited agreement may now
/// apply, or a priority was raised by an escalation. A ticket whose agreement, targets or pausing changed is
/// saved through the full pipeline (as the system), so the platform's targets take the new seconds into their
/// rounds: the due moment becomes what is left of the new time from now. Safe on several replicas at once:
/// each ticket is read again under its lock before it is saved.
pub async fn refresh_slas(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    // ponytail: one read per open ticket per run; select by a stored next-deadline column if a
    // tenant keeps ~100k tickets open.
    let ent = k.entity(ctx, "Ticket")?;
    let sctx = sys(ctx);
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let slas = load_slas(k, ctx, &mut tx, |_| true).await?;
    let ids: Vec<Uuid> = sqlx::query_scalar("select id from e_ticket where tenant_id = $1 and status = any($2) order by id")
        .bind(ctx.tenant)
        .bind(&OPEN[..])
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut groups = HashMap::new();
    let mut changed = 0;
    for chunk in ids.chunks(200) {
        for &ticket in chunk {
            let mut tx = k.db.tenant_tx(ctx.tenant).await?;
            let Some(doc) = store::load(&mut tx, &ctx.schema, &ent, ctx.tenant, ticket, false).await? else { continue };
            let g = groups_cached(k, ctx, &mut tx, &mut groups, id(&doc, "customer")).await?;
            if delta(&doc, policy_fields(&slas, &g, &doc)).is_empty() {
                continue;
            }
            // Something moved: recompute from the locked row (an agent may have just saved it).
            let Some(doc) = store::load(&mut tx, &ctx.schema, &ent, ctx.tenant, ticket, true).await? else { continue };
            if !s(&doc, "status").is_some_and(|st| OPEN.contains(&st)) {
                continue;
            }
            let g = groups_cached(k, ctx, &mut tx, &mut groups, id(&doc, "customer")).await?;
            if delta(&doc, policy_fields(&slas, &g, &doc)).is_empty() {
                continue;
            }
            // The save recomputes the agreement (its hook) and the platform's targets follow; a same-value patch is enough.
            let mut touch = Doc::new();
            touch.insert("priority".into(), doc.get("priority").cloned().unwrap_or(Value::Null));
            match k.update_tx(&sctx, &mut tx, "Ticket", ticket, touch, None).await {
                Ok(_) => {
                    tx.commit().await?;
                    changed += 1;
                }
                Err(e) => tracing::warn!(%ticket, "the agreement of a ticket could not be updated: {e}"),
            }
        }
    }
    Ok(changed)
}

/// What a ticket's service level says, kept in the fields the inbox, the escalation rules and the reports read
/// (`sla_status`, `response_breached`, `resolution_breached`, `first_response_hours`, `resolution_hours`),
/// worked out from the platform's target states and rounds, never from the clock: Breached once a target was
/// missed (even when it was met late), Fulfilled once resolved in time, At Risk when a running target has used
/// `at_risk_percent` of the time between its start and its due moment, else On Track. One statement for one
/// ticket (after its save) or for every open one (maintenance); only changed rows are written, without a new
/// version, so an agent's open form stays valid. Returns the tickets that just became Breached, for the
/// agent to be told: a row is returned by the one statement that changed it, so two replicas tell once.
pub async fn verdicts(tx: &mut Tx, tenant: Uuid, only: Option<Uuid>) -> Result<Vec<(Uuid, Option<String>, String, String)>> {
    type Changed = (Uuid, Option<String>, String, String, Option<String>);
    let pct: i64 = sqlx::query_scalar("select at_risk_percent from e_support_settings where tenant_id = $1 limit 1")
        .bind(tenant)
        .fetch_optional(&mut **tx)
        .await?
        .flatten()
        .unwrap_or(75);
    Ok(sqlx::query_as::<_, Changed>(
        "with v as ( \
           select t.id, \
             case \
               when t.response_state is null and t.resolution_state is null then null \
               when t.response_state in ('breached', 'met_late') or t.resolution_state in ('breached', 'met_late') \
                 or t.next_reply_state in ('breached', 'met_late') or t.update_state in ('breached', 'met_late') \
                 or coalesce(t.next_reply_breached, false) or coalesce(t.update_breached, false) then 'Breached' \
               when t.resolution_state = 'met' then 'Fulfilled' \
               when exists (select 1 from record_target r where r.tenant_id = t.tenant_id and r.entity = 'Ticket' and r.record_id = t.id and r.started_at is not null \
                              and r.met_at is null and r.paused_at is null and r.breached_at is null and r.due_at is not null \
                              and now() >= r.started_at + (r.due_at - r.started_at) * ($2::float8 / 100)) then 'At Risk' \
               else 'On Track' end as status, \
             coalesce(t.response_state in ('breached', 'met_late'), false) as rb, \
             coalesce(t.resolution_state in ('breached', 'met_late'), false) as zb, \
             coalesce(t.next_reply_breached, false) or coalesce(t.next_reply_state in ('breached', 'met_late'), false) as nb, \
             coalesce(t.update_breached, false) or coalesce(t.update_state in ('breached', 'met_late'), false) as ub, \
             (select round(r.worked_secs / 3600.0, 2) from record_target r where r.tenant_id = t.tenant_id and r.entity = 'Ticket' and r.record_id = t.id and r.target = 'respond' and r.met_at is not null) as frh, \
             (select round(r.worked_secs / 3600.0, 2) from record_target r where r.tenant_id = t.tenant_id and r.entity = 'Ticket' and r.record_id = t.id and r.target = 'resolve' and r.met_at is not null) as zh \
           from e_ticket t where t.tenant_id = $1 and (($3::uuid is not null and t.id = $3) or ($3::uuid is null and t.status = any($4)))) \
         update e_ticket t set sla_status = v.status, response_breached = v.rb, resolution_breached = v.zb, next_reply_breached = v.nb, update_breached = v.ub, \
                first_response_hours = coalesce(v.frh, t.first_response_hours), resolution_hours = coalesce(v.zh, t.resolution_hours) \
         from v where t.tenant_id = $1 and t.id = v.id \
           and (t.sla_status is distinct from v.status or t.response_breached is distinct from v.rb or t.resolution_breached is distinct from v.zb \
                or t.next_reply_breached is distinct from v.nb or t.update_breached is distinct from v.ub \
                or t.first_response_hours is distinct from coalesce(v.frh, t.first_response_hours) or t.resolution_hours is distinct from coalesce(v.zh, t.resolution_hours)) \
         returning t.id, t.assigned_to, coalesce(t.number, 'Ticket'), coalesce(t.subject, ''), v.status",
    )
    .bind(tenant)
    .bind(pct as f64)
    .bind(only)
    .bind(&OPEN[..])
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .filter(|c: &Changed| c.4.as_deref() == Some("Breached"))
    .map(|(i, agent, number, subject, _)| (i, agent, number, subject))
    .collect())
}

/// [`verdicts`] for every open ticket, telling each agent whose ticket just became Breached.
pub async fn refresh_verdicts(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let breached = verdicts(&mut tx, ctx.tenant, None).await?;
    for (ticket, agent, number, subject) in &breached {
        if let Some(agent) = agent {
            notify_agent(&mut tx, ctx.tenant, agent, SLA, &format!("SLA breached on {number} {subject}"), *ticket).await?;
        }
    }
    tx.commit().await?;
    Ok(breached.len())
}

/// A rule of what happens to a ticket whose agreement is in trouble, or that a condition picks out.
#[derive(Clone)]
pub struct Escalation {
    pub level: i64,
    trigger: String,
    /// The rule's condition on the ticket; `Err` when it does not compile (a rule saved before conditions were checked).
    condition: Option<std::result::Result<Expr, String>>,
    priority: Option<String>,
    team: Option<Uuid>,
    assign_to: Option<String>,
    move_to_team: Option<Uuid>,
    raise_priority_to: Option<String>,
    notify: Option<String>,
}

impl Escalation {
    fn from_doc(doc: &Doc) -> Escalation {
        let text = |f: &str| s(doc, f).map(str::to_string);
        Escalation {
            level: int(doc, "level"),
            trigger: text("trigger").unwrap_or_default(),
            condition: text("condition").map(|c| {
                Expr::compile(&c)
                    .inspect_err(|e| tracing::warn!(level = int(doc, "level"), "an escalation rule's condition does not compile, so it never applies: {e}"))
            }),
            priority: text("priority"),
            team: id(doc, "team"),
            assign_to: text("assign_to"),
            move_to_team: id(doc, "move_to_team"),
            raise_priority_to: text("raise_priority_to"),
            notify: text("notify"),
        }
    }

    /// Whether the rule fits the ticket: its trigger (Condition is always due), priority and team, then its condition on
    /// the ticket's view (`view`, as conditions read it). A condition that fails on this ticket skips the rule for it.
    fn applies(&self, doc: &Doc, view: &Value, user: &Value) -> bool {
        let verdict = s(doc, "sla_status").unwrap_or_default();
        let due = match self.trigger.as_str() {
            "Condition" => true,
            "At Risk" => matches!(verdict, "At Risk" | "Breached"),
            _ => verdict == "Breached",
        };
        if !(due && self.priority.as_deref().is_none_or(|p| s(doc, "priority") == Some(p)) && self.team.is_none_or(|t| id(doc, "team") == Some(t))) {
            return false;
        }
        match &self.condition {
            None => true,
            Some(Err(_)) => false,
            Some(Ok(e)) => e.eval_bool(&Scope { doc: view, old: None, parent: None, user }).unwrap_or_else(|err| {
                tracing::warn!(level = self.level, ticket = s(doc, "number").unwrap_or_default(), "an escalation rule's condition failed: {err}");
                false
            }),
        }
    }
}

/// The next rule for a ticket: the lowest level above the one it reached that applies to it.
pub fn next_escalation<'a>(rules: &'a [Escalation], doc: &Doc, view: &Value, user: &Value) -> Option<&'a Escalation> {
    let reached = int(doc, "escalation_level");
    rules.iter().filter(|r| r.level > reached && r.applies(doc, view, user)).min_by_key(|r| r.level)
}

/// Fires what is due on tickets in trouble. A level is recorded on the ticket, so a rule fires once
/// however often this runs, on however many replicas: rows are re-read under a lock.
pub async fn escalate(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let ent = k.entity(ctx, "Ticket")?;
    let rules: Vec<Escalation> = k
        .list(ctx, "EscalationRule", &ferrum_kernel::ListQuery { limit: Some(100), filters: vec![Filter::eq("enabled", json!(true))], ..Default::default() })
        .await?
        .rows
        .iter()
        .map(Escalation::from_doc)
        .collect();
    let Some(top) = rules.iter().map(|r| r.level).max() else { return Ok(0) };
    // A Condition rule may pick out any open ticket; the others only those whose agreement is in trouble.
    let any_condition = rules.iter().any(|r| r.trigger == "Condition");
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let rows_: Vec<(Uuid,)> = sqlx::query_as(
        "select id from e_ticket where tenant_id = $1 and status = any($2) and coalesce(escalation_level, 0) < $3 \
         and ($4 or sla_status in ('At Risk', 'Breached')) order by id",
    )
    .bind(ctx.tenant)
    .bind(&OPEN[..])
    .bind(top)
    .bind(any_condition)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let user = ctx.user_value();
    let due = |doc: &Doc| next_escalation(&rules, doc, &ent.cel_view(&Value::Object(doc.clone()), &ctx.schema), &user).cloned();
    let mut fired = 0;
    for (ticket,) in rows_ {
        let mut tx = k.db.tenant_tx(ctx.tenant).await?;
        // Looked at without a lock first, then chosen again from the locked row (another replica may have fired it).
        let Some(doc) = store::load(&mut tx, &ctx.schema, &ent, ctx.tenant, ticket, false).await? else { continue };
        if due(&doc).is_none() {
            continue;
        }
        let Some(doc) = store::load(&mut tx, &ctx.schema, &ent, ctx.tenant, ticket, true).await? else { continue };
        if !s(&doc, "status").is_some_and(|st| OPEN.contains(&st)) {
            continue;
        }
        let Some(rule) = due(&doc) else { continue };
        let mut values = Doc::new();
        values.insert("escalation_level".into(), json!(rule.level));
        values.insert("escalated_at".into(), ts_value(Utc::now()));
        if let Some(who) = &rule.assign_to {
            values.insert("assigned_to".into(), json!(who));
        }
        if let Some(team) = rule.move_to_team {
            values.insert("team".into(), json!(team.to_string()));
        }
        if let Some(priority) = &rule.raise_priority_to {
            values.insert("priority".into(), json!(priority));
        }
        // What the escalation replaced, so an automation on the ticket's updated event can tell it from any other change.
        let was: serde_json::Map<String, Value> =
            values.iter().filter(|(f, v)| doc.get(*f) != Some(*v)).map(|(f, _)| (f.clone(), doc.get(f).cloned().unwrap_or(Value::Null))).collect();
        k.set_values_tx(ctx, &mut tx, "Ticket", ticket, values).await?;
        let label = format!("{} {}", s(&doc, "number").unwrap_or("Ticket"), s(&doc, "subject").unwrap_or_default());
        let title = format!("Escalated: {label}");
        for who in rule.assign_to.iter().chain(rule.notify.iter()).map(String::as_str).chain(s(&doc, "assigned_to")) {
            notify_agent(&mut tx, ctx.tenant, who, SLA, &title, ticket).await?;
        }
        let payload = json!({"entity": "Ticket", "id": ticket, "event": "updated", "actor": Value::Null, "depth": ctx.depth, "doc": store::load(&mut tx, &ctx.schema, &ent, ctx.tenant, ticket, false).await?, "was": was});
        outbox::enqueue(&mut tx, ctx.tenant, "Ticket.updated", Some("Ticket"), Some(ticket), payload).await?;
        ferrum_kernel::audit::record(&mut tx, ctx, "Ticket", ticket, "escalate", None, json!({"level": rule.level})).await?;
        tx.commit().await?;
        fired += 1;
    }
    Ok(fired)
}

/// Closes tickets resolved longer ago than the grace period (Support Settings, 7 days by default)
/// through the full document pipeline (event, audit). The version read with the candidate is
/// required, so a ticket reopened in the meantime is left alone.
pub async fn auto_close(k: &Kernel, ctx: &Ctx) -> Result<usize> {
    let mut tx = k.db.tenant_tx(ctx.tenant).await?;
    let setting: Option<Option<i64>> =
        sqlx::query_scalar("select auto_close_days from e_support_settings where tenant_id = $1 limit 1").bind(ctx.tenant).fetch_optional(&mut *tx).await?;
    let days = setting.flatten().unwrap_or(7);
    if days <= 0 {
        tx.commit().await?;
        return Ok(0);
    }
    let due: Vec<(Uuid, i32)> = sqlx::query_as(
        "select id, version from e_ticket where tenant_id = $1 and status = 'Resolved' and resolved_at < now() - make_interval(days => $2) order by resolved_at",
    )
    .bind(ctx.tenant)
    .bind(days.min(36_500) as i32)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut closed = 0;
    for (ticket, version) in due {
        let mut patch = Doc::new();
        patch.insert("status".into(), json!("Closed"));
        match k.update(ctx, "Ticket", ticket, patch, Some(version.into())).await {
            Ok(_) => closed += 1,
            Err(Error::Conflict(_)) => {}
            Err(e) => tracing::warn!(%ticket, "auto-close failed: {e}"),
        }
    }
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(agent: &str, active: bool, max_open: i64) -> Member {
        Member { agent: agent.into(), active, max_open }
    }

    #[test]
    fn round_robin_takes_turns_and_skips_inactive_and_full_members() {
        let team = [m("a", true, 0), m("b", false, 0), m("c", true, 2), m("d", true, 0)];
        let mut open = HashMap::new();
        let mut last: Option<String> = None;
        let mut got = Vec::new();
        for _ in 0..6 {
            let next = pick_member(&team, last.as_deref(), &open, false).unwrap();
            *open.entry(next.clone()).or_insert(0) += 1;
            got.push(next.clone());
            last = Some(next);
        }
        assert_eq!(got, ["a", "c", "d", "a", "c", "d"]);
        // c now has 2 open tickets (its limit): it is skipped from now on.
        assert_eq!(pick_member(&team, Some("a"), &open, false).as_deref(), Some("d"));
        assert_eq!(pick_member(&team, Some("unknown"), &open, false).as_deref(), Some("a"), "a removed agent restarts the turn");
        let nobody = [m("x", false, 0), m("y", true, 1)];
        assert_eq!(pick_member(&nobody, None, &HashMap::from([("y".to_string(), 1)]), false), None);
        assert_eq!(pick_member(&[], None, &HashMap::new(), false), None);
    }

    #[test]
    fn load_balancing_picks_the_least_loaded_in_turn_order() {
        let team = [m("a", true, 0), m("b", true, 0), m("c", true, 0)];
        let open = HashMap::from([("a".to_string(), 3), ("b".to_string(), 1), ("c".to_string(), 1)]);
        assert_eq!(pick_member(&team, None, &open, true).as_deref(), Some("b"));
        assert_eq!(pick_member(&team, Some("b"), &open, true).as_deref(), Some("c"), "ties go to whoever's turn comes first");
        let capped = [m("a", true, 0), m("b", true, 1)];
        assert_eq!(pick_member(&capped, None, &HashMap::from([("a".to_string(), 5), ("b".to_string(), 1)]), true).as_deref(), Some("a"));
    }

    fn rule(level: i64, trigger: &str, priority: Option<&str>) -> Escalation {
        Escalation {
            level,
            trigger: trigger.into(),
            condition: None,
            priority: priority.map(str::to_string),
            team: None,
            assign_to: None,
            move_to_team: None,
            raise_priority_to: None,
            notify: None,
        }
    }

    #[test]
    fn escalations_fire_in_order_and_once() {
        let rules = [rule(2, "Breached", None), rule(1, "At Risk", None), rule(3, "Breached", Some("Urgent"))];
        let level = |fields: Value| next_escalation(&rules, &ticket(fields.clone()), &fields, &json!({})).map(|r| r.level);
        assert_eq!(level(json!({"sla_status": "On Track"})), None, "nothing is wrong");
        assert_eq!(level(json!({"sla_status": "At Risk"})), Some(1));
        assert_eq!(level(json!({"sla_status": "At Risk", "escalation_level": 1})), None, "a rule does not fire twice");
        assert_eq!(level(json!({"sla_status": "Breached", "escalation_level": 1})), Some(2), "a breach goes further");
        assert_eq!(level(json!({"sla_status": "Breached"})), Some(1), "from the bottom, one at a time");
        assert_eq!(level(json!({"sla_status": "Breached", "escalation_level": 2, "priority": "Low"})), None, "not this priority");
        assert_eq!(level(json!({"sla_status": "Breached", "escalation_level": 2, "priority": "Urgent"})), Some(3));

        // A Condition rule is due whatever the SLA says, once its condition holds; a condition that fails skips the rule.
        let mut reopened = rule(1, "Condition", None);
        reopened.condition = Some(Expr::compile("doc.reopen_count >= 2"));
        let mut hindi = rule(2, "Breached", None);
        hindi.condition = Some(Expr::compile("doc.language == 'hi'"));
        let mut broken = rule(3, "Condition", None);
        broken.condition = Some(Expr::compile("doc.nothing.deeper > 1"));
        let mut never = rule(4, "Condition", None);
        never.condition = Some(Err("does not compile".into()));
        let rules = [reopened, hindi, broken, never];
        let level = |fields: Value| next_escalation(&rules, &ticket(fields.clone()), &fields, &json!({})).map(|r| r.level);
        assert_eq!(level(json!({"sla_status": "On Track", "reopen_count": 2})), Some(1));
        assert_eq!(level(json!({"sla_status": "On Track", "reopen_count": 2, "escalation_level": 1})), None, "fired once; the others do not hold");
        assert_eq!(level(json!({"sla_status": "Breached", "language": "hi", "escalation_level": 1})), Some(2));
        assert_eq!(level(json!({"sla_status": "Breached", "language": "en", "escalation_level": 1})), None, "the condition narrows the SLA rule");
    }

    fn sla(name: &str, customer: Option<Uuid>, group: Option<Uuid>, team: Option<Uuid>, ticket_type: Option<Uuid>, priorities: &[(&str, &str, &str)]) -> Sla {
        let mut doc = Doc::new();
        doc.insert("id".into(), json!(Uuid::now_v7().to_string()));
        doc.insert("sla_name".into(), json!(name));
        doc.insert("customer".into(), json!(customer.map(|c| c.to_string())));
        doc.insert("customer_group".into(), json!(group.map(|c| c.to_string())));
        doc.insert("team".into(), json!(team.map(|c| c.to_string())));
        doc.insert("ticket_type".into(), json!(ticket_type.map(|c| c.to_string())));
        doc.insert("pause_on_hold".into(), json!(true));
        doc.insert("pause_on_replied".into(), json!(false));
        doc.insert(
            "priorities".into(),
            Value::Array(priorities.iter().map(|(p, r, z)| json!({"priority": p, "response_hours": r, "resolution_hours": z})).collect()),
        );
        Sla::from_doc(&doc, &Default::default()).unwrap()
    }

    fn ticket(fields: Value) -> Doc {
        fields.as_object().cloned().unwrap()
    }

    #[test]
    fn the_most_specific_agreement_with_the_priority_applies() {
        let (acme, retail, all, incident, billing) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let slas = [
            sla("Default", None, None, None, None, &[("Low", "16", "80"), ("Medium", "8", "40"), ("High", "4", "16"), ("Urgent", "1", "4")]),
            sla("Incidents", None, None, None, Some(incident), &[("High", "2", "8")]),
            sla("All Customers", None, Some(all), None, None, &[("High", "3", "12")]),
            sla("Retail", None, Some(retail), None, None, &[("High", "2", "10")]),
            sla("Acme", Some(acme), None, None, None, &[("High", "1", "4")]),
            sla("Billing", None, None, Some(billing), None, &[("High", "2", "6")]),
        ];
        let chain = [retail, all];
        let name = |doc: Value, groups: &[Uuid]| pick(&slas, &ticket(doc), groups).map(|x| x.name.clone());
        assert_eq!(name(json!({"priority": "High", "customer": acme.to_string()}), &chain).as_deref(), Some("Acme"));
        assert_eq!(name(json!({"priority": "High"}), &chain).as_deref(), Some("Retail"), "the nearest group wins");
        assert_eq!(name(json!({"priority": "High"}), &[all]).as_deref(), Some("All Customers"));
        assert_eq!(name(json!({"priority": "High", "ticket_type": incident.to_string()}), &[]).as_deref(), Some("Incidents"));
        assert_eq!(name(json!({"priority": "Low", "customer": acme.to_string()}), &chain).as_deref(), Some("Default"), "Acme sets no Low target");
        assert_eq!(name(json!({"priority": "High", "team": billing.to_string()}), &[]).as_deref(), Some("Billing"), "a team's own agreement");
        assert_eq!(
            name(json!({"priority": "High", "team": billing.to_string(), "ticket_type": incident.to_string()}), &[]).as_deref(),
            Some("Billing"),
            "the team outranks the type"
        );
        assert_eq!(
            name(json!({"priority": "High", "team": billing.to_string(), "customer": acme.to_string()}), &[]).as_deref(),
            Some("Acme"),
            "the customer outranks the team"
        );
    }

    #[test]
    fn what_the_targets_are_told() {
        let slas = [sla("Default", None, None, None, None, &[("Medium", "8", "40"), ("Urgent", "1", "4")])];
        let f = policy_fields(&slas, &[], &ticket(json!({"priority": "Urgent"})));
        assert_eq!((f["response_secs"].clone(), f["resolution_secs"].clone()), (json!(3600), json!(14400)), "working seconds");
        assert_eq!(
            (f["service_level_agreement"].clone(), f["sla_pause_hold"].clone(), f["sla_pause_replied"].clone()),
            (json!(slas[0].id.to_string()), json!(true), json!(false))
        );
        let none = policy_fields(&slas, &[], &ticket(json!({"priority": "Low"})));
        assert_eq!(
            (none["response_secs"].clone(), none["service_level_agreement"].clone()),
            (Value::Null, Value::Null),
            "no target at this priority: no clock"
        );
        let half = sla("Half", None, None, None, None, &[("Medium", "0.5", "1.25")]);
        let f = policy_fields(&[half], &[], &ticket(json!({"priority": "Medium"})));
        assert_eq!((f["response_secs"].clone(), f["resolution_secs"].clone()), (json!(1800), json!(4500)));
        assert_eq!((f["next_reply_secs"].clone(), f["update_secs"].clone()), (Value::Null, Value::Null), "no such clock when the row sets none");
        let mut both = sla("Both", None, None, None, None, &[]);
        both.targets.insert("Medium".into(), Promise { response: 3600, resolution: 7200, next_reply: Some(1800), update: Some(28800) });
        let f = policy_fields(&[both], &[], &ticket(json!({"priority": "Medium"})));
        assert_eq!((f["next_reply_secs"].clone(), f["update_secs"].clone()), (json!(1800), json!(28800)));
        let mut doc = Doc::new();
        doc.insert("id".into(), json!(Uuid::now_v7().to_string()));
        doc.insert(
            "priorities".into(),
            json!([{"priority": "Low", "response_hours": "1", "resolution_hours": "2", "next_reply_hours": "0.5", "update_hours": null}]),
        );
        let read = Sla::from_doc(&doc, &Default::default()).unwrap();
        let p = read.targets["Low"];
        assert_eq!((p.next_reply, p.update), (Some(1800), None), "read from the agreement's row");
    }
}
