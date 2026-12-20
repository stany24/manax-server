use std::process::ExitCode;
use std::time::{Duration, Instant};

use axum::Router;
use manax_server::address::Network;
use manax_server::auth::lockout;
use manax_server::backup::sync;
use manax_server::config::Config;
use manax_server::db::{Database, DbError};
use manax_server::features::Features;
use manax_server::server::{self, Limits};
use manax_server::settings::Settings;
use manax_server::{AppState, logging, router};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

const SWEEP_PERIOD: Duration = Duration::from_secs(5 * 60);
/// From the stop signal, for the requests to finish.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("invalid configuration: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = logging::init(&config) {
        eprintln!("cannot write the log files in {}: {error}", config.logs_dir().display());
        return ExitCode::FAILURE;
    }
    let database = match Database::open(&config.database_path()) {
        Ok(database) => database,
        Err(error) => {
            tracing::error!(%error, "cannot open the database");
            return ExitCode::FAILURE;
        }
    };

    serve(database, config).await
}

async fn serve(database: Database, config: Config) -> ExitCode {
    let listen = config.listen;
    let settings = match Settings::load(&config.data_dir) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(%error, "cannot read the settings");
            return ExitCode::FAILURE;
        }
    };
    let limits = match Settings::load(&config.data_dir) {
        Ok(limits) => limits,
        Err(error) => {
            tracing::error!(%error, "cannot read the limits");
            return ExitCode::FAILURE;
        }
    };
    let features = match Features::load(&config.data_dir) {
        Ok(features) => features,
        Err(error) => {
            tracing::error!(%error, "cannot read the features");
            return ExitCode::FAILURE;
        }
    };
    let state = AppState::new(database, config, settings, limits, features);

    let sweeper = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_PERIOD);
        loop {
            interval.tick().await;
            sweeper.pages.sweep(Instant::now());
            let tokens = sweeper.tokens.clone();
            if let Err(error) = sweeper
                .db
                .run(move |connection| tokens.sweep(connection).map_err(DbError::from))
                .await
            {
                tracing::warn!(%error, "token sweep failed");
            }
            let history = chrono::TimeDelta::days(sweeper.limits.current().login_history_days.into());
            if let Err(error) = sweeper
                .db
                .run(move |connection| lockout::sweep(connection, chrono::Utc::now(), history).map_err(DbError::from))
                .await
            {
                tracing::warn!(%error, "login attempt sweep failed");
            }
        }
    });

    let stop_backup = CancellationToken::new();
    let backup = tokio::spawn(sync::run(state.clone(), stop_backup.clone()));

    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(%error, %listen, "cannot listen");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(%listen, "listening");
    let trusted = state.config.trusted_proxies.clone();
    let changes = state.serie_changes.clone();
    let code = serve_until_stopped(listener, router(state), trusted, changes).await;
    stop_backup.cancel();
    if let Err(error) = backup.await {
        tracing::error!(%error, "backup task failed");
    }
    code
}

/// `changes` are those of the series folders, waited for too: one may outlive its request.
async fn serve_until_stopped(
    listener: tokio::net::TcpListener,
    app: Router,
    trusted: Vec<Network>,
    changes: TaskTracker,
) -> ExitCode {
    let (signalled, deadline) = tokio::sync::oneshot::channel();
    let serving = server::serve(listener, app, Limits::default(), trusted, async move {
        shutdown().await;
        let _ = signalled.send(tokio::time::Instant::now() + SHUTDOWN_TIMEOUT);
    });
    let mut served = tokio::spawn(serving);
    // Dropped without a deadline: the server ended before any stop signal.
    let deadline = match deadline.await {
        Ok(deadline) => deadline,
        Err(_) => return served_code(served.await),
    };
    let code = match tokio::time::timeout_at(deadline, &mut served).await {
        Ok(result) => served_code(result),
        Err(_) => {
            tracing::warn!("requests still running at the shutdown timeout");
            served.abort();
            ExitCode::SUCCESS
        }
    };
    changes.close();
    if tokio::time::timeout_at(deadline, changes.wait()).await.is_err() {
        tracing::warn!("changes of series still running at the shutdown timeout");
    }
    code
}

fn served_code(result: Result<std::io::Result<()>, tokio::task::JoinError>) -> ExitCode {
    match result {
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(error)) => {
            tracing::error!(%error, "server failed");
            ExitCode::FAILURE
        }
        Err(error) => {
            tracing::error!(%error, "server task failed");
            ExitCode::FAILURE
        }
    }
}

async fn shutdown() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    tracing::info!("shutting down");
}
