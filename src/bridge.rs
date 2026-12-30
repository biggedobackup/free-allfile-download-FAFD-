//! Liaison avec l'extension de navigateur (« native messaging »).
//!
//! Le navigateur lance ce même programme en mode relais ; le relais transmet la
//! demande à l'application par une socket Unix privée, en l'ouvrant au besoin.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::direct::Access;
use crate::engine::Engine;
use crate::video::Format;

const HOST: &str = "local.file_downloader";
const CHROME_ORIGIN: &str = "chrome-extension://efaeianpboegmgnflgpieihjbknabbhi/";
const FIREFOX_ID: &str = "file-downloader@extension.local";
const MAX_MESSAGE: usize = 1024 * 1024;

/// Sous « Application Support » : profil du navigateur, puis dossier où il lit la liaison.
const CHROMIUM_BROWSERS: &[(&str, &str)] = &[
    ("Google/Chrome", "Google/Chrome"),
    ("Google/Chrome Beta", "Google/Chrome Beta"),
    ("Chromium", "Chromium"),
    ("Microsoft Edge", "Microsoft Edge"),
    ("BraveSoftware/Brave-Browser", "BraveSoftware/Brave-Browser"),
    ("Vivaldi", "Vivaldi"),
    ("com.operasoftware.Opera", "com.operasoftware.Opera"),
    ("Arc/User Data", "Arc/User Data"),
    // Vérifié sur la version 0.6.5 : ego lite utilise le dossier de Chrome.
    ("Citro Labs/ego lite", "Google/Chrome"),
];

#[derive(Deserialize)]
struct Request {
    action: Action,
    #[serde(default)]
    url: String,
    #[serde(default)]
    mp3: bool,
    quality: Option<u32>,
    #[serde(flatten)]
    access: Access,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Action {
    Ping,
    Download,
}

#[derive(Serialize)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl From<Result<()>> for Reply {
    fn from(result: Result<()>) -> Self {
        Self { ok: result.is_ok(), error: result.err().map(|e| e.to_string()) }
    }
}

fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join("app.sock")
}

/// Vrai si le programme a été lancé par un navigateur, et non par l'utilisateur.
pub fn launched_by_browser() -> bool {
    std::env::args().skip(1).any(|arg| arg == CHROME_ORIGIN || arg == FIREFOX_ID)
}

// --- Côté relais -----------------------------------------------------------

pub fn relay(data_dir: &Path) -> Result<()> {
    let message = read_frame(&mut std::io::stdin().lock())?;
    let reply = match forward(data_dir, &message) {
        Ok(reply) => reply,
        Err(e) => serde_json::to_vec(&Reply::from(Err(e)))?,
    };
    write_frame(&mut std::io::stdout().lock(), &reply)
}

fn forward(data_dir: &Path, message: &[u8]) -> Result<Vec<u8>> {
    let request: Request = serde_json::from_slice(message).context("Demande illisible")?;
    if request.action == Action::Ping {
        return Ok(serde_json::to_vec(&Reply::from(Ok(())))?);
    }
    let mut stream = connect_or_launch(&socket_path(data_dir))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    write_frame(&mut stream, message)?;
    read_frame(&mut stream).context("File Downloader ne répond pas")
}

fn connect_or_launch(socket: &Path) -> Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(socket) {
        return Ok(stream);
    }
    open_app()?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(100));
        if let Ok(stream) = UnixStream::connect(socket) {
            return Ok(stream);
        }
    }
    bail!("File Downloader ne s'est pas ouvert")
}

/// Lance l'application, ou la met au premier plan si elle tourne déjà.
pub fn open_app() -> Result<()> {
    let exe = std::env::current_exe()?;
    let bundle = exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app"));
    let bundle = bundle.context("Ouvrez File Downloader, puis réessayez")?;
    Command::new("/usr/bin/open")
        .arg(bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(())
}

/// Format imposé par les navigateurs : longueur sur 4 octets, puis JSON.
fn read_frame(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut length = [0; 4];
    stream.read_exact(&mut length)?;
    let mut message = vec![0; checked_length(length)?];
    stream.read_exact(&mut message)?;
    Ok(message)
}

fn write_frame(stream: &mut impl Write, message: &[u8]) -> Result<()> {
    stream.write_all(&u32::try_from(message.len())?.to_ne_bytes())?;
    stream.write_all(message)?;
    Ok(stream.flush()?)
}

fn checked_length(bytes: [u8; 4]) -> Result<usize> {
    let length = u32::from_ne_bytes(bytes) as usize;
    if length > MAX_MESSAGE {
        bail!("Message trop volumineux");
    }
    Ok(length)
}

// --- Côté application ------------------------------------------------------

/// Écoute les demandes du relais et appelle `on_download` à chaque téléchargement accepté.
/// Sans effet si une autre fenêtre écoute déjà.
pub fn listen(
    engine: &Engine,
    data_dir: &Path,
    on_download: impl Fn() + Clone + Send + 'static,
) -> Result<()> {
    let socket = socket_path(data_dir);
    if UnixStream::connect(&socket).is_ok() {
        return Ok(());
    }
    match std::fs::remove_file(&socket) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let engine = engine.clone();
    engine.runtime().clone().spawn(async move {
        let Ok(listener) = tokio::net::UnixListener::from_std(listener) else { return };
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let serve = serve(engine.clone(), stream, on_download.clone());
                    tokio::spawn(tokio::time::timeout(Duration::from_secs(10), serve));
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    });
    Ok(())
}

async fn serve(
    engine: Engine,
    mut stream: tokio::net::UnixStream,
    on_download: impl FnOnce() + Send + 'static,
) -> Result<()> {
    let mut length = [0; 4];
    stream.read_exact(&mut length).await?;
    let mut message = vec![0; checked_length(length)?];
    stream.read_exact(&mut message).await?;
    let accepted = accept(&engine, &message);
    if accepted.is_ok() {
        tokio::task::spawn_blocking(on_download);
    }
    let reply = serde_json::to_vec(&Reply::from(accepted))?;
    stream.write_all(&u32::try_from(reply.len())?.to_ne_bytes()).await?;
    stream.write_all(&reply).await?;
    Ok(())
}

fn accept(engine: &Engine, message: &[u8]) -> Result<()> {
    let request: Request = serde_json::from_slice(message).context("Demande illisible")?;
    if request.action == Action::Ping {
        return Ok(());
    }
    // Un site ne doit jamais pouvoir désigner un fichier de ce Mac.
    if request.url.trim_start().starts_with('/') {
        bail!("Ce lien n'est pas valide");
    }
    let format = if request.mp3 { Format::Mp3 } else { Format::Video(request.quality) };
    engine.add_with(&request.url, format, request.access)?;
    Ok(())
}

// --- Déclaration auprès des navigateurs -------------------------------------

/// Déclare le relais aux navigateurs présents, avec l'emplacement actuel du programme.
pub fn register(home: &Path) -> Result<()> {
    let support = home.join("Library/Application Support");
    let exe = std::env::current_exe()?;
    let manifest = |key: &str, value: &str| {
        serde_json::to_vec_pretty(&json!({
            "name": HOST,
            "description": "File Downloader",
            "path": exe,
            "type": "stdio",
            key: [value],
        }))
    };
    let chromium = manifest("allowed_origins", CHROME_ORIGIN)?;
    for (profile, target) in CHROMIUM_BROWSERS {
        if support.join(profile).is_dir() {
            write_manifest(&support.join(target), &chromium)?;
        }
    }
    if support.join("Firefox").is_dir() {
        write_manifest(&support.join("Mozilla"), &manifest("allowed_extensions", FIREFOX_ID)?)?;
    }
    Ok(())
}

fn write_manifest(profile: &Path, content: &[u8]) -> Result<()> {
    let dir = profile.join("NativeMessagingHosts");
    let path = dir.join(format!("{HOST}.json"));
    if std::fs::read(&path).is_ok_and(|current| current == content) {
        return Ok(());
    }
    std::fs::create_dir_all(&dir)?;
    Ok(std::fs::write(path, content)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_are_bounded() {
        let mut buffer = Vec::new();
        write_frame(&mut buffer, b"{}").unwrap();
        assert_eq!(read_frame(&mut buffer.as_slice()).unwrap(), b"{}");
        assert!(read_frame(&mut u32::MAX.to_ne_bytes().as_slice()).is_err());
    }

    #[test]
    fn requests_from_the_extension() {
        let request: Request = serde_json::from_str(
            r#"{"action":"download","url":"https://a.bf/x.pdf","file":true,"cookie":"a=1","quality":720}"#,
        )
        .unwrap();
        assert!(request.access.file && !request.mp3);
        assert_eq!(request.quality, Some(720));
        assert!(serde_json::from_str::<Request>(r#"{"action":"effacer"}"#).is_err());
    }
}
