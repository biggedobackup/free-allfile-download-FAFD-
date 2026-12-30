//! File d'attente, états et persistance des téléchargements.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use librqbit::Session;
use serde::{Deserialize, Serialize};
use tokio::sync::{OnceCell, Semaphore};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::direct::{self, Access, Probe};
use crate::video::{self, Format};
use crate::torrent;

const MAX_PARALLEL: usize = 3;
/// Dossier caché, sur le même volume que la destination : la mise en place finale est un renommage.
const WORK_DIR: &str = ".file-downloader";

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Status {
    Queued,
    Preparing,
    Downloading,
    Converting,
    Paused,
    Done,
    Failed,
}

impl Status {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Preparing | Self::Downloading | Self::Converting)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Kind {
    File,
    Media,
    Torrent,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub source: String,
    pub format: Format,
    pub kind: Option<Kind>,
    pub dest: PathBuf,
    pub name: String,
    pub status: Status,
    pub downloaded: u64,
    pub total: u64,
    #[serde(skip)]
    pub speed: u64,
    #[serde(skip)]
    pub eta: Option<u64>,
    #[serde(skip)]
    pub peers: Option<u32>,
    pub error: Option<String>,
    pub outputs: Vec<PathBuf>,
    /// Contient les cookies du site : volontairement absent du fichier d'état.
    #[serde(skip)]
    access: Access,
}

impl Job {
    fn work_dir(&self) -> PathBuf {
        self.dest.join(WORK_DIR).join(self.id.to_string())
    }
}

#[derive(Serialize, Deserialize)]
struct Saved {
    next_id: u64,
    dest: PathBuf,
    jobs: Vec<Job>,
}

struct State {
    saved: Saved,
    running: HashMap<u64, CancellationToken>,
    dirty: bool,
}

struct Inner {
    state: Mutex<State>,
    state_file: PathBuf,
    slots: Semaphore,
    http: reqwest::Client,
    torrents: OnceCell<Arc<Session>>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Retire de la liste les téléchargements terminés dont les fichiers ne sont plus là.
    fn forget_missing(&self) {
        let done: Vec<(u64, Vec<PathBuf>)> = {
            let state = self.lock();
            let done = state.saved.jobs.iter().filter(|j| j.status == Status::Done);
            done.map(|j| (j.id, j.outputs.clone())).collect()
        };
        // Le disque est consulté sans bloquer la liste.
        let missing: Vec<u64> = done
            .into_iter()
            .filter(|(_, outputs)| !outputs.is_empty() && outputs.iter().all(|p| is_deleted(p)))
            .map(|(id, _)| id)
            .collect();
        if !missing.is_empty() {
            let mut state = self.lock();
            state.saved.jobs.retain(|j| !missing.contains(&j.id));
            state.dirty = true;
        }
    }
}

/// Ce qu'un téléchargement en cours peut voir et modifier.
pub struct Ctx {
    inner: Arc<Inner>,
    id: u64,
    pub work: PathBuf,
    pub dest: PathBuf,
    pub cancel: CancellationToken,
}

impl Ctx {
    pub fn update(&self, change: impl FnOnce(&mut Job)) {
        let mut state = self.inner.lock();
        if let Some(job) = state.saved.jobs.iter_mut().find(|j| j.id == self.id) {
            change(job);
        }
    }

    pub fn add_output(&self, path: PathBuf) {
        self.update(|j| {
            if let Some(name) = path.file_name().filter(|_| j.outputs.is_empty()) {
                j.name = name.to_string_lossy().into_owned();
            }
            j.outputs.push(path);
        });
        self.inner.lock().dirty = true;
    }

    pub fn outputs(&self) -> usize {
        let state = self.inner.lock();
        state.saved.jobs.iter().find(|j| j.id == self.id).map_or(0, |j| j.outputs.len())
    }
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
    runtime: tokio::runtime::Handle,
}

impl Engine {
    pub fn new(data_dir: &Path, default_dest: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let state_file = data_dir.join("state.json");
        let mut saved = load(&state_file)?.unwrap_or(Saved { next_id: 1, dest: default_dest, jobs: vec![] });
        for job in saved.jobs.iter_mut().filter(|j| j.status.is_active()) {
            job.status = Status::Paused;
        }
        let http = reqwest::Client::builder()
            .user_agent(concat!("Mozilla/5.0 (Macintosh) FileDownloader/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .build()?;
        let inner = Inner {
            state: Mutex::new(State { saved, running: HashMap::new(), dirty: false }),
            state_file,
            slots: Semaphore::new(MAX_PARALLEL),
            http,
            torrents: OnceCell::new(),
        };
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
        // Vit aussi longtemps que le programme.
        let runtime = Box::leak(Box::new(runtime)).handle().clone();
        Ok(Self { inner: Arc::new(inner), runtime })
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    pub fn jobs(&self) -> Vec<Job> {
        self.inner.lock().saved.jobs.clone()
    }

    pub fn dest(&self) -> PathBuf {
        self.inner.lock().saved.dest.clone()
    }

    pub fn set_dest(&self, dest: PathBuf) {
        let mut state = self.inner.lock();
        state.saved.dest = dest;
        state.dirty = true;
    }

    /// Ajoute un lien http(s), un lien magnet ou le chemin d'un fichier .torrent.
    pub fn add(&self, input: &str, format: Format) -> Result<u64> {
        self.add_with(input, format, Access::default())
    }

    pub fn add_with(&self, input: &str, format: Format, access: Access) -> Result<u64> {
        let source = normalize(input)?;
        self.inner.forget_missing();
        let mut state = self.inner.lock();
        let id = state.saved.next_id;
        let job = Job {
            id,
            name: display_name(&source),
            kind: None,
            source: source.clone(),
            format,
            dest: state.saved.dest.clone(),
            status: Status::Queued,
            downloaded: 0,
            total: 0,
            speed: 0,
            eta: None,
            peers: None,
            error: None,
            outputs: vec![],
            access,
        };
        // Un fichier local peut être déplacé ensuite : on en garde une copie.
        if source.starts_with('/') {
            let work = job.work_dir();
            std::fs::create_dir_all(&work)?;
            std::fs::copy(&source, work.join(torrent::SAVED)).context("Fichier torrent illisible")?;
        }
        state.saved.next_id += 1;
        state.saved.jobs.insert(0, job);
        state.dirty = true;
        drop(state);
        self.start(id);
        Ok(id)
    }

    /// Démarre ou reprend. Sans effet si le téléchargement tourne déjà ou s'il est terminé.
    pub fn start(&self, id: u64) {
        let mut state = self.inner.lock();
        if state.running.contains_key(&id) {
            return;
        }
        let Some(job) = state.saved.jobs.iter_mut().find(|j| j.id == id && j.status != Status::Done) else {
            return;
        };
        job.status = Status::Queued;
        job.error = None;
        let cancel = CancellationToken::new();
        let ctx = Ctx {
            inner: self.inner.clone(),
            id,
            work: job.work_dir(),
            dest: job.dest.clone(),
            cancel: cancel.clone(),
        };
        let job = job.clone();
        state.running.insert(id, cancel);
        state.dirty = true;
        drop(state);
        self.runtime.spawn(supervise(ctx, job));
    }

    /// Le statut « En pause » est posé quand la tâche s'est réellement arrêtée.
    pub fn pause(&self, id: u64) {
        if let Some(cancel) = self.inner.lock().running.get(&id) {
            cancel.cancel();
        }
    }

    /// Retire de la liste et efface les données partielles, jamais les fichiers terminés.
    pub fn remove(&self, id: u64) {
        let mut state = self.inner.lock();
        let Some(index) = state.saved.jobs.iter().position(|j| j.id == id) else { return };
        let job = state.saved.jobs.remove(index);
        state.dirty = true;
        match state.running.get(&id) {
            // La tâche nettoie elle-même en s'arrêtant.
            Some(cancel) => cancel.cancel(),
            None => {
                drop(state);
                self.runtime.spawn_blocking(move || clean(&job.work_dir()));
            }
        }
    }

    pub fn refresh(&self) {
        self.inner.forget_missing();
    }

    pub fn save_if_changed(&self) -> Result<()> {
        let mut state = self.inner.lock();
        if !std::mem::take(&mut state.dirty) {
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(&state.saved)?;
        drop(state);
        let temp = self.inner.state_file.with_extension("tmp");
        std::fs::write(&temp, bytes)?;
        std::fs::rename(&temp, &self.inner.state_file)?;
        Ok(())
    }

    /// Met tout en pause, attend l'arrêt des processus externes et enregistre.
    pub fn shutdown(&self) -> Result<()> {
        self.inner.lock().running.values().for_each(CancellationToken::cancel);
        let start = Instant::now();
        while !self.inner.lock().running.is_empty() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.inner.lock().dirty = true;
        self.save_if_changed()
    }
}

async fn supervise(ctx: Ctx, job: Job) {
    let result = execute(&ctx, job).await;
    let cancelled = ctx.cancel.is_cancelled();
    let mut state = ctx.inner.lock();
    let mut cleanup = true;
    if let Some(job) = state.saved.jobs.iter_mut().find(|j| j.id == ctx.id) {
        (job.speed, job.eta, job.peers) = (0, None, None);
        job.status = match result {
            Ok(()) => Status::Done,
            Err(_) if cancelled => Status::Paused,
            Err(e) => {
                job.error = Some(explain(&e));
                Status::Failed
            }
        };
        cleanup = job.status == Status::Done;
    }
    state.dirty = true;
    if cleanup {
        drop(state);
        clean(&ctx.work);
        state = ctx.inner.lock();
    }
    state.running.remove(&ctx.id);
    drop(state);
    ctx.inner.forget_missing();
}

async fn execute(ctx: &Ctx, job: Job) -> Result<()> {
    let interrupted = || anyhow::anyhow!("Interrompu");
    let slot = tokio::select! {
        slot = ctx.inner.slots.acquire() => slot?,
        () = ctx.cancel.cancelled() => return Err(interrupted()),
    };
    ctx.update(|j| j.status = Status::Preparing);
    std::fs::create_dir_all(&ctx.work).context("Dossier d'enregistrement inaccessible")?;

    let mut kind = job.kind.or_else(|| guess(&job));
    let mut opened = None;
    if kind.is_none() {
        let url = Url::parse(&job.source)?;
        let probe = tokio::select! {
            probe = direct::probe(&ctx.inner.http, &url, &job.access) => probe?,
            () = ctx.cancel.cancelled() => return Err(interrupted()),
        };
        kind = Some(match probe {
            Probe::Page if job.access.file => bail!("Ce fichier ne peut être téléchargé que par le navigateur"),
            Probe::Page => Kind::Media,
            Probe::File(response) => {
                opened = Some(response);
                Kind::File
            }
            Probe::Torrent(bytes) => {
                std::fs::write(ctx.work.join(torrent::SAVED), bytes)?;
                Kind::Torrent
            }
        });
    }
    ctx.update(|j| j.kind = kind);

    match kind {
        Some(Kind::Media) => video::run(ctx, &job.source, job.format, &job.access).await,
        Some(Kind::Torrent) => {
            // Un torrent sans source peut attendre longtemps : il ne doit pas bloquer la file.
            drop(slot);
            let magnet = job.source.starts_with("magnet:").then_some(job.source.as_str());
            let session = ctx.inner.torrents.get_or_try_init(|| Session::new(ctx.dest.clone()));
            let session = session.await.context("Moteur torrent indisponible")?;
            torrent::run(ctx, session, magnet).await
        }
        _ => {
            let url = Url::parse(&job.source)?;
            tokio::select! {
                result = direct::run(ctx, &ctx.inner.http, &url, &job.access, opened) => result,
                () = ctx.cancel.cancelled() => Err(interrupted()),
            }
        }
    }
}

/// Type déductible du lien seul ; sinon il faut interroger le serveur.
fn guess(job: &Job) -> Option<Kind> {
    if job.source.starts_with("magnet:") || job.source.starts_with('/') {
        return Some(Kind::Torrent);
    }
    let is_torrent = Url::parse(&job.source)
        .is_ok_and(|url| direct::url_extension(&url).as_deref() == Some("torrent"));
    (job.format == Format::Mp3 && !is_torrent).then_some(Kind::Media)
}

fn normalize(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        bail!("Collez d'abord un lien");
    }
    if input.starts_with('/') {
        if Path::new(input).extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) {
            return Ok(input.into());
        }
        bail!("Seuls les fichiers .torrent peuvent être ouverts");
    }
    if input.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:")) {
        return Ok(format!("magnet:{}", &input[7..]));
    }
    let candidate = if input.contains("://") { input.to_owned() } else { format!("https://{input}") };
    let url = Url::parse(&candidate).ok().filter(|u| matches!(u.scheme(), "http" | "https"));
    match url {
        Some(url) if url.host_str().is_some_and(|h| h.contains(['.', ':']) || h == "localhost") => Ok(url.into()),
        _ => bail!("Ce lien n'est pas valide"),
    }
}

fn display_name(source: &str) -> String {
    if source.starts_with("magnet:") {
        let name = Url::parse(source)
            .ok()
            .and_then(|u| u.query_pairs().find(|(k, _)| k == "dn").map(|(_, v)| v.into_owned()));
        return name.unwrap_or_else(|| "Lien magnet".into());
    }
    match Path::new(source).file_name() {
        Some(name) if source.starts_with('/') => name.to_string_lossy().into_owned(),
        _ => source.trim_start_matches("https://").trim_start_matches("http://").into(),
    }
}

fn explain(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::StorageFull => return "Disque plein".into(),
                std::io::ErrorKind::PermissionDenied => return "Accès refusé au dossier d'enregistrement".into(),
                _ => {}
            }
        }
    }
    error.to_string()
}

fn load(path: &Path) -> Result<Option<Saved>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    match serde_json::from_slice(&bytes) {
        Ok(saved) => Ok(Some(saved)),
        Err(_) => {
            // Illisible : mis de côté plutôt qu'écrasé.
            std::fs::rename(path, path.with_extension("corrompu"))?;
            Ok(None)
        }
    }
}

/// Un disque externe débranché ne compte pas comme une suppression.
fn is_deleted(path: &Path) -> bool {
    let absent = |p: &Path| p.symlink_metadata().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    let volume: PathBuf = path.components().take(3).collect();
    absent(path) && !(path.starts_with("/Volumes") && absent(&volume))
}

/// Efface un dossier de travail, puis son parent caché s'il est vide.
fn clean(work: &Path) {
    let _ = std::fs::remove_dir_all(work);
    if let Some(parent) = work.parent() {
        let _ = std::fs::remove_dir(parent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_checked() {
        assert_eq!(normalize(" youtube.com/watch?v=a ").unwrap(), "https://youtube.com/watch?v=a");
        assert_eq!(normalize("MAGNET:?xt=urn:btih:abc").unwrap(), "magnet:?xt=urn:btih:abc");
        assert!(normalize("bonjour").is_err());
        assert!(normalize("file:///etc/passwd").is_err());
        assert!(normalize("/etc/passwd").is_err());
        assert!(normalize("").is_err());
    }

    #[test]
    fn deleted_files_leave_the_list() {
        let dir = std::env::temp_dir().join(format!("fd-list-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (kept, gone) = (dir.join("présent.pdf"), dir.join("supprimé.pdf"));
        std::fs::write(&kept, "x").unwrap();
        let unplugged = PathBuf::from("/Volumes/fd-disque-débranché/film.mp4");
        let job = |id: u64, status: &str, outputs: &[&PathBuf]| {
            serde_json::json!({
                "id": id, "source": "https://a.bf/x", "format": Format::Mp3, "kind": null, "dest": dir, "name": "x",
                "status": status, "downloaded": 0, "total": 0, "error": null, "outputs": outputs,
            })
        };
        let jobs = [
            job(1, "Done", &[&kept]),
            job(2, "Done", &[&gone]),
            job(3, "Done", &[&gone, &kept]),
            job(4, "Done", &[&unplugged]),
            job(5, "Paused", &[&gone]),
            job(6, "Failed", &[]),
        ];
        let saved = serde_json::json!({ "next_id": 7, "dest": dir, "jobs": jobs });
        std::fs::write(dir.join("state.json"), saved.to_string()).unwrap();
        let engine = Engine::new(&dir, dir.clone()).unwrap();
        engine.refresh();
        assert_eq!(engine.jobs().iter().map(|j| j.id).collect::<Vec<_>>(), [1, 3, 4, 5, 6]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `FD_SOURCE=… cargo test --release live -- --ignored --nocapture`
    /// Variables : FD_DIR (obligatoire), FD_MP3=1, FD_PAUSE=1 (pause puis reprise).
    #[test]
    #[ignore = "utilise Internet"]
    fn live() {
        let dir = PathBuf::from(std::env::var("FD_DIR").unwrap());
        let source = std::env::var("FD_SOURCE").unwrap();
        let format = if std::env::var("FD_MP3").is_ok() { Format::Mp3 } else { Format::Video(Some(480)) };
        let mut pause = std::env::var("FD_PAUSE").is_ok();
        let engine = Engine::new(&dir.join("data"), dir.join("out")).unwrap();
        let id = engine.add(&source, format).unwrap();
        let mut last = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(50));
            let job = engine.jobs().into_iter().find(|j| j.id == id).unwrap();
            if last.elapsed() > Duration::from_secs(3) {
                last = Instant::now();
                println!("{:?} {}/{} {}o/s pairs={:?}", job.status, job.downloaded, job.total, job.speed, job.peers);
            }
            if pause && job.status == Status::Downloading && job.downloaded > 1_000_000 {
                pause = false;
                engine.pause(id);
                while engine.jobs()[0].status != Status::Paused || !engine.inner.lock().running.is_empty() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                println!("EN PAUSE à {}", engine.jobs()[0].downloaded);
                engine.start(id);
                std::thread::sleep(Duration::from_millis(50));
            }
            match job.status {
                Status::Done => {
                    println!("TERMINÉ {:?} {:?}", job.kind, job.outputs);
                    assert!(job.outputs.iter().all(|p| p.exists()));
                    while !engine.inner.lock().running.is_empty() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(!dir.join("out").join(WORK_DIR).exists());
                    break;
                }
                Status::Failed => panic!("{:?}", job.error),
                _ => {}
            }
        }
    }
}
