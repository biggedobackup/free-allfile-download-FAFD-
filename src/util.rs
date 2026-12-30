use std::io;
use std::path::{Path, PathBuf};

/// Extensions servies telles quelles : jamais confiées à l'extracteur vidéo.
const FILE_EXTENSIONS: &[&str] = &[
    "7z", "aac", "apk", "avi", "bmp", "bz2", "csv", "deb", "dmg", "doc", "docx", "epub", "exe",
    "flac", "flv", "gif", "gz", "iso", "jpeg", "jpg", "json", "m4a", "m4v", "mkv", "mov", "mp3",
    "mp4", "mpeg", "mpg", "msi", "odp", "ods", "odt", "ogg", "opus", "pdf", "pkg", "png", "ppt",
    "pptx", "rar", "rtf", "srt", "svg", "tar", "tgz", "tif", "tiff", "txt", "wav", "webm", "webp",
    "wma", "wmv", "xls", "xlsx", "xml", "xz", "zip",
];

pub fn is_file_extension(ext: &str) -> bool {
    FILE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
}

pub fn extension_for_mime(mime: &str) -> Option<&'static str> {
    Some(match mime {
        "application/pdf" => "pdf",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/vnd.oasis.opendocument.text" => "odt",
        "application/rtf" | "text/rtf" => "rtf",
        "application/epub+zip" => "epub",
        "application/zip" | "application/x-zip-compressed" => "zip",
        "application/x-7z-compressed" => "7z",
        "application/vnd.rar" | "application/x-rar-compressed" => "rar",
        "application/gzip" => "gz",
        "application/x-apple-diskimage" => "dmg",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "text/plain" => "txt",
        "text/csv" => "csv",
        "text/html" => "html",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/ogg" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/flac" => "flac",
        "video/mp4" => "mp4",
        "video/x-msvideo" | "video/avi" => "avi",
        "video/x-matroska" => "mkv",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        _ => return None,
    })
}

/// Rend un nom venu du réseau utilisable comme simple nom de fichier.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || matches!(c, '/' | '\\' | ':') { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim();
    if cleaned.is_empty() {
        return "fichier".into();
    }
    shorten(cleaned, 200)
}

/// Limite la longueur en octets en gardant l'extension.
pub fn shorten(name: &str, max: usize) -> String {
    if name.len() <= max {
        return name.into();
    }
    let ext = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 12 => &name[i..],
        _ => "",
    };
    let mut end = max - ext.len();
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", name[..end].trim_end())
}

fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    }
}

/// Déplace `from` dans `dir` sans jamais écraser un élément existant.
pub fn move_into(from: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let name = sanitize(name);
    let (stem, ext) = if from.is_dir() { (name.as_str(), "") } else { split_name(&name) };
    for n in 0..10_000 {
        let target = match n {
            0 => dir.join(&name),
            n => dir.join(format!("{stem} ({n}){ext}")),
        };
        match rename_exclusive(from, &target) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
            Ok(()) => return Ok(target),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Renommage atomique qui échoue si la cible existe ; repli pour les volumes
/// (exFAT, réseau) qui ne gèrent pas `RENAME_EXCL`.
fn rename_exclusive(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let from_c = CString::new(from.as_os_str().as_bytes())?;
    let to_c = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: les deux pointeurs viennent de CString valides pendant l'appel.
    if unsafe { libc::renamex_np(from_c.as_ptr(), to_c.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOTSUP) {
        return Err(error);
    }
    if to.symlink_metadata().is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["octets", "Ko", "Mo", "Go", "To"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 999.5 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit < 2 || value >= 99.95 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit]).replace('.', ",")
    }
}

pub fn format_eta(seconds: u64) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min {:02} s", seconds / 60, seconds % 60),
        _ => format!("{} h {:02} min", seconds / 3600, seconds % 3600 / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe() {
        assert_eq!(sanitize("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize("  .caché.pdf "), "caché.pdf");
        assert_eq!(sanitize("..."), "fichier");
        assert_eq!(sanitize("a\n:b.txt"), "a__b.txt");
        let long = sanitize(&format!("{}.docx", "é".repeat(300)));
        assert!(long.len() <= 200 && long.ends_with(".docx"));
    }

    #[test]
    fn moving_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("fd-move-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for content in ["un", "deux", "trois"] {
            let source = dir.join("source");
            std::fs::write(&source, content).unwrap();
            move_into(&source, &dir, "rapport.pdf").unwrap();
        }
        let read = |n: &str| std::fs::read_to_string(dir.join(n)).unwrap();
        assert_eq!(read("rapport.pdf"), "un");
        assert_eq!(read("rapport (1).pdf"), "deux");
        assert_eq!(read("rapport (2).pdf"), "trois");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sizes_and_durations() {
        assert_eq!(format_bytes(512), "512 octets");
        assert_eq!(format_bytes(45_230_000), "45,2 Mo");
        assert_eq!(format_bytes(999_999_999), "1,0 Go");
        assert_eq!(format_eta(75), "1 min 15 s");
        assert_eq!(format_eta(7380), "2 h 03 min");
    }
}
