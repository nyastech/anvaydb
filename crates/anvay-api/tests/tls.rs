//! A server that encrypts its connections itself.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, clippy::panic)]

mod support;

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anvay_api::{Config, Limits, Models, Tls};
use anvay_core::{Action, Grant, Principal, ScopePath};
use anvay_storage::{Options, Store};
use anvay_worker::Fingerprinter;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use reqwest::{Certificate, Client};
use serde_json::{Value, json};
use support::{ACTOR, Running, SCOPE, Server, TOKEN, body, write_metrics};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use uuid::Uuid;

const HOST: &str = "memory.example";
// These match verification/V12c/workload.toml.
const SILENT: usize = 100;
const REQUESTS: usize = 500;

/// The files of a certificate that signed itself, as a service makes them.
struct Files {
    certificate: PathBuf,
    key: PathBuf,
}

impl Files {
    fn new(dir: &Path, name: &str) -> Self {
        let names = [HOST, "127.0.0.1", "::1"].map(str::to_owned);
        let CertifiedKey { cert, signing_key } = generate_simple_self_signed(names).unwrap();
        let file = |end: &str, text: String| {
            let path = dir.join(format!("{name}.{end}"));
            std::fs::write(&path, text).unwrap();
            path
        };
        Self { certificate: file("crt", cert.pem()), key: file("key", signing_key.serialize_pem()) }
    }

    fn command(&self, dir: &Path, listen: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
        command.args(["serve", "--listen", listen, "--data-dir"]).arg(dir);
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        command.arg("--tls-cert").arg(&self.certificate).arg("--tls-key").arg(&self.key);
        command.args(["--profile", "demo"]).env("ANVAY_DEMO_TOKEN", TOKEN);
        command
    }

    /// Trusts only this certificate, and finds its host at the address of the server.
    fn client(&self, base: &str) -> Client {
        let certificate = Certificate::from_pem(&std::fs::read(&self.certificate).unwrap());
        Client::builder()
            .tls_certs_only([certificate.unwrap()])
            .resolve(HOST, address(base).parse().unwrap())
            .resolve("other.example", address(base).parse().unwrap())
            .pool_max_idle_per_host(0)
            .build()
            .unwrap()
    }
}

fn address(base: &str) -> &str {
    base.strip_prefix("https://").expect("the server says that it encrypts")
}

fn url(base: &str, path: &str) -> String {
    format!("https://{HOST}:{}{path}", address(base).rsplit(':').next().unwrap())
}

async fn store_and_find(client: &Client, base: &str, key: &str) -> String {
    let stored = client.post(url(base, "/v1/experience")).bearer_auth(TOKEN);
    let stored = stored.json(&body(key, "encrypted")).send().await.unwrap();
    assert_eq!(stored.status(), 202);
    let id = stored.json::<Value>().await.unwrap()["event_id"].as_str().unwrap().to_owned();
    assert!(finds(client, base, &id).await);
    id
}

async fn finds(client: &Client, base: &str, id: &str) -> bool {
    let asked = client.get(url(base, &format!("/v1/events/{id}"))).bearer_auth(TOKEN).send().await;
    let Ok(answer) = asked else { return false };
    answer.status() == 200 && answer.json::<Value>().await.unwrap()["id"] == id
}

fn serve_encrypted(dir: &Path) -> (Files, Server) {
    let files = Files::new(dir, "own");
    let server = Server::spawn(files.command(&dir.join("data"), "127.0.0.1:0"));
    (files, server)
}

/// A server inside the test, for limits that the program does not offer.
async fn serve(dir: &Path, limits: Limits) -> (Files, String, Running) {
    let store = Arc::new(Store::open(&dir.join("data"), Options::default()).unwrap());
    let actor = Principal::parse(ACTOR).unwrap();
    let grants = [Action::Capture, Action::Lookup].map(|action| Grant {
        principal: actor.clone(),
        scope: ScopePath::parse(SCOPE).unwrap(),
        action,
        expires_at: None,
        revoked: false,
    });
    store.provision(Uuid::now_v7(), &actor, TOKEN, &grants).unwrap();
    let files = Files::new(dir, "own");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}", listener.local_addr().unwrap());
    let config = Config {
        processor: Fingerprinter,
        jobs: anvay_worker::Options::default(),
        limits,
        models: Models::default(),
        tls: Some(Tls::read(&files.certificate, &files.key).unwrap()),
        backups: None,
        access: None,
    };
    (files, base, Running::start(store, config, listener, None))
}

fn connect(base: &str) -> TcpStream {
    let stream = TcpStream::connect(address(base)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    stream
}

/// How long the server takes to close it. A reset is an end too.
fn closed_after(stream: impl Read) -> Duration {
    let began = Instant::now();
    read_until_closed(stream);
    began.elapsed()
}

fn read_until_closed(mut stream: impl Read) -> usize {
    let (mut read, mut buffer) = (0, vec![0; 1 << 20]);
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return read,
            Ok(count) => read += count,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                panic!("the server did not close the connection")
            }
            Err(_) => return read,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v12c_01_everything_works_encrypted() {
    for listen in ["127.0.0.1:0", "[::1]:0"] {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::new(dir.path(), "own");
        let server = Server::spawn(files.command(&dir.path().join("data"), listen));
        let id = store_and_find(&files.client(&server.base), &server.base, "k").await;
        let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/python/src");
        let program = "import sys; from anvaydb import Client, ConnectionFailed\n\
            base, token, ca, event = sys.argv[1:]\n\
            assert Client(base, token, ca_file=ca).event(event)['id'] == event\n\
            assert not Client(base, token).ready()\n\
            for url, file in (('http://127.0.0.1', ca), (base, '')):\n\
            \x20   try: Client(url, token, ca_file=file)\n\
            \x20   except ValueError: print('refused')";
        let output = Command::new("python3")
            .args(["-B", "-c", program, &server.base, TOKEN])
            .arg(&files.certificate)
            .arg(id)
            .env("PYTHONPATH", sdk)
            .output()
            .unwrap();
        assert_eq!(
            output.stdout,
            b"refused\nrefused\n",
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn v12c_02_nobody_else_gets_an_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (files, server) = serve_encrypted(dir.path());
    let client = files.client(&server.base);
    let id = store_and_find(&client, &server.base, "k").await;
    let other = Files::new(dir.path(), "other").client(&server.base);
    assert!(!finds(&other, &server.base, &id).await);
    // The same server under a name that its certificate does not have.
    let port = address(&server.base).rsplit(':').next().unwrap();
    let wrong_name = client.get(format!("https://other.example:{port}/v1/admin/ready"));
    let error = wrong_name.send().await.unwrap_err();
    assert!(format!("{error:?}").contains("NotValidForName"), "{error:?}");

    let mut plain = connect(&server.base);
    let ask = format!("GET /v1/admin/ready HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    plain.write_all(ask.as_bytes()).unwrap();
    let mut answer = Vec::new();
    let _ = plain.read_to_end(&mut answer);
    // At most a short alert, and nothing of HTTP.
    assert!(answer.len() < 16 && !answer.starts_with(b"HTTP"), "{answer:?}");
    assert!(finds(&client, &server.base, &id).await);
}

#[test]
fn v12c_03_a_server_does_not_start_with_half_a_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let (own, other) = (Files::new(dir.path(), "own"), Files::new(dir.path(), "other"));
    let data = dir.path().join("data");
    let (certificate, key) = (own.certificate.to_str().unwrap(), own.key.to_str().unwrap());
    let missing = dir.path().join("none");
    let missing = missing.to_str().unwrap();
    for (settings, why) in [
        (vec![("CERT", certificate)], "--tls-key"),
        (vec![("KEY", key)], "--tls-cert"),
        (vec![("CERT", missing), ("KEY", key)], missing),
        (vec![("CERT", certificate), ("KEY", missing)], missing),
        (vec![("CERT", key), ("KEY", key)], "no certificate"),
        (vec![("CERT", certificate), ("KEY", certificate)], certificate),
        (vec![("CERT", certificate), ("KEY", other.key.to_str().unwrap())], "with this key"),
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
        command.args(["serve", "--listen", "127.0.0.1:0", "--data-dir"]).arg(&data);
        command.envs(settings.iter().map(|(name, path)| (format!("ANVAY_TLS_{name}"), path)));
        let output = command.output().unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success() && said.contains(why), "{settings:?}: {said}");
        assert!(!said.contains("PRIVATE") && !data.exists(), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v12c_04_nobody_waits_for_silent_clients() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // The silent ones stay longer than the test takes.
    let limits = Limits { handshake: Duration::from_secs(120), ..Limits::default() };
    let (files, base, running) = serve(dir.path(), limits).await;
    let client = files.client(&base);
    let id = store_and_find(&client, &base, "k").await;
    let silent: Vec<_> = (0..SILENT).map(|_| connect(&base)).collect();
    let mut answers = Vec::new();
    for _ in 0..REQUESTS / 10 {
        let mut asked = JoinSet::new();
        for _ in 0..10 {
            let (client, base, id) = (client.clone(), base.clone(), id.clone());
            asked.spawn(async move {
                let began = Instant::now();
                let right = finds(&client, &base, &id).await;
                (began.elapsed().as_secs_f64() * 1_000.0, right)
            });
        }
        answers.extend(asked.join_all().await);
    }
    // Still there, so they were all the time.
    for mut stream in &silent {
        stream.set_nonblocking(true).unwrap();
        let waits = stream.read(&mut [0]).unwrap_err();
        assert_eq!(waits.kind(), ErrorKind::WouldBlock);
    }
    let failed = answers.iter().filter(|(_, right)| !right).count();
    let slowest = answers.iter().map(|(time, _)| *time).fold(0.0, f64::max);
    let metrics = json!({
        "silent_clients": silent.len(), "encrypted_requests": answers.len(),
        "encrypted_failed": failed, "encrypted_max_ms": slowest,
    });
    let report = json!({ "metrics": metrics, "silent": silent.len(), "encrypted": answers });
    write_metrics(dir.path(), "v12c-metrics.json", &report);
    assert_eq!((answers.len(), failed), (REQUESTS, 0));
    drop(silent);
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn v12c_05_silent_clients_give_their_places_back() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits { connections: 3, handshake: Duration::from_secs(2), ..Limits::default() };
    let (files, base, running) = serve(dir.path(), limits).await;
    let client = files.client(&base);
    let id = store_and_find(&client, &base, "k").await;
    let began = Instant::now();
    let silent: Vec<_> = (0..limits.connections).map(|_| connect(&base)).collect();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(finds(&client, &base, &id).await);
    let waited = began.elapsed();
    // Not before the first silent one was closed.
    assert!((2..10).contains(&waited.as_secs()), "{waited:?}");
    for stream in silent {
        assert!(closed_after(stream) < Duration::from_secs(5));
    }
    running.stop().await;
}

#[test]
fn v12c_06_a_stop_does_not_wait_for_handshakes() {
    let dir = tempfile::tempdir().unwrap();
    let (_, server) = serve_encrypted(dir.path());
    let silent: Vec<_> = (0..5).map(|_| connect(&server.base)).collect();
    // Half of a hello, which says that 512 bytes follow.
    (&silent[0]).write_all(&[22, 3, 1, 2, 0, 1]).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let began = Instant::now();
    assert!(server.terminate(Duration::from_secs(8)).expect("it ends").success());
    assert!(began.elapsed() < Duration::from_secs(8));
}

#[tokio::test(flavor = "multi_thread")]
async fn v12c_07_a_client_that_reads_nothing_is_closed() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits { reply: Duration::from_secs(2), ..Limits::default() };
    let (files, base, running) = serve(dir.path(), limits).await;
    let client = files.client(&base);
    let large = body("k", &"a".repeat(1_000_000));
    let stored = client.post(url(&base, "/v1/experience")).bearer_auth(TOKEN).json(&large);
    let stored: Value = stored.send().await.unwrap().json().await.unwrap();
    let id = stored["event_id"].as_str().unwrap();

    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(&files.certificate).unwrap()).unwrap();
    let config = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = ServerName::try_from(HOST).unwrap();
    let session = ClientConnection::new(Arc::new(config), name).unwrap();
    let mut stream = StreamOwned::new(session, connect(&base));
    let ask = format!(
        "GET /v1/events/{id} HTTP/1.1\r\nHost: {HOST}\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
    );
    // Several, since the operating system buffers the first few replies.
    stream.write_all(ask.repeat(20).as_bytes()).unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    // What was sent is still to be read, and then the end.
    let read = read_until_closed(&stream.sock);
    assert!(read < 19_000_000, "{read} bytes");
    assert!(finds(&client, &base, id).await);
    running.stop().await;
}

#[test]
fn v12c_08_health_needs_the_right_certificate_and_name() {
    let dir = tempfile::tempdir().unwrap();
    let (files, server) = serve_encrypted(dir.path());
    let other = Files::new(dir.path(), "other");
    let is_ready = |ca: Option<&Files>, name: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anvaydb"));
        command.args(["health", "--address", address(&server.base)]).stderr(Stdio::null());
        ca.map(|files| command.arg("--ca-file").arg(&files.certificate));
        name.map(|name| command.args(["--server-name", name]));
        command.status().unwrap().success()
    };
    assert!(is_ready(Some(&files), Some(HOST)));
    // The address is in the certificate too.
    assert!(is_ready(Some(&files), None));
    assert!(!is_ready(Some(&files), Some("other.example")));
    assert!(!is_ready(Some(&other), Some(HOST)));
    assert!(!is_ready(None, None));
    assert!(!is_ready(None, Some(HOST)));
}
