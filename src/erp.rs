//! ERP's operation for the customer an address belongs to, the only way this app asks ERP anything: declared under `uses`
//! in the connector package `helpdesk_erp` and called with `Kernel::call_tx` in the caller's transaction (Ferrum
//! docs/app-contract.md, "Using another app's operations"). There is no Rust dependency on ERP: where the connector is not
//! installed (ERP absent, or Helpdesk not connected to it) no customer is found, and a ticket simply has none.

use crate::keys;
use ferrum_kernel::capability::Invocation;
use ferrum_kernel::{Ctx, Kernel, Result, Tx};
use serde_json::json;
use uuid::Uuid;

const CUSTOMERS_OF: &str = "selling.company.customers_of";

/// The customers an address belongs to (the customer's own email or one of its contacts'), oldest first; never a
/// disabled customer nor a web shop's guest (ERP's rule). Empty without the connector. `ctx` is the system's.
pub(crate) async fn customers_of(k: &Kernel, ctx: &Ctx, tx: &mut Tx, email: &str) -> Result<Vec<Uuid>> {
    if !ctx.schema.packages.iter().any(|p| p == "helpdesk_erp") {
        return Ok(vec![]);
    }
    // ERP offers it on a company; customers are the workspace's, so the oldest company stands for it.
    let Some(company) = k.find_tx(ctx, tx, "Company", &[], Some("created_at asc"), 1).await?.first().and_then(|c| ferrum_domain::util::id(c, "id")) else {
        return Ok(vec![]);
    };
    let ask = Invocation::new(CUSTOMERS_OF, json!({"id": company, "params": {"email": email}}));
    let answer = k.call_tx(&keys::handle()?, ctx, tx, &ask).await?.result;
    Ok(answer["customers"].as_array().into_iter().flatten().filter_map(|c| c.as_str()?.parse().ok()).collect())
}
