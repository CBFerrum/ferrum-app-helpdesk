//! A solved ticket's survey through Forms (S11-C5, `FERRUM_HELPDESK_TEST_DATABASE_URL`, reset first), with the real Forms app:
//! one invitation per resolution, the score kept on the ticket by Forms' event (the latest revision only), and a
//! ticket solved as before where the connector or a survey is missing or refused.

mod common;
use common::*;
use ferrum_kernel::tenant::NewTenant;
use serde_json::{Value, json};
use uuid::Uuid;

#[test]
fn surveys() {
    run(scenario());
}

async fn invitations(e: &Env, form: Uuid) -> i64 {
    let mut tx = e.k.db.tenant_tx(e.tenant).await.unwrap();
    let n = sqlx::query_scalar("select count(*) from e_form_invitation where tenant_id = $1 and form = $2")
        .bind(e.tenant)
        .bind(form)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    n
}

/// Forms says a survey about a ticket was answered, as its event does: ids and the score, never an answer.
async fn answered(e: &Env, ticket: Uuid, metric: &str, score: &str, revision: i64) {
    let mut tx = e.k.db.tenant_tx(e.tenant).await.unwrap();
    let payload = json!({"form": Uuid::now_v7(), "invitation": Uuid::now_v7(), "response": Uuid::now_v7(), "revision": revision,
                         "subject_entity": "Ticket", "subject_id": ticket.to_string(), "event_key": "nps", "metric": metric, "metric_score": score});
    ferrum_kernel::outbox::enqueue(&mut tx, e.tenant, "forms.survey_answered", Some("FormResponse"), None, payload).await.unwrap();
    tx.commit().await.unwrap();
    drain(&e.k).await;
}

/// The customer writes: the conversation as it is, and their message at the end.
async fn customer_says(e: &Env, ticket: Uuid, body: &str) {
    let mut conversation: Vec<Value> = e.get("Ticket", ticket).await["conversation"].as_array().cloned().unwrap_or_default();
    conversation.push(json!({"author_kind": "Customer", "author": "ada@cust.test", "body": body}));
    e.update("Ticket", ticket, json!({"conversation": conversation})).await;
}

async fn solve(e: &Env, ticket: Uuid) {
    e.update("Ticket", ticket, json!({"status": "Resolved", "resolution_details": "Done"})).await;
}

async fn scenario() {
    let e = boot_with("forms", false, vec![], &["helpdesk_forms"]).await;
    let survey = |title: &str| {
        json!({"title": title, "kind": "Survey", "min_fill_seconds": 0, "survey_metric": "NPS", "metric_question": "nps", "survey_cooldown_days": 0,
               "questions": [{"key": "nps", "label": "How likely are you to recommend us?", "question_type": "nps", "required": true}]})
    };
    let form = uid(&e.insert("Form", survey("After your ticket")).await);
    e.action(&e.admin, "Form", form, "publish", json!({})).await.expect("published");
    let ticket = uid(&e.insert("Ticket", json!({"subject": "Printer jam", "contact_email": "ada@cust.test", "contact_name": "Ada"})).await);

    // ── no survey named: solved as before, nothing asked ──
    solve(&e, ticket).await;
    assert_eq!((e.get("Ticket", ticket).await["status"].clone(), invitations(&e, form).await), (json!("Resolved"), 0), "no survey named in Support Settings");

    // ── a survey named: one invitation for the next resolution, once however often the ticket is saved ──
    e.settings(json!({"hdf_survey_form": form.to_string()})).await;
    customer_says(&e, ticket, "Still broken").await;
    assert_eq!(e.get("Ticket", ticket).await["status"], json!("Open"), "the customer's words reopened it");
    solve(&e, ticket).await;
    e.update("Ticket", ticket, json!({"resolution_details": "Done again"})).await;
    assert_eq!(invitations(&e, form).await, 1, "a_solved_ticket_gets_one_survey_per_resolution");
    let mut tx = e.k.db.tenant_tx(e.tenant).await.unwrap();
    let who: (String, String, String) =
        sqlx::query_as("select recipient_email::text, subject_entity, subject_id from e_form_invitation where tenant_id = $1 and form = $2")
            .bind(e.tenant)
            .bind(form)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(who, ("ada@cust.test".to_string(), "Ticket".to_string(), ticket.to_string()));
    // Reopened and solved again: asked again, for that resolution.
    customer_says(&e, ticket, "And again").await;
    solve(&e, ticket).await;
    assert_eq!(invitations(&e, form).await, 2, "a ticket solved again is asked again");

    // ── the score comes back by Forms' event, the latest revision only ──
    answered(&e, ticket, "NPS", "9", 1).await;
    assert_eq!(e.get("Ticket", ticket).await["hdf_nps"], json!(9), "the_score_comes_back_by_event");
    answered(&e, ticket, "NPS", "6", 2).await;
    answered(&e, ticket, "NPS", "10", 1).await;
    assert_eq!(e.get("Ticket", ticket).await["hdf_nps"], json!(6), "a later revision replaces an earlier one; an older one changes nothing");
    answered(&e, ticket, "CES", "5.0", 1).await;
    let t = e.get("Ticket", ticket).await;
    assert_eq!((t["hdf_ces"].clone(), t["hdf_nps"].clone()), (json!(5), json!(6)), "a metric keeps to its own field");
    answered(&e, ticket, "CSAT", "4", 1).await;
    assert_eq!(e.get("Ticket", ticket).await["hdf_nps"], json!(6), "a metric Helpdesk does not keep changes nothing");

    // ── a survey Forms refuses never stops a ticket being solved ──
    let draft = uid(&e.insert("Form", survey("Not published")).await);
    e.settings(json!({"hdf_survey_form": draft.to_string()})).await;
    let other = uid(&e.insert("Ticket", json!({"subject": "Second", "contact_email": "bo@cust.test", "contact_name": "Bo"})).await);
    solve(&e, other).await;
    assert_eq!(
        (e.get("Ticket", other).await["status"].clone(), invitations(&e, draft).await),
        (json!("Resolved"), 0),
        "form not published: solved, nothing sent"
    );

    // ── a workspace without the connector solves as before ──
    let tenant =
        e.k.create_tenant(NewTenant {
            slug: "alone".into(),
            name: "Alone".into(),
            admin_email: "admin@alone.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["helpdesk".into()],
            settings: None,
        })
        .await
        .expect("a workspace without the connector");
    let session = e.k.login("alone", "admin@alone.test", PASSWORD).await.expect("login");
    let admin = e.k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let t = uid(&e.k.insert(&admin, "Ticket", obj(json!({"subject": "Plain", "contact_email": "cy@cust.test"}))).await.expect("ticket"));
    e.k.update(&admin, "Ticket", t, obj(json!({"status": "Resolved", "resolution_details": "Done"})), None).await.expect("solved as before");
    assert!(admin.schema.entity("Ticket").unwrap().field("hdf_nps").is_none(), "helpdesk_without_forms_solves_as_before");
}
