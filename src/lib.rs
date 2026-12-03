//! Support: tickets with SLAs on business hours, teams and assignment, knowledge base, warranty claims and maintenance.
//!
//! Hooks are registered per entity, so a tenant without the `support` package never runs them.

mod erp;
mod forms;
mod help;
mod hours;
pub mod inbound;
mod kb;
mod keys;
mod macros;
mod mail;
mod merge;
mod outgoing;
pub mod phone;
mod replies;
mod reports;
mod request;
mod routing;
mod site;
mod split;
mod survey;
mod tags;
pub mod texts;
mod ticket;
mod visits;
pub mod voicemail;
mod warranty;

use ferrum_domain::reports::ReportSource;
use ferrum_kernel::{Ctx, Doc, Error, HookRegistry, Kernel, Result, Tx};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

/// Registers this package's document hooks. Call it inside the platform's registration of the app,
/// `hooks.app("helpdesk", …)`: Helpdesk takes its own vault handle there (`keys.rs`).
pub fn register(hooks: &mut HookRegistry) {
    keys::remember(hooks.vault());
    hooks
        .register("Ticket", Arc::new(ticket::TicketHook))
        .register("ServiceLevelAgreement", Arc::new(ticket::SlaHook))
        .register("SupportTeam", Arc::new(ticket::TeamHook))
        .register("TicketStatus", Arc::new(ticket::StatusHook))
        .register("TicketAssignmentRule", Arc::new(ticket::RuleHook))
        .register("EscalationRule", Arc::new(ticket::RuleHook))
        .register("KbArticle", Arc::new(kb::ArticleHook))
        .register("SavedReply", Arc::new(replies::ReplyHook))
        .register("WarrantyClaim", Arc::new(warranty::ClaimHook))
        .register("MaintenanceSchedule", Arc::new(visits::ScheduleHook))
        .register("MaintenanceVisit", Arc::new(visits::VisitHook))
        .register("TicketTag", Arc::new(tags::TagHook))
        .register("TagRule", Arc::new(tags::RuleHook))
        .register("SupportAddress", Arc::new(inbound::AddressHook))
        .register("InboundLog", Arc::new(inbound::LogHook));
    // A voicemail Telecom reports becomes a ticket where the connector `helpdesk_telecom` is installed (voicemail.rs).
    hooks.add_event_sink(Arc::new(voicemail::VoicemailSink));
    // A customer's text or chat message the platform filed on a ticket joins its conversation (texts.rs).
    hooks.add_event_sink(Arc::new(texts::TextSink));
    // A voicemail or a missed call on a support line of Mail's phone opens a ticket where `helpdesk_phone` is installed (phone.rs).
    hooks.add_event_sink(Arc::new(phone::PhoneSink));
    // A solved ticket's customer is asked for a score by a Forms survey, and the answer is kept on the ticket (forms.rs).
    hooks.add_event_sink(Arc::new(forms::ScoreSink));
    hooks.add_site("helpdesk", Arc::new(site::HelpdeskSite));
}

/// This package's reports.
pub fn reports() -> Vec<Arc<dyn ReportSource>> {
    vec![Arc::new(reports::SupportReports)]
}

/// One workspace's upkeep, which the platform runs every few minutes where Helpdesk is installed, on whichever replica is
/// free, and may run again: re-evaluates the SLA of open tickets and closes tickets resolved longer than the grace
/// period. A failing step is logged and the first error is returned.
pub async fn maintenance(k: &Kernel, tenant: Uuid) -> Result<()> {
    let res = async {
        let schema = k.registry.schema(tenant).await?;
        let ctx = Ctx::system(tenant, schema);
        hours::ensure_for_tenant(k, &ctx).await?;
        mail::sync_all(k, &ctx).await?;
        help::ensure_defaults(k, &ctx).await?;
        let refreshed = ticket::refresh_slas(k, &ctx).await? + ticket::refresh_verdicts(k, &ctx).await?;
        survey::send_due(k, &ctx).await?;
        let escalated = ticket::escalate(k, &ctx).await? + routing::reassign_unanswered(k, &ctx).await?;
        let closed = ticket::auto_close(k, &ctx).await?;
        if refreshed + escalated + closed > 0 {
            tracing::info!(%tenant, refreshed, escalated, closed, "support maintenance");
        }
        Ok::<_, Error>(())
    }
    .await;
    if let Err(e) = &res {
        tracing::warn!(%tenant, "support maintenance failed: {e}");
    }
    res
}

/// A whole-number field (missing or empty reads as 0).
fn int(doc: &Doc, key: &str) -> i64 {
    doc.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// Quoted physical table of a child table field (`e_parent__field`, shortened when long).
fn child_table(ctx: &Ctx, entity: &str, field: &str) -> Result<String> {
    ctx.schema
        .entity(entity)
        .and_then(|e| e.children.get(field))
        .map(|c| ferrum_kernel::ddl::q(&c.table))
        .ok_or_else(|| Error::internal(format!("{entity}.{field} is not a table")))
}

/// A linked record, or `None` when it does not exist (link validation reports that to the user).
async fn linked(k: &Kernel, ctx: &Ctx, tx: &mut Tx, entity: &str, id: Uuid) -> Result<Option<Doc>> {
    match ferrum_domain::util::get(k, ctx, tx, entity, id).await {
        Ok(d) => Ok(Some(d)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

include!(concat!(env!("OUT_DIR"), "/packages.rs"));
include!(concat!(env!("OUT_DIR"), "/ui.rs"));

/// This app's manifest (`app.yaml`).
pub const MANIFEST: &str = include_str!("../app.yaml");

/// The manifest of the connector app with ERP (`connectors/erp/app.yaml`, package `helpdesk_erp`).
/// It ships with Helpdesk.
pub const CONNECTOR_MANIFEST: &str = include_str!("../connectors/erp/app.yaml");

/// The manifest of the connector app with Telecom (`connectors/telecom/app.yaml`, package `helpdesk_telecom`): a
/// voicemail on a support number becomes a ticket with its recording. It ships with Helpdesk.
pub const TELECOM_CONNECTOR_MANIFEST: &str = include_str!("../connectors/telecom/app.yaml");

/// The manifest of the connector app with Forms (`connectors/forms/app.yaml`, package `helpdesk_forms`): a solved ticket's
/// customer is asked for an NPS or CES score. It ships with Helpdesk.
pub const FORMS_CONNECTOR_MANIFEST: &str = include_str!("../connectors/forms/app.yaml");

/// The manifest of the connector app with Mail (`connectors/mail/app.yaml`, package `helpdesk_mail`): replies go out as
/// Mail's own mail, and mail to a support address becomes a ticket. It ships with Helpdesk.
pub const MAIL_CONNECTOR_MANIFEST: &str = include_str!("../connectors/mail/app.yaml");

/// The manifest of the connector app with Mail's phone (`connectors/phone/app.yaml`, package `helpdesk_phone`): a voicemail
/// or a missed call on a support line becomes a ticket. It ships with Helpdesk.
pub const PHONE_CONNECTOR_MANIFEST: &str = include_str!("../connectors/phone/app.yaml");

/// This app's metadata packages, embedded at build time.
pub fn packages() -> std::result::Result<Vec<ferrum_meta::Package>, ferrum_meta::MetaError> {
    ferrum_meta::catalog::load_embedded(EMBEDDED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interface_is_a_release_the_platform_takes() {
        let m = ferrum_apps::AppManifest::parse(MANIFEST).expect("app.yaml");
        assert_eq!(m.routes(), vec![("helpdesk".to_string(), vec![])]);
        let files = UI.iter().map(|(p, b)| (p.to_string(), b.to_vec())).collect();
        let ui = ferrum_apps::ui::prepare("helpdesk", files).expect("ui/dist is an interface release");
        assert!(UI.iter().any(|(p, _)| *p == "index.html") && !UI.iter().any(|(p, _)| p.starts_with('.')), "{}", ui.digest);
        ferrum_apps::AppManifest::parse(CONNECTOR_MANIFEST).expect("connectors/erp/app.yaml");
        let m = ferrum_apps::AppManifest::parse(TELECOM_CONNECTOR_MANIFEST).expect("connectors/telecom/app.yaml");
        assert_eq!(m.id, "helpdesk-telecom");
        let f = ferrum_apps::AppManifest::parse(FORMS_CONNECTOR_MANIFEST).expect("connectors/forms/app.yaml");
        assert_eq!(f.id, "helpdesk-forms");
        let mail = ferrum_apps::AppManifest::parse(MAIL_CONNECTOR_MANIFEST).expect("connectors/mail/app.yaml");
        assert_eq!(mail.id, "helpdesk-mail");
        assert!(packages().expect("packages").iter().any(|p| p.manifest.package == "helpdesk_mail"), "its package ships in the crate");
        let phone = ferrum_apps::AppManifest::parse(PHONE_CONNECTOR_MANIFEST).expect("connectors/phone/app.yaml");
        assert_eq!(phone.id, "helpdesk-phone");
        assert!(packages().expect("packages").iter().any(|p| p.manifest.package == "helpdesk_phone"), "its package ships in the crate");
        assert!(packages().expect("packages").iter().any(|p| p.manifest.package == "helpdesk_forms"), "its package ships in the crate");
        assert!(packages().expect("packages").iter().any(|p| p.manifest.package == "helpdesk_telecom"), "its package ships in the crate");
    }
}
