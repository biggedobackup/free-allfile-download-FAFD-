//! Torrents : lien magnet, fichier .torrent local ou distant.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Session, TorrentStatsState};

use crate::engine::{Ctx, Status};
use crate::util;

pub const SAVED: &str = "source.torrent";

/// `magnet` n'est utile que si le fichier .torrent n'est pas encore dans `ctx.work`.
pub async fn run(ctx: &Ctx, session: &Arc<Session>, magnet: Option<&str>) -> Result<()> {
    let saved = ctx.work.join(SAVED);
    let mut peers = Vec::new();
    let bytes = match (std::fs::read(&saved), magnet) {
        (Ok(bytes), _) => bytes,
        (Err(_), Some(magnet)) => {
            // Bloque jusqu'à ce qu'un pair fournisse la description du torrent.
            let listing = tokio::select! {
                listing = list(session, AddTorrent::from_url(magnet)) => listing?,
                () = ctx.cancel.cancelled() => bail!("Interrompu"),
            };
            peers = listing.seen_peers;
            std::fs::write(&saved, &listing.torrent_bytes)?;
            listing.torrent_bytes.to_vec()
        }
        (Err(e), None) => return Err(e).context("Fichier torrent illisible"),
    };

    let listing = list(session, AddTorrent::from_bytes(bytes.clone())).await?;
    let name = listing.info.name().map(|n| n.into_owned()).filter(|n| !n.is_empty());
    let name = util::sanitize(name.as_deref().unwrap_or("torrent"));
    let single = listing.info.iter_file_lengths().count() == 1;
    ctx.update(|j| {
        j.name = name.clone();
        j.total = listing.info.iter_file_lengths().sum();
    });

    let content = ctx.work.join("content");
    let options = AddTorrentOptions {
        output_folder: Some(content.to_string_lossy().into_owned()),
        // Sans risque : `content` n'appartient qu'à ce téléchargement. Requis pour reprendre.
        overwrite: true,
        initial_peers: (!peers.is_empty()).then_some(peers),
        ..Default::default()
    };
    let (id, handle) = match session.add_torrent(AddTorrent::from_bytes(bytes), Some(options)).await? {
        AddTorrentResponse::Added(id, handle) => (id, handle),
        AddTorrentResponse::AlreadyManaged(..) => bail!("Ce torrent est déjà en cours de téléchargement"),
        AddTorrentResponse::ListOnly(_) => bail!("Réponse inattendue du moteur torrent"),
    };

    let result = tokio::select! {
        result = watch(ctx, &handle) => result,
        () = ctx.cancel.cancelled() => Err(anyhow::anyhow!("Interrompu")),
    };
    drop(handle);
    // Retire le torrent de la session (fin du partage) sans toucher aux fichiers.
    session.delete(id.into(), false).await?;
    result?;

    let path = if single {
        let file = only_file(&content)?;
        let file_name = file.file_name().map_or(name, |n| n.to_string_lossy().into_owned());
        util::move_into(&file, &ctx.dest, &file_name)?
    } else {
        util::move_into(&content, &ctx.dest, &name)?
    };
    ctx.add_output(path);
    Ok(())
}

async fn list(session: &Arc<Session>, add: AddTorrent<'_>) -> Result<librqbit::ListOnlyResponse> {
    let options = AddTorrentOptions { list_only: true, ..Default::default() };
    match session.add_torrent(add, Some(options)).await.context("Torrent invalide ou introuvable")? {
        AddTorrentResponse::ListOnly(listing) => Ok(listing),
        _ => bail!("Réponse inattendue du moteur torrent"),
    }
}

async fn watch(ctx: &Ctx, handle: &librqbit::ManagedTorrent) -> Result<()> {
    loop {
        let stats = handle.stats();
        if let TorrentStatsState::Error = stats.state {
            bail!(stats.error.unwrap_or_else(|| "Erreur du moteur torrent".into()));
        }
        let live = stats.live.as_ref();
        ctx.update(|j| {
            j.status = if live.is_some() { Status::Downloading } else { Status::Preparing };
            j.downloaded = stats.progress_bytes;
            j.total = stats.total_bytes;
            j.speed = live.map_or(0, |l| l.download_speed.as_bytes());
            j.eta = (j.speed > 0).then(|| j.total.saturating_sub(j.downloaded) / j.speed);
            j.peers = live.map(|l| l.snapshot.peer_stats.live);
        });
        if stats.finished {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Descend jusqu'au fichier unique d'un torrent à un seul fichier.
fn only_file(dir: &Path) -> Result<std::path::PathBuf> {
    let entry = std::fs::read_dir(dir)?.next().context("Le torrent n'a produit aucun fichier")??;
    let path = entry.path();
    if path.is_dir() { only_file(&path) } else { Ok(path) }
}
