//! flare-server: the delivery service (ARCHITECTURE.md §1, §5). With no
//! argument it serves the delivery API on `FLARE_LISTEN` until it is told to
//! stop. `api-docs <out_dir>` writes the API reference that the handlers
//! document. `blobs end <group_id>` ends every blob of the group not ended
//! yet, on the database `FLARE_DB` names, with no server running: the
//! sweeper deletes their bytes on its next pass (docs/guidelines/delivery.md
//! D13). It prints how many it ended. `admin suspend|unsuspend
//! <identity-key|@handle>`, `admin remove-handle <@handle>` and `admin
//! revoke-agent <agent-id>` are the operator's enforcement on that database
//! (docs/guidelines/agents.md A4, keys.md K1, K7; `service::admin`): each
//! prints what it did.

use std::path::Path;
use std::process::ExitCode;

use flare_server::config::Config;
use flare_server::obs;
use flare_server::service::admin::{self, AdminError};
use flare_server::state::{AppState, Clock, StartError};
use tokio::signal::unix::{SignalKind, signal};
use tracing_subscriber::util::SubscriberInitExt;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => serve(),
        ["api-docs", out_dir] => match flare_server::api::docs::write(Path::new(out_dir)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("flare-server: api-docs {out_dir}: {error}");
                ExitCode::FAILURE
            }
        },
        ["blobs", "end", group_id] => end_blobs(group_id),
        ["admin", command, target] => enforce(command, target),
        _ => {
            eprintln!(
                "usage: flare-server [api-docs <out_dir> | blobs end <group_id> | \
                 admin suspend|unsuspend <identity-key|@handle> | \
                 admin remove-handle <@handle> | admin revoke-agent <agent-id>]"
            );
            ExitCode::from(2)
        }
    }
}

/// Serves until interrupted or terminated. A start the operator's settings
/// prevent exits with 2, as a wrong argument does.
fn serve() -> ExitCode {
    obs::subscriber(std::io::stdout).init();
    // A panic's message may hold what a request carried: the line says one
    // happened, and nothing else (docs/guidelines/observability.md O1).
    std::panic::set_hook(Box::new(|_| tracing::error!(code = "panic", "panic")));
    let run = || -> Result<(), StartError> {
        let state = AppState::open(Config::from_env()?, Clock::system())?;
        let listen = state.config.listen;
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let listener = tokio::net::TcpListener::bind(listen).await?;
                tracing::info!(cell = %state.config.cell_host, "listening");
                flare_server::serve(listener, state, shutdown()).await
            })?;
        Ok(())
    };
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("flare-server: {error}");
            match error {
                StartError::Config(_) => ExitCode::from(2),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

/// `blobs end <group_id>`: the settings' database opened as the server
/// opens it, and the group's blobs ended now.
fn end_blobs(group_id: &str) -> ExitCode {
    let ended = Config::from_env()
        .map_err(StartError::from)
        .and_then(|config| {
            let now = Clock::system().unix();
            flare_server::service::blob_sweep::end_group(&config, group_id, now)
        });
    match ended {
        Ok(count) => {
            println!("{count}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("flare-server: blobs end {group_id}: {error}");
            match error {
                StartError::Config(_) => ExitCode::from(2),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

/// Ends at the first interrupt (Ctrl-C) or terminate signal.
async fn shutdown() {
    match signal(SignalKind::terminate()) {
        Ok(mut terminate) => {
            tokio::select! {
                () = interrupt() => {}
                _ = terminate.recv() => {}
            }
        }
        Err(_) => interrupt().await,
    }
}

/// Ends at Ctrl-C. If the handler cannot be installed it never ends, so
/// the server keeps serving instead of stopping at once.
async fn interrupt() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// `admin <command> <target>`: the settings' state opened as the server
/// opens it, and one enforcement done. A wrong command or target, a setting
/// refused or a database that is not there exits 2, as a wrong argument
/// does; nothing found on the cell, or a failure, exits 1.
fn enforce(command: &str, target: &str) -> ExitCode {
    let fail = |code: u8, reason: &dyn std::fmt::Display| {
        eprintln!("flare-server: admin {command} {target}: {reason}");
        ExitCode::from(code)
    };
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => return fail(2, &error),
    };
    if !config.db.exists() {
        return fail(2, &"FLARE_DB names no database");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => return fail(1, &error),
    };
    let done = runtime.block_on(async {
        let state = AppState::open(config, Clock::system())?;
        Ok::<_, StartError>(match command {
            "suspend" => admin::suspend(&state, target).await,
            "unsuspend" => admin::unsuspend(&state, target).await,
            "remove-handle" => admin::remove_handle(&state, target).await,
            "revoke-agent" => admin::revoke_agent(&state, target).await,
            _ => Err(AdminError::Usage("no such admin command")),
        })
    });
    match done {
        Ok(Ok(line)) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Ok(Err(AdminError::Usage(reason))) => fail(2, &reason),
        Ok(Err(error)) => fail(1, &error),
        Err(error @ StartError::Config(_)) => fail(2, &error),
        Err(error) => fail(1, &error),
    }
}
