//! Ghost's bar: the conversation with the ghost as a prompt near the bottom of the screen and the answer above it,
//! with no window. It is a client of ghostd's API, like the `ghost` CLI; it keeps no data of its own.
//! The look and the shared widgets are omui's; `style.css` holds only what is Ghost's own.
//!
//!   ghost-bar   summon the bar: started if it is not running, shown and given the keyboard if it is

mod api;
mod bar;
mod dictation;
mod md;

use omui::gtk::{gio, glib, prelude::*};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const APP_ID: &str = "io.github.ferdousbhai.Ghost";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Identity of the binary on disk: version plus its file's device, inode, and status-change time so
/// rebuilding or switching binaries within the same version still replaces an already-running bar.
fn executable_stamp(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => format!("{VERSION}:{}:{}:{}", meta.dev(), meta.ino(), meta.ctime()),
        Err(_) => VERSION.to_string(),
    }
}

fn current_stamp() -> String {
    std::env::current_exe().map_or_else(|_| VERSION.to_string(), |path| executable_stamp(&path))
}

/// The binary stamp of the bar that is running, when one is: the state of its `version` action, asked over the
/// session bus as GApplication exports it (`org.gtk.Actions`). A launch cannot ask through GApplication itself until
/// it has registered, and by then it can no longer ask to replace.
fn running_version() -> Option<String> {
    let bus = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE).ok()?;
    let path = format!("/{}", APP_ID.replace('.', "/"));
    let name = ("version",).to_variant();
    let flags = gio::DBusCallFlags::NO_AUTO_START;
    let reply_type = glib::VariantTy::new("((bgav))").ok();
    let described =
        bus.call_sync(Some(APP_ID), &path, "org.gtk.Actions", "Describe", Some(&name), reply_type, flags, 1000, gio::Cancellable::NONE).ok()?;
    // `((bgav))`: enabled, its parameter's type, and its state.
    let (_, _, state) =
        (described.n_children() > 0).then(|| described.child_value(0).get::<(bool, glib::variant::Signature, Vec<glib::Variant>)>()).flatten()?;
    state.first()?.str().map(str::to_string)
}

fn main() -> glib::ExitCode {
    if std::env::args().any(|arg| arg == "--version") {
        println!("{VERSION}");
        return glib::ExitCode::SUCCESS;
    }
    // One bar: a second launch shows the first, unless the first is another version or build (upgraded or rebuilt
    // under it): that one ends, and this launch is the bar.
    let stamp = current_stamp();
    let app = omui::application(APP_ID, APP_ID, "Ghost", include_str!("style.css"), bar::Bar::build);
    let mut flags = gio::ApplicationFlags::ALLOW_REPLACEMENT;
    if running_version().is_some_and(|running| running != stamp) {
        flags |= gio::ApplicationFlags::REPLACE;
    }
    app.set_flags(flags);
    app.add_action(&gio::SimpleAction::new_stateful("version", None, &stamp.to_variant()));
    app.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_stamp_is_stable_for_one_file_and_differs_across_binaries() {
        let dir = std::env::temp_dir().join(format!("ghost-bar-stamp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, b"one").unwrap();
        std::fs::write(&b, b"two").unwrap();
        let s1 = executable_stamp(&a);
        let s2 = executable_stamp(&a);
        let s3 = executable_stamp(&b);
        assert_eq!(s1, s2);
        assert_ne!(s1, s3);
        assert_ne!(s1, VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
