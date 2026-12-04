//! orvyn-api: serves the API on PORT (default 3100) with the database at DATABASE_URL, and runs the
//! orchestrator in the same process: token launches, subscriptions kept in sync with the on-chain
//! registry (autopay included), the escrow operator, and provisioning, suspending and resuming each
//! agent's own Render service (with HOSTING_MODE=shared, every agent's jobs too).
//!
//! With MAIL_WEBHOOK_SECRET it also hosts Orvyn Mail (inbound on /api/mail/webhook, outbound through
//! OUTBOUND_RELAY): see mail_host.rs.
//!
//!   orvyn-api            serve and orchestrate (ORVYN_ORCHESTRATOR=off: serve only)
//!   orvyn-api migrate    apply new migrations (Render's pre-deploy step) and exit
//!   orvyn-api aster-relay  forward Orvyn's Aster traffic from a region Aster serves (no database)

use std::time::Duration;

use orvyn_core::env::env;
use orvyn_core::service;
use orvyn_core::worker::{start_worker, Role, WorkerOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The Aster relay runs on its own (Singapore), with no database or settings of the API.
    if std::env::args().nth(1).as_deref() == Some("aster-relay") {
        return orvyn_api::aster_relay::serve().await;
    }
    // The monorepo's root .env when run from a checkout (as the TypeScript API did).
    service::load_dotenv(&["../../.env", ".env"]);
    service::init_env()?;
    let pool = orvyn_core::db::pool_for(&env().database_url, 20).map_err(|e| anyhow::anyhow!(e.message))?;
    if std::env::args().nth(1).as_deref() == Some("migrate") {
        let applied = orvyn_core::db::migrate::migrate(&pool).await.map_err(|e| anyhow::anyhow!(e.message))?;
        println!("{}", if applied.is_empty() { "migrations: up to date".to_string() } else { format!("migrations applied: {}", applied.join(", ")) });
        return Ok(());
    }
    orvyn_core::db::use_database(pool);
    orvyn_stack::install();
    eprintln!("agent stack {}", orvyn_stack::VERSION);

    // Jobs are claimed in the database with leases, so a restart picks up where it left off.
    let orchestrate = !matches!(std::env::var("ORVYN_ORCHESTRATOR").as_deref(), Ok("off" | "0" | "false"));
    let worker = orchestrate.then(|| start_worker(WorkerOptions { role: Role::Orchestrator, agent_id: None, concurrency: None }));
    if let Some(w) = &worker {
        eprintln!("orchestrator started: {}", w.tasks.join(", "));
    }

    let mail = orvyn_api::mail_host::start()?;

    let port = std::env::var("PORT").ok().and_then(|p| p.parse::<u16>().ok()).unwrap_or(3100);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    eprintln!("orvyn-api listening on :{port}");
    // Render sends SIGTERM on deploy: stop taking requests, stop claiming jobs, let in-flight ones finish.
    axum::serve(listener, orvyn_api::app()).with_graceful_shutdown(service::shutdown_signal()).await?;
    let mail_stop = async {
        if let Some(m) = mail {
            orvyn_api::mail_host::stop(m).await;
        }
    };
    match worker {
        Some(w) => tokio::join!(w.stop(Duration::from_secs(55)), mail_stop).0,
        None => mail_stop.await,
    }
    Ok(())
}
