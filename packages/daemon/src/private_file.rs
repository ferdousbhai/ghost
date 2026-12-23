//! Reads and atomic writes for the files ghostd keeps in a ghost home and its
//! own state: control files are capped at 1 MiB and decoded strictly on read,
//! and all writes go private (0600) through a temporary file and one rename.
use serde_json::Value;
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

const MAX_PRIVATE_FILE_BYTES: u64 = 1_048_576;

/// Make `dir` and its parents with owner-only permissions (0700).
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// Open `path` without following symlinks or blocking on FIFOs, verifying it is a regular file.
fn open_regular_nofollow(path: &Path) -> Result<Option<std::fs::File>, String> {
    let opened = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path);
    let file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let meta = file.metadata().map_err(|error| error.to_string())?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file.", path.display()));
    }
    Ok(Some(file))
}

/// The control file's text, or None when it does not exist; symlinks, non-regular files,
/// files past 1 MiB, or invalid UTF-8 are errors naming the file.
pub fn read_text(path: &Path) -> Result<Option<String>, String> {
    let Some(file) = open_regular_nofollow(path)? else { return Ok(None) };
    let mut bytes = Vec::new();
    file.take(MAX_PRIVATE_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_PRIVATE_FILE_BYTES {
        return Err(format!("{} exceeds the 1 MiB limit.", path.display()));
    }
    String::from_utf8(bytes).map(Some).map_err(|_| format!("{} is not valid UTF-8.", path.display()))
}

/// Read a daemon-owned state/audit file without the 1 MiB control-file cap, returning `Ok(None)` when absent.
/// Refuses symlinks and non-regular files without blocking.
pub fn read_state_text(path: &Path) -> Result<Option<String>, String> {
    let Some(mut file) = open_regular_nofollow(path)? else { return Ok(None) };
    let mut text = String::new();
    file.read_to_string(&mut text).map_err(|error| error.to_string())?;
    Ok(Some(text))
}

/// `value` as the files hold it: two-space indented JSON and a final newline.
fn pretty(value: &Value) -> String {
    format!("{}\n", serde_json::to_string_pretty(value).expect("a JSON value serializes"))
}

/// Replace `path` with `value` as pretty JSON, private (0600), through a
/// per-writer temporary file and one rename, so a reader never sees a torn
/// file and two concurrent writers never share a temporary name.
pub fn write_json_atomic(path: &Path, value: &Value) -> io::Result<()> {
    let rendered = pretty(value);
    if rendered.len() as u64 > MAX_PRIVATE_FILE_BYTES {
        return Err(io::Error::other(format!("{} would exceed the 1 MiB private-file limit.", path.display())));
    }
    write_text_atomic(path, &rendered)
}

/// Replace `path` with `text`, private (0600), through a temporary file and one rename.
pub fn write_text_atomic(path: &Path, text: &str) -> io::Result<()> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".{}.{}.tmp", std::process::id(), crate::random::uuid()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn control_files_enforce_one_mib_cap() {
        let dir = std::env::temp_dir().join(format!("ghost-private-file-{}", crate::random::uuid()));
        ensure_private_dir(&dir).unwrap();
        let big = json!({ "payload": "x".repeat(1_250_000) });

        let control = dir.join("config.json");
        assert!(write_json_atomic(&control, &big).is_err());

        write_text_atomic(&control, &"x".repeat(1_250_000)).unwrap();
        assert!(read_text(&control).is_err(), "control-file reader enforces 1 MiB cap");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_symlinks_directories_and_fifos_without_blocking() {
        let dir = std::env::temp_dir().join(format!("ghost-private-nofollow-{}", crate::random::uuid()));
        ensure_private_dir(&dir).unwrap();

        let real = dir.join("real.json");
        write_text_atomic(&real, "{\"ok\":true}\n").unwrap();
        assert_eq!(read_text(&real).unwrap().as_deref(), Some("{\"ok\":true}\n"));
        assert_eq!(read_state_text(&real).unwrap().as_deref(), Some("{\"ok\":true}\n"));

        // Symlink is refused by O_NOFOLLOW.
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_text(&link).is_err(), "read_text must refuse symlinks");
        assert!(read_state_text(&link).is_err(), "read_state_text must refuse symlinks");

        // Directory is refused as non-regular file.
        let subdir = dir.join("subdir");
        std::fs::create_dir(&subdir).unwrap();
        assert!(read_text(&subdir).unwrap_err().contains("not a regular file"));
        assert!(read_state_text(&subdir).unwrap_err().contains("not a regular file"));

        // FIFO opens non-blocking and is refused immediately as non-regular file.
        let fifo = dir.join("pipe");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: valid NUL-terminated path passed to POSIX `mkfifo`.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        assert!(read_text(&fifo).unwrap_err().contains("not a regular file"));
        assert!(read_state_text(&fifo).unwrap_err().contains("not a regular file"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
