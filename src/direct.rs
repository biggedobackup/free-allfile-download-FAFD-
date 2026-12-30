//! Téléchargement HTTP(S) d'un fichier, avec reprise et nouvelles tentatives.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use percent_encoding::percent_decode_str;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue,
    COOKIE, IF_RANGE, LAST_MODIFIED, RANGE, REFERER, USER_AGENT,
};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::engine::{Ctx, Status};
use crate::util;

const MAX_TORRENT_SIZE: usize = 32 * 1024 * 1024;
const MAX_RETRIES: u32 = 5;

/// Contexte transmis par le navigateur pour les fichiers réservés à une session ouverte.
/// Jamais enregistré sur le disque. reqwest retire le cookie si le site redirige ailleurs.
#[derive(Clone, Default, Deserialize)]
pub struct Access {
    /// Le navigateur a déjà reconnu un fichier : une page web reçue à la place est un refus.
    #[serde(default)]
    pub file: bool,
    cookie: Option<String>,
    pub referer: Option<String>,
    user_agent: Option<String>,
    /// Les mêmes cookies avec leur domaine, pour les vidéos réservées aux personnes connectées.
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    /// Flux vus par le navigateur : utilisés si la page elle-même ne donne aucune vidéo.
    #[serde(default)]
    pub media: Vec<String>,
    pub title: Option<String>,
}

#[derive(Clone, Deserialize)]
pub struct Cookie {
    domain: String,
    path: String,
    secure: bool,
    name: String,
    value: String,
}

/// Format « cookies.txt » lu par yt-dlp.
pub fn cookies_txt(cookies: &[Cookie]) -> String {
    let mut text = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        let fields = [&c.domain, &c.path, &c.name, &c.value];
        // Un séparateur dans une valeur fausserait tout le fichier.
        if fields.iter().any(|f| f.contains(['\t', '\n', '\r'])) {
            continue;
        }
        let flag = |yes: bool| if yes { "TRUE" } else { "FALSE" };
        let line = [
            &c.domain, flag(c.domain.starts_with('.')), &c.path, flag(c.secure), "0", &c.name, &c.value,
        ];
        text.push_str(&line.join("\t"));
        text.push('\n');
    }
    text
}

impl Access {
    fn get(&self, client: &Client, url: &Url) -> RequestBuilder {
        let mut request = client.get(url.clone()).header(ACCEPT_ENCODING, "identity");
        for (name, value) in [(COOKIE, &self.cookie), (REFERER, &self.referer), (USER_AGENT, &self.user_agent)] {
            let value = value.as_deref().filter(|v| !v.is_empty());
            if let Some(Ok(value)) = value.map(|v| HeaderValue::from_bytes(v.as_bytes())) {
                request = request.header(name, value);
            }
        }
        request
    }
}

pub enum Probe {
    /// Un fichier à enregistrer tel quel ; la réponse est déjà ouverte.
    File(Response),
    /// Une page web ou un flux : à confier à yt-dlp.
    Page,
    Torrent(Vec<u8>),
}

#[derive(Serialize, Deserialize)]
struct Meta {
    name: String,
    /// ETag fort ou date de modification : garantit que la reprise vise le même fichier.
    validator: Option<String>,
    total: Option<u64>,
}

pub async fn probe(client: &Client, url: &Url, access: &Access) -> Result<Probe> {
    let ext = url_extension(url);
    let ext = ext.as_deref().unwrap_or("");
    if matches!(ext, "m3u8" | "mpd") {
        return Ok(Probe::Page);
    }
    // Beaucoup de sites vidéo refusent les clients inconnus : yt-dlp sait s'y présenter.
    let maybe_page = !access.file && !util::is_file_extension(ext) && ext != "torrent";
    let mut response = match access.get(client, url).send().await {
        Err(_) if maybe_page => return Ok(Probe::Page),
        response => response.context("Connexion impossible")?,
    };

    let status = response.status();
    if !status.is_success() {
        if maybe_page && !matches!(status, StatusCode::NOT_FOUND | StatusCode::GONE) {
            return Ok(Probe::Page);
        }
        bail!(http_error(status));
    }

    let mime = mime_of(response.headers());
    if mime == "application/x-bittorrent" || (ext == "torrent" && mime != "text/html") {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > MAX_TORRENT_SIZE {
                bail!("Fichier torrent trop volumineux");
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(Probe::Torrent(bytes));
    }

    let attachment = header(response.headers(), CONTENT_DISPOSITION.as_str())
        .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("attachment"));
    let html = matches!(mime.as_str(), "text/html" | "application/xhtml+xml");
    let playlist = mime.contains("mpegurl") || mime == "application/dash+xml";
    if playlist || (html && !attachment && !matches!(ext, "html" | "htm")) {
        return Ok(Probe::Page);
    }
    Ok(Probe::File(response))
}

/// Télécharge dans `ctx.work` puis déplace le résultat dans le dossier choisi.
/// `first` est la réponse déjà ouverte par `probe`, s'il y en a une.
pub async fn run(ctx: &Ctx, client: &Client, url: &Url, access: &Access, first: Option<Response>) -> Result<()> {
    let part = ctx.work.join("data.part");
    let meta_path = ctx.work.join("meta.json");
    let mut first = first;
    let mut failures = 0;

    let name = loop {
        let before = file_len(&part);
        match attempt(ctx, access.get(client, url), first.take(), &part, &meta_path).await {
            Ok(name) => break name,
            Err(Failure::Fatal(e)) => return Err(e),
            Err(Failure::Transient(e)) => {
                failures = if file_len(&part) > before { 1 } else { failures + 1 };
                if failures > MAX_RETRIES {
                    return Err(e);
                }
                ctx.update(|j| j.speed = 0);
                tokio::time::sleep(Duration::from_secs(1 << (failures - 1))).await;
            }
        }
    };
    let path = util::move_into(&part, &ctx.dest, &name)?;
    ctx.add_output(path);
    Ok(())
}

enum Failure {
    Transient(anyhow::Error),
    Fatal(anyhow::Error),
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Fatal(e.into())
    }
}

async fn attempt(
    ctx: &Ctx,
    mut request: RequestBuilder,
    first: Option<Response>,
    part: &Path,
    meta_path: &Path,
) -> Result<String, Failure> {
    let mut offset = 0;
    let mut response = match first {
        Some(response) => response,
        None => {
            let saved = read_meta(meta_path);
            if let Some(Meta { validator: Some(validator), total, name }) = &saved {
                offset = file_len(part);
                if offset > 0 && *total == Some(offset) {
                    return Ok(name.clone());
                }
                if offset > 0 {
                    let validator = HeaderValue::from_str(validator)
                        .map_err(|e| Failure::Fatal(e.into()))?;
                    request = request.header(RANGE, format!("bytes={offset}-")).header(IF_RANGE, validator);
                }
            }
            request
                .send()
                .await
                .map_err(|e| Failure::Transient(anyhow::Error::new(e).context("Connexion impossible")))?
        }
    };

    let status = response.status();
    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        // La partie locale ne correspond plus au fichier distant : repartir de zéro.
        let _ = std::fs::remove_file(part);
        let _ = std::fs::remove_file(meta_path);
        return Err(Failure::Transient(anyhow::anyhow!(http_error(status))));
    }
    if !status.is_success() {
        let error = anyhow::anyhow!(http_error(status));
        let transient = status.is_server_error() || matches!(status.as_u16(), 408 | 429);
        return Err(if transient { Failure::Transient(error) } else { Failure::Fatal(error) });
    }

    let resumed = status == StatusCode::PARTIAL_CONTENT
        && offset > 0
        && range_start(response.headers()) == Some(offset);
    if status == StatusCode::PARTIAL_CONTENT && !resumed {
        let _ = std::fs::remove_file(part);
        return Err(Failure::Transient(anyhow::anyhow!("Réponse de reprise invalide")));
    }
    if !resumed {
        offset = 0;
    }

    let total = response.content_length().map(|len| len + offset);
    let name = file_name(response.headers(), response.url());
    let meta = Meta { name: name.clone(), validator: validator(response.headers()), total };
    std::fs::write(meta_path, serde_json::to_vec(&meta).map_err(|e| Failure::Fatal(e.into()))?)?;

    let mut file: File = if resumed {
        OpenOptions::new().append(true).open(part)?
    } else {
        File::create(part)?
    };
    ctx.update(|j| {
        j.name = name.clone();
        j.status = Status::Downloading;
        j.downloaded = offset;
        j.total = total.unwrap_or(0);
    });

    let mut done = offset;
    let mut meter = Meter::new(done);
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(60), response.chunk())
            .await
            .map_err(|_| Failure::Transient(anyhow::anyhow!("Le serveur ne répond plus")))?
            .map_err(|e| Failure::Transient(anyhow::Error::new(e).context("Connexion interrompue")))?;
        let Some(chunk) = chunk else { break };
        file.write_all(&chunk)?;
        done += chunk.len() as u64;
        if let Some(speed) = meter.tick(done) {
            ctx.update(|j| {
                j.downloaded = done;
                j.speed = speed;
                j.eta = total.filter(|_| speed > 0).map(|t| t.saturating_sub(done) / speed);
            });
        }
    }
    if total.is_some_and(|t| t != done) {
        return Err(Failure::Transient(anyhow::anyhow!("Téléchargement incomplet")));
    }
    file.sync_all()?;
    ctx.update(|j| {
        j.downloaded = done;
        j.total = done;
    });
    Ok(name)
}

/// Vitesse lissée, recalculée au plus deux fois par seconde.
struct Meter {
    last: std::time::Instant,
    bytes: u64,
    speed: f64,
}

impl Meter {
    fn new(bytes: u64) -> Self {
        Self { last: std::time::Instant::now(), bytes, speed: 0.0 }
    }

    fn tick(&mut self, bytes: u64) -> Option<u64> {
        let elapsed = self.last.elapsed().as_secs_f64();
        if elapsed < 0.5 {
            return None;
        }
        let current = (bytes - self.bytes) as f64 / elapsed;
        self.speed = if self.speed == 0.0 { current } else { self.speed * 0.7 + current * 0.3 };
        self.last = std::time::Instant::now();
        self.bytes = bytes;
        Some(self.speed as u64)
    }
}

fn file_len(path: &Path) -> u64 {
    path.metadata().map_or(0, |m| m.len())
}

fn read_meta(path: &Path) -> Option<Meta> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
}

fn mime_of(headers: &HeaderMap) -> String {
    header(headers, CONTENT_TYPE.as_str())
        .and_then(|v| v.split(';').next().map(|m| m.trim().to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Seul un ETag fort (ou une date) est accepté par `If-Range`.
fn validator(headers: &HeaderMap) -> Option<String> {
    header(headers, ETAG.as_str())
        .filter(|tag| tag.starts_with('"'))
        .or_else(|| header(headers, LAST_MODIFIED.as_str()))
}

fn range_start(headers: &HeaderMap) -> Option<u64> {
    let value = header(headers, CONTENT_RANGE.as_str())?;
    value.strip_prefix("bytes ")?.split('-').next()?.trim().parse().ok()
}

fn url_file_name(url: &Url) -> Option<String> {
    let last = url.path_segments()?.rfind(|s| !s.is_empty())?;
    Some(percent_decode_str(last).decode_utf8_lossy().into_owned())
}

pub fn url_extension(url: &Url) -> Option<String> {
    let name = url_file_name(url)?;
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty()).then(|| ext.to_ascii_lowercase())
}

fn file_name(headers: &HeaderMap, url: &Url) -> String {
    let name = header(headers, CONTENT_DISPOSITION.as_str())
        .and_then(|v| disposition_name(&v))
        .or_else(|| url_file_name(url))
        .or_else(|| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    let name = util::sanitize(&name);
    let has_known_ext = name.rsplit_once('.').is_some_and(|(_, ext)| {
        (1..=5).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
    });
    let mime = mime_of(headers);
    match util::extension_for_mime(&mime) {
        // Page dynamique (« download.php ») : seul le type MIME est fiable.
        Some(ext) if ends_with_script(&name) && ext != "html" => {
            format!("{}.{ext}", &name[..name.rfind('.').unwrap_or(name.len())])
        }
        Some(ext) if !has_known_ext => format!("{name}.{ext}"),
        _ => name,
    }
}

fn ends_with_script(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".php", ".asp", ".aspx", ".jsp", ".cgi"].iter().any(|ext| lower.ends_with(ext))
}

/// Lit `filename*=` (RFC 5987) en priorité, puis `filename=`.
fn disposition_name(value: &str) -> Option<String> {
    let mut plain = None;
    for part in split_params(value) {
        let Some((key, raw)) = part.split_once('=') else { continue };
        let raw = raw.trim();
        match key.trim().to_ascii_lowercase().as_str() {
            "filename*" => {
                let mut pieces = raw.trim_matches('"').splitn(3, '\'');
                let charset = pieces.next()?.to_ascii_lowercase();
                if let (Some(_), Some(encoded)) = (pieces.next(), pieces.next()) {
                    let bytes: Vec<u8> = percent_decode_str(encoded).collect();
                    return Some(if charset == "iso-8859-1" {
                        bytes.iter().map(|&b| b as char).collect()
                    } else {
                        String::from_utf8_lossy(&bytes).into_owned()
                    });
                }
            }
            "filename" => {
                let text = match raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
                    Some(quoted) => quoted.replace("\\\"", "\"").replace("\\\\", "\\"),
                    None => raw.to_owned(),
                };
                plain = Some(percent_decode_str(&text).decode_utf8().map_or(text.clone(), Into::into));
            }
            _ => {}
        }
    }
    plain.filter(|name| !name.is_empty())
}

/// Découpe sur `;` en ignorant ceux placés entre guillemets.
fn split_params(value: &str) -> Vec<&str> {
    let (mut parts, mut start, mut quoted, mut escaped) = (Vec::new(), 0, false, false);
    for (i, c) in value.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ';' if !quoted => {
                parts.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&value[start..]);
    parts
}

fn http_error(status: StatusCode) -> String {
    match status.as_u16() {
        401 | 403 => "Accès refusé par le site".into(),
        404 | 410 => "Fichier introuvable (lien expiré ou incorrect)".into(),
        429 => "Trop de demandes : réessayez plus tard".into(),
        code => format!("Le serveur a répondu avec l'erreur {code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(headers: &[(&'static str, &str)], url: &str) -> String {
        let mut map = HeaderMap::new();
        for (key, value) in headers {
            map.insert(*key, HeaderValue::from_bytes(value.as_bytes()).unwrap());
        }
        file_name(&map, &Url::parse(url).unwrap())
    }

    #[test]
    fn cookies_keep_their_domain() {
        let cookies: Vec<Cookie> = serde_json::from_str(
            r#"[{"domain":".a.bf","path":"/","secure":true,"name":"s","value":"1"},
                {"domain":"a.bf","path":"/","secure":false,"name":"x","value":"faux\tchamp"}]"#,
        )
        .unwrap();
        assert_eq!(cookies_txt(&cookies), "# Netscape HTTP Cookie File\n.a.bf\tTRUE\t/\tTRUE\t0\ts\t1\n");
    }

    #[test]
    fn names_from_headers_and_urls() {
        let url = "https://exemple.bf/telecharger?id=4";
        assert_eq!(name(&[("content-disposition", "attachment; filename=\"a;b.pdf\"")], url), "a;b.pdf");
        assert_eq!(
            name(&[("content-disposition", "attachment; filename=x.doc; filename*=UTF-8''r%C3%A9sum%C3%A9.docx")], url),
            "résumé.docx"
        );
        assert_eq!(name(&[("content-disposition", "attachment; filename=\"../../x.sh\"")], url), "_.._x.sh");
        assert_eq!(name(&[("content-type", "application/pdf")], url), "telecharger.pdf");
        assert_eq!(name(&[], "https://exemple.bf/Mon%20rapport.docx"), "Mon rapport.docx");
        assert_eq!(name(&[("content-type", "application/pdf")], "https://exemple.bf/get.php"), "get.pdf");
        assert_eq!(name(&[("content-type", "application/pdf")], "https://arxiv.org/pdf/1706.03762"), "1706.03762.pdf");
    }

    #[test]
    fn weak_etags_are_not_used_for_resuming() {
        let mut map = HeaderMap::new();
        map.insert(ETAG, HeaderValue::from_static("W/\"abc\""));
        assert_eq!(validator(&map), None);
        map.insert(ETAG, HeaderValue::from_static("\"abc\""));
        assert_eq!(validator(&map).as_deref(), Some("\"abc\""));
    }
}
