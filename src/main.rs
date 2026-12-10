use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use manax_server::config::Config;
use manax_server::db::{Database, DbError};
use manax_server::features::Features;
use manax_server::settings::Settings;
use manax_server::{AppState, import, logging, router};

const SWEEP_PERIOD: Duration = Duration::from_secs(5 * 60);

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

    let mut arguments = std::env::args().skip(1);
    match (arguments.next().as_deref(), arguments.next()) {
        (None, _) | (Some("serve"), _) => serve(database, config).await,
        (Some("import"), Some(old)) => match import::import(&database, &PathBuf::from(old)).await {
            Ok(imported) => {
                tracing::info!(
                    users = imported.users,
                    series = imported.series,
                    chapters = imported.chapters,
                    "imported"
                );
                ExitCode::SUCCESS
            }
            Err(error) => {
                tracing::error!(%error, "import failed");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("usage: manax-server [serve | import <C# server database.db>]");
            ExitCode::FAILURE
        }
    }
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
    let features = match Features::load(&config.data_dir) {
        Ok(features) => features,
        Err(error) => {
            tracing::error!(%error, "cannot read the features");
            return ExitCode::FAILURE;
        }
    };
    let state = AppState::new(database, config, settings, features);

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
        }
    });

    let listener = match tokio::net::TcpListener::bind(listen).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!(%error, %listen, "cannot listen");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(%listen, "listening");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    if let Err(error) = axum::serve(listener, app).with_graceful_shutdown(shutdown()).await {
        tracing::error!(%error, "server failed");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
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
