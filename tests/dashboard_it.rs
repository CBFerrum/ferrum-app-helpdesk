//! The service dashboard Helpdesk ships (S8-A-HD, `FERRUM_HELPDESK_TEST_DATABASE_URL`, reset first): it arrives with Studio
//! as standard items, and each figure is read with the viewer's own rights. Written against platform branch s8-1 (the
//! `studio:` section, `ferrum_studio::builder`); it builds when S8 is on the platform's main.

mod common;
use common::*;
use ferrum_kernel::tenant::NewTenant;
use ferrum_kernel::{Ctx, Db, DbConfig, HookRegistry, Kernel, KernelSettings};
use ferrum_meta::Catalog;
use ferrum_studio::builder;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use uuid::Uuid;

#[test]
fn helpdesk_items_install_and_show_with_a_support_manager_rights() {
    run(scenario());
}

async fn kernel_with_studio() -> Arc<Kernel> {
    let url = std::env::var("FERRUM_HELPDESK_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://ferrum:ferrum@localhost:5432/ferrum_helpdesk_test".into());
    let db = Db::connect(DbConfig { url: url.clone(), max_connections: 16, ..Default::default() }).await.expect("connect");
    sqlx::raw_sql("drop schema if exists vault cascade; drop schema if exists public cascade; create schema public;").execute(&db.pool).await.expect("reset");
    ferrum_kernel::vault::open(&db, opener(&url), false).await.expect("the vault");
    let studio: Vec<String> = ferrum_studio::packages().expect("Studio's packages").iter().map(|p| p.name().to_string()).collect();
    let mut packages = ferrum_domain::packages().expect("platform packages");
    packages.extend(ferrum_studio::packages().expect("Studio's packages"));
    // Helpdesk's roles name ERP's records (a sales order), so ERP's packages are in the catalog, as the rest of this suite has them.
    packages.extend(ferrum_app_erp::packages().expect("ERP's packages"));
    // The connectors need their apps, which this suite does not run.
    packages.extend(
        ferrum_app_helpdesk::packages()
            .expect("app packages")
            .into_iter()
            .filter(|p| !matches!(p.name(), "helpdesk_erp" | "helpdesk_telecom" | "helpdesk_forms" | "helpdesk_mail" | "helpdesk_phone")),
    );
    let mut hooks = HookRegistry::default();
    ferrum_domain::register(&mut hooks);
    hooks.app("studio", &studio, ferrum_studio::register).own("studio", &studio);
    hooks.app("erp", &[], ferrum_app_erp::register);
    for source in ferrum_app_erp::reports() {
        ferrum_domain::reports::add_source(source);
    }
    hooks.app("helpdesk", &[], ferrum_app_helpdesk::register);
    hooks.own("helpdesk", &["helpdesk".to_string()]);
    for source in ferrum_app_helpdesk::reports() {
        ferrum_domain::reports::add_source(source);
    }
    Kernel::boot(db, Catalog::from_packages(packages).expect("catalog"), hooks, KernelSettings::default(), None).await.expect("boot")
}

async fn user(k: &Kernel, admin: &Ctx, tenant: Uuid, email: &str, roles: &[&str]) -> Ctx {
    let roles: Vec<String> = roles.iter().map(|r| r.to_string()).collect();
    let id = k.create_user(admin, email, email, Some(PASSWORD), &roles, false).await.expect("user");
    k.load_ctx(tenant, id, None, "it".into()).await.expect("ctx")
}

/// What each widget of the dashboard shows `ctx`, by the layout's `i`.
async fn board(k: &Kernel, ctx: &Ctx, id: Uuid) -> std::collections::BTreeMap<String, Value> {
    let data = builder::dashboard_read(k, ctx, id, &Map::new(), true).await.unwrap_or_else(|e| panic!("the dashboard for {}: {e:?}", ctx.email));
    data["items"].as_array().unwrap().iter().map(|i| (i["i"].as_str().unwrap().to_string(), i["widget"].clone())).collect()
}

async fn scenario() {
    let k = kernel_with_studio().await;
    // Installing is the first assertion: a bad item fails it, naming the item.
    let tenant = k
        .create_tenant(NewTenant {
            slug: "svc".into(),
            name: "Service".into(),
            admin_email: "admin@svc.test".into(),
            admin_password: PASSWORD.into(),
            admin_name: None,
            packages: vec!["helpdesk".into(), "studio".into()],
            settings: None,
        })
        .await
        .expect("Helpdesk and Studio install together, every item passing Studio's own checks");
    let session = k.login("svc", "admin@svc.test", PASSWORD).await.expect("login");
    let admin = k.load_ctx(tenant, session.user, Some(session.token_version), "it".into()).await.expect("ctx");
    let listed = builder::list(&k, &admin, "Dashboard", None, None, Some("helpdesk")).await.unwrap();
    let rows = listed["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "the service dashboard, standard and the package's: {listed}");
    let id: Uuid = rows[0]["id"].as_str().unwrap().parse().unwrap();
    assert_eq!((rows[0]["label"].as_str(), rows[0]["is_standard"].as_bool()), (Some("Helpdesk service"), Some(true)));

    // A few tickets: three open (one urgent), one solved and rated 5, one solved and rated 4, one that missed its response target.
    let make = |subject: &'static str, extra: Value| {
        let (k, admin) = (k.clone(), admin.clone());
        async move {
            let mut v = json!({"subject": subject, "contact_email": "ada@cust.test", "contact_name": "Ada"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            k.insert(&admin, "Ticket", obj(v)).await.expect("ticket")
        }
    };
    make("One", json!({"priority": "Urgent"})).await;
    make("Two", json!({"priority": "Low"})).await;
    let missed = make("Three", json!({"priority": "Low"})).await;
    for (subject, rating) in [("Four", 5), ("Five", 4)] {
        let t = uid(&make(subject, json!({})).await);
        k.update(&admin, "Ticket", t, obj(json!({"status": "Resolved", "resolution_details": "Done"})), None).await.expect("solved");
        let mut tx = k.db.tenant_tx(tenant).await.unwrap();
        sqlx::query("select set_config('ferrum.system', 'on', true)").execute(&mut *tx).await.unwrap();
        sqlx::query("update e_ticket set satisfaction_rating = $3 where tenant_id = $1 and id = $2")
            .bind(tenant)
            .bind(t)
            .bind(rating)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let mut tx = k.db.tenant_tx(tenant).await.unwrap();
    sqlx::query("select set_config('ferrum.system', 'on', true)").execute(&mut *tx).await.unwrap();
    sqlx::query("update e_ticket set response_breached = true where tenant_id = $1 and id = $2")
        .bind(tenant)
        .bind(uid(&missed))
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    // A support manager sees the exact figures; an agent too; a person with no role of the dashboard's is not told it exists.
    let manager = user(&k, &admin, tenant, "mia@svc.test", &["Support Manager", "Studio User"]).await;
    let agent = user(&k, &admin, tenant, "sam@svc.test", &["Support Agent", "Studio User"]).await;
    let outsider = user(&k, &admin, tenant, "kit@svc.test", &["Knowledge Base Editor", "Studio User"]).await;
    for who in [&manager, &agent] {
        let seen = board(&k, who, id).await;
        let value = |i: &str| seen[i]["value"].as_str().map_or_else(|| seen[i]["value"].to_string(), String::from);
        assert_eq!(value("open"), "3", "open tickets, for {}", who.email);
        assert_eq!(value("missed"), "1", "response targets missed");
        assert_eq!(value("csat").trim_end_matches('0').trim_end_matches('.'), "4.5", "the average rating");
        for chart in ["priority", "response", "created", "solved"] {
            assert!(seen.contains_key(chart), "{chart} is drawn for {}", who.email);
        }
    }
    // An agent limited to one team (the role's own row scoping: "Give the user Support Team scopes") counts that team's tickets only.
    let front = uid(&k.insert(&admin, "SupportTeam", obj(json!({"team_name": "Front line"}))).await.expect("team"));
    let back = uid(&k.insert(&admin, "SupportTeam", obj(json!({"team_name": "Back office"}))).await.expect("team"));
    for (subject, team) in [("Six", front), ("Seven", back)] {
        let v = json!({"subject": subject, "contact_email": "ada@cust.test", "contact_name": "Ada", "team": team.to_string(), "priority": "Low"});
        k.insert(&admin, "Ticket", obj(v)).await.expect("team ticket");
    }
    let fay_id = user(&k, &admin, tenant, "fay@svc.test", &["Support Agent", "Studio User"]).await.user;
    k.set_user_scopes(&admin, fay_id, "SupportTeam", &[front], None).await.expect("scopes");
    let fay = k.load_ctx(tenant, fay_id, None, "it".into()).await.expect("ctx");
    let figure =
        |seen: &std::collections::BTreeMap<String, Value>, i: &str| seen[i]["value"].as_str().map_or_else(|| seen[i]["value"].to_string(), String::from);
    // (A second manager, as the first one's figures are kept for a few seconds.)
    let lee = user(&k, &admin, tenant, "lee@svc.test", &["Support Manager", "Studio User"]).await;
    let (whole, part) = (board(&k, &lee, id).await, board(&k, &fay, id).await);
    assert_eq!(figure(&whole, "open"), "5", "the manager counts every open ticket, the two team tickets too");
    assert_eq!(
        figure(&part, "open"),
        "4",
        "the agent scoped to Front line counts the three tickets that belong to no team and Front line's one, not Back office's"
    );
    assert_eq!(figure(&part, "missed"), "1", "the missed target is of a ticket that belongs to no team, which they read");
    let e = builder::dashboard_read(&k, &outsider, id, &Map::new(), false).await.expect_err("not shared with a Knowledge Base Editor");
    assert_eq!(e.code(), "not_found", "its existence is not disclosed");
}
