mod bridge;
mod direct;
mod engine;
mod torrent;
mod util;
mod video;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use engine::{Engine, Job, Kind, Status};
use video::Format;

slint::include_modules!();

fn main() -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("Dossier personnel introuvable")?);
    let data = home.join("Library/Application Support/File Downloader");
    if bridge::launched_by_browser() {
        return bridge::relay(&data);
    }
    let engine = Rc::new(Engine::new(&data, home.join("Downloads"))?);

    let window = AppWindow::new()?;
    let rows = Rc::new(VecModel::<JobRow>::default());
    window.set_jobs(ModelRc::from(rows.clone()));
    window.set_missing_tools(video::missing_tools().join(", ").into());
    window.set_folder(short_path(&engine.dest(), &home).into());
    refresh(&engine, &window, &rows);
    connect(&window, &engine, &home);
    let show = {
        let window = window.as_weak();
        move || {
            // Sans fenêtre à rétablir, l'application est en train de se fermer.
            let _ = window.upgrade_in_event_loop(|window| window.window().set_minimized(false));
            let _ = bridge::open_app();
        }
    };
    if let Err(e) = bridge::listen(&engine, &data, show).and_then(|()| bridge::register(&home)) {
        window.set_message(format!("Extension de navigateur indisponible : {e}").into());
    }

    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_millis(250), {
        let (engine, window) = (engine.clone(), window.as_weak());
        move || {
            let Some(window) = window.upgrade() else { return };
            refresh(&engine, &window, &rows);
            if let Err(e) = engine.save_if_changed() {
                window.set_message(format!("Liste non enregistrée : {e}").into());
            }
        }
    });

    window.run()?;
    timer.stop();
    engine.shutdown()
}

fn connect(window: &AppWindow, engine: &Rc<Engine>, home: &Path) {
    window.on_add({
        let (engine, window) = (engine.clone(), window.as_weak());
        move || {
            let Some(window) = window.upgrade() else { return };
            match engine.add(&window.get_link(), selected_format(&window)) {
                Ok(_) => {
                    window.set_link("".into());
                    window.set_message("".into());
                }
                Err(e) => window.set_message(e.to_string().into()),
            }
        }
    });

    window.on_pick_torrent({
        let (engine, window) = (engine.clone(), window.as_weak());
        move || {
            let (engine, window) = (engine.clone(), window.clone());
            let dialog = rfd::AsyncFileDialog::new().add_filter("Torrent", &["torrent"]).pick_files();
            spawn(async move {
                for file in dialog.await.unwrap_or_default() {
                    let result = engine.add(&file.path().to_string_lossy(), Format::Video(None));
                    if let (Err(e), Some(window)) = (result, window.upgrade()) {
                        window.set_message(e.to_string().into());
                    }
                }
            });
        }
    });

    window.on_pick_folder({
        let (engine, window, home) = (engine.clone(), window.as_weak(), home.to_owned());
        move || {
            let (engine, window, home) = (engine.clone(), window.clone(), home.clone());
            let dialog = rfd::AsyncFileDialog::new().set_directory(engine.dest()).pick_folder();
            spawn(async move {
                if let (Some(folder), Some(window)) = (dialog.await, window.upgrade()) {
                    window.set_folder(short_path(folder.path(), &home).into());
                    engine.set_dest(folder.path().to_owned());
                }
            });
        }
    });

    window.on_pause({
        let engine = engine.clone();
        move |id| engine.pause(id as u64)
    });
    window.on_resume({
        let engine = engine.clone();
        move |id| engine.start(id as u64)
    });
    window.on_remove({
        let engine = engine.clone();
        move |id| engine.remove(id as u64)
    });
    window.on_refresh({
        let engine = engine.clone();
        move || engine.refresh()
    });
    window.on_open(opener(window, engine, &[]));
    window.on_reveal(opener(window, engine, &["-R"]));
}

fn selected_format(window: &AppWindow) -> Format {
    if window.get_mp3() {
        return Format::Mp3;
    }
    Format::Video(match window.get_quality() {
        1 => Some(1080),
        2 => Some(720),
        3 => Some(480),
        4 => Some(360),
        _ => None,
    })
}

/// Ouvre le premier fichier du téléchargement, ou le montre dans le Finder (`-R`).
fn opener(window: &AppWindow, engine: &Rc<Engine>, args: &'static [&'static str]) -> impl Fn(i32) + 'static {
    let (engine, window) = (engine.clone(), window.as_weak());
    move |id| {
        let job = engine.jobs().into_iter().find(|j| j.id == id as u64);
        let Some(path) = job.and_then(|j| j.outputs.into_iter().next()) else { return };
        let opened = path.exists()
            && Command::new("/usr/bin/open").args(args).arg(&path).status().is_ok_and(|s| s.success());
        if let (false, Some(window)) = (opened, window.upgrade()) {
            window.set_message(format!("Impossible d'ouvrir {}", path.display()).into());
        }
    }
}

fn spawn(future: impl Future<Output = ()> + 'static) {
    // N'échoue que si la boucle d'événements est arrêtée : il n'y a alors plus rien à faire.
    let _ = slint::spawn_local(future);
}

/// Ne touche que les lignes modifiées, pour garder la position de défilement.
fn refresh(engine: &Engine, window: &AppWindow, rows: &VecModel<JobRow>) {
    let new: Vec<JobRow> = engine.jobs().iter().map(row).collect();
    window.set_done_count(new.iter().filter(|r| r.state == JobState::Done).count() as i32);
    let same_jobs = rows.row_count() == new.len() && rows.iter().zip(&new).all(|(a, b)| a.id == b.id);
    if !same_jobs {
        rows.set_vec(new);
        return;
    }
    for (i, new) in new.into_iter().enumerate() {
        if rows.row_data(i).as_ref() != Some(&new) {
            rows.set_row_data(i, new);
        }
    }
}

fn row(job: &Job) -> JobRow {
    let known = job.total > 0;
    JobRow {
        id: job.id as i32,
        badge: badge(job).into(),
        name: job.name.as_str().into(),
        detail: detail(job).into(),
        progress: if known { (job.downloaded as f64 / job.total as f64) as f32 } else { 0.0 },
        unknown_size: job.status == Status::Converting || (!known && job.status != Status::Paused),
        state: match job.status {
            Status::Paused => JobState::Paused,
            Status::Done => JobState::Done,
            Status::Failed => JobState::Failed,
            _ => JobState::Active,
        },
    }
}

fn badge(job: &Job) -> String {
    if job.kind == Some(Kind::Torrent) {
        return "TORR.".into();
    }
    let name = job.outputs.first().map_or(Path::new(&job.name), PathBuf::as_path);
    match (name.extension().and_then(|e| e.to_str()), job.format) {
        (Some(ext), _) if util::is_file_extension(ext) => ext.to_uppercase(),
        (_, Format::Mp3) => "MP3".into(),
        _ if job.kind == Some(Kind::Media) => "VIDÉO".into(),
        _ => "WEB".into(),
    }
}

fn detail(job: &Job) -> String {
    let size = || match (job.downloaded, job.total) {
        (done, 0) => util::format_bytes(done),
        (done, total) => format!("{} sur {}", util::format_bytes(done), util::format_bytes(total)),
    };
    match job.status {
        Status::Queued => "En attente".into(),
        Status::Preparing if job.kind == Some(Kind::Torrent) => "Recherche de sources…".into(),
        Status::Preparing => "Analyse du lien…".into(),
        Status::Converting => "Conversion…".into(),
        Status::Paused if job.downloaded == 0 => "En pause".into(),
        Status::Paused => format!("En pause · {}", size()),
        Status::Failed => job.error.clone().unwrap_or_else(|| "Échec".into()),
        Status::Done => {
            let count = if job.outputs.len() > 1 { format!("{} fichiers · ", job.outputs.len()) } else { String::new() };
            let bytes = if job.outputs.len() == 1 { on_disk(job) } else { job.total };
            format!("Terminé · {count}{}", util::format_bytes(bytes))
        }
        Status::Downloading => {
            let mut parts = vec![size()];
            if job.speed > 0 {
                parts.push(format!("{}/s", util::format_bytes(job.speed)));
            }
            if let Some(eta) = job.eta {
                parts.push(format!("reste {}", util::format_eta(eta)));
            }
            if let Some(peers) = job.peers {
                parts.push(format!("{peers} source{}", if peers > 1 { "s" } else { "" }));
            }
            parts.join(" · ")
        }
    }
}

/// Taille réelle : un MP3 converti ne pèse pas ce qui a été téléchargé.
fn on_disk(job: &Job) -> u64 {
    match job.outputs[0].metadata() {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => job.total,
    }
}

fn short_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}
