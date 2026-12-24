//! Recoverable deletion: `gio trash` on Linux (freedesktop Trash, rename-only)
//! and macOS built-in `trash -s` (Finder Trash). Where it cannot, it refuses
//! and nothing is removed.
use crate::env::Env;
use crate::error::{GhostError, Result};
use crate::process::{CommandFailure, run_command};
use std::path::Path;
use std::time::Duration;

/// A rename is quick; this only bounds a trash command that hangs.
const TRASH_TIMEOUT: Duration = Duration::from_secs(60);

pub fn trash_path(path: &Path, env: &Env) -> Result<()> {
    let shown = path.to_string_lossy();
    #[cfg(target_os = "macos")]
    let (tool, target_arg): (&str, std::borrow::Cow<'_, str>) =
        ("trash", if shown.starts_with('-') { std::borrow::Cow::Owned(format!("./{shown}")) } else { std::borrow::Cow::Borrowed(shown.as_ref()) });
    #[cfg(target_os = "macos")]
    let args: [&str; 2] = ["-s", &target_arg];

    #[cfg(not(target_os = "macos"))]
    let tool = "gio";
    #[cfg(not(target_os = "macos"))]
    let args: [&str; 3] = ["trash", "--", &shown];

    let reason = match run_command(tool, &args, env, TRASH_TIMEOUT) {
        Ok(result) if result.code == 0 => return Ok(()),
        Ok(result) => match result.stderr.trim().rsplit('\n').next() {
            Some(line) if !line.is_empty() => line.to_string(),
            _ => format!("Command failed: {tool} {} {shown}", args[0]),
        },
        Err(CommandFailure::Missing) => format!("{tool} is not installed."),
        Err(CommandFailure::Other(message)) => message,
    };
    Err(GhostError::new("trash_failed", format!("Could not move {shown} to Trash; nothing was deleted. {reason}"), 500))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A scratch root, and an environment whose home trash is inside it.
    fn scratch() -> (PathBuf, Env) {
        let root = std::env::temp_dir().join(format!("ghostd-trash-{}", crate::random::uuid()));
        std::fs::create_dir_all(&root).unwrap();
        let env = Env::from([
            ("PATH".to_string(), std::env::var("PATH").unwrap_or_default()),
            ("HOME".to_string(), root.display().to_string()),
            ("XDG_DATA_HOME".to_string(), root.join("data").display().to_string()),
        ]);
        (root, env)
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn moves_a_directory_into_the_freedesktop_trash_with_a_restorable_trashinfo_suffixing_a_second_copy() {
        let (root, env) = scratch();
        if crate::env::which("gio", &env).is_none() {
            eprintln!("skipped: gio is not installed");
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        for _ in 0..2 {
            std::fs::create_dir(root.join("casper")).unwrap();
            std::fs::write(root.join("casper/keepsake.md"), "remember this\n").unwrap();
            trash_path(&root.join("casper"), &env).unwrap();
            assert!(!root.join("casper").exists());
        }
        let trash = root.join("data/Trash");
        assert_eq!(std::fs::read_to_string(trash.join("files/casper/keepsake.md")).unwrap(), "remember this\n");
        assert!(trash.join("files/casper.2").exists());
        let info = std::fs::read_to_string(trash.join("info/casper.trashinfo")).unwrap();
        assert!(info.contains(&format!("Path={}\n", root.join("casper").display())), "{info}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn invokes_macos_trash_with_stop_on_error() {
        use std::os::unix::fs::PermissionsExt;
        let (root, mut env) = scratch();
        let bin = root.join("bin");
        let log = root.join("trash.log");
        std::fs::create_dir_all(&bin).unwrap();
        let stub = bin.join("trash");
        std::fs::write(&stub, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", log.display())).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        env.insert("PATH".to_string(), format!("{}:/usr/bin:/bin", bin.display()));
        let target = root.join("casper");
        trash_path(&target, &env).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), format!("-s\n{}\n", target.display()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn says_nothing_was_deleted_when_gio_cannot_trash_the_path() {
        let (root, env) = scratch();
        let refusal = trash_path(&root.join("missing"), &env).unwrap_err();
        assert_eq!((refusal.code.as_str(), refusal.status), ("trash_failed", 500));
        assert!(refusal.message.starts_with(&format!("Could not move {} to Trash; nothing was deleted. ", root.join("missing").display())));
        // Without the trash binary at all, the refusal is the same and says why.
        let bare = Env::from([("PATH".to_string(), root.display().to_string())]);
        let refusal = trash_path(&root.join("missing"), &bare).unwrap_err();
        assert_eq!(refusal.code, "trash_failed");
        #[cfg(target_os = "macos")]
        assert!(refusal.message.ends_with("nothing was deleted. trash is not installed."), "{}", refusal.message);
        #[cfg(not(target_os = "macos"))]
        assert!(refusal.message.ends_with("nothing was deleted. gio is not installed."), "{}", refusal.message);
        std::fs::remove_dir_all(root).unwrap();
    }
}
