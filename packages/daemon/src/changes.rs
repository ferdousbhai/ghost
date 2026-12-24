//! What the ghost changed in the owner's Markdown documents, its notes among
//! them: after each command, every
//! `.md` file under the watched directories that was written, created or
//! deleted, with the lines added and removed. The ghost writes with its shell,
//! so nothing says which files a command touched: the directories are looked
//! at before a pass and after each of its commands.
use std::collections::{HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::ffi::{CStr, CString};
use std::io::Read;
#[cfg(target_os = "linux")]
use std::os::fd::RawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A file past this is watched for having changed, but its lines are not kept to compare.
const MAX_FILE: u64 = 512 * 1024;
/// Total cached file text bytes held in RAM across all watched `.md` files.
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
/// As many files as are watched under one directory, total entries visited, and max depth.
const MAX_FILES: usize = 20_000;
const MAX_SCANNED: usize = 50_000;
const MAX_DEPTH: usize = 8;
/// As many changed lines as one change shows; the rest are counted.
const MAX_SHOWN: usize = 60;
/// Two texts are compared line by line up to this many pairs of lines; past it a change is all of one and then all of the other.
const MAX_COMPARED: usize = 4_000_000;

/// A file as it was last seen: its inode, timestamps, length, and text when kept.
struct Seen {
    ino: u64,
    written: Option<SystemTime>,
    changed: (i64, i64),
    length: u64,
    text: Option<String>,
}

/// One document the ghost changed.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub path: PathBuf,
    /// The file as the owner would name it: under its watched directory's own name.
    pub name: String,
    pub added: usize,
    pub removed: usize,
    /// The change as the reply shows it, in Markdown: the document, linked so a click opens it, the counts, and the lines.
    pub text: String,
}

#[cfg(target_os = "linux")]
const WATCH_MASK: u32 = libc::IN_CLOSE_WRITE
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_MOVED_TO
    | libc::IN_MOVED_FROM
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

/// Without kernel watch notifications (macOS or Linux ENOSPC fallback), re-read files modified within
/// this window so rapid back-to-back same-length in-place writes are never missed as racy-clean.
const RACY_CLEAN_WINDOW: Duration = Duration::from_secs(2);

/// The directories watched, each under the name its files are shown by.
pub struct Watch {
    roots: Vec<(PathBuf, String)>,
    seen: HashMap<PathBuf, Seen>,
    cached_bytes: usize,
    #[cfg(target_os = "linux")]
    inotify_fd: Option<RawFd>,
    #[cfg(target_os = "linux")]
    wd_to_dir: HashMap<i32, (PathBuf, usize, usize)>,
    #[cfg(target_os = "linux")]
    dir_to_wd: HashMap<PathBuf, i32>,
    watching: bool,
    missing_roots: bool,
}

#[cfg(target_os = "linux")]
impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(fd) = self.inotify_fd.take() {
            // SAFETY: `fd` was returned by `inotify_init1` and is owned solely by `Watch`.
            unsafe { libc::close(fd) };
        }
    }
}

fn scan_subtree(root: &Path, start_depth: usize) -> (Vec<(PathBuf, usize)>, Vec<PathBuf>) {
    let mut dirs = Vec::new();
    let mut found = Vec::new();
    if !root.is_dir() {
        return (dirs, found);
    }
    let mut pending = vec![(root.to_path_buf(), start_depth)];
    let mut scanned = 0usize;
    while let Some((dir, depth)) = pending.pop() {
        dirs.push((dir.clone(), depth));
        let Ok(listing) = std::fs::read_dir(&dir) else { continue };
        for entry in listing.flatten() {
            if scanned >= MAX_SCANNED || found.len() >= MAX_FILES {
                return (dirs, found);
            }
            scanned += 1;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            // A hidden entry is some program's own, not a document.
            if name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() && depth < MAX_DEPTH {
                pending.push((entry.path(), depth + 1));
            } else if kind.is_file() && name.ends_with(".md") {
                found.push(entry.path());
            }
        }
    }
    (dirs, found)
}

fn read_with_meta(path: &Path, meta: &std::fs::Metadata, read_text: bool) -> Option<Seen> {
    let mut text = None;
    if read_text && meta.len() <= MAX_FILE {
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        std::fs::File::open(path).ok()?.take(MAX_FILE).read_to_end(&mut bytes).ok()?;
        text = String::from_utf8(bytes).ok();
    }
    Some(Seen { ino: meta.ino(), written: meta.modified().ok(), changed: (meta.ctime(), meta.ctime_nsec()), length: meta.len(), text })
}

/// The lines of `before` that are not in `after`, and of `after` that are not in `before`, in the order they stand:
/// `-` and `+`, with a blank entry between two changes that are apart.
fn lines(before: &str, after: &str) -> Vec<(char, String)> {
    let (old, new): (Vec<&str>, Vec<&str>) = (before.lines().collect(), after.lines().collect());
    let start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let end = old[start..].iter().rev().zip(new[start..].iter().rev()).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[start..old.len() - end], &new[start..new.len() - end]);
    let mut out = Vec::new();
    if old.is_empty() || new.is_empty() || old.len().saturating_mul(new.len()) > MAX_COMPARED {
        out.extend(old.iter().map(|line| ('-', line.to_string())));
        out.extend(new.iter().map(|line| ('+', line.to_string())));
        return out;
    }
    // The longest run of lines the two share, from the end of each: what is not on it was removed or added.
    let width = new.len() + 1;
    let mut shared = vec![0u32; (old.len() + 1) * width];
    for a in (0..old.len()).rev() {
        for b in (0..new.len()).rev() {
            shared[a * width + b] =
                if old[a] == new[b] { shared[(a + 1) * width + b + 1] + 1 } else { shared[(a + 1) * width + b].max(shared[a * width + b + 1]) };
        }
    }
    let (mut a, mut b, mut kept) = (0, 0, false);
    while a < old.len() || b < new.len() {
        if a < old.len() && b < new.len() && old[a] == new[b] {
            (a, b, kept) = (a + 1, b + 1, true);
            continue;
        }
        if std::mem::take(&mut kept) && !out.is_empty() {
            out.push((' ', String::new()));
        }
        if b < new.len() && (a == old.len() || shared[a * width + b + 1] > shared[(a + 1) * width + b]) {
            out.push(('+', new[b].to_string()));
            b += 1;
        } else {
            out.push(('-', old[a].to_string()));
            a += 1;
        }
    }
    out
}

/// A path as a `file://` address a Markdown link can hold.
fn address(path: &Path) -> String {
    let mut address = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => address.push(byte as char),
            _ => address.push_str(&format!("%{byte:02X}")),
        }
    }
    address
}

/// The change as Markdown: the document's name, a link to it unless it is gone, how many lines, and the lines in a `diff` block.
fn shown(path: &Path, name: &str, before: Option<&str>, after: Option<&str>) -> Change {
    let changed = lines(before.unwrap_or_default(), after.unwrap_or_default());
    let added = changed.iter().filter(|(sign, _)| *sign == '+').count();
    let removed = changed.iter().filter(|(sign, _)| *sign == '-').count();
    // A name is plain text inside the link.
    let label: String =
        name.chars().map(|character| if character.is_control() || matches!(character, '[' | ']' | '\\' | '*') { '_' } else { character }).collect();
    let head = match (before, after) {
        (_, None) => format!("**{label}** deleted, −{removed}"),
        (None, Some(_)) => format!("[{label}]({}) new, +{added}", address(path)),
        _ => format!("[{label}]({}) +{added} −{removed}", address(path)),
    };
    let mut body: Vec<String> = changed
        .iter()
        .take(MAX_SHOWN)
        .map(|(sign, line)| match sign {
            ' ' => "⋯".to_string(),
            _ => format!("{sign}{line}"),
        })
        .collect();
    if changed.len() > MAX_SHOWN {
        body.push(format!("⋯ {} more lines", changed.iter().skip(MAX_SHOWN).filter(|(sign, _)| *sign != ' ').count()));
    }
    let body = body.join("\n");
    // A fence longer than any run of backticks in the lines, so a document's own code blocks stay inside it.
    let longest = body.split(|character| character != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let text = if body.is_empty() { head } else { format!("{head}\n{fence}diff\n{body}\n{fence}") };
    Change { path: path.to_path_buf(), name: name.to_string(), added, removed, text }
}

impl Watch {
    /// Watch `roots`, each a directory and the name its files are shown under, as they stand now.
    pub fn new(roots: Vec<(PathBuf, String)>) -> Self {
        let mut watch = Self {
            roots,
            seen: HashMap::new(),
            cached_bytes: 0,
            #[cfg(target_os = "linux")]
            inotify_fd: None,
            #[cfg(target_os = "linux")]
            wd_to_dir: HashMap::new(),
            #[cfg(target_os = "linux")]
            dir_to_wd: HashMap::new(),
            watching: false,
            missing_roots: false,
        };
        watch.reset_inotify();
        watch.refresh_full(false);
        watch
    }

    #[cfg(target_os = "linux")]
    fn reset_inotify(&mut self) {
        if let Some(fd) = self.inotify_fd.take() {
            // SAFETY: owned inotify fd.
            unsafe { libc::close(fd) };
        }
        self.wd_to_dir.clear();
        self.dir_to_wd.clear();
        // SAFETY: creating a non-blocking close-on-exec inotify descriptor.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd >= 0 {
            self.inotify_fd = Some(fd);
            self.watching = true;
        } else {
            self.watching = false;
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn reset_inotify(&mut self) {
        self.watching = false;
    }

    #[cfg(target_os = "linux")]
    fn watch_dir(&mut self, dir: &Path, root_idx: usize, depth: usize) {
        if !self.watching || self.dir_to_wd.contains_key(dir) {
            return;
        }
        let Some(fd) = self.inotify_fd else {
            self.watching = false;
            return;
        };
        let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
            self.watching = false;
            return;
        };
        // SAFETY: `fd` is a live inotify fd and `cpath` is a valid NUL-terminated path.
        let wd = unsafe { libc::inotify_add_watch(fd, cpath.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            // Watch limit (ENOSPC) or permission error: degrade cleanly to full-tree scans.
            self.watching = false;
            return;
        }
        self.dir_to_wd.insert(dir.to_path_buf(), wd);
        self.wd_to_dir.insert(wd, (dir.to_path_buf(), root_idx, depth));
    }

    #[cfg(not(target_os = "linux"))]
    fn watch_dir(&mut self, _dir: &Path, _root_idx: usize, _depth: usize) {}

    /// Drain queued inotify events into a set of dirty `.md` paths, or `None` when a full scan is required.
    #[cfg(target_os = "linux")]
    fn drain_inotify(&mut self) -> Option<HashSet<PathBuf>> {
        if !self.watching {
            return None;
        }
        if self.missing_roots && self.roots.iter().any(|(root, _)| !self.dir_to_wd.contains_key(root) && root.is_dir()) {
            return None;
        }
        let fd = self.inotify_fd?;
        let mut dirty = HashSet::new();
        let mut new_dirs: Vec<(PathBuf, usize, usize)> = Vec::new();
        let mut buf = [0u8; 8192];
        let hdr_size = std::mem::size_of::<libc::inotify_event>();
        loop {
            // SAFETY: reading from non-blocking inotify fd into stack buffer.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock {
                    break;
                }
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return None;
            }
            if n == 0 {
                break;
            }
            let mut offset = 0usize;
            let len = n as usize;
            while offset + hdr_size <= len {
                // SAFETY: `buf[offset..]` contains a kernel-written `inotify_event` header.
                let ev: libc::inotify_event = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast()) };
                let name_start = offset + hdr_size;
                let name_end = (name_start + ev.len as usize).min(len);
                offset = name_end;

                if (ev.mask & (libc::IN_Q_OVERFLOW | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED)) != 0 {
                    return None;
                }
                let Some((dir, root_idx, depth)) = self.wd_to_dir.get(&ev.wd) else { continue };
                let name_bytes = &buf[name_start..name_end];
                let name = name_bytes
                    .iter()
                    .position(|&b| b == 0)
                    .and_then(|nul| CStr::from_bytes_with_nul(&name_bytes[..=nul]).ok().and_then(|s| s.to_str().ok()));
                let Some(name) = name.filter(|s| !s.is_empty() && !s.starts_with('.')) else { continue };
                let path = dir.join(name);
                if (ev.mask & libc::IN_ISDIR) != 0 {
                    if (ev.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM)) != 0 {
                        return None;
                    }
                    if (ev.mask & (libc::IN_CREATE | libc::IN_MOVED_TO)) != 0 && *depth < MAX_DEPTH {
                        new_dirs.push((path, *root_idx, *depth + 1));
                    }
                } else if name.ends_with(".md") {
                    dirty.insert(path);
                }
            }
        }
        for (subdir, root_idx, depth) in new_dirs {
            let (dirs, md_files) = scan_subtree(&subdir, depth);
            for (d, d_depth) in dirs {
                self.watch_dir(&d, root_idx, d_depth);
            }
            dirty.extend(md_files);
        }
        if !self.watching {
            return None;
        }
        Some(dirty)
    }

    #[cfg(not(target_os = "linux"))]
    fn drain_inotify(&mut self) -> Option<HashSet<PathBuf>> {
        None
    }

    /// What changed since this was last asked, oldest name first; the files are then as they stand now.
    pub fn changed(&mut self) -> Vec<Change> {
        self.refresh(true)
    }

    /// Take the files as they stand, reporting nothing: what changed while no pass ran was not the ghost's doing.
    pub fn settle(&mut self) {
        self.refresh(false);
    }

    fn display_name(root: &Path, shown_as: &str, path: &Path) -> Option<String> {
        let under = path.strip_prefix(root).ok()?.to_string_lossy();
        Some(if shown_as.is_empty() { under.into_owned() } else { format!("{shown_as}/{under}") })
    }

    fn display_name_any(&self, path: &Path) -> String {
        self.roots
            .iter()
            .rev()
            .find_map(|(root, shown_as)| Self::display_name(root, shown_as, path))
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    }

    fn check_file(&mut self, path: &Path, name_override: Option<(&Path, &str)>, trust_meta: bool, report: bool, changes: &mut Vec<Change>) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
        if !meta.file_type().is_file() {
            return false;
        }
        let racy_recent =
            !self.watching && meta.modified().ok().is_none_or(|m| SystemTime::now().duration_since(m).map_or(true, |age| age <= RACY_CLEAN_WINDOW));
        let unchanged = trust_meta
            && !racy_recent
            && self.seen.get(path).is_some_and(|seen| {
                seen.ino == meta.ino()
                    && seen.length == meta.len()
                    && seen.written == meta.modified().ok()
                    && seen.changed == (meta.ctime(), meta.ctime_nsec())
            });
        if !unchanged {
            let prev_len = self.seen.get(path).and_then(|s| s.text.as_ref()).map_or(0, String::len);
            let budget_ok = self.cached_bytes.saturating_sub(prev_len).saturating_add(meta.len() as usize) <= MAX_TOTAL_BYTES;
            if let Some(now) = read_with_meta(path, &meta, budget_ok) {
                if report {
                    let before = self.seen.get(path);
                    // A file too long to keep is said to have changed, with no lines to show.
                    let same = before.is_some_and(|before| before.text.is_some() && before.text == now.text);
                    if !same {
                        let was = before.map(|seen| seen.text.as_deref().unwrap_or_default());
                        let name = name_override
                            .and_then(|(root, shown_as)| Self::display_name(root, shown_as, path))
                            .unwrap_or_else(|| self.display_name_any(path));
                        changes.push(shown(path, &name, was, Some(now.text.as_deref().unwrap_or_default())));
                    }
                }
                let new_len = now.text.as_ref().map_or(0, String::len);
                self.cached_bytes = self.cached_bytes.saturating_sub(prev_len).saturating_add(new_len);
                self.seen.insert(path.to_path_buf(), now);
            }
        }
        true
    }

    /// Update `seen` from inotify dirty paths when active, falling back to a full scan on overflow or watch loss.
    fn refresh(&mut self, report: bool) -> Vec<Change> {
        if let Some(dirty) = self.drain_inotify() {
            if dirty.is_empty() {
                return Vec::new();
            }
            let mut changes = Vec::new();
            for path in dirty {
                if !self.check_file(&path, None, false, report, &mut changes)
                    && let Some(seen) = self.seen.remove(&path)
                {
                    self.cached_bytes = self.cached_bytes.saturating_sub(seen.text.as_ref().map_or(0, String::len));
                    if report {
                        let name = self.display_name_any(&path);
                        changes.push(shown(&path, &name, Some(seen.text.as_deref().unwrap_or_default()), None));
                    }
                }
            }
            changes.sort_by(|a, b| a.name.cmp(&b.name));
            return changes;
        }
        self.reset_inotify();
        self.refresh_full(report)
    }

    /// Full scan of `roots`, updating `seen` and attaching inotify watches; only diff/format when `report` is true.
    fn refresh_full(&mut self, report: bool) -> Vec<Change> {
        let mut changes = Vec::new();
        let mut present: HashSet<PathBuf> = HashSet::with_capacity(self.seen.len());
        self.missing_roots = false;
        let roots = self.roots.clone();
        for (root_idx, (root, shown_as)) in roots.iter().enumerate() {
            if !root.is_dir() {
                self.missing_roots = true;
                continue;
            }
            let (dirs, md_files) = scan_subtree(root, 0);
            for (dir, depth) in dirs {
                self.watch_dir(&dir, root_idx, depth);
            }
            for path in md_files {
                if self.check_file(&path, Some((root, shown_as)), true, report, &mut changes) {
                    present.insert(path);
                }
            }
        }
        if !report {
            self.seen.retain(|path, seen| {
                if present.contains(path) {
                    true
                } else {
                    self.cached_bytes = self.cached_bytes.saturating_sub(seen.text.as_ref().map_or(0, String::len));
                    false
                }
            });
            return changes;
        }
        let gone: Vec<PathBuf> = self.seen.keys().filter(|path| !present.contains(*path)).cloned().collect();
        for path in gone {
            let seen = self.seen.remove(&path).expect("it was seen");
            self.cached_bytes = self.cached_bytes.saturating_sub(seen.text.as_ref().map_or(0, String::len));
            let name = self.display_name_any(&path);
            changes.push(shown(&path, &name, Some(seen.text.as_deref().unwrap_or_default()), None));
        }
        changes.sort_by(|a, b| a.name.cmp(&b.name));
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("ghost-changes-{}", crate::random::uuid()));
            std::fs::create_dir_all(dir.join("Documents/Notes")).unwrap();
            std::fs::create_dir_all(dir.join("topics")).unwrap();
            Self(dir)
        }

        fn watch(&self) -> Watch {
            Watch::new(vec![(self.0.join("Documents"), String::new()), (self.0.join("topics"), "topics".to_string())])
        }

        /// Written, and stamped later than anything before it: two writes within one clock tick would look the same.
        fn write(&self, name: &str, text: &str) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_change_is_the_lines_added_and_removed_where_they_stand() {
        let before = "# Trip\n\nLeaves at nine.\nNorth pier.\nBring tickets.\n\nSara meets you.\n";
        let after = "# Trip\n\nLeaves at ten.\nNorth pier.\nBring tickets.\nBring water.\n\nSara meets you.\n";
        let sign = |sign: char, line: &str| (sign, line.to_string());
        assert_eq!(lines(before, after), [sign('-', "Leaves at nine."), sign('+', "Leaves at ten."), sign(' ', ""), sign('+', "Bring water.")]);
        assert_eq!(lines(before, before), []);
        assert_eq!(lines("", "a\nb\n"), [sign('+', "a"), sign('+', "b")]);
        assert_eq!(lines("a\nb\n", ""), [sign('-', "a"), sign('-', "b")]);
    }

    #[test]
    fn what_the_ghost_wrote_created_and_deleted_is_reported_once_with_a_link_to_open() {
        let scratch = Scratch::new();
        scratch.write("Documents/Notes/Ferry trip.md", "# Trip\n\nLeaves at nine.\n");
        scratch.write("Documents/Notes/old.md", "gone soon\n");
        scratch.write("Documents/report.txt", "not a document\n");
        scratch.write("Documents/.obsidian/workspace.md", "a program's own\n");
        let mut watch = scratch.watch();
        // Nothing changed since the watch began.
        assert_eq!(watch.changed(), []);

        scratch.write("Documents/Notes/Ferry trip.md", "# Trip\n\nLeaves at ten.\n```sh\ndate\n```\n");
        scratch.write("topics/boat.md", "The Heron\n");
        std::fs::remove_file(scratch.0.join("Documents/Notes/old.md")).unwrap();
        scratch.write("Documents/report.txt", "still not a document\n");
        scratch.write("Documents/.obsidian/workspace.md", "still a program's own\n");
        let changes = watch.changed();
        let texts: Vec<&str> = changes.iter().map(|change| change.text.as_str()).collect();
        let trip = format!("file://{}/Documents/Notes/Ferry%20trip.md", scratch.0.display());
        let boat = format!("file://{}/topics/boat.md", scratch.0.display());
        assert_eq!(
            texts,
            [
                // The document's own code block stays inside a longer fence.
                format!("[Notes/Ferry trip.md]({trip}) +4 −1\n````diff\n-Leaves at nine.\n+Leaves at ten.\n+```sh\n+date\n+```\n````").as_str(),
                "**Notes/old.md** deleted, −1\n```diff\n-gone soon\n```",
                format!("[topics/boat.md]({boat}) new, +1\n```diff\n+The Heron\n```").as_str(),
            ]
        );
        assert_eq!((changes[0].added, changes[0].removed, changes[0].name.as_str()), (4, 1, "Notes/Ferry trip.md"));
        // Reported once.
        assert_eq!(watch.changed(), []);
        // What changed while nobody asked is taken as it stands.
        scratch.write("topics/boat.md", "The Heron, north pier\n");
        watch.settle();
        assert_eq!(watch.changed(), []);
    }

    #[test]
    fn detects_same_length_atomic_replacement_even_with_identical_mtime() {
        let scratch = Scratch::new();
        scratch.write("Documents/Notes/todo.md", "- [ ] Buy milk\n");
        let target = scratch.0.join("Documents/Notes/todo.md");
        let mut watch = scratch.watch();
        // Atomic rename of an equal-length file preserving the original mtime (same tick / sed -i).
        let orig_mtime = std::fs::metadata(&target).unwrap().modified().unwrap();
        let staged = scratch.0.join("Documents/Notes/.todo.tmp");
        std::fs::write(&staged, "- [x] Buy milk\n").unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&staged).unwrap();
        let _ = file.set_modified(orig_mtime);
        drop(file);
        std::fs::rename(&staged, &target).unwrap();
        let changes = watch.changed();
        assert_eq!(changes.len(), 1);
        assert_eq!((changes[0].added, changes[0].removed), (1, 1));
    }

    #[test]
    fn a_long_change_shows_its_first_lines_and_counts_the_rest() {
        let scratch = Scratch::new();
        let mut watch = scratch.watch();
        let long: String = (1..=100).map(|n| format!("line {n}\n")).collect();
        scratch.write("Documents/long.md", &long);
        let changes = watch.changed();
        assert_eq!((changes[0].added, changes[0].removed), (100, 0));
        assert!(changes[0].text.ends_with("+line 60\n⋯ 40 more lines\n```"), "{}", changes[0].text);
    }

    #[test]
    fn inotify_tracks_nested_subdirectories_in_place_overwrites_deletions_and_new_roots() {
        let scratch = Scratch::new();
        let mut watch = Watch::new(vec![(scratch.0.join("Documents"), String::new()), (scratch.0.join("Later"), "later".to_string())]);
        assert_eq!(watch.changed(), []);

        // Create nested subdirectories and a new Markdown file under an already-watched root.
        scratch.write("Documents/Sub/Deep/note.md", "alpha\n");
        let created = watch.changed();
        assert_eq!(created.len(), 1);
        assert_eq!((created[0].name.as_str(), created[0].added, created[0].removed), ("Sub/Deep/note.md", 1, 0));

        // Same-length in-place overwrite inside the newly watched nested directory.
        scratch.write("Documents/Sub/Deep/note.md", "bravo\n");
        let edited = watch.changed();
        assert_eq!(edited.len(), 1);
        assert_eq!((edited[0].name.as_str(), edited[0].added, edited[0].removed), ("Sub/Deep/note.md", 1, 1));

        // Remove the entire nested directory tree.
        std::fs::remove_dir_all(scratch.0.join("Documents/Sub")).unwrap();
        let deleted = watch.changed();
        assert_eq!(deleted.len(), 1);
        assert_eq!((deleted[0].name.as_str(), deleted[0].added, deleted[0].removed), ("Sub/Deep/note.md", 0, 1));

        // Materialize a root that did not exist when `Watch::new` started.
        scratch.write("Later/fresh.md", "arrived\n");
        let from_new_root = watch.changed();
        assert_eq!(from_new_root.len(), 1);
        assert_eq!((from_new_root[0].name.as_str(), from_new_root[0].added, from_new_root[0].removed), ("later/fresh.md", 1, 0));
    }
}
