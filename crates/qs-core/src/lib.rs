//! QuantSuite core — the infrastructure every module shares.
//!
//! Registered as Tauri plugin `core`, so its commands are invoked as
//! `plugin:core|<name>` and cannot collide with a module's (ARCHITECTURE.md §2).
//!
//! What lives here: the event bus (§3), `core.db` with entities/links/settings
//! (§5), the process register (§6), the tray and window lifecycle (§10), the
//! ordered shutdown and the seams one module offers another without a crate
//! dependency (`agent`, `runtime`, `embeddings`). Modules own their own data
//! and commands; they never duplicate any of this.

pub mod agent;
pub mod apps;
pub mod autostart;
pub mod bundle;
pub mod bus;
pub mod commands;
pub mod diagnostics;
pub mod embeddings;
pub mod import;
pub mod inventory;
pub mod runtime;
pub mod server;
pub mod db;
pub mod migrations;
pub mod paths;
pub mod processes;
pub mod shutdown;
pub mod system_path;
pub mod tray;
pub mod vault;
pub mod gateway;
pub mod movement;
pub mod open;
pub mod window;
pub mod workspaces;

pub use bus::{Bus, Event};
pub use db::{Db, Entity, Link};
pub use processes::{ProcessInfo, ProcessRegistry, ProcessState};

use tauri::{
    plugin::{Builder, TauriPlugin},
    Manager, Runtime,
};

/// Build the `qs` plugin. Registered first in the Tauri builder, before any
/// module plugin — modules assume its state exists.
///
/// The name is `qs`, not `core`: Tauri reserves `core` for its own built-in
/// commands and panics with `ReservedName("core")` at startup otherwise.
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    Builder::<R>::new("qs")
        .invoke_handler(crate::diagnostics::traced(tauri::generate_handler![
            commands::get_settings,
            commands::get_setting,
            commands::set_setting,
            commands::emit_event,
            commands::recent_events,
            commands::upsert_entity,
            commands::delete_entity,
            commands::list_entities,
            commands::count_entities,
            commands::search_entities,
            commands::link_entities,
            commands::unlink_entities,
            commands::linked_entities,
            commands::process_list,
            commands::set_circular_window,
            commands::window_new,
            commands::window_show,
            commands::window_hide,
            commands::window_toggle,
            commands::quit,
            commands::autostart_enabled,
            commands::set_autostart,
            commands::app_version,
            commands::suite_paths,
            commands::agent_tools,
            commands::agent_tool_decision,
            commands::agent_pending_calls,
            commands::agent_call_claim,
            commands::agent_call_complete,
            commands::vault_status,
            commands::vault_unlock,
            commands::bundle_plan,
            commands::bundle_export,
            commands::bundle_export_cancel,
            commands::import_propose,
            commands::import_bundle,
            commands::import_status,
            commands::server_status,
            commands::server_set_role,
            commands::server_set_watchdog,
            commands::gateway_status,
            commands::gateway_configure,
            commands::gateway_pairing_start,
            commands::gateway_pairing_status,
            commands::gateway_pairing_confirm,
            commands::gateway_pairing_cancel,
            commands::gateway_devices,
            commands::gateway_device_rename,
            commands::gateway_device_set_role,
            commands::gateway_device_revoke,
            commands::gateway_device_forget,
            commands::gateway_audit,
            commands::gateway_set_pin,
            commands::gateway_pair_begin,
            commands::gateway_pair_finish,
            commands::gateway_pair_current,
            commands::gateway_remote_call,
            commands::gateway_step_up,
            commands::gateway_link_status,
            commands::gateway_link_retry,
            commands::gateway_use_connection,
            commands::move_info,
            commands::move_export,
            commands::move_send,
            commands::move_cancel,
            commands::move_remote_propose,
            commands::move_remote_import,
            commands::move_finish,
            commands::move_propose,
            commands::move_import,
            commands::gateway_connections,
            commands::gateway_connection_test,
            commands::gateway_connection_forget,
        ]))
        .setup(|app, _api| {
            // A staged import takes the data root's place before anything
            // opens it (PLAN-MIGRATION §2.2 step 4).
            import::apply_pending(&paths::root());
            paths::ensure()?;

            // First, so every line below actually lands somewhere, and so the
            // main-thread watchdog covers startup too — the phase where a
            // blocking command is most tempting (ARCHITECTURE.md §11).
            diagnostics::install(app.clone());

            let conn = db::open()?;
            // One-time renames (dirs + rows) must land before any module
            // plugin's setup reads its own scope or data directory.
            migrations::run(&conn)?;
            migrations::run_zen_to_notes(&conn)?;
            // The role (local, server, client) before any module's setup asks
            // for it: a client never starts executors (PLAN-SERVER-CLIENT §5).
            server::init(&conn);
            app.manage(Db(std::sync::Mutex::new(conn)));
            app.manage(Bus::new());
            // A map of what the modules run, not an owner of it — module
            // plugins announce into this during their own setup, which runs
            // after ours (see `processes.rs` for why nothing is owned here).
            app.manage(ProcessRegistry::new());
            app.manage(tray::TrayRegistry::default());
            app.manage(shutdown::Teardown::new());
            app.manage(agent::AgentBroker::default());
            // The server's gateway (devices, pairing, audit) and this PC's
            // connections to servers (PLAN-SERVER-CLIENT §4, card Server 3/7).
            app.manage(gateway::GatewayState::default());
            // Moving this installation to a server (card Migration 4/4).
            app.manage(movement::MoveState::default());
            // The broker's entry point for QuantMCP's MCP server (E4). Must
            // come after the states above — a call reads settings and state.
            agent::install(app.clone());
            // Erased data-plane writers for sibling crates (kanban mirror).
            runtime::install(app.clone());

            tray::init(app)?;
            // A server listens on its chosen address (LAN or tailnet); a
            // client connects to the server it uses.
            gateway::start(app);
            if let Ok(conn) = app.state::<Db>().0.lock() {
                gateway::start_link(app, &conn);
            }
            // No geometry to restore: the suite window is always maximised
            // (launcher and app differ only by the circular region), and
            // QuantHUD's overlays place themselves in `tauri-plugin-hud`. The
            // save/restore pair that used to live in `window.rs` had no reader
            // at all, so it wrote a settings row per hide and nothing else.

            install_panic_hook(app.clone());

            log::info!("qs-core ready — data at {}", paths::root().display());
            Ok(())
        })
        .build()
}

/// Write panics to `~/.quantsuite/logs/` before unwinding. A crash in a fused
/// binary is much harder to diagnose than in eight separate apps, so this is
/// not optional (ARCHITECTURE.md §11).
fn install_panic_hook<R: Runtime>(app: tauri::AppHandle<R>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info.to_string();
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown".into());

        let line = format!(
            "[{}] panic at {location}: {message}\n",
            chrono::Utc::now().to_rfc3339()
        );
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(paths::logs_dir().join("panic.log"))
        {
            use std::io::Write;
            let _ = f.write_all(line.as_bytes());
        }

        let _ = bus::emit(
            &app,
            "core.process.panicked",
            serde_json::json!({ "location": location, "message": message }),
        );

        previous(info);
    }));
}
