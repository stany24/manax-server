//! The program under test: started on a free loopback port and a temp folder, its console read as it goes, killed when
//! dropped.

use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use manax_library::api::ManaxApi;
use manax_library::dto::chapter::NewChapterDto;
use manax_library::dto::save_point::SavePointCreateDto;
use manax_library::dto::serie::SerieCreateDto;
use manax_library::dto::user::UserLoginResultDto;
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Meets the rule for a new password, as a claim needs.
pub(crate) const PASSWORD: &str = "Correct-horse-1";

/// For anything waited for: over the 30 s of the program's own timeouts.
pub(crate) const PATIENCE: Duration = Duration::from_secs(90);

/// Waits until `done`, looked at every few milliseconds.
pub(crate) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "still waiting for {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// The folders of a server: `data`, which the program makes, and `save`, for a save point.
pub(crate) struct Folder {
    pub(crate) data: PathBuf,
    pub(crate) save: PathBuf,
    _dir: TempDir,
}

impl Folder {
    pub(crate) fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let (data, save) = (dir.path().join("data"), dir.path().join("save"));
        std::fs::create_dir(&save).unwrap();
        Self { data, save, _dir: dir }
    }

    /// The folder of a serie of the save point.
    pub(crate) fn serie(&self, id: i64) -> PathBuf {
        self.save.join(id.to_string())
    }

    /// The database, beside the program or in its absence.
    pub(crate) fn database(&self) -> SqliteConnection {
        let mut connection = SqliteConnection::establish(self.data.join("manax.db").to_str().unwrap()).unwrap();
        connection.batch_execute("PRAGMA busy_timeout = 5000").unwrap();
        connection
    }
}

pub(crate) struct Program {
    pub(crate) address: String,
    child: Child,
    console: Arc<Mutex<String>>,
    readers: Vec<JoinHandle<()>>,
}

impl Program {
    /// Runs it, whatever comes of it.
    pub(crate) fn run(data: &Path, address: &str, environment: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_manax-server"));
        for variable in [
            "MANAX_KNOWN_PROXIES",
            "MANAX_KNOWN_NETWORKS",
            "MANAX_ENVIRONMENT",
            "RUST_LOG",
        ] {
            command.env_remove(variable);
        }
        let mut child = command
            .env("MANAX_DATA_DIR", data)
            .env("MANAX_LISTEN", address)
            .env("NO_COLOR", "1")
            .envs(environment.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let console = Arc::new(Mutex::new(String::new()));
        let readers = vec![
            follow(child.stdout.take().unwrap(), console.clone()),
            follow(child.stderr.take().unwrap(), console.clone()),
        ];
        Self {
            address: address.to_owned(),
            child,
            console,
            readers,
        }
    }

    /// Returns once it listens.
    pub(crate) async fn start(data: &Path) -> Self {
        Self::start_with(data, &[]).await
    }

    pub(crate) async fn start_with(data: &Path, environment: &[(&str, &str)]) -> Self {
        for _ in 0..10 {
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = free.local_addr().unwrap().to_string();
            drop(free);
            let mut program = Self::run(data, &address, environment);
            until("the start", || program.says("listening") || program.has_ended()).await;
            if program.says("listening") {
                return program;
            }
            // Another test took the port meanwhile.
            let (_, console) = program.ended().await;
            assert!(console.contains("cannot listen"), "{console}");
        }
        panic!("no free port");
    }

    /// Whether the console shows this text, whole lines only.
    pub(crate) fn says(&self, text: &str) -> bool {
        self.console.lock().unwrap().contains(text)
    }

    pub(crate) fn has_ended(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    /// Waits for its end, and gives all it wrote.
    pub(crate) async fn ended(&mut self) -> (ExitStatus, String) {
        until("the end", || self.has_ended()).await;
        for reader in self.readers.drain(..) {
            reader.join().unwrap();
        }
        let status = self.child.wait().unwrap();
        (status, self.console.lock().unwrap().clone())
    }

    #[cfg(unix)]
    pub(crate) fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .args(["-s", name, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    /// Asks it to stop, as Docker does, and gives all it wrote.
    #[cfg(unix)]
    pub(crate) async fn stop(mut self) -> String {
        self.signal("TERM");
        let (status, console) = self.ended().await;
        assert!(status.success(), "{status}: {console}");
        console
    }

    /// Ends it at once, whatever it is doing.
    pub(crate) fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    pub(crate) fn api(&self) -> ManaxApi {
        ManaxApi::new(&self.address).unwrap()
    }

    /// The owner's client. The first sign-in claims the server.
    pub(crate) async fn owner(&self) -> ManaxApi {
        let api = self.api();
        api.login("owner", PASSWORD).await.unwrap();
        api
    }

    /// The owner's client on a new server, given the save point of `folder` and a serie, whose id comes with it.
    pub(crate) async fn owner_with_serie(&self, folder: &Folder) -> (ManaxApi, i64) {
        let api = self.owner().await;
        api.create_save_point(&save_point(&folder.save)).await.unwrap();
        let serie = api.create_serie(&serie("Serie")).await.unwrap();
        (api, serie)
    }

    /// An access token of the owner, for the requests written by hand.
    pub(crate) async fn token(&self) -> String {
        let body = json!({ "username": "owner", "password": PASSWORD }).to_string();
        let answer = self
            .exchange(&format!(
                "POST /api/auth/login HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                self.address,
                body.len()
            ))
            .await;
        let (_, body) = answer.split_once("\r\n\r\n").unwrap();
        serde_json::from_str::<UserLoginResultDto>(body).unwrap().access_token
    }

    pub(crate) async fn connect(&self) -> TcpStream {
        TcpStream::connect(&self.address).await.unwrap()
    }

    /// Sends a request asking for the connection to be closed, and gives the whole answer.
    pub(crate) async fn exchange(&self, request: &str) -> String {
        let mut stream = self.connect().await;
        stream.write_all(request.as_bytes()).await.unwrap();
        read_to_end(&mut stream).await
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn follow(stream: impl Read + Send + 'static, console: Arc<Mutex<String>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).split(b'\n') {
            let Ok(line) = line else { return };
            let mut console = console.lock().unwrap();
            console.push_str(&String::from_utf8_lossy(&line));
            console.push('\n');
        }
    })
}

/// The rest of an answer, until the server closes the connection.
pub(crate) async fn read_to_end(stream: &mut TcpStream) -> String {
    let mut answer = Vec::new();
    tokio::time::timeout(PATIENCE, stream.read_to_end(&mut answer))
        .await
        .expect("the connection stays open")
        .unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

/// The status and the headers of an answer, nothing of its body.
pub(crate) async fn read_head(stream: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let reading = async {
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
    };
    tokio::time::timeout(PATIENCE, reading).await.expect("no answer");
    String::from_utf8(head).unwrap()
}

pub(crate) fn save_point(path: &Path) -> SavePointCreateDto {
    SavePointCreateDto {
        path: path.to_str().unwrap().to_owned(),
    }
}

pub(crate) fn serie(title: &str) -> SerieCreateDto {
    SerieCreateDto {
        title: title.to_owned(),
    }
}

pub(crate) fn chapter(serie_id: i64, number: u32) -> NewChapterDto {
    NewChapterDto {
        number,
        serie_id,
        ..NewChapterDto::default()
    }
}

/// An image the default settings take, made `padding` bytes larger.
pub(crate) fn picture(padding: usize) -> Vec<u8> {
    static PICTURE: LazyLock<Vec<u8>> = LazyLock::new(|| {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::RgbImage::new(720, 1000))
            .write_to(&mut bytes, image::ImageFormat::WebP)
            .unwrap();
        bytes.into_inner()
    });
    let mut picture = PICTURE.clone();
    picture.resize(picture.len() + padding, 7);
    picture
}

/// A cbz of that many pages, each made `padding` bytes larger. Always the same bytes for the same numbers.
pub(crate) fn archive(pages: usize, padding: usize) -> Vec<u8> {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .last_modified_time(zip::DateTime::default());
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let picture = picture(padding);
    for page in 0..pages {
        zip.start_file(format!("{page}.webp"), options).unwrap();
        zip.write_all(&picture).unwrap();
    }
    zip.finish().unwrap().into_inner()
}
