//! What keeps the program from starting, said on the console with a failure exit, and what does not.

use std::fs;
use std::path::Path;

use diesel::connection::SimpleConnection;
use manax_library::dto::limits::ServerLimitsDto;
use manax_library::dto::setting::SettingsDataDto;

use crate::program::{Folder, Program};

const ANY_PORT: &str = "127.0.0.1:0";

/// Runs it on what it cannot start with, and gives what it says.
async fn refused(data: &Path, address: &str, environment: &[(&str, &str)]) -> String {
    let (status, console) = Program::run(data, address, environment).ended().await;
    assert_eq!(status.code(), Some(1), "{console}");
    assert!(!console.contains("panicked"), "{console}");
    console
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_environment_is_named_and_nothing_is_written() {
    let folder = Folder::new();
    for (variable, value) in [
        ("MANAX_LISTEN", "nowhere"),
        ("MANAX_LISTEN", "127.0.0.1"),
        ("MANAX_KNOWN_PROXIES", "10.0.0.1, proxy.example.org"),
        ("MANAX_KNOWN_NETWORKS", "10.0.0.0/33"),
    ] {
        let console = refused(&folder.data, ANY_PORT, &[(variable, value)]).await;
        assert!(
            console.contains(&format!("invalid configuration: {variable}: ")),
            "{console}"
        );
        assert!(!folder.data.exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_port_in_use_is_named() {
    let folder = Folder::new();
    let taken = std::net::TcpListener::bind(ANY_PORT).unwrap();
    let address = taken.local_addr().unwrap().to_string();
    let console = refused(&folder.data, &address, &[]).await;
    assert!(console.contains("cannot listen"), "{console}");
    assert!(console.contains(&address), "{console}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_it_cannot_read_is_named() {
    for name in ["settings", "limits", "features"] {
        let folder = Folder::new();
        // Neither missing nor readable, whoever runs the test.
        let file = folder.data.join(format!("{name}.json"));
        fs::create_dir_all(&file).unwrap();
        let console = refused(&folder.data, ANY_PORT, &[]).await;
        assert!(console.contains(&format!("cannot read the {name}")), "{console}");
        assert!(file.is_dir());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_that_make_no_sense_are_set_aside() {
    let folder = Folder::new();
    fs::create_dir(&folder.data).unwrap();
    let names = ["settings", "limits", "features"];
    for name in names {
        fs::write(folder.data.join(format!("{name}.json")), "{ not json").unwrap();
    }
    let program = Program::start(&folder.data).await;
    for name in names {
        assert!(program.says(&format!("{name}.json is unreadable")), "{name}");
        let kept = fs::read_to_string(folder.data.join(format!("{name}_backup.json"))).unwrap();
        assert_eq!(kept, "{ not json");
    }
    let api = program.owner().await;
    assert_eq!(api.server_settings().await.unwrap(), SettingsDataDto::default());
    assert_eq!(api.server_limits().await.unwrap(), ServerLimitsDto::default());
    assert!(api.features().await.unwrap().iter().all(|feature| !feature.value));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_log_folder_it_cannot_write_in_is_named() {
    let folder = Folder::new();
    fs::create_dir(&folder.data).unwrap();
    let logs = folder.data.join("logs");
    fs::write(&logs, "").unwrap();
    let console = refused(&folder.data, ANY_PORT, &[]).await;
    let said = format!("cannot write the log files in {}", logs.display());
    assert!(console.contains(&said), "{console}");
    assert!(!folder.data.join("manax.db").exists());
}

/// Takes the 30 s the connection pool tries for.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_it_cannot_open_is_left_as_it_is() {
    let (garbage, taken) = (Folder::new(), Folder::new());
    let content = "not a database, ".repeat(1000);
    fs::create_dir(&garbage.data).unwrap();
    fs::write(garbage.data.join("manax.db"), &content).unwrap();
    fs::create_dir_all(taken.data.join("manax.db")).unwrap();
    let (first, second) = tokio::join!(
        refused(&garbage.data, ANY_PORT, &[]),
        refused(&taken.data, ANY_PORT, &[])
    );
    assert!(first.contains("cannot open the database"), "{first}");
    assert!(first.contains("file is not a database"), "{first}");
    assert!(second.contains("cannot open the database"), "{second}");
    assert_eq!(fs::read_to_string(garbage.data.join("manax.db")).unwrap(), content);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_migration_that_fails_is_named_and_goes_on_once_it_can() {
    let folder = Folder::new();
    fs::create_dir(&folder.data).unwrap();
    // In the way of the migration creating it.
    folder
        .database()
        .batch_execute("CREATE TABLE tags (mine TEXT)")
        .unwrap();
    let console = refused(&folder.data, ANY_PORT, &[]).await;
    assert!(console.contains("cannot open the database"), "{console}");
    assert!(console.contains("tags"), "{console}");

    folder.database().batch_execute("DROP TABLE tags").unwrap();
    let program = Program::start(&folder.data).await;
    assert!(program.owner().await.tag_ids().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_api_document_is_served_in_development_alone() {
    for (environment, status) in [("development", "200"), ("Production", "404")] {
        let folder = Folder::new();
        let program = Program::start_with(&folder.data, &[("MANAX_ENVIRONMENT", environment)]).await;
        let request = format!(
            "GET /openapi/v1.json HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            program.address
        );
        let answer = program.exchange(&request).await;
        assert!(answer.starts_with(&format!("HTTP/1.1 {status} ")), "{answer}");
    }
}
