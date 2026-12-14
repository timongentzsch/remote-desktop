//! Files in both directions. The client uploads files one after another, each a header, then pieces of under
//! 64 kB: they are written into the host's Downloads folder as they come, never held whole, and once the last
//! of a batch is in, they go on the desktop's clipboard to be pasted. The other way, files copied on the host are
//! offered to the client, which may download them: they are read and sent piece by piece, only as fast as the
//! link takes them. The client names a download by nothing but the offer it saw, never by a path.

use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::outbox::Outbox;
use crate::ws;

use crate::ws::PIECE;

/// A file under way from the client: where it goes, how large it said it is, and how much has come.
struct Arriving {
    file: File,
    path: PathBuf,
    size: u64,
    written: u64,
    /// Which of how many in its batch.
    index: u64,
    count: u64,
}

/// What the client is uploading, and the files of its batch saved so far.
#[derive(Default)]
pub struct Upload {
    arriving: Option<Arriving>,
    saved: Vec<PathBuf>,
}

/// A file that is complete; with the whole batch, once it is the last.
#[derive(Debug, PartialEq)]
pub struct Saved {
    pub path: PathBuf,
    pub index: u64,
    pub count: u64,
    pub batch: Option<Vec<PathBuf>>,
}

impl Upload {
    /// Begins the file a header announces, in `folder`. The first of a batch forgets the batch before.
    pub fn begin(&mut self, folder: &Path, header: &Value) -> Result<Option<Saved>, String> {
        self.cancel();
        let number = |key: &str| header[key].as_u64().unwrap_or(0);
        let (size, index, count) = (number("size"), number("index"), number("count").max(1));
        if index == 0 {
            self.saved.clear();
        }
        fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        let (file, path) = create_new(folder, &plain_name(header["name"].as_str().unwrap_or("")))?;
        self.arriving = Some(Arriving { file, path, size, written: 0, index, count });
        self.finish_if_complete()
    }

    /// Writes the next piece of the file under way. Pieces beyond its size are refused; those with none under
    /// way, the rest of one that failed or was cancelled, are let go.
    pub fn add(&mut self, piece: &[u8]) -> Result<Option<Saved>, String> {
        let Some(arriving) = &mut self.arriving else { return Ok(None) };
        if arriving.written + piece.len() as u64 > arriving.size {
            self.cancel();
            return Err("more than the file's size".into());
        }
        if let Err(error) = arriving.file.write_all(piece) {
            let name = name(&arriving.path).into_owned();
            self.cancel();
            return Err(format!("{name}: {error}"));
        }
        arriving.written += piece.len() as u64;
        self.finish_if_complete()
    }

    fn finish_if_complete(&mut self) -> Result<Option<Saved>, String> {
        let Some(arriving) = self.arriving.take_if(|arriving| arriving.written == arriving.size) else {
            return Ok(None);
        };
        let Arriving { file, path, index, count, .. } = arriving;
        file.sync_all().map_err(|error| format!("{}: {error}", path.display()))?;
        self.saved.push(path.clone());
        let batch = (index + 1 == count).then(|| std::mem::take(&mut self.saved));
        Ok(Some(Saved { path, index, count, batch }))
    }

    /// Stops the file under way and removes what of it was written.
    pub fn cancel(&mut self) {
        if let Some(arriving) = self.arriving.take() {
            drop(arriving.file);
            let _ = fs::remove_file(arriving.path);
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// A name the client gave as one that is safe to create in a folder on any system: no folders, no characters a
/// system refuses or treats specially, not empty, and not one of the names Windows keeps for devices.
pub fn plain_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String =
        name.chars().map(|c| if c.is_control() || "<>:\"|?*".contains(c) { '_' } else { c }).take(200).collect();
    let cleaned = cleaned.trim_matches([' ', '.']).to_string();
    let stem = cleaned.split('.').next().unwrap_or_default().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.is_ascii()
            && stem.len() == 4
            && ["COM", "LPT"].contains(&&stem[..3])
            && stem.as_bytes()[3].is_ascii_digit());
    match () {
        _ if cleaned.is_empty() => "file".into(),
        _ if reserved => format!("_{cleaned}"),
        _ => cleaned,
    }
}

/// Creates `name` in `folder`, or `name (2)`, `name (3)` and so on where it is taken, never replacing a file.
fn create_new(folder: &Path, name: &str) -> Result<(File, PathBuf), String> {
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => (stem, format!(".{extension}")),
        _ => (name, String::new()),
    };
    for number in 1.. {
        let candidate = if number == 1 { name.to_string() } else { format!("{stem} ({number}){extension}") };
        let path = folder.join(candidate);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists && number < 1000 => continue,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    unreachable!("the loop returns")
}

/// The name of the file at `path`, as the client is told it.
pub fn name(path: &Path) -> Cow<'_, str> {
    path.file_name().unwrap_or_default().to_string_lossy()
}

/// `folder` as the client is told it, the user's home as ~.
pub fn shown(folder: &Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
    match home.and_then(|home| folder.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(inside) => Path::new("~").join(inside).display().to_string(),
        None => folder.display().to_string(),
    }
}

/// What the client is offered: the regular files among those on the host's clipboard, with their names and sizes.
pub fn offer(paths: &[PathBuf]) -> (Vec<PathBuf>, Value) {
    let files: Vec<(PathBuf, u64)> = paths
        .iter()
        .filter_map(|path| Some((path.clone(), fs::metadata(path).ok().filter(|meta| meta.is_file())?.len())))
        .collect();
    let listed = files.iter().map(|(path, size)| json!({"name": name(path), "size": size})).collect();
    (files.into_iter().map(|(path, _)| path).collect(), Value::Array(listed))
}

/// The longest a download waits for `room` before a piece, so that a link whose round trip grew for good still
/// carries it, and how often it looks meanwhile.
const LONGEST_WAIT: Duration = Duration::from_millis(250);
const LOOK: Duration = Duration::from_millis(5);

/// Sends `paths` to the client, each a header and then its pieces, until `stop` is set or the session ends. Each
/// piece waits a moment for `room`, which says whether the link has no more queued than keys and clicks may wait
/// behind. A file that cannot be read ends the download with the reason.
pub fn send(paths: &[PathBuf], outbox: &Outbox, stop: &AtomicBool, room: &dyn Fn() -> bool) {
    let count = paths.len();
    for (index, path) in paths.iter().enumerate() {
        let opened = File::open(path).and_then(|file| Ok((file.metadata()?.len(), file)));
        let (size, mut file) = match opened {
            Ok(opened) => opened,
            Err(error) => return failed(outbox, path, &error),
        };
        let header = json!(["file", {"name": name(path), "size": size, "index": index, "count": count}]);
        if !outbox.push_piece(ws::FILE, ws::json(&header)) {
            return;
        }
        let mut piece = vec![0; PIECE + 1];
        piece[0] = ws::FILE;
        let mut left = size;
        while left > 0 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let since = Instant::now();
            while !room() && since.elapsed() < LONGEST_WAIT {
                std::thread::sleep(LOOK);
            }
            let length = (left as usize).min(PIECE);
            if let Err(error) = file.read_exact(&mut piece[1..=length]) {
                return failed(outbox, path, &error);
            }
            if !outbox.push_piece(ws::FILE, ws::frame(ws::BINARY, &piece[..=length])) {
                return;
            }
            left -= length as u64;
        }
    }
}

fn failed(outbox: &Outbox, path: &Path, error: &std::io::Error) {
    let reason = format!("{}: {error}", name(path));
    outbox.push_piece(ws::FILE, ws::json(&json!(["file-failed", reason])));
}

/// A download under way, which a new one or the client's word stops.
#[derive(Default)]
pub struct Sending {
    under_way: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
}

impl Sending {
    /// Stops the download under way and drops what of it is still queued. The thread that sends it is waited
    /// for, a piece being queued or a wait for room, so that nothing of it follows a download started next.
    pub fn stop(&mut self, outbox: &Outbox) {
        if let Some((stop, sender)) = self.under_way.take() {
            stop.store(true, Ordering::Relaxed);
            outbox.drop_transfer(ws::FILE);
            let _ = sender.join();
            outbox.drop_transfer(ws::FILE);
        }
    }

    /// Starts sending `paths` on a thread of its own, paced by `room` (see `send`).
    pub fn start(&mut self, paths: Vec<PathBuf>, outbox: Arc<Outbox>, room: impl Fn() -> bool + Send + 'static) {
        self.stop(&outbox);
        let stop = Arc::new(AtomicBool::new(false));
        let sender = std::thread::spawn({
            let stop = stop.clone();
            move || send(&paths, &outbox, &stop, &room)
        });
        self.under_way = Some((stop, sender));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("remote-desktop-files-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn names_from_the_client_stay_plain() {
        assert_eq!(plain_name("report.pdf"), "report.pdf");
        assert_eq!(plain_name("../../etc/passwd"), "passwd");
        assert_eq!(plain_name("C:\\Windows\\win.ini"), "win.ini");
        assert_eq!(plain_name("a<b>:c?.txt"), "a_b__c_.txt");
        assert_eq!(plain_name(".."), "file");
        assert_eq!(plain_name(""), "file");
        assert_eq!(plain_name("con.txt"), "_con.txt");
        assert_eq!(plain_name("COM1"), "_COM1");
        assert_eq!(plain_name("computer.txt"), "computer.txt");
        assert_eq!(plain_name("ünïcode ✓.md"), "ünïcode ✓.md");
    }

    #[test]
    fn a_batch_is_written_as_it_comes_and_numbered_where_names_are_taken() {
        let folder = folder("batch");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("notes.md"), "already here").unwrap();
        let mut upload = Upload::default();
        let header =
            |name: &str, size: u64, index: u64| json!({"name": name, "size": size, "index": index, "count": 2});
        assert_eq!(upload.begin(&folder, &header("notes.md", 5, 0)), Ok(None));
        assert_eq!(upload.add(b"ab"), Ok(None));
        let first = folder.join("notes (2).md");
        assert_eq!(upload.add(b"cde"), Ok(Some(Saved { path: first.clone(), index: 0, count: 2, batch: None })));
        let empty = folder.join("empty");
        assert_eq!(
            upload.begin(&folder, &header("empty", 0, 1)),
            Ok(Some(Saved { path: empty.clone(), index: 1, count: 2, batch: Some(vec![first.clone(), empty]) }))
        );
        assert_eq!(fs::read(&first).unwrap(), b"abcde");
        assert_eq!(fs::read(folder.join("notes.md")).unwrap(), b"already here");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_cancelled_or_overlong_file_leaves_nothing_behind() {
        let folder = folder("cancel");
        let mut upload = Upload::default();
        let header = json!({"name": "big.bin", "size": 4, "index": 0, "count": 1});
        upload.begin(&folder, &header).unwrap();
        upload.add(b"ab").unwrap();
        upload.cancel();
        assert!(!folder.join("big.bin").exists());
        upload.begin(&folder, &header).unwrap();
        assert!(upload.add(b"abcde").is_err());
        assert!(!folder.join("big.bin").exists());
        upload.begin(&folder, &header).unwrap();
        drop(upload);
        assert!(!folder.join("big.bin").exists(), "a session that ends removes its partial file");
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn only_regular_files_are_offered_and_sent_in_order() {
        let folder = folder("offer");
        fs::create_dir_all(folder.join("a folder")).unwrap();
        fs::write(folder.join("one.txt"), vec![1; PIECE + 10]).unwrap();
        let paths = vec![folder.join("one.txt"), folder.join("a folder"), folder.join("gone.txt")];
        let (files, listed) = offer(&paths);
        assert_eq!(files, vec![folder.join("one.txt")]);
        assert_eq!(listed, json!([{"name": "one.txt", "size": PIECE + 10}]));
        let outbox = Outbox::default();
        send(&files, &outbox, &AtomicBool::new(false), &|| true);
        let mut sent = Vec::new();
        while let crate::outbox::Next::Send(message) = outbox.next(std::time::Duration::ZERO, crate::outbox::Room::All)
        {
            sent.push(message);
        }
        assert_eq!(sent.len(), 3, "a header and two pieces");
        assert!(String::from_utf8_lossy(&sent[0]).contains("\"one.txt\""));
        fs::remove_dir_all(folder).unwrap();
    }
}
