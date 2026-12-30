//! Vidéos et audio des sites web, via yt-dlp et ffmpeg.

use std::fs::{File, OpenOptions};
use std::io::{Seek, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};

use crate::direct::{self, Access, Cookie};
use crate::engine::{Ctx, Status};
use crate::util;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Format {
    /// Hauteur maximale en pixels ; `None` = la meilleure disponible.
    Video(Option<u32>),
    Mp3,
}

const TOOL_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

fn find_tool(name: &str) -> Option<PathBuf> {
    TOOL_DIRS.iter().map(|dir| Path::new(dir).join(name)).find(|p| p.is_file())
}

/// Outils externes absents de ce Mac.
pub fn missing_tools() -> Vec<&'static str> {
    ["yt-dlp", "ffmpeg", "deno"].into_iter().filter(|t| find_tool(t).is_none()).collect()
}

/// Essaie la page, puis la page avec la session du navigateur, puis les flux vus par le navigateur.
pub async fn run(ctx: &Ctx, url: &str, format: Format, access: &Access) -> Result<()> {
    let mut result = extract(ctx, &Source { url, ..Source::default() }, format).await;
    let retry = |result: &Result<()>| result.is_err() && ctx.outputs() == 0 && !ctx.cancel.is_cancelled();

    if retry(&result) && !access.cookies.is_empty() {
        result = extract(ctx, &Source { url, cookies: &access.cookies, ..Source::default() }, format).await;
    }
    for media in access.media.iter().filter(|m| m.starts_with("https://") || m.starts_with("http://")) {
        if !retry(&result) {
            break;
        }
        let referer = access.referer.as_deref().or(Some(url));
        let source = Source { url: media, referer, title: access.title.as_deref(), cookies: &[] };
        // En cas d'échec, l'erreur de la page reste la plus parlante.
        if extract(ctx, &source, format).await.is_ok() {
            return Ok(());
        }
    }
    result
}

#[derive(Default)]
struct Source<'a> {
    url: &'a str,
    cookies: &'a [Cookie],
    referer: Option<&'a str>,
    /// Remplace le titre des flux, qui n'en portent pas.
    title: Option<&'a str>,
}

async fn extract(ctx: &Ctx, source: &Source<'_>, format: Format) -> Result<()> {
    let tool = find_tool("yt-dlp").context("yt-dlp n'est pas installé : brew install yt-dlp ffmpeg")?;
    if find_tool("ffmpeg").is_none() {
        bail!("ffmpeg n'est pas installé : brew install ffmpeg");
    }
    let out = ctx.work.join("out");
    std::fs::create_dir_all(&out)?;

    ctx.update(|j| j.status = Status::Preparing);
    let title = match source.title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(title) => util::shorten(&util::sanitize(title), 150).replace('%', "%%"),
        None => "%(title).150B".into(),
    };

    let mut command = Command::new(tool);
    command
        .args(["--ignore-config", "--no-playlist", "--newline", "--progress", "--color", "never"])
        .args(["--encoding", "utf-8", "--retries", "10", "--fragment-retries", "10"])
        .args(["--concurrent-fragments", "4", "--embed-metadata", "--no-mtime"])
        .args(["--progress-template", "download:FD|%(progress.status)s|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s"])
        .args(["--progress-template", "postprocess:FDC|%(progress.status)s"])
        .args(["--print", &format!("before_dl:FDT|%(playlist_index|0)s|%(n_entries|0)s|%(filesize,filesize_approx|0)s|{title}")])
        .args(["--print", "after_move:FDF|%(filepath)s"])
        .arg("--output").arg(format!("{title}.%(ext)s"))
        .arg("--download-archive").arg(ctx.work.join("archive.txt"))
        .arg("--paths").arg(format!("home:{}", out.display()))
        .arg("--paths").arg(format!("temp:{}", ctx.work.join("tmp").display()));
    match format {
        Format::Mp3 => {
            command.args(["--format", "ba/b", "--extract-audio", "--audio-format", "mp3", "--audio-quality", "0"]);
        }
        Format::Video(height) => {
            // À définition égale, H.264 + AAC : lisible par QuickTime sans autre logiciel.
            let res = height.map_or("res".to_owned(), |h| format!("res:{h}"));
            command
                .args(["--format", "bv*+ba/b", "--format-sort", &format!("{res},vcodec:h264,acodec:aac")])
                .args(["--merge-output-format", "mp4/mkv", "--remux-video", "webm>mp4/mkv>mp4/mov>mp4/flv>mp4"]);
        }
    }
    if let Some(referer) = source.referer {
        command.args(["--referer", referer]);
    }
    let stdin = if source.cookies.is_empty() {
        Stdio::null()
    } else {
        command.args(["--cookies", "/dev/fd/0"]);
        nameless_file(&ctx.work.join("session"), &direct::cookies_txt(source.cookies))?.into()
    };
    command
        .arg("--")
        .arg(source.url)
        .env("PATH", format!("{}:/usr/bin:/bin", TOOL_DIRS.join(":")))
        .env("PYTHONUNBUFFERED", "1")
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Groupe à part : l'arrêt atteint aussi les processus ffmpeg lancés par yt-dlp.
        .process_group(0);

    let mut child = Group(command.spawn().context("Impossible de lancer yt-dlp")?);
    let stdout = child.0.stdout.take().context("sortie yt-dlp indisponible")?;
    let stderr = child.0.stderr.take().context("sortie yt-dlp indisponible")?;

    let work = async {
        let (files, error) = tokio::join!(read_stdout(ctx, stdout, &out), read_errors(stderr));
        let status = child.0.wait().await?;
        let files = files?;
        if !status.success() {
            let message = explain(&error);
            if files > 0 {
                bail!("{files} fichier(s) enregistré(s), les autres ont échoué : {message}");
            }
            bail!(message);
        }
        // Avec l'archive, une reprise peut n'avoir plus rien à faire.
        if files == 0 && ctx.outputs() == 0 {
            bail!("Aucune vidéo trouvée à cette adresse");
        }
        Ok(())
    };
    tokio::select! {
        result = work => return result,
        () = ctx.cancel.cancelled() => {}
    }
    child.terminate().await;
    bail!("Interrompu")
}

/// Fichier effacé avant même d'être rempli : les cookies n'ont jamais de nom sur le disque,
/// ni dans la liste des processus, et disparaissent avec yt-dlp.
fn nameless_file(path: &Path, content: &str) -> std::io::Result<File> {
    let mut file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)?;
    std::fs::remove_file(path)?;
    file.write_all(content.as_bytes())?;
    file.rewind()?;
    Ok(file)
}

/// Enfant dont tout le groupe est tué si la tâche est abandonnée.
struct Group(Child);

impl Group {
    fn signal(&self, signal: i32) {
        if let Some(pid) = self.0.id() {
            // SAFETY: simple appel système ; le groupe a été créé par `process_group(0)`.
            unsafe { libc::killpg(pid as i32, signal) };
        }
    }

    async fn terminate(&mut self) {
        self.signal(libc::SIGTERM);
        if tokio::time::timeout(Duration::from_secs(2), self.0.wait()).await.is_err() {
            self.signal(libc::SIGKILL);
            let _ = self.0.wait().await;
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.signal(libc::SIGKILL);
    }
}

async fn read_stdout(ctx: &Ctx, stream: impl AsyncRead + Unpin, out: &Path) -> Result<usize> {
    let mut lines = BufReader::new(stream).split(b'\n');
    let mut files = 0;
    // Vidéo et audio arrivent l'un après l'autre : on les cumule dans une seule progression.
    let (mut finished, mut expected) = (0u64, 0u64);
    while let Some(line) = lines.next_segment().await? {
        let line = String::from_utf8_lossy(&line);
        match parse_line(line.trim_end()) {
            Some(Line::Start { index, count, size, title }) => {
                (finished, expected) = (0, size);
                ctx.update(|j| {
                    j.name = if count > 1 { format!("{title} ({index}/{count})") } else { title };
                    j.status = Status::Downloading;
                    j.downloaded = 0;
                    j.total = size;
                });
            }
            Some(Line::Progress { done, downloaded, total, speed, eta }) => {
                let current = finished + downloaded;
                let total = expected.max(finished + total).max(current);
                if done {
                    finished = current;
                }
                ctx.update(|j| {
                    j.status = Status::Downloading;
                    j.downloaded = current;
                    j.total = total;
                    j.speed = speed;
                    j.eta = eta;
                });
            }
            Some(Line::Converting) => ctx.update(|j| {
                j.status = Status::Converting;
                j.speed = 0;
                j.eta = None;
            }),
            Some(Line::File(path)) => {
                let path = PathBuf::from(path);
                let name = path.file_name().context("nom de fichier absent")?.to_string_lossy();
                if !path.starts_with(out) {
                    bail!("Emplacement de fichier inattendu");
                }
                let target = util::move_into(&path, &ctx.dest, &name)?;
                ctx.add_output(target);
                files += 1;
            }
            None => {}
        }
    }
    Ok(files)
}

async fn read_errors(stream: impl AsyncRead + Unpin) -> String {
    let mut lines = BufReader::new(stream).split(b'\n');
    let mut last = String::new();
    while let Ok(Some(line)) = lines.next_segment().await {
        let line = String::from_utf8_lossy(&line);
        if let Some(error) = line.trim().strip_prefix("ERROR: ") {
            last = error.to_owned();
        }
    }
    last
}

#[derive(Debug, PartialEq)]
enum Line {
    Start { index: u64, count: u64, size: u64, title: String },
    Progress { done: bool, downloaded: u64, total: u64, speed: u64, eta: Option<u64> },
    Converting,
    File(String),
}

fn parse_line(line: &str) -> Option<Line> {
    let number = |s: &str| s.parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n as u64);
    let (tag, rest) = line.split_once('|')?;
    match tag {
        "FD" => {
            let f: Vec<&str> = rest.split('|').collect();
            let [status, downloaded, total, estimate, speed, eta] = f[..] else { return None };
            Some(Line::Progress {
                done: status == "finished",
                downloaded: number(downloaded).unwrap_or(0),
                total: number(total).or_else(|| number(estimate)).unwrap_or(0),
                speed: number(speed).unwrap_or(0),
                eta: number(eta),
            })
        }
        "FDT" => {
            let mut f = rest.splitn(4, '|');
            let mut next = || number(f.next()?);
            let (index, count, size) = (next().unwrap_or(0), next().unwrap_or(0), next().unwrap_or(0));
            Some(Line::Start { index, count, size, title: f.next()?.to_owned() })
        }
        "FDC" => (rest == "started").then_some(Line::Converting),
        "FDF" => Some(Line::File(rest.to_owned())),
        _ => None,
    }
}

fn explain(error: &str) -> String {
    let known = [
        ("Unsupported URL", "Aucune vidéo trouvée sur cette page"),
        ("No video formats found", "Aucune vidéo trouvée sur cette page"),
        ("There is no video", "Aucune vidéo trouvée sur cette page"),
        ("DRM", "Vidéo protégée par DRM : téléchargement impossible"),
        ("not a bot", "Le site demande de se connecter pour vérifier que vous n'êtes pas un robot"),
        ("Private video", "Vidéo privée"),
        ("ogin required", "Connexion au site requise : ouvrez la vidéo dans Chrome et passez par l'extension"),
        ("logged-in", "Connexion au site requise : ouvrez la vidéo dans Chrome et passez par l'extension"),
        ("registered users", "Connexion au site requise : ouvrez la vidéo dans Chrome et passez par l'extension"),
        ("--cookies", "Connexion au site requise : ouvrez la vidéo dans Chrome et passez par l'extension"),
        ("confirm your age", "Vidéo soumise à une limite d'âge : connexion requise"),
        ("Video unavailable", "Vidéo indisponible"),
        ("HTTP Error 403", "Accès refusé par le site (essayez : brew upgrade yt-dlp)"),
        ("HTTP Error 404", "Page introuvable"),
        ("Failed to resolve", "Connexion impossible"),
        ("No space left", "Disque plein"),
    ];
    match known.iter().find(|(pattern, _)| error.contains(pattern)) {
        Some((_, message)) => (*message).to_owned(),
        None if error.is_empty() => "yt-dlp s'est arrêté sans explication".into(),
        None => error.chars().take(200).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_yt_dlp_output() {
        assert_eq!(
            parse_line("FD|downloading|1024|NA|2048.7|512.3|NA"),
            Some(Line::Progress { done: false, downloaded: 1024, total: 2048, speed: 512, eta: None })
        );
        assert_eq!(
            parse_line("FDT|NA|0|900|Titre | avec barre"),
            Some(Line::Start { index: 0, count: 0, size: 900, title: "Titre | avec barre".into() })
        );
        assert_eq!(parse_line("FDF|/a/b|c.mp4"), Some(Line::File("/a/b|c.mp4".into())));
        assert_eq!(parse_line("[youtube] abc"), None);
    }

    #[test]
    fn errors_are_translated() {
        assert_eq!(explain("Unsupported URL: https://x.y"), "Aucune vidéo trouvée sur cette page");
        assert_eq!(explain("autre chose"), "autre chose");
    }
}
