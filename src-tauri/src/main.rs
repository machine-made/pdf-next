// pdf-next — a tiny PDF/PNG/Markdown viewer that reloads when the file changes.
//
// The Rust side does five things and nothing else: resolve the file to open,
// serve its bytes to the webview, watch it once a second, render markdown to
// sanitized HTML, and open a file dialog on request. PDF and image rendering
// live in the frontend.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(test)]
mod properties;
mod review_command;
mod review_directory;
mod review_locate;
mod review_source;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::{Duration, Instant, SystemTime};

use review_directory::{AllowedDocuments, ReviewPath};
use serde::{Deserialize, Serialize};
use tauri::{http, AppHandle, DragDropEvent, Emitter, Manager, State, Theme, WindowEvent};
use tauri_plugin_dialog::DialogExt;

/// Document poll cadence in seconds; 0 turns *document* watching off.
/// The store `.pdf-next/{stem}.json` is followed on every IDLE_TICK while a PDF
/// or Markdown file is open, so an agent can edit the store with poll off.
static POLL_SECONDS: AtomicU64 = AtomicU64::new(1);
const IDLE_TICK: Duration = Duration::from_millis(500);

/// Modification time and length: what the watcher compares.
type Stamp = (Option<SystemTime>, u64);

/// Snapshot of the watched file. `missing` is a state, not an error: TeX-style
/// builds delete and recreate the PDF, and the viewer must hold the last good
/// render across that gap instead of clearing.
#[derive(Default)]
struct WatchState {
    path: Option<PathBuf>,
    modified: Option<SystemTime>,
    len: u64,
    missing: bool,
    /// `.pdf-next/{stem}.json` next to the watched document. Followed even
    /// when document poll is off, so a store save shows up in the Review panel
    /// without reloading the PDF. `sidecar_missing` starts true: no store
    /// is the usual case, not a deletion to report.
    sidecar_modified: Option<SystemTime>,
    sidecar_len: u64,
    sidecar_missing: bool,
    /// Every file the reader has opened this session, canonicalized. The doc
    /// protocol and the markdown renderer serve members of this set and
    /// nothing else; `adopt` is the only way in, and it takes supported kinds
    /// only.
    allowed: AllowedDocuments,
    /// Canonical images that an opened Markdown file referenced and that
    /// passed `judge_image`. Only the doc protocol reads this set; no command
    /// accepts a path because it is in here.
    embedded: HashSet<PathBuf>,
    /// The images of the watched Markdown file, with their last `stat`. A
    /// change to one counts as a change to the document. An image that was
    /// missing at render time is listed too, so its arrival is seen.
    images: Vec<(PathBuf, Option<Stamp>)>,
    /// Where the next watcher tick starts in `images`.
    image_cursor: usize,
    /// Files shown in panes other than the live one, watched so their
    /// copies stay current.
    secondaries: Vec<Secondary>,
    /// Files that arrived before the frontend was listening — from a Finder
    /// double-click on macOS, or a second `pdf-next` run — waiting to be
    /// collected by `pending_files`. Once `ready` is set they are emitted
    /// live instead.
    pending: Vec<Opening>,
    ready: bool,
    /// Markdown files to settle again once they have been quiet: when each is
    /// due. One entry per path, set when a file is opened or seen changed.
    settle_later: HashMap<PathBuf, Instant>,
}

impl WatchState {
    /// Settle `path` again `SETTLE_AGAIN_AFTER` from `now`. A later change
    /// pushes the time back.
    fn settle_again(&mut self, path: &Path, now: Instant) {
        if kind_for(path) == "markdown" {
            self.settle_later
                .insert(path.to_path_buf(), now + SETTLE_AGAIN_AFTER);
        }
    }

    /// The files whose time has come; they leave the table.
    fn take_due_settles(&mut self, now: Instant) -> Vec<PathBuf> {
        let due: Vec<PathBuf> = self
            .settle_later
            .iter()
            .filter(|(_, at)| **at <= now)
            .map(|(path, _)| path.clone())
            .collect();
        for path in &due {
            self.settle_later.remove(path);
        }
        due
    }
}

#[derive(Default)]
struct Watched(Mutex<WatchState>);

/// Bumped on every detected change so the frontend can bust the webview's
/// cache for a path that never changes.
static REVISION: AtomicU64 = AtomicU64::new(1);

/// A file shown in a pane that is not live, with its last `stat`.
#[derive(Clone, Debug)]
struct Secondary {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
    missing: bool,
}

/// At most this many panes are watched besides the live one.
const MAX_SECONDARIES: usize = 8;
const MAX_QUOTE_BYTES: usize = 20_000;

#[derive(Clone, Serialize)]
struct FileInfo {
    path: String,
    name: String,
    kind: &'static str,
    revision: u64,
}

#[derive(Clone, Serialize)]
struct WatchEvent {
    path: String,
    kind: &'static str,
    revision: u64,
}

/// Where in a document to land: the fragment on a path
/// (`paper.pdf#page=12&search=Figure%203`, `notes.md#line=12`), or the flags
/// that say the same thing. `page`, `nameddest` and `search` are the RFC 8118
/// names for PDF links, so a browser reference opens here too. `line` is the
/// Markdown counterpart of `page`. A key this viewer has no answer for —
/// `zoom`, `view`, `viewrect` — is dropped rather than refused, because a
/// fragment is a hint and the file still opens without it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct Target {
    page: Option<u32>,
    line: Option<u32>,
    nameddest: Option<String>,
    search: Option<String>,
}

/// What has to survive a round trip through a fragment. The others are
/// percent-encoded on the way out so the printed reference can be pasted back
/// in unchanged.
const FRAGMENT_ESCAPES: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'<')
    .add(b'>');

impl Target {
    /// The fragment this target amounts to, rebuilt. It goes on the `opened`
    /// line so a caller reads back what was understood instead of assuming.
    fn fragment(&self) -> String {
        let mut fields: Vec<String> = Vec::new();
        if let Some(page) = self.page {
            fields.push(format!("page={page}"));
        }
        if let Some(line) = self.line {
            fields.push(format!("line={line}"));
        }
        if let Some(destination) = &self.nameddest {
            fields.push(format!("nameddest={}", escape_fragment(destination)));
        }
        if let Some(search) = &self.search {
            fields.push(format!("search={}", escape_fragment(search)));
        }
        fields.join("&")
    }

    /// Let a more specific target win field by field. A fragment written on
    /// the path speaks about that one file, so it overrides a flag that was
    /// aimed at whichever file came next.
    fn overridden_by(&mut self, other: Target) {
        if other.page.is_some() {
            self.page = other.page;
        }
        if other.line.is_some() {
            self.line = other.line;
        }
        if other.nameddest.is_some() {
            self.nameddest = other.nameddest;
        }
        if other.search.is_some() {
            self.search = other.search;
        }
    }
}

fn escape_fragment(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, FRAGMENT_ESCAPES).to_string()
}

/// Read `page=12&search=Figure%203` or `line=12&search=wake`.
fn parse_fragment(fragment: &str) -> Target {
    let mut target = Target::default();
    for field in fragment.split('&').filter(|field| !field.is_empty()) {
        let (key, value) = field.split_once('=').unwrap_or((field, ""));
        let value = percent_encoding::percent_decode_str(value)
            .decode_utf8_lossy()
            .to_string();
        match key.to_ascii_lowercase().as_str() {
            "page" => target.page = value.parse().ok().filter(|page| *page >= 1),
            "line" => target.line = value.parse().ok().filter(|line| *line >= 1),
            "nameddest" | "dest" if !value.is_empty() => target.nameddest = Some(value),
            "search" | "find" if !value.is_empty() => target.search = Some(value),
            _ => {}
        }
    }
    target
}

/// One file to open, and where in it. Every route into the window — the launch
/// arguments, a second `pdf-next` run, a Finder double-click, a drop — hands
/// the frontend this shape.
#[derive(Clone, Debug, Serialize)]
struct Opening {
    path: String,
    target: Target,
}

/// Leftover 0.10 sidecar in a folder. 0.11 reads it, then writes per file.
const LEGACY_REVIEW_FILE: &str = "_review.json";
/// Where 0.11 to 0.18 kept a document's store: `{stem}_review.json`.
const REVIEW_SUFFIX: &str = "_review.json";
/// The hidden folder of a document's store, beside the document.
const STORE_FOLDER: &str = ".pdf-next";

fn is_review_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(REVIEW_SUFFIX))
}

fn document_stem(doc: &Path) -> &str {
    doc.file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or("file")
}

fn document_folder(doc: &Path) -> &Path {
    doc.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// The store of a document: `.pdf-next/{stem}.json` in its folder.
fn review_sidecar(doc: &Path) -> PathBuf {
    document_folder(doc)
        .join(STORE_FOLDER)
        .join(format!("{}.json", document_stem(doc)))
}

/// The pre-0.19 store, `{stem}_review.json`, read once and then removed.
fn legacy_review_sidecar(doc: &Path) -> PathBuf {
    document_folder(doc).join(format!("{}{REVIEW_SUFFIX}", document_stem(doc)))
}

/// The file the agent reads: `{stem}_review.txt`, the open comments only.
fn review_inbox(doc: &Path) -> PathBuf {
    document_folder(doc).join(format!("{}_review.txt", document_stem(doc)))
}

fn kind_for(path: &Path) -> &'static str {
    if is_review_file(path) {
        return "json";
    }
    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pdf") => "pdf",
        Some("png" | "jpg" | "jpeg" | "webp" | "avif" | "gif" | "bmp") => "image",
        Some("md" | "markdown") => "markdown",
        _ => "unknown",
    }
}

/// Windows canonical paths carry a `\\?\` prefix no person types, and a
/// network path becomes `\\?\UNC\server\share\…`. Both are turned back into
/// the form a person would type; everything the frontend hands back is
/// canonicalized again before use, so the shorter form is as good as the long
/// one.
fn display_path(path: &Path) -> String {
    let shown = path.to_string_lossy();
    if let Some(unc) = shown.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{unc}");
    }
    shown.strip_prefix(r"\\?\").unwrap_or(&shown).to_string()
}

fn describe(path: &Path) -> FileInfo {
    FileInfo {
        path: display_path(path),
        name: path
            .file_name()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_default(),
        kind: kind_for(path),
        revision: REVISION.load(Ordering::Relaxed),
    }
}

fn stamp_of(metadata: &std::fs::Metadata) -> Stamp {
    (metadata.modified().ok(), metadata.len())
}

fn stat(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path)
        .ok()
        .map(|metadata| stamp_of(&metadata))
}

/// Is the file finished being written?
///
/// A build tool rewrites a PDF over hundreds of milliseconds, and the metadata
/// changes the moment it starts. Reloading then shows a truncated document. On
/// Windows the writer usually holds an exclusive lock so `File::open` fails
/// outright; on macOS and Linux nothing stops us reading a half-written file,
/// so PDFs are additionally checked for their `%%EOF` trailer.
fn is_complete(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(mut file) = std::fs::File::open(path) else {
        return false; // locked by the writer (Windows) or briefly gone
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    let len = metadata.len();
    if len == 0 {
        return false;
    }
    if kind_for(path) != "pdf" {
        return true;
    }

    let tail = len.min(2048);
    if file.seek(SeekFrom::End(-(tail as i64))).is_err() {
        return false;
    }
    let mut buffer = vec![0u8; tail as usize];
    if file.read_exact(&mut buffer).is_err() {
        return false;
    }
    buffer.windows(5).any(|window| window == b"%%EOF")
}

/// Point the watcher at a file and describe it for the frontend.
///
/// This is also where a file joins the served set: the doc protocol and the
/// markdown renderer answer only for paths recorded here. The set is the
/// files the reader has named — on the command line, in the dialog, by
/// dropping them, or by stepping through a folder — and only of the kinds the
/// viewer can show. The webview can name a path itself, so this is a limit on
/// what is served, not a proof that nothing else is reachable.
fn adopt(watched: &Watched, path: PathBuf, activate: bool) -> Result<FileInfo, String> {
    if !path.is_file() {
        return Err(format!("{} does not exist", path.display()));
    }
    if kind_for(&path) == "unknown" {
        return Err(format!(
            "unsupported file type: {}",
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let (modified, len) = stat(&canonical).unwrap_or((None, 0));
    let mut state = watched.0.lock().map_err(|error| error.to_string())?;
    state.allowed.insert(canonical.clone())?;
    let admitted = state.allowed.get(&canonical).cloned();
    drop(state);
    // A store from before 0.19 moves to its new place, and comments whose
    // text changed while the file was closed are closed. A failure leaves the
    // old files as they are; the next command tries again.
    if let Some(admitted) = admitted {
        let _ = settle_document(&admitted);
        // A file written in the last two seconds was left alone: look again.
        if let Ok(mut state) = watched.0.lock() {
            state.settle_again(&canonical, Instant::now());
        }
    }

    let sidecar = review_sidecar(&canonical);
    let (sidecar_modified, sidecar_len) = stat(&sidecar).unwrap_or((None, 0));
    let mut state = watched.0.lock().map_err(|error| error.to_string())?;
    if activate {
        state.path = Some(canonical.clone());
        state.modified = modified;
        state.len = len;
        state.missing = false;
        state.sidecar_modified = sidecar_modified;
        state.sidecar_len = sidecar_len;
        state.sidecar_missing = !sidecar.exists();
        state.images.clear();
    }
    drop(state);

    Ok(describe(&canonical))
}

#[tauri::command]
fn open_path(
    path: String,
    activate: Option<bool>,
    watched: State<'_, Watched>,
) -> Result<FileInfo, String> {
    adopt(&watched, PathBuf::from(path), activate.unwrap_or(true))
}

/// Whether each path is a file, for the recent list. Only metadata is read:
/// nothing is opened, watched or added to the files the frontend may read.
#[tauri::command]
fn files_exist(paths: Vec<String>) -> Vec<bool> {
    paths
        .iter()
        .take(MAX_RECENT_PROBES)
        .map(|path| std::path::Path::new(path).is_file())
        .collect()
}

const MAX_RECENT_PROBES: usize = 16;

#[tauri::command]
fn close_document(watched: State<'_, Watched>) -> Result<(), String> {
    let mut state = watched.0.lock().map_err(|error| error.to_string())?;
    state.path = None;
    state.images.clear();
    state.secondaries.clear();
    Ok(())
}

#[tauri::command]
fn watch_secondary(paths: Vec<String>, watched: State<'_, Watched>) -> Result<(), String> {
    let mut list = Vec::new();
    for raw in paths
        .iter()
        .filter(|s| !s.trim().is_empty())
        .take(MAX_SECONDARIES)
    {
        let canonical =
            std::fs::canonicalize(PathBuf::from(raw)).map_err(|error| error.to_string())?;
        if list.iter().any(|known: &Secondary| known.path == canonical) {
            continue;
        }
        let (modified, len) = stat(&canonical).unwrap_or((None, 0));
        list.push(Secondary {
            path: canonical,
            modified,
            len,
            missing: false,
        });
    }
    let mut state = watched.0.lock().map_err(|error| error.to_string())?;
    if list.iter().any(|item| !state.allowed.contains(&item.path)) {
        return Err("file was never opened".into());
    }
    state.secondaries = list;
    Ok(())
}

/// The one document that may go to the trash: the one on screen. The path
/// the frontend sends is canonicalized and compared with the watched path,
/// so no other file can be named.
fn trash_target(path: &str, shown: Option<&Path>) -> Result<PathBuf, String> {
    let target = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
    if shown != Some(target.as_path()) {
        return Err("only the document on screen can be moved to the trash".into());
    }
    Ok(target)
}

fn shown_document(watched: &Watched) -> Result<Option<PathBuf>, String> {
    Ok(watched
        .0
        .lock()
        .map_err(|error| error.to_string())?
        .path
        .clone())
}

/// What Delete will do to the document on screen: "trash" when its folder
/// has a Recycle Bin or trash, "permanent" when it has none. The frontend
/// asks the reader with the matching question before it calls
/// `trash_document`.
#[tauri::command]
fn trash_plan(path: String, watched: State<'_, Watched>) -> Result<&'static str, String> {
    let target = trash_target(&path, shown_document(&watched)?.as_deref())?;
    Ok(if has_trash(&target) {
        "trash"
    } else {
        "permanent"
    })
}

/// Move the document on screen to the Recycle Bin (Windows), the Trash
/// (macOS) or the user's trash (Linux), or delete it when `permanent` is set.
/// Without `permanent`, a folder with no trash is refused, so a file is never
/// deleted for good unless the reader agreed to that. Watching stops, so the
/// removal is not reported back as a missing file.
#[tauri::command]
fn trash_document(
    path: String,
    permanent: bool,
    watched: State<'_, Watched>,
) -> Result<(), String> {
    let target = trash_target(&path, shown_document(&watched)?.as_deref())?;
    if permanent {
        std::fs::remove_file(&target).map_err(|error| error.to_string())?;
    } else if has_trash(&target) {
        move_to_trash(&target)?;
    } else {
        return Err("this folder has no Recycle Bin".into());
    }
    let mut state = watched.0.lock().map_err(|error| error.to_string())?;
    if state.path.as_deref() == Some(target.as_path()) {
        state.path = None;
    }
    Ok(())
}

/// A network share, including WSL's \\wsl.localhost, has no Recycle Bin;
/// Windows deletes a file there for good, without a warning.
#[cfg(any(windows, test))]
fn is_network_path(shown: &str) -> bool {
    shown.starts_with(r"\\")
}

#[cfg(windows)]
fn has_trash(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

    let shown = display_path(path);
    if is_network_path(&shown) {
        return false;
    }
    // A mapped network drive (Z:) is remote as well.
    let root: Vec<u16> = std::ffi::OsStr::new(&shown[..shown.len().min(3)])
        .encode_wide()
        .chain([0])
        .collect();
    // SAFETY: `root` is NUL-terminated and outlives the call.
    unsafe { GetDriveTypeW(root.as_ptr()) != DRIVE_REMOTE }
}

/// macOS and GIO refuse a folder with no trash instead of deleting, so the
/// move is tried and its error reported.
#[cfg(not(windows))]
fn has_trash(_path: &Path) -> bool {
    true
}

#[cfg(windows)]
fn move_to_trash(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW,
    };

    // SHFileOperationW does not accept the \\?\ form, and it reads a list
    // of names that ends with two NULs.
    let mut from: Vec<u16> = std::ffi::OsStr::new(&display_path(path))
        .encode_wide()
        .collect();
    from.extend([0, 0]);
    let mut operation = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        // ALLOWUNDO sends the file to the Recycle Bin. `has_trash` has
        // already turned away a drive without one: Windows would delete the
        // file there for good, with no warning even under WANTNUKEWARNING.
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    // SAFETY: `operation` and the NUL-terminated `from` outlive the call.
    let code = unsafe { SHFileOperationW(&mut operation) };
    if code != 0 {
        return Err(format!(
            "could not move the file to the Recycle Bin (code {code})"
        ));
    }
    if operation.fAnyOperationsAborted != 0 {
        return Err("the file was not deleted".into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn move_to_trash(path: &Path) -> Result<(), String> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};

    let text = path.to_str().ok_or("the path is not valid UTF-8")?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(text));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|error| error.localizedDescription().to_string())
}

#[cfg(target_os = "linux")]
fn move_to_trash(path: &Path) -> Result<(), String> {
    use gio::prelude::FileExt;

    gio::File::for_path(path)
        .trash(gio::Cancellable::NONE)
        .map_err(|error| error.to_string())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn move_to_trash(_path: &Path) -> Result<(), String> {
    Err("moving files to the trash is not supported on this system".into())
}

#[derive(Clone, Serialize)]
struct ReducePdfResult {
    /// Absolute path of `{stem}_reduced.pdf` when a smaller file was written.
    path: String,
    before: u64,
    after: u64,
    wrote: bool,
}

/// `{dir}/{stem}_reduced.pdf` next to the open PDF. Never overwrites the source.
fn reduced_pdf_path(path: &Path) -> Result<PathBuf, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "pdf has no folder".to_string())?;
    let stem = path
        .file_stem()
        .ok_or_else(|| "pdf has no name".to_string())?
        .to_string_lossy();
    Ok(parent.join(format!("{stem}_reduced.pdf")))
}

/// Shrink PDF bytes with picamatl. Target ~200 DPI — same ballpark as
/// `bin/reduce_pdf`'s Ghostscript `/ebook` path. Fail-safe: never larger than
/// the input; malformed PDFs come back unchanged.
fn shrink_pdf_bytes(input: &[u8]) -> Vec<u8> {
    shrink_pdf_bytes_with_limit::<{ 64 * 1024 * 1024 }>(input)
}

fn shrink_pdf_bytes_with_limit<const MAX_STREAM_BYTES: usize>(input: &[u8]) -> Vec<u8> {
    std::panic::catch_unwind(|| {
        // picamatl's initial load is unbounded. Preflight the exact same bytes
        // with its lopdf version before allowing that load. Xref streams are
        // bounded by LoadOptions; the filter also checks raw streams before
        // lopdf can silently skip an oversized object stream.
        let options = lopdf::LoadOptions {
            max_decompressed_size: Some(MAX_STREAM_BYTES),
            filter: Some(oversized_pdf_stream::<MAX_STREAM_BYTES>),
            ..Default::default()
        };
        match lopdf::Document::load_mem_with_options(input, options) {
            Ok(doc) if doc.objects.is_empty() && !doc.is_encrypted() && !doc.was_encrypted() => {}
            _ => return input.to_vec(),
        }
        let opts = picamatl::OptimizeOptions::default().with_target_dpi(200.0);
        picamatl::optimize_with_options(input, opts)
    })
    .unwrap_or_else(|_| input.to_vec())
}

fn oversized_pdf_stream<const MAX_STREAM_BYTES: usize>(
    id: lopdf::ObjectId,
    object: &mut lopdf::Object,
) -> Option<(lopdf::ObjectId, lopdf::Object)> {
    // Discard safe objects: this is only a preflight, not the optimizer's
    // document. Keep a null marker for any oversized stream, since lopdf
    // otherwise silently drops streams that fail its load-time size limit.
    // Safe objects cannot overwrite a failure marker, even with duplicate IDs.
    if let lopdf::Object::Stream(stream) = object {
        // Check all streams: an indirect /Length can make lopdf decode a
        // compressed-object container even when it has no /Type /ObjStm.
        if matches!(
            stream.decompressed_content_with_limit(MAX_STREAM_BYTES),
            Err(lopdf::Error::Decompress(
                lopdf::DecompressError::MemoryLimitExceeded { .. }
            ))
        ) {
            *object = lopdf::Object::Null;
            return Some((id, lopdf::Object::Null));
        }
    }
    // Encrypted documents bypass lopdf's filter and retain objects, so the
    // preflight declines them rather than invoking the unbounded optimizer.
    None
}

/// Write a smaller copy beside the open PDF as `{stem}_reduced.pdf`.
/// Leaves the original alone. Adds the copy to the served set so the
/// frontend can open it as a tab.
#[tauri::command]
async fn reduce_pdf(path: String, watched: State<'_, Watched>) -> Result<ReducePdfResult, String> {
    let allowed = allowed_set(&watched)?;
    let canonical =
        std::fs::canonicalize(PathBuf::from(&path)).map_err(|error| error.to_string())?;
    if !allowed.contains(&canonical) {
        return Err("file is not open".into());
    }
    if kind_for(&canonical) != "pdf" {
        return Err("only PDF files can be reduced".into());
    }

    let result = tauri::async_runtime::spawn_blocking(move || reduce_pdf_file(&canonical))
        .await
        .map_err(|error| error.to_string())??;
    if result.wrote {
        let served = std::fs::canonicalize(&result.path).map_err(|error| error.to_string())?;
        let mut state = watched.0.lock().map_err(|error| error.to_string())?;
        state.allowed.insert(served)?;
    }
    Ok(result)
}

fn write_reduced_copy(source: &Path, output: &[u8]) -> Result<PathBuf, String> {
    use std::io::Write;
    let dest = reduced_pdf_path(source)?;
    if dest.exists() {
        return Err(format!(
            "{} already exists; move it before reducing again",
            dest.display()
        ));
    }
    let mut temp = tempfile::NamedTempFile::new_in(dest.parent().unwrap_or(Path::new(".")))
        .map_err(|error| error.to_string())?;
    temp.write_all(output).map_err(|error| error.to_string())?;
    temp.as_file()
        .sync_all()
        .map_err(|error| error.to_string())?;
    temp.persist_noclobber(&dest)
        .map_err(|error| error.to_string())?;
    Ok(dest)
}

fn reduce_pdf_file(canonical: &Path) -> Result<ReducePdfResult, String> {
    let input = std::fs::read(canonical).map_err(|error| error.to_string())?;
    let before = input.len() as u64;
    let output = shrink_pdf_bytes(&input);
    let after = output.len() as u64;
    if after >= before {
        return Ok(ReducePdfResult {
            path: String::new(),
            before,
            after: before,
            wrote: false,
        });
    }

    let dest = write_reduced_copy(canonical, &output)?;
    let served = std::fs::canonicalize(&dest).unwrap_or(dest.clone());

    Ok(ReducePdfResult {
        path: display_path(&served),
        before,
        after,
        wrote: true,
    })
}

/// Sort the way a person reads file names: `fig2` before `fig10`.
///
/// A digit run is compared by its length and then its digits, with leading
/// zeros dropped, so runs longer than a machine integer still order correctly
/// instead of all reading as zero.
fn natural_key(name: &str) -> Vec<(usize, String, String)> {
    let mut parts = Vec::new();
    let mut characters = name.chars().peekable();
    while characters.peek().is_some() {
        let digits: String =
            std::iter::from_fn(|| characters.next_if(char::is_ascii_digit)).collect();
        let text: String =
            std::iter::from_fn(|| characters.next_if(|c| !c.is_ascii_digit())).collect();
        let digits = digits.trim_start_matches('0').to_string();
        parts.push((digits.len(), digits, text.to_lowercase()));
    }
    parts
}

/// Every file of the same kind sitting next to this one, in reading order, so
/// the viewer can step through a folder of figures.
#[tauri::command]
fn siblings(path: String) -> Vec<String> {
    let path = PathBuf::from(path);
    let kind = kind_for(&path);
    let Some(directory) = path.parent() else {
        return Vec::new();
    };

    let mut entries: Vec<PathBuf> = std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|candidate| candidate.is_file() && kind_for(candidate) == kind)
        .collect();

    entries.sort_by_key(|candidate| {
        natural_key(&candidate.file_name().unwrap_or_default().to_string_lossy())
    });
    entries
        .into_iter()
        .map(|candidate| candidate.to_string_lossy().to_string())
        .collect()
}

/// The file this window was launched with, if any.
#[tauri::command]
fn initial_file(watched: State<'_, Watched>) -> Option<FileInfo> {
    let state = watched.0.lock().ok()?;
    state.path.as_deref().map(describe)
}

/// Files handed to the app before the frontend was listening. Calling this
/// also marks the frontend ready, so anything that arrives afterwards comes as
/// an `open-files` event instead.
#[tauri::command]
fn pending_files(watched: State<'_, Watched>) -> Vec<Opening> {
    let Ok(mut state) = watched.0.lock() else {
        return Vec::new();
    };
    state.ready = true;
    std::mem::take(&mut state.pending)
}

/// Hand files to the window, however they arrived: a Finder double-click or
/// `open -a pdf-next x.pdf` on macOS, or a second `pdf-next x.pdf` while the
/// first is running. Live when the frontend is listening; otherwise every
/// path waits for `pending_files`, and the first also becomes the launch file
/// if there is none yet, so the watcher has something to follow. The frontend
/// opens a path once however many times it hears it, so the overlap is free.
///
/// `focus` is what `--no-focus` turns off. A person handing over a file wants
/// the window; a script opening six figures in a row does not want the desktop
/// yanked six times, and the tabs are there when they look.
/// The paths of the files on the drag pasteboard, for a drop that arrived
/// with none.
///
/// macOS carries the names of dropped files on more than one pasteboard type.
/// The webview reads the older one, `NSFilenamesPboardType`, and hands over an
/// empty list when the drop carries only the current one. The pasteboard
/// itself still holds the names: it keeps its contents until the next drag
/// begins, and this runs one turn of the event loop after the drop, on the
/// thread that owns it.
///
/// Every other platform reads its own paths, so this answers with nothing.
#[cfg(target_os = "macos")]
fn dropped_paths() -> Vec<PathBuf> {
    use objc2::ClassType;
    use objc2_app_kit::{NSPasteboard, NSPasteboardNameDrag};
    use objc2_foundation::{NSArray, NSURL};

    // SAFETY: `NSPasteboardNameDrag` is AppKit's own name for the pasteboard a
    // drag is carried on. The classes asked for are a single AppKit class and
    // no reading options are given, so every object that comes back is an
    // NSURL. The handler runs on the main thread, which is where AppKit wants
    // the pasteboard read.
    let objects = unsafe {
        let board = NSPasteboard::pasteboardWithName(NSPasteboardNameDrag);
        let classes = NSArray::from_slice(&[NSURL::class()]);
        board.readObjectsForClasses_options(&classes, None)
    };
    let Some(objects) = objects else {
        return Vec::new();
    };

    let mut paths = Vec::new();
    for object in objects {
        let Ok(url) = object.downcast::<NSURL>() else {
            continue;
        };
        if !url.isFileURL() {
            continue;
        }
        // Finder can hand over a reference URL, `file:///.file/id=...`, whose
        // path is that literal string and not a name anything can open.
        let path = match url.filePathURL() {
            Some(file) => file.path(),
            None => url.path(),
        };
        if let Some(path) = path {
            paths.push(PathBuf::from(path.to_string()));
        }
    }
    paths
}

#[cfg(not(target_os = "macos"))]
fn dropped_paths() -> Vec<PathBuf> {
    Vec::new()
}

/// Let the webview accept a drop whose only name is a file URL.
///
/// tao registers the window for `NSFilenamesPboardType` only. A Finder drag
/// that carries just `NSPasteboardTypeFileURL` is then refused before the
/// pasteboard recovery can run: the cursor says "not allowed" and there is
/// no Drop event. Registering the current type on the webview — not the
/// window — is what lets wry take the drag. wry still hands over an empty
/// path list; `dropped_paths` fills it in.
///
/// The window must not gain this type. tao's `draggingEntered` unwraps the
/// older property list and would panic on a FileURL-only drop.
#[cfg(target_os = "macos")]
fn accept_file_url_drops(window: &tauri::WebviewWindow) {
    let _ = window.with_webview(|webview| {
        use objc2_app_kit::{NSPasteboardTypeFileURL, NSView};
        use objc2_foundation::NSArray;

        // SAFETY: Tauri's inner handle is the WKWebView, which is an NSView.
        // setup runs on the main thread, which is where AppKit wants this.
        unsafe {
            let view = &*webview.inner().cast::<NSView>();
            view.registerForDraggedTypes(&NSArray::from_slice(&[NSPasteboardTypeFileURL]));
        }
    });
}

fn deliver(app: &AppHandle, files: Vec<(PathBuf, Target)>, focus: bool) {
    let openings: Vec<Opening> = files
        .into_iter()
        .filter_map(|(path, target)| {
            let path = std::fs::canonicalize(path).ok()?;
            Some(Opening {
                path: display_path(&path),
                target,
            })
        })
        .collect();
    if openings.is_empty() {
        return;
    }
    let Some(watched) = app.try_state::<Watched>() else {
        return;
    };
    let ready = {
        let Ok(mut state) = watched.0.lock() else {
            return;
        };
        if !state.ready {
            if state.path.is_none() {
                if let Some(first) = openings.first() {
                    let path = PathBuf::from(&first.path);
                    drop(state);
                    let _ = adopt(&watched, path, true);
                    state = match watched.0.lock() {
                        Ok(state) => state,
                        Err(_) => return,
                    };
                }
            }
            state.pending.extend(openings.iter().cloned());
        }
        state.ready
    };
    if ready {
        let _ = app.emit("open-files", &openings);
    }
    if focus {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    }
}

// ── Markdown ──────────────────────────────────────────────────────────────

/// Markdown is a text format; anything bigger than this is not a document a
/// person is reading, and rendering it would only stall the reload loop.
const MARKDOWN_LIMIT: u64 = 10 * 1024 * 1024;

#[derive(Serialize)]
struct MarkdownDoc {
    html: String,
    raw: String,
    /// `sha256:` of the file's bytes, as stored in a review's `documentRevision`.
    digest: String,
}

/// CommonMark plus the GitHub extras people actually write, sanitized before
/// it crosses to the webview. The threat model is the same as for PDFs: the
/// attacker controls every byte of the file, and the rendered HTML lands in
/// the app origin — so scripts, event handlers and javascript: URLs must not
/// survive, and they don't: ammonia strips everything outside its allowlist.
/// Images are shown only when they are local files: a relative or absolute
/// path that resolves to a regular file of a known image type, at most 64 MiB.
/// Remote, `data:` and `file:` sources are refused, because a remote image
/// tells a server when the file is read, and the reader opened one file, not
/// the network. A refused image becomes its alt text in a marked placeholder.
/// Accepted paths go into the `embedded` set, which only the doc protocol
/// reads.
///
/// A relative link must not navigate the webview: a
/// click on `[notes](other.md)` would be a top-level navigation inside the
/// app origin, which the navigation guard allows, and the viewer would be
/// replaced by a blank page with no way back. Absolute links stay, and are
/// stopped by the guard when clicked.
///
/// Same-page links survive, because footnotes are made of them. Every id the
/// document carries is prefixed so it cannot collide with the viewer's own
/// elements, and fragment links are rewritten to match; the frontend scrolls
/// to them rather than letting them navigate.
const MARKDOWN_ID_PREFIX: &str = "md-";
const DRIVE_LETTERS: [&str; 26] = [
    "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p", "q", "r", "s",
    "t", "u", "v", "w", "x", "y", "z",
];

/// ammonia asks this about every relative URL. A fragment is pointed at the
/// prefixed id it will find in the cleaned document; any other relative path
/// is kept as written, for the frontend to resolve against the file's own
/// folder and open as a tab. Nothing here navigates: the click handler
/// intercepts every link, and the webview's navigation guard sits behind it.
fn keep_local_links(url: &str) -> Option<std::borrow::Cow<'_, str>> {
    let Some(fragment) = url.strip_prefix('#') else {
        return Some(std::borrow::Cow::Borrowed(url));
    };
    if fragment.is_empty() {
        return None;
    }
    Some(std::borrow::Cow::Owned(format!(
        "#{MARKDOWN_ID_PREFIX}{fragment}"
    )))
}

// Bounds apply before parsing and after writing, independently of the source-file
// limit. A minimum charge also caps the number of tiny equations per document.
const MATH_EXPRESSION_LIMIT: usize = 16 * 1024;
const MATH_SOURCE_BUDGET: usize = 256 * 1024;
const MATH_OUTPUT_BUDGET: usize = 4 * 1024 * 1024;
const MATH_MIN_CHARGE: usize = 256;
// A macro body can copy its argument and a macro can be called again and
// again, so a few KiB of source can expand to hundreds of MB before the output
// budget is checked. The converter's own limit is 1000 expansions, which still
// allows about 1.6 GB and two seconds from 12 KiB of source (measured on
// math-core 0.9.0). These two limits and the definition rules in
// `math_definitions_are_bounded` keep the work near the output budget.
const MATH_MAX_EXPANSIONS: u32 = 100;
const MATH_PARAMETER_LIMIT: usize = 32;
// Address space reserved for one conversion's recursion; pages are used only
// as deep as an equation nests. The deepest equation the limits allow (16 KiB
// of nested braces plus 100 expansions of a 512-byte body of braces) needed
// 51 MiB in a release build; this is five times that. A debug build needs
// about 18 times as much, so there the deepest of these overflow.
const MATH_STACK_BYTES: usize = 256 * 1024 * 1024;

struct MathBudget {
    source: usize,
    output: usize,
}

impl Default for MathBudget {
    fn default() -> Self {
        Self {
            source: MATH_SOURCE_BUDGET,
            output: MATH_OUTPUT_BUDGET,
        }
    }
}

/// One converter per document. A `\newcommand` stays defined for the equations
/// after it, equation numbers count across the file, and `\eqref` finds its
/// `\label`. Labels get their own id prefix so they cannot meet a footnote or
/// a heading. A command it does not know is shown as red text and the rest of
/// the equation still renders. No annotation, which would carry the TeX source
/// through unescaped.
fn math_converter() -> math_core::LatexToMathML {
    let config = math_core::MathCoreConfig {
        global_group: true,
        ignore_unknown_commands: true,
        annotation: false,
        max_expansions: math_core::MaxExpansions(MATH_MAX_EXPANSIONS),
        id_prefix: "math:".into(),
        ..Default::default()
    };
    math_core::LatexToMathML::new(config, Vec::new()).expect("no custom macros to parse")
}

/// math-core 0.9.1 accepts a display environment after any leading definitions.
/// Decide before conversion, so probes never change macros or equation numbers.
/// A definition must store a nestable body even if it first expands pages later.
fn math_layout(tex: &str, mode: math_core::MathDisplay) -> (String, math_core::MathDisplay) {
    use math_core::MathDisplay;
    let tex = tex.trim();
    let mut tokens = TexTokens { rest: tex };
    let mut result = String::with_capacity(tex.len());
    let mut copied = 0;
    let first = math_expression_start(tex);
    let mut opening = None;
    // Delimiters must close in order, even across separate macro bodies.
    #[derive(PartialEq)]
    enum Group<'a> {
        Brace,
        Explicit,
        Environment(&'a str),
    }
    let mut groups = Vec::new();
    while let Some(token) = tokens.next() {
        let cmd = match token {
            TexToken::Char('{') => {
                groups.push(Group::Brace);
                continue;
            }
            TexToken::Command("begingroup") => {
                groups.push(Group::Explicit);
                continue;
            }
            TexToken::Char('}') | TexToken::Command("endgroup") => {
                let group = match token {
                    TexToken::Char(_) => Group::Brace,
                    TexToken::Command(_) => Group::Explicit,
                };
                if groups.pop() != Some(group) {
                    return (tex.to_owned(), mode);
                }
                continue;
            }
            TexToken::Command(cmd @ ("begin" | "end")) => cmd,
            _ => continue,
        };
        let start = tex.len() - tokens.rest.len() - cmd.len() - 1;
        let Some(after) = tokens.rest.trim_start().strip_prefix('{') else {
            continue;
        };
        let Some((name, tail)) = after.split_once('}') else {
            continue;
        };
        if cmd == "begin" {
            groups.push(Group::Environment(name));
        } else if groups.pop() != Some(Group::Environment(name)) {
            return (tex.to_owned(), mode);
        }
        let (open, close) = match name.strip_suffix('*').unwrap_or(name) {
            "align" => (r"\begin{aligned}", r"\end{aligned}"),
            "gather" | "multline" => (r"\begin{gathered}", r"\end{gathered}"),
            "equation" => ("{", "}"),
            _ => continue,
        };
        result.push_str(&tex[copied..start]);
        tokens.rest = tail;
        copied = tex.len() - tail.len();
        // Only the matching close can tell us whether this is the whole
        // expression. A macro inside it may contain the same environment.
        if cmd == "begin" && first == Some(start) {
            let from = result.len();
            result.push_str(r"\begin{");
            result.push_str(name);
            result.push('}');
            opening = Some(from..result.len());
            continue;
        }
        if let Some(range) = opening.take_if(|_| groups.is_empty()) {
            if tokens.clone().next_solid().is_none() {
                result.push_str(r"\end{");
                result.push_str(name);
                result.push('}');
                result.push_str(tail);
                return (result, MathDisplay::Block);
            }
            result.replace_range(range, open);
        }
        result.push_str(if cmd == "begin" { open } else { close });
    }
    if !groups.is_empty() {
        return (tex.to_owned(), mode);
    }
    result.push_str(&tex[copied..]);
    (result, mode)
}

fn math_source(tex: &str) -> String {
    let mut fallback = String::from("<code>");
    html_escape_into(&mut fallback, tex);
    fallback.push_str("</code>");
    fallback
}

// The commands that define a macro which the definition rules below can read.
const MATH_DEFINERS: [&str; 4] = ["newcommand", "renewcommand", "providecommand", "def"];
// Other ways to define or alias a command. An equation with one of these is
// shown as source: their expansion is not bounded by the rules below.
const MATH_REFUSED_DEFINERS: [&str; 9] = [
    "edef",
    "gdef",
    "xdef",
    "let",
    "futurelet",
    "global",
    "newenvironment",
    "renewenvironment",
    "DeclareMathOperator",
];
const MATH_BODY_LIMIT: usize = 512;

/// TeX source split into commands and single characters the way the
/// converter's lexer splits it: a command is a run of ASCII letters with an
/// optional `*`, or one other character, and a `%` hides the rest of its line.
#[derive(Clone)]
struct TexTokens<'a> {
    rest: &'a str,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum TexToken<'a> {
    Command(&'a str),
    Char(char),
}

impl<'a> Iterator for TexTokens<'a> {
    type Item = TexToken<'a>;

    fn next(&mut self) -> Option<TexToken<'a>> {
        loop {
            let mut chars = self.rest.chars();
            let first = chars.next()?;
            if first == '%' {
                let line_end = self.rest.find('\n').map_or(self.rest.len(), |at| at + 1);
                self.rest =
                    self.rest[line_end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
                continue;
            }
            if first != '\\' {
                self.rest = chars.as_str();
                return Some(TexToken::Char(first));
            }
            let after = &self.rest[1..];
            let mut end = after
                .find(|c: char| !c.is_ascii_alphabetic())
                .unwrap_or(after.len());
            if after[end..].starts_with('*') {
                end += 1;
            }
            if end == 0 {
                end = after.chars().next().map_or(0, char::len_utf8);
            }
            let (name, rest) = after.split_at(end);
            self.rest = rest;
            return Some(TexToken::Command(name));
        }
    }
}

impl<'a> TexTokens<'a> {
    /// The next token that is not white space.
    fn next_solid(&mut self) -> Option<TexToken<'a>> {
        self.find(|token| !matches!(token, TexToken::Char(c) if c.is_ascii_whitespace()))
    }

    fn peek_solid(&self) -> Option<TexToken<'a>> {
        self.clone().next_solid()
    }
}

fn is_math_definer(name: &str) -> bool {
    let base = name.trim_end_matches('*');
    MATH_DEFINERS.contains(&base) || MATH_REFUSED_DEFINERS.contains(&base)
}

/// Whether every macro definition in an equation keeps its expansion small.
/// The converter copies a macro argument as often as the body names it and
/// counts only expansions, so one `\newcommand{\a}[1]{\a{#1#1}}` doubles its
/// argument each time. Here a body may name each parameter once and hold at
/// most `MATH_BODY_LIMIT` bytes, so each expansion adds at most that much.
fn math_definitions_are_bounded(tex: &str) -> bool {
    let mut tokens = TexTokens { rest: tex };
    while let Some(token) = tokens.next() {
        let TexToken::Command(name) = token else {
            continue;
        };
        if !is_math_definer(name) {
            continue;
        }
        if !MATH_DEFINERS.contains(&name) || !math_definition_is_bounded(&mut tokens, name == "def")
        {
            return false;
        }
    }
    true
}

/// Reads one definition after its command: `{\name}` or `\name`, then `[n]`
/// for the LaTeX forms or `#1#2…` for `\def`, then a braced body. The
/// converter has no default argument, so `[default]` is refused here.
fn math_definition_is_bounded(tokens: &mut TexTokens, plain_def: bool) -> bool {
    let braced = !plain_def && tokens.peek_solid() == Some(TexToken::Char('{'));
    if braced {
        tokens.next_solid();
    }
    if !matches!(tokens.next_solid(), Some(TexToken::Command(_))) {
        return false;
    }
    if braced && tokens.next_solid() != Some(TexToken::Char('}')) {
        return false;
    }
    let mut parameters = 0;
    if plain_def {
        while tokens.peek_solid() == Some(TexToken::Char('#')) {
            tokens.next_solid();
            parameters += 1;
            if tokens.next() != char::from_digit(parameters, 10).map(TexToken::Char) {
                return false;
            }
        }
    } else if tokens.peek_solid() == Some(TexToken::Char('[')) {
        tokens.next_solid();
        let Some(TexToken::Char(digit @ '1'..='9')) = tokens.next_solid() else {
            return false;
        };
        parameters = digit.to_digit(10).unwrap_or(0);
        if tokens.next_solid() != Some(TexToken::Char(']')) {
            return false;
        }
    }
    if tokens.next_solid() != Some(TexToken::Char('{')) {
        return false;
    }
    let start = tokens.rest.len();
    let mut depth = 0usize;
    let mut used = 0u16;
    loop {
        let before = tokens.rest.len();
        match tokens.next() {
            None => return false,
            Some(TexToken::Char('{')) => depth += 1,
            Some(TexToken::Char('}')) if depth == 0 => return start - before <= MATH_BODY_LIMIT,
            Some(TexToken::Char('}')) => depth -= 1,
            Some(TexToken::Char('#')) => {
                let Some(TexToken::Char(digit)) = tokens.next() else {
                    return false;
                };
                let bit = match digit.to_digit(10) {
                    Some(n @ 1..) if n <= parameters => 1u16 << n,
                    _ => return false,
                };
                if used & bit != 0 {
                    return false;
                }
                used |= bit;
            }
            Some(TexToken::Command(name)) if is_math_definer(name) => return false,
            Some(_) => {}
        }
    }
}

/// One TeX equation as MathML, for the sanitizer to read like any other
/// markup. Nothing here is trusted on its own: the result is cleaned with the
/// rest of the document against the MathML allowlist below. A macro that
/// calls itself stops at the converter's expansion limit; an equation that
/// fails, or whose markup would overrun the document's output budget, is
/// shown as its escaped source.
fn render_math(
    converter: &mut math_core::LatexToMathML,
    tex: &str,
    display: bool,
    budget: &mut MathBudget,
) -> String {
    use math_core::MathDisplay;
    let charge = tex.len().max(MATH_MIN_CHARGE);
    if tex.len() > MATH_EXPRESSION_LIMIT || charge > budget.source || budget.output == 0 {
        return math_source(tex);
    }
    budget.source -= charge;
    if tex.bytes().filter(|&byte| byte == b'#').count() > MATH_PARAMETER_LIMIT
        || !math_definitions_are_bounded(tex)
    {
        return math_source(tex);
    }

    // The converter has no `split`; `aligned` lays out the same inside an equation.
    let mut converted = tex
        .replace(r"\begin{split}", r"\begin{aligned}")
        .replace(r"\end{split}", r"\end{aligned}");
    let mut explicit_tag: Option<ExplicitTag> = None;
    if display {
        match prepare_display_math(&converted) {
            Ok((next_tex, tag)) => {
                converted = next_tex;
                explicit_tag = tag;
            }
            Err(()) => return math_source(tex),
        }
    }
    let mode = if display {
        MathDisplay::Block
    } else {
        MathDisplay::Inline
    };
    let (converted, mode) = if converted.contains(r"\begin") {
        math_layout(&converted, mode)
    } else {
        (converted, mode)
    };
    // The converter recurses once per nesting level, and a 16 KiB equation can
    // nest thousands deep: more than a worker thread's stack. It converts on a
    // thread of its own with room for that. A thread that cannot start, or a
    // panic there, ends as source for this equation only.
    let converted = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(MATH_STACK_BYTES)
            .spawn_scoped(scope, || {
                converter.convert_with_global_state(&converted, mode)
            })
            .ok()?
            .join()
            .ok()
    });
    let Some(Ok(result)) = converted else {
        return math_source(tex);
    };
    let mathml = match explicit_tag {
        Some(tag) => wrap_math_tag(&result.mathml, &tag.label, tag.id.as_deref()),
        None if !display && mode == MathDisplay::Block => {
            result
                .mathml
                .replacen(r#"<math display="block">"#, "<math>", 1)
        }
        None => result.mathml,
    };
    // Markup that is discarded still counts against the document's budget.
    let fits = mathml.len() <= budget.output;
    budget.output = budget.output.saturating_sub(mathml.len());
    if fits {
        mathml
    } else {
        math_source(tex)
    }
}

#[derive(Clone, Debug)]
struct ExplicitTag {
    label: String,
    id: Option<String>,
}

/// Extract an explicit `\tag{...}` or `\tag*{...}` from display math, or wrap
/// plain display math into `\begin{equation}...\end{equation}` so `math-core`
/// numbers display equations and links `\eqref{...}`.
fn prepare_display_math(tex: &str) -> Result<(String, Option<ExplicitTag>), ()> {
    if let Some((cleaned, tag)) = extract_math_tag(tex)? {
        return Ok((cleaned, Some(tag)));
    }
    let has_suppress = tex.contains(r"\notag") || tex.contains(r"\nonumber");
    let has_outer_env = [
        r"\begin{equation",
        r"\begin{align",
        r"\begin{gather",
        r"\begin{multline",
    ]
    .iter()
    .any(|env| tex.contains(env));
    if has_suppress && !has_outer_env {
        let cleaned = tex.replace(r"\notag", "").replace(r"\nonumber", "");
        return Ok((cleaned, None));
    }
    if !has_suppress && !has_outer_env && math_expression_start(tex).is_some() {
        return Ok((format!(r"\begin{{equation}}{tex}\end{{equation}}"), None));
    }
    Ok((tex.to_string(), None))
}

/// First visible token after comments, whitespace and complete macro definitions.
fn math_expression_start(tex: &str) -> Option<usize> {
    let mut tokens = TexTokens { rest: tex };
    while let Some(token) = tokens.next_solid() {
        let end = tex.len() - tokens.rest.len();
        match token {
            TexToken::Command(name)
                if MATH_DEFINERS.contains(&name)
                    && math_definition_is_bounded(&mut tokens, name == "def") => {}
            TexToken::Command(name) => return Some(end - name.len() - 1),
            TexToken::Char(c) => return Some(end - c.len_utf8()),
        }
    }
    None
}

fn extract_braced_command(tex: &str, prefix: &str) -> Result<Option<(usize, usize, String)>, ()> {
    let mut search_from = 0usize;
    let start = loop {
        let Some(rel) = tex[search_from..].find(prefix) else {
            return Ok(None);
        };
        let pos = search_from + rel;
        let next_char = tex[pos + prefix.len()..].chars().next();
        // Skip longer command names that merely share a prefix (e.g. `\tagx` vs `\tag`).
        if next_char.is_some_and(|c| c.is_ascii_alphabetic()) {
            search_from = pos + prefix.len();
            continue;
        }
        break pos;
    };
    let after_cmd = &tex[start + prefix.len()..];
    let ws = after_cmd.len() - after_cmd.trim_start().len();
    let brace_open = start + prefix.len() + ws;
    if !tex[brace_open..].starts_with('{') {
        return Err(());
    }
    let body_start = brace_open + 1;
    let mut depth = 1usize;
    let mut end = body_start;
    for (offset, ch) in tex[body_start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = body_start + offset;
                    break;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err(());
    }
    let content = tex[body_start..end].trim().to_string();
    if content.is_empty() || content.contains(['<', '>', '{', '}', '\\']) {
        return Err(());
    }
    Ok(Some((start, end + 1, content)))
}

fn extract_math_tag(tex: &str) -> Result<Option<(String, ExplicitTag)>, ()> {
    let (starred, found) = if tex.contains(r"\tag*") {
        (true, extract_braced_command(tex, r"\tag*")?)
    } else if tex.contains(r"\tag") {
        (false, extract_braced_command(tex, r"\tag")?)
    } else {
        (false, None)
    };
    let Some((start, end, raw_tag)) = found else {
        return Ok(None);
    };
    let mut cleaned = format!("{}{}", &tex[..start], &tex[end..]);
    let mut label_id = None;
    if let Ok(Some((l_start, l_end, lbl))) = extract_braced_command(&cleaned, r"\label") {
        cleaned = format!("{}{}", &cleaned[..l_start], &cleaned[l_end..]);
        let encoded: String =
            percent_encoding::utf8_percent_encode(&lbl, FRAGMENT_ESCAPES).to_string();
        label_id = Some(encoded);
    }
    for env in ["equation*", "equation"] {
        let trimmed = cleaned.trim();
        let begin = format!("\\begin{{{env}}}");
        let end = format!("\\end{{{env}}}");
        if let Some(inner) = trimmed
            .strip_prefix(&begin)
            .and_then(|s| s.strip_suffix(&end))
        {
            cleaned = inner.to_string();
            break;
        }
    }
    for env in ["equation", "align", "gather", "multline"] {
        cleaned = cleaned
            .replace(&format!("\\begin{{{env}}}"), &format!("\\begin{{{env}*}}"))
            .replace(&format!("\\end{{{env}}}"), &format!("\\end{{{env}*}}"));
    }
    let label = if starred {
        raw_tag
    } else {
        format!("({raw_tag})")
    };
    Ok(Some((
        cleaned,
        ExplicitTag {
            label,
            id: label_id,
        },
    )))
}

fn wrap_math_tag(mathml: &str, tag_label: &str, label_id: Option<&str>) -> String {
    const OPEN: &str = "<math display=\"block\">";
    const CLOSE: &str = "</math>";
    let Some(inner) = mathml
        .strip_prefix(OPEN)
        .and_then(|s| s.strip_suffix(CLOSE))
    else {
        return mathml.to_string();
    };
    let mut out = String::with_capacity(mathml.len() + 180);
    out.push_str(OPEN);
    out.push_str("<mtable displaystyle=\"true\" style=\"width: 100%\"><mtr><mtd style=\"width: 50%\"></mtd><mtd>");
    out.push_str(inner);
    out.push_str("</mtd><mtd style=\"width: 50%; justify-items: right\"");
    if let Some(id) = label_id {
        out.push_str(" id=\"math:");
        html_escape_into(&mut out, id);
        out.push('"');
    }
    out.push_str("><mtext>");
    html_escape_into(&mut out, tag_label);
    out.push_str("</mtext></mtd></mtr></mtable>");
    out.push_str(CLOSE);
    out
}

fn html_escape_into(out: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
}

/// The MathML elements the converter writes and the attributes it sets on
/// each, found by converting a wide list of equations (see
/// `mathml_allowlist_matches_the_converter`). `style` is the only attribute
/// that could say more than it should, and it is filtered below. There is no
/// `href`: the one link an equation makes, `\eqref`, is an ordinary `<a>` in
/// an `<mtext>`.
const MATHML: [(&str, &[&str]); 25] = [
    ("math", &["display"]),
    ("menclose", &["notation"]),
    ("merror", &[]),
    (
        "mfrac",
        &["displaystyle", "linethickness", "scriptlevel", "style"],
    ),
    ("mi", &["mathvariant"]),
    ("mmultiscripts", &[]),
    ("mn", &[]),
    (
        "mo",
        &[
            "form",
            "lspace",
            "maxsize",
            "minsize",
            "movablelimits",
            "rspace",
            "stretchy",
            "symmetric",
        ],
    ),
    ("mover", &["accent"]),
    ("mpadded", &["height", "style", "voffset", "width"]),
    ("mphantom", &[]),
    ("mprescripts", &[]),
    ("mroot", &[]),
    ("mrow", &["displaystyle", "scriptlevel", "style"]),
    ("mspace", &["style", "width"]),
    ("msqrt", &[]),
    ("msub", &[]),
    ("msubsup", &[]),
    ("msup", &[]),
    ("mtable", &["displaystyle", "scriptlevel", "style"]),
    ("mtd", &["id", "style"]),
    ("mtext", &[]),
    ("mtr", &[]),
    ("munder", &["accentunder"]),
    ("munderover", &[]),
];

/// The fence tags the frontend colours (src/code-colour.mjs TAGS). The class
/// stays on `code` for these and nothing else, so a document cannot put its
/// own class names on the page.
const CODE_CLASSES: [&str; 35] = [
    "language-python",
    "language-py",
    "language-c",
    "language-h",
    "language-cpp",
    "language-hpp",
    "language-cc",
    "language-cxx",
    "language-rust",
    "language-rs",
    "language-fortran",
    "language-f90",
    "language-f95",
    "language-f",
    "language-julia",
    "language-jl",
    "language-bash",
    "language-sh",
    "language-zsh",
    "language-shell",
    "language-console",
    "language-toml",
    "language-yaml",
    "language-yml",
    "language-json",
    "language-latex",
    "language-tex",
    "language-matlab",
    "language-makefile",
    "language-mk",
    "language-cmake",
    "language-diff",
    "language-patch",
    "language-javascript",
    "language-js",
];

/// The class names the converter writes, by element: red text for an unknown
/// command, the strokes of a crossed-out term, and the two `\textsf` and
/// `\textrm` spans inside text.
const MATHML_CLASSES: [(&str, &[&str]); 3] = [
    ("merror", &["math-core-unknown-cmd"]),
    (
        "mrow",
        &[
            "menclose-updiagonalstrike",
            "menclose-downdiagonalstrike",
            "menclose-phasorangle",
        ],
    ),
    (
        "span",
        &["math-core-sans-serif-font", "math-core-serif-font"],
    ),
];

const MATH_STYLE_PROPERTIES: [&str; 11] = [
    "border-right",
    "border-top",
    "color",
    "justify-items",
    "margin-left",
    "padding-bottom",
    "padding-left",
    "padding-right",
    "padding-top",
    "text-align",
    "width",
];

/// The only inline styles that pass: a column alignment on a table cell, the
/// small capitals of `\textsc`, and the handful of declarations the converter
/// writes on MathML elements. Each is a known property with a value made of
/// nothing but letters, digits, spaces and the punctuation a colour or a
/// length needs.
fn keep_known_styles<'a>(
    element: &str,
    attribute: &str,
    value: &'a str,
) -> Option<std::borrow::Cow<'a, str>> {
    if attribute != "style" {
        return Some(std::borrow::Cow::Borrowed(value));
    }
    if matches!(element, "th" | "td") {
        return matches!(
            value,
            "text-align: left" | "text-align: center" | "text-align: right"
        )
        .then_some(std::borrow::Cow::Borrowed(value));
    }
    if element == "span" {
        return (value == "font-variant-caps: small-caps")
            .then_some(std::borrow::Cow::Borrowed(value));
    }
    if !MATHML.iter().any(|(tag, _)| *tag == element) {
        return None;
    }
    let every_declaration_known = value.split(';').all(|declaration| {
        let declaration = declaration.trim();
        if declaration.is_empty() {
            return true;
        }
        let Some((property, rest)) = declaration.split_once(':') else {
            return false;
        };
        let known = MATH_STYLE_PROPERTIES.contains(&property.trim());
        let plain = rest.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '-' | '#' | '(' | ')' | '%')
        });
        known && plain
    });
    every_declaration_known.then_some(std::borrow::Cow::Borrowed(value))
}

/// Compute byte offsets of line starts (1-based line numbers).
/// Treats both "\n" and "\r\n" as line separators.
fn line_start_offsets(source: &str) -> Vec<usize> {
    let mut offsets = vec![0]; // Line 1 starts at byte 0
    let mut i = 0;
    let bytes = source.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            offsets.push(i + 1);
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'\r' && bytes[i + 1] == b'\n' {
            offsets.push(i + 2);
            i += 2;
        } else {
            i += 1;
        }
    }
    offsets
}

/// Find the 1-based line number for a byte offset.
fn line_at_offset(offsets: &[usize], offset: usize) -> usize {
    match offsets.binary_search(&offset) {
        Ok(idx) => idx + 1,
        Err(idx) => {
            if idx == 0 {
                1
            } else {
                idx
            }
        }
    }
}

/// Check if raw HTML contains "data-line" (case-insensitive).
/// Our injected anchors are the only HTML allowed to carry data-line attributes.
fn hides_anchor(html: &str) -> bool {
    html.to_ascii_lowercase().contains("data-line")
}

type OffsetEvent<'a> = (pulldown_cmark::Event<'a>, std::ops::Range<usize>);

/// GitHub's other way to write display math: a fenced block whose info string
/// is `math`. It becomes the same event as `$$…$$`; every other fence, and
/// any `$` inside one, stays code. Bare LaTeX display environments
/// (`\begin{equation}…\end{equation}`, `\begin{align}…\end{align}`, etc.)
/// written as a paragraph are also promoted to display math from the raw slice.
fn math_fences<'a>(source: &'a str, events: Vec<OffsetEvent<'a>>) -> Vec<OffsetEvent<'a>> {
    use pulldown_cmark::{CodeBlockKind, Event, Tag, TagEnd};
    const ENVS: [&str; 8] = [
        "equation",
        "equation*",
        "align",
        "align*",
        "gather",
        "gather*",
        "multline",
        "multline*",
    ];
    let mut out = Vec::with_capacity(events.len());
    let mut open: Option<(std::ops::Range<usize>, String)> = None;
    let mut skip_paragraph = false;
    for (event, range) in events {
        if skip_paragraph {
            if matches!(event, Event::End(TagEnd::Paragraph)) {
                skip_paragraph = false;
            }
            continue;
        }
        match (open.as_mut(), event) {
            (Some((_, tex)), Event::Text(text)) => tex.push_str(&text),
            (Some(_), Event::End(TagEnd::CodeBlock)) => {
                let (start, mut tex) = open.take().expect("matched Some above");
                tex.truncate(tex.trim_end().len());
                out.push((Event::DisplayMath(tex.into()), start));
            }
            (None, Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))))
                if info.split_whitespace().next() == Some("math") =>
            {
                open = Some((range, String::new()));
            }
            (None, Event::Start(Tag::Paragraph)) => {
                let slice = source.get(range.clone()).unwrap_or("").trim();
                let is_math_env = ENVS.iter().any(|env| {
                    let begin = format!("\\begin{{{env}}}");
                    let end = format!("\\end{{{env}}}");
                    slice.starts_with(&begin) && slice.ends_with(&end)
                });
                if is_math_env {
                    skip_paragraph = true;
                    out.push((Event::DisplayMath(slice.into()), range));
                } else {
                    out.push((Event::Start(Tag::Paragraph), range));
                }
            }
            (_, event) => out.push((event, range)),
        }
    }
    out
}

/// GitHub's heading ids, so `[see](#results)` finds `## Results`: lower case,
/// spaces to `-`, other punctuation dropped, and `-1`, `-2` on repeats. The
/// sanitizer adds the `md-` prefix to the id and to the links that point at it.
fn name_headings(events: &mut [OffsetEvent<'_>]) {
    use pulldown_cmark::{Event, Tag, TagEnd};
    let mut seen = std::collections::HashMap::<String, usize>::new();
    let mut used = HashSet::new();
    for start in 0..events.len() {
        if !matches!(
            &events[start].0,
            Event::Start(Tag::Heading { id: None, .. })
        ) {
            continue;
        }
        let mut slug = String::new();
        for (event, _) in &events[start + 1..] {
            match event {
                Event::End(TagEnd::Heading(_)) => break,
                Event::Text(text) | Event::Code(text) => {
                    for c in text.chars().flat_map(char::to_lowercase) {
                        if c.is_alphanumeric() || c == '-' || c == '_' {
                            slug.push(c);
                        } else if c == ' ' {
                            slug.push('-');
                        }
                    }
                }
                _ => {}
            }
        }
        // `Foo`, `Foo`, `Foo-1` must not share `foo-1`, so every id given
        // out is kept and the suffix grows until the id is free.
        let count = seen.entry(slug.clone()).or_insert(0);
        let mut id = slug.clone();
        while !used.insert(id.clone()) {
            *count += 1;
            id = format!("{slug}-{count}");
        }
        slug = id;
        if let Event::Start(Tag::Heading { id, .. }) = &mut events[start].0 {
            *id = Some(slug.into());
        }
    }
}

/// Bare web addresses in prose become links, as on GitHub: `http://`,
/// `https://` and `www.` runs, never inside code, math or an existing link.
/// Trailing punctuation and an unmatched `)` stay outside the link.
/// A size written after an image, `{width=60%}`, as an HTML size: a percent,
/// or whole pixels. Absolute units are converted at 96 pixels per inch.
fn figure_size(value: &str) -> Option<String> {
    let value = value.trim_matches(|c| c == '"' || c == '\'');
    let split = value
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(value.len());
    let (number, unit) = value.split_at(split);
    let amount: f64 = number
        .parse()
        .ok()
        .filter(|n: &f64| n.is_finite() && *n > 0.0)?;
    let pixels = |scale: f64| {
        let px = (amount * scale).round();
        (1.0..=20_000.0).contains(&px).then(|| format!("{px}"))
    };
    match unit {
        "%" => (amount <= 100.0).then(|| format!("{}%", amount.round().max(1.0))),
        "" | "px" => pixels(1.0),
        "cm" => pixels(96.0 / 2.54),
        "mm" => pixels(96.0 / 25.4),
        "in" => pixels(96.0),
        "pt" => pixels(96.0 / 72.0),
        _ => None,
    }
}

/// `{width=60% height=4cm .left}` read the way Pandoc and Quarto read it:
/// `key=value` pairs and `.class` / `#id` words. Only `width`, `height` and
/// the classes `.left`, `.right` and `.center` mean something here; anything
/// that is not shaped like an attribute block leaves the text alone.
fn figure_attributes(block: &str) -> Option<Vec<(&'static str, String)>> {
    let inner = block.strip_prefix('{')?.strip_suffix('}')?;
    if inner.contains(['\n', '{', '}', '<', '>']) || inner.trim().is_empty() {
        return None;
    }
    let mut found = Vec::new();
    for word in inner.split_whitespace() {
        if let Some(class) = word.strip_prefix('.') {
            if let Some(align) = ["left", "right", "center"]
                .into_iter()
                .find(|a| *a == class)
            {
                found.push(("align", align.to_string()));
            }
        } else if word.starts_with('#') {
            // An identifier is for cross-references elsewhere; nothing to draw.
        } else if let Some((key, value)) = word.split_once('=') {
            match key {
                "width" | "height" => {
                    if let Some(size) = figure_size(value) {
                        found.push((if key == "width" { "width" } else { "height" }, size));
                    }
                }
                _ if key
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') => {}
                _ => return None,
            }
        } else {
            return None;
        }
    }
    Some(found)
}

/// Images written with Pandoc attributes, `![Wake](fig.png){width=60% .left}`,
/// become a raw `<img>` with those attributes, which then goes through the
/// sanitizer and the image judge like any other. The attribute text is
/// removed from the page.
fn image_attributes(events: Vec<OffsetEvent<'_>>) -> Vec<OffsetEvent<'_>> {
    use pulldown_cmark::{CowStr, Event, Tag, TagEnd};
    let mut out: Vec<OffsetEvent<'_>> = Vec::with_capacity(events.len());
    let mut index = 0;
    while index < events.len() {
        let (event, range) = &events[index];
        let Event::Start(Tag::Image {
            dest_url, title, ..
        }) = event
        else {
            out.push(events[index].clone());
            index += 1;
            continue;
        };
        let Some(end) = events[index..]
            .iter()
            .position(|(event, _)| matches!(event, Event::End(TagEnd::Image)))
            .map(|offset| index + offset)
        else {
            out.push(events[index].clone());
            index += 1;
            continue;
        };
        let attributes = match events.get(end + 1) {
            Some((Event::Text(text), _)) if text.starts_with('{') => text
                .find('}')
                .and_then(|close| figure_attributes(&text[..=close]).map(|found| (close, found))),
            _ => None,
        };
        let Some((close, found)) = attributes else {
            out.extend(events[index..=end].iter().cloned());
            index = end + 1;
            continue;
        };
        let alt: String = events[index + 1..end]
            .iter()
            .filter_map(|(event, _)| match event {
                Event::Text(text) | Event::Code(text) => Some(text.as_ref()),
                Event::SoftBreak | Event::HardBreak => Some(" "),
                _ => None,
            })
            .collect();
        let mut tag = format!(
            r#"<img src="{}" alt="{}""#,
            escape_attribute(dest_url),
            escape_attribute(&alt)
        );
        if !title.is_empty() {
            tag.push_str(&format!(r#" title="{}""#, escape_attribute(title)));
        }
        for (name, value) in found {
            tag.push_str(&format!(r#" {name}="{value}""#));
        }
        tag.push('>');
        out.push((Event::InlineHtml(CowStr::from(tag)), range.clone()));
        let (Event::Text(text), after) = &events[end + 1] else {
            unreachable!("checked above");
        };
        let rest = &text[close + 1..];
        if !rest.is_empty() {
            let start = after.start + close + 1;
            out.push((
                Event::Text(CowStr::from(rest.to_string())),
                start.min(after.end)..after.end,
            ));
        }
        index = end + 2;
    }
    out
}

fn link_bare_urls(events: Vec<OffsetEvent<'_>>) -> Vec<OffsetEvent<'_>> {
    use pulldown_cmark::{Event, LinkType, Tag, TagEnd};
    let mut out = Vec::with_capacity(events.len());
    let mut shielded = 0usize;
    for (event, range) in events {
        match &event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_)) => shielded += 1,
            Event::End(TagEnd::Link | TagEnd::Image | TagEnd::CodeBlock) => {
                shielded = shielded.saturating_sub(1)
            }
            Event::InlineHtml(tag) if tag.to_ascii_lowercase().starts_with("<a") => shielded += 1,
            Event::InlineHtml(tag) if tag.to_ascii_lowercase().starts_with("</a") => {
                shielded = shielded.saturating_sub(1)
            }
            _ => {}
        }
        let Event::Text(text) = &event else {
            out.push((event, range));
            continue;
        };
        if shielded > 0 {
            out.push((event, range));
            continue;
        }
        let spans = bare_urls(text);
        if spans.is_empty() {
            out.push((event, range));
            continue;
        }
        let mut last = 0;
        for (from, to) in spans {
            if from > last {
                out.push((
                    Event::Text(text[last..from].to_string().into()),
                    range.clone(),
                ));
            }
            let shown = &text[from..to];
            let dest = if shown.starts_with("www.") {
                format!("https://{shown}")
            } else {
                shown.to_string()
            };
            out.push((
                Event::Start(Tag::Link {
                    link_type: LinkType::Autolink,
                    dest_url: dest.into(),
                    title: "".into(),
                    id: "".into(),
                }),
                range.clone(),
            ));
            out.push((Event::Text(shown.to_string().into()), range.clone()));
            out.push((Event::End(TagEnd::Link), range.clone()));
            last = to;
        }
        if last < text.len() {
            out.push((Event::Text(text[last..].to_string().into()), range));
        }
    }
    out
}

/// Byte spans of the web addresses in `text`, found in one forward pass.
fn bare_urls(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        // The prefixes are ASCII, so a match starts on a character boundary.
        let Some(prefix) = ["https://", "http://", "www."]
            .into_iter()
            .find(|prefix| bytes[at..].starts_with(prefix.as_bytes()))
        else {
            at += 1;
            continue;
        };
        let from = at;
        let after_word = text[..from]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_whitespace() || "([{<\"'*_~".contains(c));
        let mut to = from
            + text[from..]
                .find(|c: char| c.is_whitespace() || c == '<')
                .unwrap_or(text.len() - from);
        let opens = text[from..to].matches('(').count();
        let mut closes = text[from..to].matches(')').count();
        loop {
            match text[from..to].chars().next_back() {
                Some(c) if ".,:;!?'\"*_~".contains(c) => to -= c.len_utf8(),
                Some(')') if closes > opens => {
                    to -= 1;
                    closes -= 1;
                }
                _ => break,
            }
        }
        if after_word && to > from + prefix.len() {
            spans.push((from, to));
        }
        at = to.max(from + prefix.len());
    }
    spans
}

fn render_markdown(source: &str, base: &Path) -> Rendered {
    use pulldown_cmark::{html, Event, Options, Parser, Tag};
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_SMART_PUNCTUATION);
    options.insert(Options::ENABLE_MATH);

    let line_offsets = line_start_offsets(source);

    // `$…$` and `$$…$$` become MathML in the same stream, and the sanitizer
    // reads them along with everything else.
    let mut rendered = String::with_capacity(source.len() + source.len() / 2);
    // Adjacent text is merged first, so a URL or heading is never split at a `_`.
    let mut merged: Vec<_> = pulldown_cmark::TextMergeWithOffset::new(
        Parser::new_ext(source, options).into_offset_iter(),
    )
    .collect();
    name_headings(&mut merged);
    let events_with_offset = image_attributes(link_bare_urls(math_fences(source, merged)));
    let mut math_budget = MathBudget::default();
    let mut converter = math_converter();

    let events = events_with_offset.into_iter().flat_map(|(event, range)| {
        let mut result = vec![];

        // Handle Start tags: order depends on tag type.
        // For Table, anchor comes before Start (can't be first child of <table>).
        // For other block tags, anchor comes after Start (first child of <p>, <li>, etc.).
        if let Event::Start(tag) = &event {
            let is_block_level = matches!(
                tag,
                Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::BlockQuote(_)
                    | Tag::CodeBlock(_)
                    | Tag::Item
                    | Tag::Table(_)
                    | Tag::FootnoteDefinition(_)
            );
            if is_block_level {
                let line = line_at_offset(&line_offsets, range.start);
                let anchor = Event::Html(
                    format!(r#"<span class="src" data-line="{}"></span>"#, line).into(),
                );
                if matches!(tag, Tag::Table(_)) {
                    result.push(anchor);
                    result.push(event.clone());
                } else {
                    result.push(event.clone());
                    result.push(anchor);
                }
                return result;
            }
        }

        // Our anchors are the only HTML allowed to carry data-line, so raw HTML
        // from the file that mentions it is shown as text.
        let event_to_push = match &event {
            Event::Html(h) if hides_anchor(h) => Event::Text(h.clone()),
            Event::InlineHtml(h) if hides_anchor(h) => Event::Text(h.clone()),
            Event::InlineMath(tex) => {
                Event::Html(render_math(&mut converter, tex, false, &mut math_budget).into())
            }
            Event::DisplayMath(tex) => {
                // Emit line anchor before the rendered math.
                let line = line_at_offset(&line_offsets, range.start);
                result.push(Event::Html(
                    format!(r#"<span class="src" data-line="{}"></span>"#, line).into(),
                ));
                Event::Html(render_math(&mut converter, tex, true, &mut math_budget).into())
            }
            other => other.clone(),
        };

        result.push(event_to_push);
        result
    });

    html::push_html(&mut rendered, events);

    let mut builder = ammonia::Builder::default();
    builder.add_generic_attributes(["id"]);
    builder.id_prefix(Some(MARKDOWN_ID_PREFIX));
    builder.url_relative(ammonia::UrlRelative::Custom(Box::new(keep_local_links)));
    // A Windows drive path (`C:/figs/a.png`) parses as a URL with scheme `c`,
    // which ammonia drops before `judge_image` sees it, in Markdown images and
    // raw `<img>` alike. A link to such a scheme is not followed on click.
    if cfg!(windows) {
        builder.add_url_schemes(DRIVE_LETTERS);
    }
    // Task-list checkboxes; forms are inert anyway (form-action 'none').
    builder.add_tags(["input"]);
    builder.add_tag_attributes("input", ["type", "checked", "disabled"]);
    // Footnotes are styled by class, and table columns keep their alignment.
    builder.add_allowed_classes("div", ["footnote-definition"]);
    builder.add_allowed_classes("code", CODE_CLASSES);
    builder.add_allowed_classes("sup", ["footnote-definition-label", "footnote-reference"]);
    builder.add_tag_attributes("th", ["style"]);
    builder.add_tag_attributes("td", ["style"]);
    // Source line anchors for mapping selections back to markdown.
    builder.add_tags(["span"]);
    builder.add_tag_attributes("span", ["data-line", "style"]);
    builder.add_allowed_classes("span", ["src"]);
    // Equations.
    for (tag, attributes) in MATHML {
        builder.add_tags([tag]);
        builder.add_tag_attributes(tag, attributes);
    }
    for (tag, classes) in MATHML_CLASSES {
        builder.add_allowed_classes(tag, classes);
    }
    // Every `img src` is judged here and replaced by `img:<n>`, an index into
    // `verdicts`. `replace_images` turns the index into the final markup, so
    // nothing the file wrote reaches the output as an image source.
    let verdicts = std::sync::Arc::new(Mutex::new(Vec::new()));
    let judged = std::sync::Arc::clone(&verdicts);
    let base = base.to_path_buf();
    builder.attribute_filter(move |element, attribute, value| {
        if (element, attribute) != ("img", "src") {
            return keep_known_styles(element, attribute, value);
        }
        let mut judged = judged.lock().ok()?;
        let verdict = if judged.len() < MARKDOWN_IMAGE_COUNT {
            judge_image(value, &base)
        } else {
            ImageVerdict::refused("too many images in this document")
        };
        judged.push(verdict);
        Some(std::borrow::Cow::Owned(format!("img:{}", judged.len() - 1)))
    });
    let cleaned = builder.clean(&rendered).to_string();
    drop(builder);
    let verdicts = verdicts.lock().map(|v| v.clone()).unwrap_or_default();
    let mut shown = Vec::new();
    let mut watch: Vec<(PathBuf, Option<Stamp>)> = Vec::new();
    for verdict in &verdicts {
        let (path, stamp) = match verdict {
            ImageVerdict::Shown { path, stamp } => {
                if !shown.contains(path) {
                    shown.push(path.clone());
                }
                (path, Some(*stamp))
            }
            ImageVerdict::Refused {
                watch: Some(path), ..
            } => (path, None),
            _ => continue,
        };
        if !watch.iter().any(|(seen, _)| seen == path) {
            watch.push((path.clone(), stamp));
        }
    }
    Rendered {
        html: replace_images(&cleaned, &verdicts),
        shown,
        watch,
    }
}

/// What `render_markdown` hands back: the sanitized page, the canonical paths
/// of the images it shows, and every local image path the watcher should
/// follow (shown or missing) with its `stat` from the moment it was judged.
/// Each image is judged once and the count is capped, so `watch` is too.
struct Rendered {
    html: String,
    shown: Vec<PathBuf>,
    watch: Vec<(PathBuf, Option<Stamp>)>,
}

const IMAGE_LIMIT: u64 = 64 * 1024 * 1024;
/// A document is read on every reload, and each image costs a few disk calls.
const MARKDOWN_IMAGE_COUNT: usize = 1024;
const IMAGE_EXTENSIONS: [&str; 8] = ["png", "jpg", "jpeg", "webp", "avif", "gif", "bmp", "svg"];

#[derive(Clone, Debug)]
enum ImageVerdict {
    /// `stamp` is the file's `stat` when it was judged.
    Shown { path: PathBuf, stamp: Stamp },
    /// `watch` is where a missing file was looked for, so the watcher can see
    /// it arrive.
    Refused {
        reason: &'static str,
        watch: Option<PathBuf>,
    },
}

impl ImageVerdict {
    fn refused(reason: &'static str) -> Self {
        Self::Refused {
            reason,
            watch: None,
        }
    }
}

/// Why a canonical path may not be shown as an image, if it may not.
/// `metadata` comes from the caller, so a file already open is judged by the
/// handle and not by a path that may have changed since.
fn image_problem(canonical: &Path, metadata: &std::fs::Metadata) -> Option<&'static str> {
    if !metadata.is_file() {
        return Some("not a regular file");
    }
    let known = canonical
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()));
    if !known {
        return Some("not an image type");
    }
    (metadata.len() > IMAGE_LIMIT).then_some("larger than 64 MB")
}

fn is_separator(c: char) -> bool {
    c == '/' || c == '\\'
}

/// `C:/dir` or `C:\dir`: a drive letter, a colon and a separator.
fn drive_path(src: &str) -> bool {
    let mut chars = src.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.next() == Some(':')
        && chars.next().is_some_and(is_separator)
}

/// A Windows path prefix other than a plain drive letter (UNC share, verbatim
/// or device path) that the folder of the document does not already have.
/// Joining such a source would send the reader to another machine or device.
/// Other systems have no prefixes.
fn foreign_prefix(joined: &Path, base: &Path) -> bool {
    use std::path::{Component, Prefix};
    match joined.components().next() {
        Some(Component::Prefix(prefix)) => {
            !matches!(prefix.kind(), Prefix::Disk(_))
                && base.components().next() != Some(Component::Prefix(prefix))
        }
        _ => false,
    }
}

/// A resolved path on a network share or device that the folder of the
/// document is not on. A link can lead there from a local-looking source.
fn network_target(canonical: &Path, base: &Path) -> bool {
    use std::path::{Component, Prefix};
    match canonical.components().next() {
        Some(Component::Prefix(prefix)) => {
            !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
                && base.components().next() != Some(Component::Prefix(prefix))
        }
        _ => false,
    }
}

/// Decide whether an `img src` written in a Markdown file may be shown. The
/// source is a path, never a URL: anything with a scheme, and anything that
/// starts like a network share, is refused before the disk is touched. A
/// local source that resolves to a Windows network share is refused too. A
/// Windows drive path counts as a path on Windows only.
fn judge_image(src: &str, base: &Path) -> ImageVerdict {
    let decoded = percent_encoding::percent_decode_str(src).decode_utf8_lossy();
    let mut leading = decoded.chars();
    let share =
        leading.next().is_some_and(is_separator) && leading.next().is_some_and(is_separator);
    let drive = cfg!(windows) && drive_path(&decoded);
    if share || (!drive && ammonia::Url::parse(&decoded).is_ok()) {
        return ImageVerdict::refused("remote images are not loaded");
    }
    let joined = base.join(decoded.as_ref());
    if foreign_prefix(&joined, base) {
        return ImageVerdict::refused("remote images are not loaded");
    }
    let Ok(canonical) = std::fs::canonicalize(&joined) else {
        return ImageVerdict::Refused {
            reason: "not found",
            watch: Some(joined),
        };
    };
    if network_target(&canonical, base) {
        return ImageVerdict::refused("remote images are not loaded");
    }
    let Ok(metadata) = std::fs::metadata(&canonical) else {
        return ImageVerdict::Refused {
            reason: "not found",
            watch: Some(canonical),
        };
    };
    match image_problem(&canonical, &metadata) {
        Some(reason) => ImageVerdict::refused(reason),
        None => ImageVerdict::Shown {
            stamp: stamp_of(&metadata),
            path: canonical,
        },
    }
}

/// Escaped text from the serializer is safe in an attribute and in text once
/// the angle brackets, which it leaves alone inside attribute values, are
/// escaped too.
fn angle_free(value: &str) -> String {
    value.replace('<', "&lt;").replace('>', "&gt;")
}

fn escape_attribute(value: &str) -> String {
    angle_free(&value.replace('&', "&amp;").replace('"', "&quot;"))
}

/// The index of the closing `>` of the tag at the start of `html`, quoted
/// values skipped. ammonia writes every attribute value in double quotes.
fn tag_len(html: &str) -> usize {
    let mut quoted = false;
    for (at, c) in html.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '>' if !quoted => return at + 1,
            _ => {}
        }
    }
    html.len()
}

/// Rewrite each `<img>` in sanitized HTML. A shown image keeps `alt`, `title`
/// and a plain `width` and `height`, and carries its canonical path in
/// `data-doc` for the frontend to turn into a doc URL. A refused one becomes
/// its alt text in a placeholder. Text in sanitized HTML never holds a raw
/// `<`, so each `<` starts a tag.
fn replace_images(html: &str, verdicts: &[ImageVerdict]) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let end = tag_len(rest);
        let tag = &rest[..end];
        let is_img = tag
            .strip_prefix("<img")
            .is_some_and(|after| after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>'));
        if is_img {
            out.push_str(&image_markup(tag, verdicts));
        } else {
            out.push_str(tag);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn image_markup(tag: &str, verdicts: &[ImageVerdict]) -> String {
    let mut attributes: Vec<(&str, &str)> = Vec::new();
    let mut rest = tag.strip_prefix("<img").unwrap_or_default();
    while let Some((name, after)) = rest.trim_start().split_once("=\"") {
        let Some((value, tail)) = after.split_once('"') else {
            break;
        };
        attributes.push((name.trim(), value));
        rest = tail;
    }
    let get = |name: &str| {
        attributes
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| angle_free(value))
    };
    let alt = get("alt").unwrap_or_default();
    let verdict = get("src")
        .and_then(|src| {
            src.strip_prefix("img:")
                .and_then(|n| n.parse::<usize>().ok())
        })
        .and_then(|n| verdicts.get(n));
    let Some(ImageVerdict::Shown { path, .. }) = verdict else {
        let reason = match verdict {
            Some(ImageVerdict::Refused { reason, .. }) => reason,
            _ => "only local image files are shown",
        };
        return format!(
            r#"<span class="md-image-refused" title="image not shown: {reason}">{alt}</span>"#
        );
    };
    let mut markup = format!(
        r#"<img data-doc="{}" alt="{alt}""#,
        escape_attribute(&display_path(path))
    );
    if let Some(title) = get("title") {
        markup.push_str(&format!(r#" title="{title}""#));
    }
    if let Some(align) = get("align").filter(|a| matches!(a.as_str(), "left" | "right" | "center"))
    {
        markup.push_str(&format!(r#" data-align="{align}""#));
    }
    for name in ["width", "height"] {
        let plain = get(name).filter(|value| {
            let digits = value.strip_suffix('%').unwrap_or(value);
            (1..=5).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        });
        if let Some(value) = plain {
            markup.push_str(&format!(r#" {name}="{value}""#));
        }
    }
    markup.push('>');
    markup
}

/// Rendered and raw in one call, so the raw/rendered toggle costs nothing.
/// Only files the reader has opened may be read — same boundary as the bytes.
#[tauri::command]
fn read_markdown(path: String, watched: State<'_, Watched>) -> Result<MarkdownDoc, String> {
    let canonical =
        std::fs::canonicalize(PathBuf::from(path)).map_err(|error| error.to_string())?;
    {
        let state = watched.0.lock().map_err(|error| error.to_string())?;
        if !state.allowed.contains(&canonical) {
            return Err("file was never opened".into());
        }
    }
    if kind_for(&canonical) != "markdown" {
        return Err("not a markdown file".into());
    }
    let metadata = std::fs::metadata(&canonical).map_err(|error| error.to_string())?;
    if metadata.len() > MARKDOWN_LIMIT {
        return Err("markdown file is larger than 10 MB".into());
    }
    let raw = std::fs::read_to_string(&canonical).map_err(|error| error.to_string())?;
    let rendered = render_markdown(&raw, canonical.parent().unwrap_or(Path::new("")));
    {
        let mut state = watched.0.lock().map_err(|error| error.to_string())?;
        state.embedded.extend(rendered.shown);
        if state.path.as_deref() == Some(canonical.as_path()) {
            state.images = rendered.watch;
            state.image_cursor = 0;
        }
    }
    Ok(MarkdownDoc {
        html: rendered.html,
        digest: text_sha256(&raw),
        raw,
    })
}

/// Largest text one direct edit may put into a Markdown file.
const MARKDOWN_EDIT_LIMIT: usize = 1024 * 1024;

/// Replace `expected` at UTF-16 offset `start` of `raw` with `replacement`.
///
/// Offsets come from the webview, which counts in UTF-16 units; they are
/// turned into byte offsets here, on character boundaries only, and the text
/// found there must be exactly `expected`, or nothing is changed.
fn splice_utf16(
    raw: &str,
    start: usize,
    expected: &str,
    replacement: &str,
) -> Result<String, String> {
    let mut units = 0usize;
    let mut begin = None;
    for (index, character) in raw.char_indices() {
        if units == start {
            begin = Some(index);
            break;
        }
        if units > start {
            break;
        }
        units += character.len_utf16();
    }
    if begin.is_none() && units == start {
        begin = Some(raw.len());
    }
    let begin = begin.ok_or_else(|| "edit position is outside the file".to_string())?;
    let end = begin + expected.len();
    if raw.get(begin..end) != Some(expected) {
        return Err("the text to edit is not where it was; reload and try again".into());
    }
    let mut out = String::with_capacity(raw.len() - expected.len() + replacement.len());
    out.push_str(&raw[..begin]);
    out.push_str(replacement);
    out.push_str(&raw[end..]);
    Ok(out)
}

/// Write `text` over `path` atomically, keeping the file's permissions.
fn replace_text_file(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let permissions = std::fs::metadata(path)
        .map_err(|error| error.to_string())?
        .permissions();
    rename_with_retry(
        || {
            let mut temp =
                tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
            temp.write_all(text.as_bytes())?;
            temp.as_file().set_permissions(permissions.clone())?;
            temp.as_file().sync_all()?;
            temp.persist(path).map(|_| ()).map_err(|error| error.error)
        },
        |error| cfg!(windows) && is_windows_replace_contention(error),
    )
    .map_err(|error| error.to_string())
}

/// Apply one direct edit to the Markdown file the reader has open.
///
/// The edit is made against the text that was shown: the file's digest must
/// still be `expected_digest` and the text at `start` must still be
/// `expected`. Anything else, an agent's write in between for one, refuses
/// the edit rather than merging it. Returns the new digest, which the undo of
/// this edit then expects.
fn edit_markdown_file(
    canonical: &Path,
    expected_digest: &str,
    start: usize,
    expected: &str,
    replacement: &str,
) -> Result<String, String> {
    if kind_for(canonical) != "markdown" {
        return Err("not a markdown file".into());
    }
    if replacement.len() > MARKDOWN_EDIT_LIMIT || expected.len() > MARKDOWN_EDIT_LIMIT {
        return Err("edit is larger than 1 MB".into());
    }
    let metadata = std::fs::metadata(canonical).map_err(|error| error.to_string())?;
    if metadata.len() > MARKDOWN_LIMIT {
        return Err("markdown file is larger than 10 MB".into());
    }
    let raw = std::fs::read_to_string(canonical).map_err(|error| error.to_string())?;
    if text_sha256(&raw) != expected_digest {
        return Err("the file changed since it was shown; try again".into());
    }
    let edited = splice_utf16(&raw, start, expected, replacement)?;
    if edited.len() as u64 > MARKDOWN_LIMIT {
        return Err("markdown file would be larger than 10 MB".into());
    }
    replace_text_file(canonical, &edited)?;
    Ok(text_sha256(&edited))
}

#[tauri::command]
fn edit_markdown(
    path: String,
    expected_digest: String,
    start: usize,
    expected_text: String,
    replacement: String,
    watched: State<'_, Watched>,
) -> Result<String, String> {
    let canonical =
        std::fs::canonicalize(PathBuf::from(path)).map_err(|error| error.to_string())?;
    {
        let state = watched.0.lock().map_err(|error| error.to_string())?;
        if !state.allowed.contains(&canonical) {
            return Err("file was never opened".into());
        }
    }
    edit_markdown_file(
        &canonical,
        &expected_digest,
        start,
        &expected_text,
        &replacement,
    )
}

/// Raw text of an allowed `_review.json`. The sidecar is not Markdown, so it
/// does not go through the renderer.
#[tauri::command]
fn read_json(path: String, watched: State<'_, Watched>) -> Result<String, String> {
    let canonical =
        std::fs::canonicalize(PathBuf::from(path)).map_err(|error| error.to_string())?;
    {
        let state = watched.0.lock().map_err(|error| error.to_string())?;
        if !state.allowed.contains(&canonical) {
            return Err("file was never opened".into());
        }
    }
    if kind_for(&canonical) != "json" {
        return Err("not a review file".into());
    }
    let metadata = std::fs::metadata(&canonical).map_err(|error| error.to_string())?;
    if metadata.len() > MARKDOWN_LIMIT {
        return Err("review file is larger than 10 MB".into());
    }
    std::fs::read_to_string(&canonical).map_err(|error| error.to_string())
}

// ── Serving document bytes ────────────────────────────────────────────────

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("pdf") => "application/pdf",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        Some("md" | "markdown") => "text/markdown",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

/// Which set a path to serve belongs to. Opened files are read whole; an
/// embedded image is checked and capped again at read time.
#[derive(Debug, PartialEq)]
enum Served {
    Opened,
    Embedded,
}

fn serving(state: &WatchState, canonical: &Path) -> Option<Served> {
    if state.allowed.contains(canonical) {
        Some(Served::Opened)
    } else if state.embedded.contains(canonical) {
        Some(Served::Embedded)
    } else {
        None
    }
}

/// Open for reading without waiting. Opening a FIFO that no process writes
/// to blocks forever otherwise, and a file can be swapped for one after it was
/// judged.
fn open_nonblocking(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK is 0o4000 on Linux and Android, 0x4 on macOS and the BSDs.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_NONBLOCK: i32 = 0o4000;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        const O_NONBLOCK: i32 = 0x4;
        options.custom_flags(O_NONBLOCK);
    }
    options.open(path)
}

/// The bytes of an embedded image, if it is still a regular image file within
/// the size cap. The file is opened first and judged by its own handle; the
/// read is capped as well, in case the file grows after the check.
fn read_image(canonical: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = open_nonblocking(canonical).ok()?;
    if image_problem(canonical, &file.metadata().ok()?).is_some() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(IMAGE_LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= IMAGE_LIMIT).then_some(bytes)
}

/// The response for bytes that passed the allow check. Nothing may be sniffed
/// into another type. An embedded image is Markdown-controlled content: an SVG
/// opened as a document must not run script or load anything. PDF.js needs
/// none of that for the documents the reader opened.
fn document_response(served: &Served, canonical: &Path, bytes: Vec<u8>) -> http::Response<Vec<u8>> {
    let mut response = http::Response::builder()
        .status(200)
        .header("Content-Type", mime_for(canonical))
        .header("Content-Length", bytes.len().to_string())
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        // PDF.js fetches these bytes from the app origin; without this header
        // the cross-origin fetch to doc.localhost is blocked by the webview.
        .header("Access-Control-Allow-Origin", "*");
    if *served == Served::Embedded {
        response = response.header(
            "Content-Security-Policy",
            "sandbox; default-src 'none'; style-src 'unsafe-inline'",
        );
    }
    response.body(bytes).expect("document response")
}

/// The `doc://` protocol carries document bytes into the webview, replacing
/// the asset protocol. Two reasons it exists:
///
/// Memory: every reload used to hit the webview's HTTP cache under a fresh
/// cache-busted URL, growing the process by ~10 MB per reload of a real paper.
/// `Cache-Control: no-store` keeps revisions out of the cache entirely.
///
/// Security: the allowlist check lives in this handler, in our own code, and
/// the served set is the files the reader has opened this session, plus the
/// local images those Markdown files showed.
fn serve_document(app: &AppHandle, request: &http::Request<Vec<u8>>) -> http::Response<Vec<u8>> {
    let deny = |status: u16| {
        http::Response::builder()
            .status(status)
            .header("Cache-Control", "no-store")
            .body(Vec::new())
            .expect("static response")
    };
    if request.method() != http::Method::GET {
        return deny(405);
    }
    // convertFileSrc percent-encodes the whole path into the URL path segment.
    let Ok(requested) =
        percent_encoding::percent_decode_str(request.uri().path().trim_start_matches('/'))
            .decode_utf8()
    else {
        return deny(400);
    };
    let Ok(canonical) = std::fs::canonicalize(PathBuf::from(requested.as_ref())) else {
        return deny(404);
    };
    let Some(served) = app.try_state::<Watched>().and_then(|watched| {
        let state = watched.0.lock().ok()?;
        serving(&state, &canonical)
    }) else {
        return deny(404);
    };
    let bytes = match served {
        Served::Opened => std::fs::read(&canonical).ok(),
        Served::Embedded => read_image(&canonical),
    };
    let Some(bytes) = bytes else {
        return deny(404);
    };
    document_response(&served, &canonical, bytes)
}

/// How much bigger the whole window is than its content, in logical pixels.
fn frame_extents(window: &tauri::Window) -> (f64, f64) {
    let scale = window.scale_factor().unwrap_or(1.0);
    match (window.outer_size(), window.inner_size()) {
        (Ok(outer), Ok(inner)) => (
            f64::from(outer.width.saturating_sub(inner.width)) / scale,
            f64::from(outer.height.saturating_sub(inner.height)) / scale,
        ),
        _ => (0.0, 40.0),
    }
}

/// Resize to an exact inner size in logical pixels, clamped to the monitor's
/// usable area. The frontend measures the rendered page, so the window ends up
/// wrapped tightly around the document instead of guessing from an aspect ratio.
///
/// `exact` picks how a clamp is spent. On a fresh open the document is about to
/// be scaled to fit, so shrinking one axis has to shrink the other or the page
/// sits in a letterbox — that is the aspect-preserving path. When the frontend
/// is wrapping the window around content it has already laid out, the content
/// does not rescale; it scrolls. Preserving the aspect there would leave a band
/// of empty desk down the side of a page taller than the screen, so each axis
/// is clamped on its own.
#[tauri::command]
fn fit_window(
    window: tauri::Window,
    width: f64,
    height: f64,
    recenter: bool,
    exact: bool,
) -> Result<(), String> {
    if !(width.is_finite() && height.is_finite() && width > 80.0 && height > 80.0) {
        return Err("implausible window size".into());
    }
    let monitor = window
        .current_monitor()
        .map_err(|error| error.to_string())?
        .ok_or("no monitor")?;
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    // set_size sets the *inner* size, so the title bar and borders have to come
    // off the budget or the window ends up under the taskbar.
    let (frame_width, frame_height) = frame_extents(&window);
    let available_width = f64::from(area.size.width) / scale - frame_width;
    let available_height = f64::from(area.size.height) / scale - frame_height;

    let aspect = width / height;
    let mut inner_width = width.min(available_width);
    let mut inner_height = height.min(available_height);
    if !exact {
        // Keep the document's proportions when the screen forces a clamp.
        if inner_width < width {
            inner_height = inner_height.min(inner_width / aspect);
        }
        if inner_height < height {
            inner_width = inner_width.min(inner_height * aspect);
        }
    }

    // A maximized window ignores set_size on Windows until unmaximize
    // actually lands. Wait for that or the trim never happens.
    if window.is_maximized().unwrap_or(false) {
        let _ = window.unmaximize();
        #[cfg(windows)]
        {
            for _ in 0..25 {
                if !window.is_maximized().unwrap_or(true) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
            }
        }
    }

    // A floor low enough that zooming a figure down still gives you the window
    // you asked for. Below roughly this the toolbar starts to clip, which is
    // the reader's business, not something to silently override.
    window
        .set_size(tauri::Size::Logical(tauri::LogicalSize::new(
            inner_width.max(240.0),
            inner_height.max(160.0),
        )))
        .map_err(|error| error.to_string())?;
    if recenter {
        window.center().map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Current inner size in logical pixels, so the frontend can remember it.
#[tauri::command]
fn window_size(window: tauri::Window) -> Result<(f64, f64), String> {
    let scale = window.scale_factor().unwrap_or(1.0);
    let size = window.inner_size().map_err(|error| error.to_string())?;
    Ok((
        f64::from(size.width) / scale,
        f64::from(size.height) / scale,
    ))
}

/// 0 turns the watcher off; anything else is the poll cadence in seconds.
#[tauri::command]
fn set_poll_seconds(seconds: u64) {
    POLL_SECONDS.store(seconds.min(60), Ordering::Relaxed);
}

/// Fill half of the usable screen — the other half is where your editor
/// lives. `edge` names the half: left, right, top or bottom.
#[tauri::command]
fn snap(window: tauri::Window, edge: String) -> Result<(), String> {
    let monitor = window
        .current_monitor()
        .map_err(|error| error.to_string())?
        .ok_or("no monitor")?;
    let area = monitor.work_area();
    let scale = window.scale_factor().unwrap_or(1.0);
    let (frame_width, frame_height) = frame_extents(&window);
    let frame_width = (frame_width * scale).round() as u32;
    let frame_height = (frame_height * scale).round() as u32;

    let half_width = area.size.width / 2;
    let half_height = area.size.height / 2;
    let (x, y, width, height) = match edge.as_str() {
        "left" => (
            area.position.x,
            area.position.y,
            half_width,
            area.size.height,
        ),
        "right" => (
            area.position.x + half_width as i32,
            area.position.y,
            half_width,
            area.size.height,
        ),
        "top" => (
            area.position.x,
            area.position.y,
            area.size.width,
            half_height,
        ),
        "bottom" => (
            area.position.x,
            area.position.y + half_height as i32,
            area.size.width,
            half_height,
        ),
        _ => return Err(format!("unknown dock edge: {edge}")),
    };

    window
        .set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            x, y,
        )))
        .map_err(|error| error.to_string())?;
    window
        .set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
            width.saturating_sub(frame_width),
            height.saturating_sub(frame_height),
        )))
        .map_err(|error| error.to_string())
}

fn theme_name(theme: Theme) -> &'static str {
    match theme {
        Theme::Dark => "dark",
        _ => "light",
    }
}

/// WebView2 does not resolve `prefers-color-scheme` from the OS on its own, so
/// the shell reports the window theme and the frontend stamps it on <html>.
#[tauri::command]
fn os_theme(window: tauri::Window) -> &'static str {
    window.theme().map(theme_name).unwrap_or("light")
}

/// Async commands run off the main thread, so the blocking dialog is safe here.
#[tauri::command]
async fn pick_file(app: AppHandle) -> Option<String> {
    app.dialog()
        .file()
        .add_filter(
            "Documents and images",
            &[
                "pdf", "md", "markdown", "png", "jpg", "jpeg", "webp", "avif", "gif", "bmp",
            ],
        )
        .blocking_pick_file()
        .map(|file| file.to_string())
}

/// Document poll is off at 0. Sidecar watching does not use this.
fn document_watch_due(poll_seconds: u64, since_last: Duration) -> bool {
    poll_seconds != 0 && since_last >= Duration::from_secs(poll_seconds)
}

/// A sidecar the editor is still writing is left for the next tick, the same
/// way a half-written PDF is. Empty text is a valid store; truncated JSON is
/// not.
fn sidecar_ready(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .is_some_and(|text| parse_store(&text).is_ok())
}

/// Record the sidecar's current stat so our own write is not seen as an
/// incoming edit on the next poll.
fn note_sidecar_written(watched: &Watched, document: &str) {
    let Ok(doc) = std::fs::canonicalize(PathBuf::from(document)) else {
        return;
    };
    let sidecar = review_sidecar(&doc);
    let Ok(mut state) = watched.0.lock() else {
        return;
    };
    if state.path.as_deref() != Some(doc.as_path()) {
        return;
    }
    match stat(&sidecar) {
        Some((modified, len)) => {
            state.sidecar_modified = modified;
            state.sidecar_len = len;
            state.sidecar_missing = false;
        }
        None => {
            state.sidecar_modified = None;
            state.sidecar_len = 0;
            state.sidecar_missing = true;
        }
    }
}

/// Close the comments of the watched Markdown file whose quoted text the
/// change edited or removed. The store write that results is seen by
/// `watch_review_sidecar` like any other, and the panel reloads.
fn settle_watched(watched: &Watched, doc: &Path) {
    let admitted = {
        let Ok(state) = watched.0.lock() else {
            return;
        };
        state.allowed.get(doc).cloned()
    };
    if let Some(admitted) = admitted {
        let _ = settle_document(&admitted);
    }
}

/// The poll toggle follows `.pdf-next/{stem}.json` as well as the document.
/// A change here only reloads the Review panel — not the PDF.
fn watch_review_sidecar(
    app: &AppHandle,
    watched: &Watched,
    doc: &Path,
    recorded_modified: Option<SystemTime>,
    recorded_len: u64,
    recorded_missing: bool,
) {
    let kind = kind_for(doc);
    if kind != "markdown" && kind != "pdf" {
        return;
    }
    let sidecar = review_sidecar(doc);
    match stat(&sidecar) {
        Some((modified, len)) => {
            let changed = modified != recorded_modified || len != recorded_len;
            let reappeared = recorded_missing;
            if !(changed || reappeared) {
                return;
            }
            if !sidecar_ready(&sidecar) {
                return;
            }
            {
                let Ok(mut state) = watched.0.lock() else {
                    return;
                };
                if state.path.as_deref() != Some(doc) {
                    return;
                }
                state.sidecar_modified = modified;
                state.sidecar_len = len;
                state.sidecar_missing = false;
            }
            let _ = app.emit(
                "reviews-changed",
                WatchEvent {
                    path: display_path(doc),
                    kind: if reappeared { "restored" } else { "changed" },
                    revision: REVISION.load(Ordering::Relaxed),
                },
            );
        }
        None => {
            if recorded_missing {
                return;
            }
            {
                let Ok(mut state) = watched.0.lock() else {
                    return;
                };
                if state.path.as_deref() != Some(doc) {
                    return;
                }
                state.sidecar_modified = None;
                state.sidecar_len = 0;
                state.sidecar_missing = true;
            }
            let _ = app.emit(
                "reviews-changed",
                WatchEvent {
                    path: display_path(doc),
                    kind: "missing",
                    revision: REVISION.load(Ordering::Relaxed),
                },
            );
        }
    }
}

/// At most this many image paths are stat-ed per watcher tick, so a document
/// with a thousand figures does not stall the loop. Ticks go round the list.
const IMAGES_PER_TICK: usize = 256;

/// Did an image of the watched Markdown file change, appear or disappear since
/// the last look? One batch of the list is checked per call, and its new
/// `stat`s are recorded, so one change is reported once.
fn embedded_images_changed(
    watched: &Watched,
    path: &Path,
    stat: impl Fn(&Path) -> Option<Stamp>,
) -> bool {
    let Ok(mut state) = watched.0.lock() else {
        return false;
    };
    let total = state.images.len();
    if state.path.as_deref() != Some(path) || total == 0 {
        return false;
    }
    let start = state.image_cursor % total;
    let count = total.min(IMAGES_PER_TICK);
    state.image_cursor = (start + count) % total;
    let batch: Vec<_> = (0..count)
        .map(|offset| {
            let at = (start + offset) % total;
            (at, state.images[at].clone())
        })
        .collect();
    drop(state);
    let now: Vec<_> = batch
        .iter()
        .map(|(at, (image, _))| (*at, image.clone(), stat(image)))
        .collect();
    let changed = now
        .iter()
        .zip(&batch)
        .any(|((_, _, stamp), (_, (_, recorded)))| stamp != recorded);
    if !changed {
        return false;
    }
    let Ok(mut state) = watched.0.lock() else {
        return false;
    };
    if state.path.as_deref() != Some(path) {
        return false;
    }
    for (at, image, stamp) in now {
        if let Some(entry) = state.images.get_mut(at).filter(|entry| entry.0 == image) {
            entry.1 = stamp;
        }
    }
    true
}

/// Sidecar `stat` every IDLE_TICK. Document `stat` follows POLL_SECONDS, and
/// not at all when that is 0.
///
/// The lock is held only to read and write the snapshot, never across the
/// disk: the doc protocol and every command take the same lock, and a stat on
/// a slow volume must not stall a page fetch.
fn spawn_watcher(app: AppHandle) {
    std::thread::spawn(move || {
        let mut last_doc = Instant::now();
        loop {
            std::thread::sleep(IDLE_TICK);

            let Some(watched) = app.try_state::<Watched>() else {
                continue;
            };
            // A file that changed or was opened a moment ago is settled again
            // once quiet: the first pass leaves a file written in the last two
            // seconds alone, as it may be half written.
            let due = watched
                .0
                .lock()
                .map(|mut state| state.take_due_settles(Instant::now()))
                .unwrap_or_default();
            for later in due {
                settle_watched(&watched, &later);
            }
            let snapshot = {
                let Ok(state) = watched.0.lock() else {
                    continue;
                };
                state.path.clone().map(|path| {
                    (
                        path,
                        state.modified,
                        state.len,
                        state.missing,
                        state.sidecar_modified,
                        state.sidecar_len,
                        state.sidecar_missing,
                    )
                })
            };
            let Some((
                path,
                recorded_modified,
                recorded_len,
                missing,
                sidecar_modified,
                sidecar_len,
                sidecar_missing,
            )) = snapshot
            else {
                continue;
            };

            watch_review_sidecar(
                &app,
                &watched,
                &path,
                sidecar_modified,
                sidecar_len,
                sidecar_missing,
            );

            let poll = POLL_SECONDS.load(Ordering::Relaxed);
            if !document_watch_due(poll, last_doc.elapsed()) {
                continue;
            }
            last_doc = Instant::now();

            match stat(&path) {
                Some((modified, len)) => {
                    let changed = modified != recorded_modified || len != recorded_len;
                    let reappeared = missing;
                    if (changed || reappeared) && !is_complete(&path) {
                        // Still being written. Leave the recorded stat alone so the
                        // next tick sees it as a change again.
                        continue;
                    }
                    {
                        let Ok(mut state) = watched.0.lock() else {
                            continue;
                        };
                        if state.path.as_deref() != Some(path.as_path()) {
                            continue; // the reader moved on while the disk answered
                        }
                        state.modified = modified;
                        state.len = len;
                        state.missing = false;
                    }
                    let images =
                        !changed && !reappeared && embedded_images_changed(&watched, &path, stat);
                    if changed || reappeared {
                        settle_watched(&watched, &path);
                        if let Ok(mut state) = watched.0.lock() {
                            state.settle_again(&path, Instant::now());
                        }
                    }
                    if changed || reappeared || images {
                        let revision = REVISION.fetch_add(1, Ordering::Relaxed) + 1;
                        let _ = app.emit(
                            "file-changed",
                            WatchEvent {
                                path: display_path(&path),
                                kind: if reappeared { "restored" } else { "changed" },
                                revision,
                            },
                        );
                    }
                }
                None => {
                    // Mid-build gap. Report it once and keep the current render.
                    if missing {
                        continue;
                    }
                    {
                        let Ok(mut state) = watched.0.lock() else {
                            continue;
                        };
                        if state.path.as_deref() != Some(path.as_path()) {
                            continue;
                        }
                        state.missing = true;
                    }
                    let _ = app.emit(
                        "file-changed",
                        WatchEvent {
                            path: display_path(&path),
                            kind: "missing",
                            revision: REVISION.load(Ordering::Relaxed),
                        },
                    );
                }
            }
            check_secondary_watched(&app, &watched);
        }
    });
}

fn check_secondary_watched(app: &AppHandle, watched: &Watched) {
    let list = {
        let Ok(state) = watched.0.lock() else {
            return;
        };
        state
            .secondaries
            .iter()
            .filter(|item| state.path.as_deref() != Some(item.path.as_path()))
            .cloned()
            .collect::<Vec<_>>()
    };
    for item in list {
        check_one_secondary(app, watched, item);
    }
}

fn check_one_secondary(app: &AppHandle, watched: &Watched, item: Secondary) {
    let update = |change: &dyn Fn(&mut Secondary)| -> bool {
        let Ok(mut state) = watched.0.lock() else {
            return false;
        };
        match state
            .secondaries
            .iter_mut()
            .find(|known| known.path == item.path)
        {
            Some(known) => {
                change(known);
                true
            }
            None => false,
        }
    };
    match stat(&item.path) {
        Some((modified, len)) => {
            let changed = modified != item.modified || len != item.len;
            let reappeared = item.missing;
            if (changed || reappeared) && !is_complete(&item.path) {
                return;
            }
            let still_watched = update(&|known| {
                known.modified = modified;
                known.len = len;
                known.missing = false;
            });
            if still_watched && (changed || reappeared) {
                let revision = REVISION.fetch_add(1, Ordering::Relaxed) + 1;
                let _ = app.emit(
                    "file-changed",
                    WatchEvent {
                        path: display_path(&item.path),
                        kind: if reappeared { "restored" } else { "changed" },
                        revision,
                    },
                );
            }
        }
        None => {
            if !item.missing {
                update(&|known| known.missing = true);
            }
        }
    }
}

/// How the window should come up, from the command line.
#[derive(Clone, Default, Serialize)]
struct Launch {
    mode: Option<String>,
    /// Which screen half to fill, if any: left, right, top or bottom.
    dock: Option<String>,
    poll: Option<u64>,
    /// Where to land in the launch file, if the command line said.
    target: Target,
    /// Everything after the first file, for the frontend to open as tabs. The
    /// first one is adopted here, because it is what the watcher follows.
    rest: Vec<Opening>,
    /// This build, for the update check: the version it compares against and
    /// the platform whose installer it should offer.
    version: String,
    platform: String,
    /// True when `PDF_NEXT_SMOKE` is set in the environment. The frontend then
    /// reports whether the launch file actually rendered, through
    /// `smoke_report`, and the process exits on that answer instead of waiting
    /// for a reader. Off in every normal launch.
    smoke: bool,
}

/// Where a selection sits. Markdown uses `line`; PDF uses `page`. `end` is
/// the last line or page when the selection spans more than one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct ReviewAt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<u32>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct ReviewPosition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    y: Option<f64>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct ReviewAnchor {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suffix: Option<String>,
    #[serde(
        default,
        rename = "documentRevision",
        skip_serializing_if = "Option::is_none"
    )]
    document_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    position: Option<ReviewPosition>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct ReviewDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pdf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tex: Option<String>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

fn review_action_default() -> String {
    "improve".into()
}

fn review_status_default() -> String {
    "open".into()
}

/// One review record. Markdown and PDF share these keys; only `at` differs.
///
/// Fields serialize in this order, which is the order a reader of one store
/// line wants: where, what, the instruction and the outcome first, then the
/// long quote and its anchor. Every item carries every key (`comment` and
/// `resolution` too, empty when there is nothing), so a script never meets a
/// missing key.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Review {
    #[serde(default)]
    id: String,
    #[serde(default)]
    at: ReviewAt,
    #[serde(default = "review_action_default")]
    action: String,
    #[serde(default = "review_status_default")]
    status: String,
    #[serde(default)]
    comment: String,
    #[serde(default)]
    resolution: String,
    #[serde(default = "default_review_color")]
    color: u8,
    #[serde(default)]
    file: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    quote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    anchor: Option<ReviewAnchor>,
    /// The Markdown source of the reviewed lines when the review was made.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    before: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build: Option<serde_json::Value>,
    /// The buttons clicked on the review card, as `group:name`
    /// (REVIEW_REQUESTS). The agent view spells each out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requests: Vec<String>,
    /// The store revision of this item's last change, set by `save_store`.
    /// Missing on items written before 0.17: read as changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rev: Option<u64>,
    /// Who closed a `done` comment, when pdf-next did it by itself because
    /// the quoted text was edited or removed. Only such a comment is ever
    /// opened again by pdf-next.
    #[serde(default, rename = "closedBy", skip_serializing_if = "Option::is_none")]
    closed_by: Option<String>,
    /// The file digest at which the reader reopened the comment: settle
    /// leaves it alone on that text.
    #[serde(
        default,
        rename = "reopenedAt",
        skip_serializing_if = "Option::is_none"
    )]
    reopened_at: Option<String>,
    /// A file digest at which the renderer found the quote in place. Only a
    /// comment with one may be closed by pdf-next.
    #[serde(
        default,
        rename = "verifiedDigest",
        skip_serializing_if = "Option::is_none"
    )]
    verified_digest: Option<String>,
    /// The renderer never found the quote in place, so pdf-next will not
    /// close this comment by itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unverifiable: bool,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

fn default_review_color() -> u8 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReviewFile {
    #[serde(default = "review_format_2")]
    format: u32,
    #[serde(default)]
    revision: u64,
    #[serde(default, rename = "nextId")]
    next_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    document: Option<ReviewDocument>,
    /// The revision at which this version last set the reviews' `rev`. An
    /// older app keeps the stamps but not this, so a store it wrote last has
    /// stamps that may be stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stamped: Option<u64>,
    #[serde(default)]
    reviews: Vec<Review>,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
    /// Set on the copy a save returns when the store was written but the
    /// inbox was not (a file of someone else's stands there). Never on disk.
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "Option::is_none",
        rename = "inboxWarning"
    )]
    inbox_warning: Option<String>,
    #[serde(skip)]
    origin: Origin,
}

/// Where a loaded store came from; not part of the file.
#[derive(Clone, Debug, Default)]
struct Origin {
    /// Read from the files of a version before 0.19 (`{stem}_review.json`, or
    /// the folder's `_review.json`): the next save writes the new store and
    /// then removes them.
    old_files: bool,
    /// The folder's `_review.json` was merged in.
    legacy_folder: bool,
    /// Every line of a pending `{stem}_review.done` was applied (or there was
    /// none): the file may go with the other old files.
    done_applied: bool,
    /// Format 1 or 2, or a merge from the folder's `_review.json`: records
    /// are not checked on load, only when written.
    lenient: bool,
}

/// Whether every review's `rev` can be trusted: this version wrote last.
fn stamps_current(store: &ReviewFile) -> bool {
    store.stamped == Some(store.revision)
}

fn review_format_2() -> u32 {
    2
}

fn empty_store() -> ReviewFile {
    ReviewFile {
        format: REVIEW_FORMAT,
        revision: 0,
        next_id: 1,
        document: None,
        reviews: Vec::new(),
        extra: serde_json::Map::new(),
        stamped: None,
        inbox_warning: None,
        origin: Origin::default(),
    }
}

fn review_basename(name: &str) -> bool {
    !name.is_empty() && !name.contains('/') && !name.contains('\\') && name != ".." && name != "."
}

/// What a review asks of the agent. Improve carries its instruction in
/// `comment`; the others are complete on their own, a comment optional.
const REVIEW_ACTIONS: &[&str] = &[
    "request", "improve", "polish", "clarify", "shorten", "expand", "check", "define", "gloss",
    "bold", "italic", "delete",
];

/// The review card's buttons, with what each asks of the agent. Same list as
/// src/review-requests.mjs. `scope:*` and `tone:*` take one choice each.
/// An Ask means the text is unclear: the agent rewrites it so that it
/// answers the question, it does not answer on the side.
const REVIEW_REQUESTS: &[(&str, &str)] = &[
    ("ask:why", "make the text say why"),
    ("ask:how", "make the text say how"),
    ("ask:more", "add the missing information"),
    ("ask:example", "add an example"),
    ("ask:source", "cite the source"),
    ("ask:derive", "show the derivation"),
    ("change:simplify", "simplify"),
    ("change:shorten", "shorten"),
    ("change:expand", "expand"),
    ("change:check", "check facts, numbers and equations"),
    ("change:figure", "add or improve a figure"),
    ("scope:phrase", "scope: this phrase"),
    ("scope:paragraph", "scope: whole paragraph"),
    ("scope:section", "scope: whole section"),
    ("tone:formal", "tone: more formal"),
    ("tone:plain", "tone: plainer"),
    ("tone:jfm", "tone: Journal of Fluid Mechanics style"),
];

/// Every status a review can have. pdf-next closes a Markdown comment when
/// its quoted text is edited or removed; a PDF comment closes with `done`.
const REVIEW_STATUSES: &[&str] = &["open", "done"];

/// A migrated question joins its comment whole: up to a comment, a question
/// and an answer of 2 000 bytes each, and the labels between them.
const FOLDED_COMMENT_LIMIT: usize = 6_100;

/// The format `save_store` writes. Formats 1 to 4 are read.
const REVIEW_FORMAT: u32 = 4;

fn validate_requests(requests: &[String]) -> Result<(), String> {
    if requests.len() > REVIEW_REQUESTS.len() {
        return Err("too many requests".into());
    }
    for (index, request) in requests.iter().enumerate() {
        if !REVIEW_REQUESTS.iter().any(|(name, _)| name == request) {
            return Err(format!("unknown request {request:?}"));
        }
        if requests[..index].contains(request) {
            return Err(format!("request {request} is repeated"));
        }
    }
    for group in ["scope:", "tone:"] {
        if requests.iter().filter(|r| r.starts_with(group)).count() > 1 {
            return Err(format!("only one {} request", group.trim_end_matches(':')));
        }
    }
    Ok(())
}

/// What the requests ask, in the agent view's words: "explain why; shorten; scope: …".
fn requests_text(requests: &[String]) -> String {
    REVIEW_REQUESTS
        .iter()
        .filter(|(name, _)| requests.iter().any(|r| r == name))
        .map(|(_, text)| *text)
        .collect::<Vec<_>>()
        .join("; ")
}

fn validate_review(review: &Review) -> Result<(), String> {
    validate_requests(&review.requests)?;
    if review.action == "request" && review.requests.is_empty() {
        return Err("a request review needs at least one request".into());
    }
    if review.quote.len() > MAX_QUOTE_BYTES {
        return Err("quote is too long (max 20 000 chars)".into());
    }
    let comment_limit = if review.extra.contains_key("folded") {
        FOLDED_COMMENT_LIMIT
    } else {
        2_000
    };
    if review.comment.len() > comment_limit {
        return Err(format!("comment is too long (max {comment_limit} chars)"));
    }
    if review.resolution.len() > 4_000 {
        return Err("resolution is too long (max 4 000 chars)".into());
    }
    if review.before.len() > 20_000 {
        return Err("before is too long (max 20 000 chars)".into());
    }
    if let Some(anchor) = review.anchor.as_ref() {
        for (name, value) in [("prefix", &anchor.prefix), ("suffix", &anchor.suffix)] {
            if value.as_ref().is_some_and(|value| value.len() > 2_000) {
                return Err(format!("anchor {name} is too long (max 2 000 chars)"));
            }
        }
        if anchor
            .document_revision
            .as_ref()
            .is_some_and(|value| value.len() > 256)
        {
            return Err("anchor documentRevision is too long".into());
        }
        if let Some(position) = anchor.position.as_ref() {
            if position
                .x
                .is_some_and(|value| !value.is_finite() || value < 0.0)
                || position
                    .y
                    .is_some_and(|value| !value.is_finite() || value < 0.0)
                || position.page.is_some_and(|value| value == 0)
            {
                return Err(
                    "anchor position must use nonnegative PDF points and a positive page".into(),
                );
            }
        }
    }
    if serde_json::to_vec(review)
        .map_err(|error| error.to_string())?
        .len()
        > 64_000
    {
        return Err("review record is too large (max 64 000 bytes)".into());
    }
    if !REVIEW_ACTIONS.contains(&review.action.as_str()) {
        return Err(format!(
            "action must be one of {}",
            REVIEW_ACTIONS.join(", ")
        ));
    }
    if !REVIEW_STATUSES.contains(&review.status.as_str()) {
        return Err(format!(
            "status must be one of {}",
            REVIEW_STATUSES.join(", ")
        ));
    }
    if !(1..=16).contains(&review.color) {
        return Err("color must be between 1 and 16".into());
    }
    for (label, value) in [("source", &review.source), ("build", &review.build)] {
        if let Some(value) = value {
            if serde_json::to_vec(value)
                .map_err(|error| error.to_string())?
                .len()
                > 16_000
            {
                return Err(format!("{label} metadata is too large"));
            }
        }
    }
    if !review_basename(&review.file) {
        return Err("file must be a basename".into());
    }
    match review.kind.as_str() {
        "markdown" => {
            let line = review
                .at
                .line
                .filter(|line| *line >= 1)
                .ok_or_else(|| "markdown review needs at.line".to_string())?;
            if review.at.page.is_some() {
                return Err("markdown review must not have at.page".into());
            }
            if let Some(end) = review.at.end {
                if end < line {
                    return Err("at.end is before at.line".into());
                }
            }
        }
        "pdf" => {
            let page = review
                .at
                .page
                .filter(|page| *page >= 1)
                .ok_or_else(|| "pdf review needs at.page".to_string())?;
            if review.at.line.is_some() {
                return Err("pdf review must not have at.line".into());
            }
            if let Some(end) = review.at.end {
                if end < page {
                    return Err("at.end is before at.page".into());
                }
            }
        }
        _ => return Err("kind must be markdown or pdf".into()),
    }
    Ok(())
}

/// Stamp `verifiedDigest` when the comment's quote is found in this text,
/// unchanged: from then on settle may close it. The anchor digest is the one
/// this text has now; a comment the panel collected while it showed an older
/// version is still seen in place when its words are here.
fn verify_in_place(review: &mut Review, source: &str) {
    if review.kind != "markdown" {
        return;
    }
    let digest = text_sha256(source);
    if matches!(
        place_review(&review_locate::rendered(source), review),
        Place::Intact(..)
    ) {
        review
            .anchor
            .get_or_insert_with(ReviewAnchor::default)
            .document_revision = Some(digest.clone());
        review.verified_digest = Some(digest);
    }
}

/// A PDF comment is done only after a build that succeeded. Checked on every
/// way a record is written; reading an old record is not a write.
fn pdf_done_needs_build(review: &Review) -> Result<(), String> {
    if review.status == "done"
        && review.kind == "pdf"
        && review
            .build
            .as_ref()
            .and_then(|value| value.get("success"))
            .and_then(serde_json::Value::as_bool)
            != Some(true)
    {
        return Err("PDF review cannot be marked done without a successful build".into());
    }
    Ok(())
}

fn drop_redundant_end(review: &mut Review) {
    let start = if review.kind == "markdown" {
        review.at.line
    } else {
        review.at.page
    };
    if review.at.end == start {
        review.at.end = None;
    }
}

/// Largest sidecar read, so the largest one written.
const STORE_LIMIT: usize = 4_000_000;

fn parse_store(text: &str) -> Result<ReviewFile, String> {
    if text.len() > STORE_LIMIT {
        return Err("review sidecar is too large (max 4 MB)".into());
    }
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err("review sidecar is empty or incomplete".into());
    }
    let raw: serde_json::Value = serde_json::from_str(trimmed)
        .or_else(|_| serde_json::from_str(&strip_trailing_commas(trimmed)))
        .map_err(|error| error.to_string())?;
    let mut parsed: ReviewFile =
        serde_json::from_value(raw.clone()).map_err(|error| error.to_string())?;
    if !matches!(parsed.format, 1..=REVIEW_FORMAT) {
        return Err("unsupported review format".into());
    }
    let original_format = parsed.format;
    if original_format >= 3 {
        validate_store_ids(&parsed)?;
        let max_next = parsed
            .reviews
            .iter()
            .filter_map(|review| review.id.strip_prefix('r')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("review id limit reached")?;
        if parsed.next_id == 0 {
            parsed.next_id = max_next;
        }
        if parsed.next_id < max_next {
            return Err("nextId must be greater than every existing review ID".into());
        }
    } else {
        ensure_ids(&mut parsed.reviews)?;
        for (index, review) in parsed.reviews.iter_mut().enumerate() {
            let color_was_stored = raw
                .get("reviews")
                .and_then(serde_json::Value::as_array)
                .and_then(|reviews| reviews.get(index))
                .and_then(serde_json::Value::as_object)
                .is_some_and(|record| record.contains_key("color"));
            if !color_was_stored {
                review.color = legacy_review_color(&review.id);
            }
        }
        parsed.next_id = parsed
            .reviews
            .iter()
            .filter_map(|review| review.id.strip_prefix('r')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("review id limit reached")?;
        parsed.origin.lenient = true;
    }
    for review in &mut parsed.reviews {
        migrate_review(review);
    }
    parsed.format = REVIEW_FORMAT;
    Ok(parsed)
}

/// Format 4 has two statuses. `applied` and `resolved` are `done`. A
/// `question` is `open` again: the agent asks in its terminal now, and the
/// question and the reader's answer, if any, join the comment so nothing is
/// lost. Safe to run on a record that is already in format 4.
fn migrate_review(review: &mut Review) {
    if matches!(review.status.as_str(), "applied" | "resolved") {
        review.status = "done".into();
    }
    let mut text = |key: &str| match review.extra.remove(key) {
        Some(serde_json::Value::String(text)) => text.trim().to_string(),
        _ => String::new(),
    };
    let (question, reply) = (text("question"), text("reply"));
    if review.status == "question" {
        review.status = "open".into();
    }
    let mut parts = vec![review.comment.trim().to_string()];
    if !question.is_empty() {
        parts.push(format!("asked: {question}"));
    }
    if !reply.is_empty() {
        parts.push(format!("answer: {reply}"));
    }
    if parts.len() > 1 {
        parts.retain(|part| !part.is_empty());
        review.comment = cut_bytes(&parts.join(" | "), FOLDED_COMMENT_LIMIT).to_string();
        if review.comment.len() > 2_000 {
            // Whole, not cut: validation allows a folded comment this long.
            review
                .extra
                .insert("folded".into(), serde_json::Value::Bool(true));
        }
    }
}

fn legacy_review_color(id: &str) -> u8 {
    id.strip_prefix('r')
        .and_then(|number| number.parse::<u64>().ok())
        .map(|number| ((number.saturating_sub(1) % 6) + 1) as u8)
        .unwrap_or(1)
}

fn validate_store_ids(store: &ReviewFile) -> Result<(), String> {
    let mut seen = HashSet::new();
    for review in &store.reviews {
        if review.id.is_empty() {
            return Err("format 3 review is missing an id".into());
        }
        if !seen.insert(&review.id) {
            return Err(format!("duplicate review id: {}", review.id));
        }
    }
    Ok(())
}

/// Agents often leave a trailing comma. serde_json will not.
fn strip_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escape = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut next = i + 1;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            if next < chars.len() && (chars[next] == '}' || chars[next] == ']') {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn adopt_reviews(store: &mut ReviewFile, basename: &str, kind: &str) {
    for review in &mut store.reviews {
        if review.file.is_empty() {
            review.file = basename.to_string();
        }
        if review.kind.is_empty() {
            review.kind = kind.to_string();
        }
    }
}

fn ensure_ids(reviews: &mut [Review]) -> Result<(), String> {
    let mut max = reviews
        .iter()
        .filter_map(|review| {
            review
                .id
                .strip_prefix('r')
                .and_then(|rest| rest.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(0);
    let mut seen = HashSet::new();
    for review in reviews.iter_mut() {
        let fresh = review.id.is_empty() || !seen.insert(review.id.clone());
        if fresh {
            max = max.checked_add(1).ok_or("review id limit reached")?;
            review.id = format!("r{max}");
            seen.insert(review.id.clone());
        }
    }
    Ok(())
}

fn next_review_id(store: &ReviewFile) -> Result<String, String> {
    if store.next_id == 0 {
        return Err("review id limit reached".into());
    }
    Ok(format!("r{}", store.next_id))
}

fn review_ranges_overlap(first: &Review, second: &Review) -> bool {
    if first.kind != second.kind {
        return false;
    }
    let range = |review: &Review| {
        let start = if review.kind == "pdf" {
            review.at.page
        } else {
            review.at.line
        }?;
        Some((start, review.at.end.unwrap_or(start).max(start)))
    };
    let (Some((first_start, first_end)), Some((second_start, second_end))) =
        (range(first), range(second))
    else {
        return false;
    };
    first_start <= second_end && second_start <= first_end
}

fn choose_review_color(store: &ReviewFile, review: &Review) -> u8 {
    let mut counts = [0usize; 17];
    for existing in &store.reviews {
        if existing.status == "open"
            && review_ranges_overlap(existing, review)
            && (1..=16).contains(&existing.color)
        {
            counts[usize::from(existing.color)] += 1;
        }
    }
    let seed = store.next_id.saturating_sub(1) as usize % 16;
    for offset in 0..16 {
        let color = (seed + offset) % 16 + 1;
        if counts[color] == 0 {
            return color as u8;
        }
    }
    let least_used = *counts[1..].iter().min().unwrap_or(&0);
    for offset in 0..16 {
        let color = (seed + offset) % 16 + 1;
        if counts[color] == least_used {
            return color as u8;
        }
    }
    1
}

fn document_sha256(path: &Path) -> Result<String, String> {
    file_sha256(std::fs::File::open(path).map_err(|error| error.to_string())?)
}

fn file_sha256(mut file: std::fs::File) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    Ok(format!("sha256:{}", hex_lower(&digest.finalize())))
}

/// Lowercase hex of a digest. sha2 0.11 digests no longer implement `LowerHex`.
fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Same digest as `file_sha256`, for text already read. `read_to_string`
/// accepts only valid UTF-8, so the string holds exactly the file's bytes.
fn text_sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex_lower(&Sha256::digest(text.as_bytes())))
}

struct ReviewLock(std::fs::File);

impl ReviewLock {
    fn acquire(sidecar: &ReviewPath) -> Result<Self, String> {
        let file = Self::open(sidecar).map_err(|error| error.to_string())?;
        Self::wait(file)
    }

    /// Like `acquire`, but `None` when the folder does not let us create the
    /// lock file. Reads then go ahead without it.
    fn acquire_for_read(sidecar: &ReviewPath) -> Result<Option<Self>, String> {
        match Self::open(sidecar) {
            Ok(file) => Self::wait(file).map(Some),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn open(sidecar: &ReviewPath) -> std::io::Result<std::fs::File> {
        sidecar.ensure_folder()?;
        let lock_path = sidecar.with_extension(format!(
            "{}.lock",
            sidecar
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("json")
        ));
        let mut options = cap_std::fs::OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        // macOS answers ENOENT to every writer that loses a race to create
        // the same name relative to a directory handle, although the file
        // then exists. One more try opens it; a missing folder still fails.
        let mut tries = 0;
        loop {
            match lock_path.open_with(&options) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && tries < 3 => {
                    tries += 1;
                }
                result => return result,
            }
        }
    }

    fn wait(file: std::fs::File) -> Result<Self, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self(file)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err("timed out waiting for review transaction lock".into());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.to_string()),
            }
        }
    }
}

impl Drop for ReviewLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Write the document's store `.pdf-next/{stem}.json` and its inbox
/// `{stem}_review.txt`. A store read from the files of a version before 0.19
/// is written, read back and compared first; only then are those files
/// removed. When a step fails the old files stay and the error is returned.
fn save_store(doc: &ReviewPath, store: &mut ReviewFile) -> Result<(), String> {
    save_store_as(doc, store, true)
}

/// `save_store`; with `bump` false the revision stays: settle stamps digests
/// that no reader or agent sees, and an agent's `--expected-revision` must
/// survive them.
fn save_store_as(doc: &ReviewPath, store: &mut ReviewFile, bump: bool) -> Result<(), String> {
    let sidecar = doc.sidecar();
    store.inbox_warning = None;
    store.format = REVIEW_FORMAT;
    if store.origin.old_files {
        apply_pending_done(doc, store);
    }
    let minimum_next_id = store
        .reviews
        .iter()
        .filter_map(|review| review.id.strip_prefix('r')?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("review id limit reached")?;
    store.next_id = store.next_id.max(minimum_next_id);
    if bump {
        store.revision = store
            .revision
            .checked_add(1)
            .ok_or("review revision limit reached")?;
    }
    validate_store_ids(store)?;
    // A quote is matched with its whitespace collapsed, so it is stored that
    // way: one line, no newlines from a selection across MathML glyphs.
    for review in &mut store.reviews {
        if review
            .quote
            .contains(|c: char| c.is_whitespace() && c != ' ')
            || review.quote.contains("  ")
        {
            review.quote = review
                .quote
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    for review in &store.reviews {
        validate_review(review)?;
    }
    if sidecar.exists() {
        let previous = sidecar
            .read_to_string()
            .map_err(|error| error.to_string())?;
        stamp_changes(&parse_store(&previous)?, store);
    } else {
        stamp_changes(&empty_store(), store);
    }
    store.stamped = Some(store.revision);
    let json = store_json(store)?;
    if json.len() > STORE_LIMIT {
        return Err(
            "the review store would be too large (max 4 MB): resolve or remove some reviews".into(),
        );
    }
    // Windows readers can briefly block an atomic replacement.
    write_atomic_bytes(&sidecar, json.as_bytes())?;
    if store.origin.old_files {
        if let Err(error) = confirm_migration(doc, store) {
            // Back to where it was: the old files are read again next time.
            let _ = sidecar.remove_file();
            return Err(error);
        }
    }
    // The store is saved. The inbox follows it, but a failure here is a
    // warning: an error would make a caller retry and file a comment twice.
    if let Err(error) = write_inbox(doc, store) {
        eprintln!("pdf-next: warning: {error}");
        store.inbox_warning = Some(error);
    }
    if store.origin.old_files {
        remove_migrated_files(doc, store);
        store.origin = Origin::default();
    }
    Ok(())
}

/// The first line pdf-next writes in `{stem}_review.txt`: `# notes.md rev 12: …`.
///
/// `inbox_header_start` writes it and this reads it, so they cannot drift.
/// A document name may itself contain " rev ", so every occurrence is tried.
fn is_inbox_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("# ") else {
        return false;
    };
    rest.match_indices(INBOX_REV).any(|(at, _)| {
        let after = &rest[at + INBOX_REV.len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        digits > 0 && after[digits..].starts_with(':')
    })
}

const INBOX_REV: &str = " rev ";

/// `# notes.md rev 12: 3 open`
fn inbox_header_start(document: &str, revision: u64, open: usize) -> String {
    format!("# {document}{INBOX_REV}{revision}: {open} open")
}

/// `{stem}_review.txt`: what the agent reads. It follows every store write.
/// A file there that pdf-next did not write is not overwritten.
fn write_inbox(doc: &ReviewPath, store: &ReviewFile) -> Result<(), String> {
    let name = review_inbox(doc).file_name().unwrap_or_default().to_owned();
    let inbox = doc.sibling(&name);
    let shown = name.to_string_lossy();
    match inbox.open() {
        Ok(mut file) => {
            use std::io::Read;
            let mut head = Vec::new();
            file.by_ref()
                .take(512)
                .read_to_end(&mut head)
                .map_err(|error| format!("{shown}: {error}"))?;
            let head = String::from_utf8_lossy(&head);
            let first = head.lines().next().unwrap_or("");
            if !head.trim().is_empty() && !is_inbox_header(first) {
                return Err(format!(
                    "{shown} is not pdf-next's inbox; move it so the agent can read the comments"
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("{shown}: {error}")),
    }
    write_atomic_bytes(
        &inbox,
        agent_view(store, &doc.file_name_string()).as_bytes(),
    )
    .map_err(|error| format!("{shown}: {error}"))
}

/// Lines an agent left in a version-0.18 `{stem}_review.done`: `<id> <what
/// changed>` closes the Markdown comment. A line that cannot be applied (a
/// question, a PDF, an id that is not here) keeps the file.
fn apply_pending_done(doc: &ReviewPath, store: &mut ReviewFile) {
    const LIMIT: u64 = 1024 * 1024;
    let file = doc.sibling(format!("{}_review.done", document_stem(doc)));
    let Ok(basename) = document_basename(doc) else {
        store.origin.done_applied = false;
        return;
    };
    let text = match file.metadata() {
        Err(_) => {
            store.origin.done_applied = true;
            return;
        }
        Ok(metadata) if metadata.len() > LIMIT => {
            store.origin.done_applied = false;
            return;
        }
        Ok(_) => file.read_to_string(),
    };
    let Ok(text) = text else {
        store.origin.done_applied = false;
        return;
    };
    let mut all = true;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (id, note) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let note = note.trim();
        let review = store
            .reviews
            .iter_mut()
            .find(|review| review.id == id && review.file == basename && review.kind == "markdown");
        match review {
            Some(review)
                if review_command::valid_id(id) && !note.is_empty() && !note.starts_with('?') =>
            {
                review.status = "done".into();
                review.resolution = cut_bytes(note, 4_000).to_string();
                review.closed_by = None;
            }
            _ => all = false,
        }
    }
    store.origin.done_applied = all;
}

/// Read the new store back: the same number of comments, the same ids.
fn confirm_migration(doc: &ReviewPath, store: &ReviewFile) -> Result<(), String> {
    let text = doc
        .sidecar()
        .read_to_string()
        .map_err(|error| format!("could not read the new review store back: {error}"))?;
    let back = parse_store(&text)?;
    let ids = |store: &ReviewFile| -> Vec<String> {
        store
            .reviews
            .iter()
            .map(|review| review.id.clone())
            .collect()
    };
    if ids(&back) != ids(store) {
        return Err("the new review store does not match the old one; the old files stay".into());
    }
    Ok(())
}

/// The files a version before 0.19 wrote for this document, which the new
/// store replaces. Exact names, in the document's folder. The folder's own
/// `_review.json` goes only when it was merged and every row in it names this
/// document or has no name (a row without one is adopted for this document);
/// a pending `.done` goes only when all its lines were applied.
fn remove_migrated_files(doc: &ReviewPath, store: &ReviewFile) {
    let name = |suffix: &str| format!("{}{suffix}", document_stem(doc));
    let mut old = vec![
        name("_review.json"),
        name("_review.json.bak"),
        name("_review.json.pre-v3.bak"), // legacy backup of a format 1 or 2 store
        name("_review.json.lock"),
        name("_review.agent.txt"),
    ];
    if store.origin.done_applied {
        old.push(name("_review.done"));
    }
    if store.origin.legacy_folder && legacy_folder_is_only_this_document(doc) {
        old.push(LEGACY_REVIEW_FILE.to_string());
        old.push(format!("{LEGACY_REVIEW_FILE}.lock"));
    }
    for file in old {
        let _ = doc.sibling(file).remove_file();
    }
}

fn legacy_folder_is_only_this_document(doc: &ReviewPath) -> bool {
    let Ok(basename) = document_basename(doc) else {
        return false;
    };
    doc.sibling(LEGACY_REVIEW_FILE)
        .read_to_string()
        .ok()
        .and_then(|text| parse_store(&text).ok())
        // A row without a name is adopted for this document, so it does not
        // keep the file.
        .is_some_and(|old| {
            old.reviews
                .iter()
                .all(|review| review.file.is_empty() || review.file == basename)
        })
}

/// Give every review that differs from the stored one, or has no stamp yet,
/// this revision as its `rev`. `brief --since` reads it. After a write by an
/// older version, which keeps stamps it does not update, every item is
/// stamped again: it may have changed.
fn stamp_changes(prior: &ReviewFile, store: &mut ReviewFile) {
    let before: HashMap<&str, &Review> = prior
        .reviews
        .iter()
        .map(|review| (review.id.as_str(), review))
        .collect();
    for review in &mut store.reviews {
        let same = stamps_current(prior)
            && review.rev.is_some()
            && before
                .get(review.id.as_str())
                .is_some_and(|old| **old == *review);
        if !same {
            review.rev = Some(store.revision);
        }
    }
}

/// The store as written to disk: the header on the first line, then one
/// review per line as compact JSON, so `grep '"id":"r12"'` prints the whole
/// item and an agent can read one item without the rest. Still plain JSON.
fn store_json(store: &ReviewFile) -> Result<String, String> {
    let head = ReviewFile {
        reviews: Vec::new(),
        inbox_warning: None,
        ..store.clone()
    };
    let head = serde_json::to_string(&head).map_err(|error| error.to_string())?;
    let empty = head
        .match_indices("\"reviews\":[]")
        .find(|(at, _)| matches!(head[..*at].chars().last(), Some(',' | '{')))
        .map(|(at, _)| at)
        .ok_or("could not lay out the review store")?;
    let mut out = String::with_capacity(head.len() + store.reviews.len() * 512);
    out.push_str(&head[..empty]);
    out.push_str("\"reviews\":[");
    for (index, review) in store.reviews.iter().enumerate() {
        out.push_str(if index == 0 { "\n" } else { ",\n" });
        out.push_str(&serde_json::to_string(review).map_err(|error| error.to_string())?);
    }
    if !store.reviews.is_empty() {
        out.push('\n');
    }
    out.push(']');
    out.push_str(&head[empty + "\"reviews\":[]".len()..]);
    out.push('\n');
    Ok(out)
}

/// Quote text for the agent view: compatibility forms folded (the math
/// alphabet's 𝑣 reads v), whitespace collapsed, cut on a word boundary.
fn view_quote(quote: &str, limit: usize) -> String {
    use unicode_normalization::UnicodeNormalization;
    let folded: String = quote.nfkc().collect();
    let flat = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let cut: String = flat.chars().take(limit).collect();
    let kept = match cut.rfind(' ') {
        Some(space) if space > 0 => &cut[..space],
        _ => cut.as_str(),
    };
    format!("{}…", kept.trim_end())
}

/// Line or page where a review starts.
fn review_start(review: &Review) -> Option<u32> {
    if review.kind == "pdf" {
        review.at.page
    } else {
        review.at.line
    }
}

/// `L12`, `L40-42`, `p7`.
fn review_location(review: &Review) -> String {
    let mark = if review.kind == "pdf" { "p" } else { "L" };
    match (review_start(review), review.at.end) {
        (Some(start), Some(end)) if end > start => format!("{mark}{start}-{end}"),
        (Some(start), _) => format!("{mark}{start}"),
        (None, _) => format!("{mark}?"),
    }
}

/// Open reviews in reading order, then by ID.
fn open_in_order(store: &ReviewFile) -> Vec<&Review> {
    let mut open: Vec<&Review> = store
        .reviews
        .iter()
        .filter(|r| r.status == "open")
        .collect();
    open.sort_by_key(|review| {
        let start = review_start(review);
        (
            start.is_none(),
            start.unwrap_or(0),
            review
                .id
                .trim_start_matches('r')
                .parse::<u64>()
                .unwrap_or(0),
        )
    });
    open
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What one review asks, in the agent view's words. Improve and Request say
/// it in the comment and the buttons; the other actions name themselves.
fn review_task(review: &Review) -> String {
    let comment = one_line(&review.comment);
    let asked = requests_text(&review.requests);
    let action = review.action.as_str();
    let mut task = match (action, comment.is_empty()) {
        ("improve" | "request", true) if !asked.is_empty() => asked.clone(),
        ("request", false) if !asked.is_empty() => format!("{asked}; note \"{comment}\""),
        ("improve" | "request", false) => comment,
        ("improve" | "request", true) => "improve (no comment)".into(),
        ("define", true) => "define: add parenthetical definition () after term".into(),
        ("define", false) => {
            format!("define: suggestion \"{comment}\" (parenthetical definition () after term)")
        }
        ("gloss", true) => "gloss: add brief gloss in text".into(),
        ("gloss", false) => format!("gloss: suggestion \"{comment}\" (brief gloss in text)"),
        (_, true) => action.to_string(),
        (_, false) => format!("{action}: {comment}"),
    };
    if !asked.is_empty() && !task.contains(&asked) {
        task = format!("{task} ({asked})");
    }
    task
}

/// Quote characters the agent view keeps: enough to find the place. The
/// exact words are in the document.
const VIEW_QUOTE: usize = 80;

/// One item of the agent view: `r3 L7 move this before the table | "the table below"`.
fn view_line(review: &Review, file: bool, quote_limit: usize) -> String {
    format!(
        "{} {}{} {} | \"{}\"",
        review.id,
        if file {
            format!("{} ", review.file)
        } else {
            String::new()
        },
        review_location(review),
        review_task(review),
        view_quote(&review.quote, quote_limit),
    )
}

/// The document the view names, and whether items need their file name: a
/// store shared by more than one file names it on every line.
fn view_document(store: &ReviewFile, stem: &str) -> (String, bool) {
    let files: std::collections::BTreeSet<&str> =
        store.reviews.iter().map(|r| r.file.as_str()).collect();
    match files.len() {
        0 => (stem.to_string(), false),
        1 => (files.into_iter().next().unwrap_or(stem).to_string(), false),
        _ => (stem.to_string(), true),
    }
}

/// `done …` as the agent types it; a PDF needs the build that succeeded.
fn done_usage(document: &str, id: &str, pdf: bool) -> String {
    format!(
        "pdf-next reviews done {document} {id} \"<what you changed>\"{}",
        if pdf {
            " --built \"<build command>\""
        } else {
            ""
        }
    )
}

const ASK_RULE: &str = "An ask item means the text is unclear: rewrite it so it answers that";

/// What the header of the agent view says to do about the reader.
const ASK_IN_TERMINAL: &str = "Ask the reader in your terminal, not through pdf-next";

/// `{stem}_review.txt`: one header line, then one line per open review, in
/// reading order. Built for an agent's context window: the location, the
/// task and enough of the quote to find the text. With nothing open it is one
/// line.
fn agent_view(store: &ReviewFile, document_name: &str) -> String {
    agent_view_since(store, document_name, None)
}

/// The agent view, with `since`: only the open items changed after that
/// store revision. An item without a change stamp counts as changed.
fn agent_view_since(store: &ReviewFile, document_name: &str, since: Option<u64>) -> String {
    let (document, named) = view_document(store, document_name);
    let pdf = store.reviews.iter().any(|r| r.kind == "pdf") || document.ends_with(".pdf");
    let open = open_in_order(store);
    if open.is_empty() {
        return format!("# {document} rev {}: nothing open\n", store.revision);
    }
    let listed: Vec<&Review> = open
        .iter()
        .copied()
        .filter(|r| {
            since.is_none_or(|since| !stamps_current(store) || r.rev.is_none_or(|rev| rev > since))
        })
        .collect();
    let mut out = inbox_header_start(&document, store.revision, open.len());
    if let Some(since) = since {
        out.push_str(&format!(" ({} changed since rev {since})", listed.len()));
    }
    out.push_str(". Read the open items, edit ");
    if pdf {
        out.push_str(&format!(
            "the LaTeX source and build. Close an item: {}",
            done_usage(&document, "<id>", true)
        ));
    } else {
        out.push_str(&format!(
            "{document}. pdf-next marks a Markdown item done when its quoted text is edited or removed, once the file has been quiet for 2 seconds, and only for an item it has seen in place. Any other item (words kept: bold, italic, define, gloss, check, expand, a request) stays open: close it with {}",
            done_usage(&document, "<id>", false)
        ));
    }
    out.push_str(&format!(". {ASK_IN_TERMINAL}"));
    if listed
        .iter()
        .any(|r| r.requests.iter().any(|q| q.starts_with("ask:")))
    {
        out.push_str(". ");
        out.push_str(ASK_RULE);
    }
    out.push('\n');
    for review in listed {
        out.push_str(&view_line(review, named, VIEW_QUOTE));
        out.push('\n');
    }
    out
}

/// `reviews next`: the first open item in reading order and, for Markdown,
/// the source lines its quote is on, numbered.
fn next_view(store: &ReviewFile, stem: &str, source: Option<&str>) -> String {
    let (document, named) = view_document(store, stem);
    let open = open_in_order(store);
    let Some(review) = open.first().copied() else {
        return format!("# {document}: nothing open");
    };
    let mut item = review.clone();
    let lines = source.and_then(|source| quote_lines(source, review));
    if let Some((first, last, _)) = lines.as_ref() {
        item.at.line = Some(*first);
        item.at.end = (last > first).then_some(*last);
    }
    let mut out = format!(
        "# {document}: {} open. {} ({ASK_IN_TERMINAL})",
        open.len(),
        if review.kind == "pdf" {
            format!("Close it: {}", done_usage(&document, &review.id, true))
        } else {
            format!(
                "Edit the quoted text, then close it: {}",
                done_usage(&document, &review.id, false)
            )
        },
    );
    if review.requests.iter().any(|q| q.starts_with("ask:")) {
        out.push_str(". ");
        out.push_str(ASK_RULE);
    }
    out.push('\n');
    // A PDF has no source lines to show, so its quote is the way in.
    let quote_limit = if review.kind == "pdf" {
        400
    } else {
        VIEW_QUOTE
    };
    out.push_str(&view_line(&item, named, quote_limit));
    out.push('\n');
    if let Some((_, _, text)) = lines {
        out.push_str(&text);
    }
    out
}

/// Most source lines `next` prints for one item.
const NEXT_LINES: u32 = 30;

/// The lines of a Markdown source that hold a review's quote, found as the
/// app finds it, or else its recorded block up to the next blank line.
fn quote_lines(source: &str, review: &Review) -> Option<(u32, u32, String)> {
    let all: Vec<&str> = source.lines().collect();
    let anchor = review.anchor.clone().unwrap_or_default();
    let text = review_locate::rendered(source);
    let found = match review_locate::resolve(
        &text.chars,
        &review.quote,
        anchor.prefix.as_deref().unwrap_or(""),
        anchor.suffix.as_deref().unwrap_or(""),
    ) {
        review_locate::Found::Located { start, end, .. }
        | review_locate::Found::Changed { start, end } => Some((start, end)),
        _ => None,
    };
    let (first, last) = match found {
        Some((start, end)) => (text.lines[start], text.lines[end - 1]),
        None => {
            let first = review.at.line?;
            let mut last = review.at.end.unwrap_or(first).max(first);
            while (last as usize) < all.len() && !all[last as usize].trim().is_empty() {
                last += 1;
            }
            (first, last)
        }
    };
    let last = last.min(first + NEXT_LINES - 1);
    let mut out = String::new();
    for number in first..=last {
        let line = all.get(number as usize - 1)?;
        out.push_str(&format!("{number}| {line}\n"));
    }
    Some((first, last, out))
}

/// At most `limit` bytes of `text`, cut on a character boundary: the store
/// limits are bytes.
fn cut_bytes(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The agent view of a document's store, as `{stem}_review.txt` holds it, or
/// with `since` only the items changed after that revision.
fn review_brief(doc_path: &ReviewPath, since: Option<u64>) -> Result<String, String> {
    let store = load_store(doc_path)?;
    Ok(agent_view_since(
        &store,
        &doc_path.file_name_string(),
        since,
    ))
}

/// `reviews next`: the first open item, with its source lines for Markdown.
fn review_next(doc_path: &ReviewPath) -> Result<String, String> {
    let store = load_store(doc_path)?;
    let source = if kind_for(doc_path) == "markdown" {
        Some(read_markdown_source(doc_path)?)
    } else {
        None
    };
    Ok(next_view(
        &reviews_for_file(store, &document_basename(doc_path)?),
        &doc_path.file_name_string(),
        source.as_deref(),
    ))
}

/// The text of an admitted Markdown document, bounded like the viewer's read.
fn read_markdown_source(doc_path: &ReviewPath) -> Result<String, String> {
    let metadata = doc_path.metadata().map_err(|error| error.to_string())?;
    if metadata.len() > MARKDOWN_LIMIT {
        return Err("markdown file is too large".into());
    }
    doc_path.read_to_string().map_err(|error| error.to_string())
}

/// `pdf-next reviews done`: mark one review done with what was changed.
/// For a PDF, `built` is the build command that succeeded; a PDF review is
/// never marked done without one.
fn mark_review_done(
    doc_path: &ReviewPath,
    id: &str,
    text: &str,
    built: Option<&str>,
) -> Result<ReviewFile, String> {
    let basename = document_basename(doc_path)?;
    let _lock = ReviewLock::acquire(&doc_path.sidecar())?;
    let mut store = load_store(doc_path)?;
    let review = store
        .reviews
        .iter_mut()
        .find(|review| review.id == id && review.file == basename)
        .ok_or_else(|| format!("{id} is not a review of {basename}"))?;
    if review.kind == "pdf" {
        let command =
            built.ok_or("a PDF review needs --built \"<the build command that succeeded>\"")?;
        review.build = Some(serde_json::json!({ "success": true, "command": command }));
    }
    review.status = "done".into();
    review.closed_by = None;
    review.resolution = text.trim().to_string();
    save_store(doc_path, &mut store)?;
    Ok(reviews_for_file(store, &basename))
}

/// `pdf-next reviews add`: file a review from a script. It goes through the
/// same checks, lock and colour choice as one made in the app. Markdown
/// reviews get their context from the source when the quote is found there.
fn add_review_record(
    document: &str,
    mut review: Review,
    allowed: &AllowedDocuments,
) -> Result<(String, ReviewFile), String> {
    let doc_path = open_review_document(document, allowed)?;
    review.file = document_basename(&doc_path)?;
    review.kind = kind_for(&doc_path).to_string();
    if review.kind == "markdown" && review.anchor.is_none() {
        let source = read_markdown_source(&doc_path)?;
        let text = review_locate::rendered(&source);
        let line = review.at.line.unwrap_or(1);
        let candidates = match review_locate::resolve(&text.chars, &review.quote, "", "") {
            review_locate::Found::Located { start, end, .. } => vec![(start, end)],
            review_locate::Found::Ambiguous(all) => all,
            _ => Vec::new(),
        };
        // A repeated quote is the one nearest the line given.
        if let Some((start, end)) = candidates
            .into_iter()
            .min_by_key(|(start, _)| text.block_lines[*start].abs_diff(line))
        {
            let (prefix, suffix) = review_locate::context_at(&text.chars, start, end);
            review.anchor = Some(ReviewAnchor {
                prefix: Some(prefix),
                suffix: Some(suffix),
                ..ReviewAnchor::default()
            });
        }
    }
    let store = write_review(document, review, allowed)?;
    let id = store
        .reviews
        .iter()
        .filter_map(|review| Some((review.id.strip_prefix('r')?.parse::<u64>().ok()?, review)))
        .max_by_key(|(number, _)| *number)
        .map(|(_, review)| review.id.clone())
        .ok_or("the review was not saved")?;
    Ok((id, store))
}

/// Where an open Markdown review stands in the source as it is now.
enum Place {
    /// The quoted words are there, at these characters of the rendered text.
    Intact(usize, usize),
    /// The words were edited; this is what stands there now.
    Edited(usize, usize),
    /// Neither the words nor a close edit of them are in the text.
    Gone,
    /// The place cannot be told: a repeated quote with no context to choose by,
    /// or a quote too short to search for.
    Unsure,
}

/// Find a review in the rendered text, as the app finds it, then with a fuzzy
/// search near its old line for a quote the app's rules cannot place.
fn place_review(text: &review_locate::Rendered, review: &Review) -> Place {
    let anchor = review.anchor.clone().unwrap_or_default();
    let near = review
        .at
        .line
        .and_then(|line| text.block_lines.iter().position(|at| *at >= line))
        .unwrap_or(0);
    if review_locate::normalize(&review.quote).len() < 2 {
        return Place::Unsure;
    }
    match review_locate::resolve(
        &text.chars,
        &review.quote,
        anchor.prefix.as_deref().unwrap_or(""),
        anchor.suffix.as_deref().unwrap_or(""),
    ) {
        review_locate::Found::Located { start, end, .. } => Place::Intact(start, end),
        // The words changed: the quote stays as the reader made it, and
        // its lines follow the text that stands there now.
        review_locate::Found::Changed { start, end } => Place::Edited(start, end),
        review_locate::Found::Ambiguous(all) => all
            .into_iter()
            .min_by_key(|(start, _)| start.abs_diff(near))
            .filter(|_| anchor.prefix.is_some() || anchor.suffix.is_some())
            .map_or(Place::Unsure, |(start, end)| Place::Intact(start, end)),
        // The quote is in the text but the rules could not tell where it
        // belongs (a short quote whose neighbours changed): it is not gone.
        review_locate::Found::Unlocated
            if review_locate::count_exact(&text.chars, &review.quote) > 0 =>
        {
            Place::Unsure
        }
        review_locate::Found::Unlocated => review_locate::fuzzy(&text.chars, &review.quote, near)
            .map_or(Place::Gone, |(start, end)| Place::Edited(start, end)),
    }
}

/// Record the lines and the context where a review was found. True when
/// anything differs from what the review held. The anchor digest is stamped
/// only when before is this text's digest: an edited quote is recorded where
/// it follows, but it is not placed on this text, so settle still examines it.
fn record_place(
    review: &mut Review,
    text: &review_locate::Rendered,
    (start, end): (usize, usize),
    before: Option<&str>,
) -> bool {
    let anchor = review.anchor.clone().unwrap_or_default();
    let line = text.block_lines[start];
    let last = text.block_lines[end - 1].max(line);
    let (prefix, suffix) = review_locate::context_at(&text.chars, start, end);
    let lines = (review.at.line, review.at.end);
    review.at.line = Some(line);
    review.at.end = (last > line).then_some(last);
    let context = (Some(prefix), Some(suffix));
    if context != (anchor.prefix.clone(), anchor.suffix.clone())
        || lines != (review.at.line, review.at.end)
    {
        let moved_anchor = review.anchor.get_or_insert_with(ReviewAnchor::default);
        (moved_anchor.prefix, moved_anchor.suffix) = context;
        if let Some(digest) = before {
            moved_anchor.document_revision = Some(digest.to_string());
        }
        return true;
    }
    false
}

/// What `relocate` did with one review.
#[derive(Debug, PartialEq)]
enum Relocated {
    Moved { from: String, to: String },
    Unchanged,
    NotFound,
}

/// `pdf-next reviews relocate`: find each open Markdown review in the source
/// as it is now, and record its lines and context, as the app does while it
/// shows the file. A quote the app's rules cannot place is looked for with a
/// fuzzy search near its old line. Done items are left alone.
fn relocate_reviews(
    document: &str,
    expected_revision: Option<u64>,
    allowed: &AllowedDocuments,
    dry_run: bool,
) -> Result<(Vec<(String, Relocated)>, ReviewFile), String> {
    let doc_path = open_review_document(document, allowed)?;
    if kind_for(&doc_path) != "markdown" {
        return Err("relocate is for Markdown documents".into());
    }
    let basename = document_basename(&doc_path)?;
    let _lock = ReviewLock::acquire(&doc_path.sidecar())?;
    let mut store = load_store(&doc_path)?;
    if let Some(revision) = expected_revision {
        if revision != store.revision {
            return Err(format!(
                "review conflict: revision changed (expected {revision}, found {})",
                store.revision
            ));
        }
    }
    let source = read_markdown_source(&doc_path)?;
    let digest = text_sha256(&source);
    let text = review_locate::rendered(&source);
    let mut report = Vec::new();
    let mut changed = false;
    for review in store
        .reviews
        .iter_mut()
        .filter(|review| review.file == basename && review.status == "open")
    {
        let from = review_location(review);
        let (place_start, place_end, intact) = match place_review(&text, review) {
            Place::Intact(start, end) => (start, end, true),
            Place::Edited(start, end) => (start, end, false),
            _ => {
                report.push((review.id.clone(), Relocated::NotFound));
                continue;
            }
        };
        let lines = (review.at.line, review.at.end);
        // Only an intact quote is placed on this text; an edited one follows
        // the lines but stays for settle to close.
        changed |= record_place(
            review,
            &text,
            (place_start, place_end),
            intact.then_some(digest.as_str()),
        );
        report.push((
            review.id.clone(),
            if lines == (review.at.line, review.at.end) {
                Relocated::Unchanged
            } else {
                Relocated::Moved {
                    from,
                    to: review_location(review),
                }
            },
        ));
    }
    if changed && !dry_run {
        save_store(&doc_path, &mut store)?;
    }
    Ok((report, reviews_for_file(store, &basename)))
}

/// What pdf-next writes as the resolution of a comment it closes itself.
const CLOSED_EDITED: &str = "closed by pdf-next: quoted text edited";
const CLOSED_REMOVED: &str = "closed by pdf-next: quoted text removed";
/// `closedBy` of a comment pdf-next closed on its own.
const CLOSED_BY: &str = "pdf-next";

/// A file written in the last two seconds may be half written (a writer that
/// truncates and then writes, a branch switch): settle leaves it for later.
const QUIET_BEFORE_SETTLE: Duration = Duration::from_secs(2);
/// A modification time further ahead than this does not count as recent.
const FUTURE_MTIME_SLACK: Duration = Duration::from_secs(5);
/// The watcher settles a changed file again this long after the change.
const SETTLE_AGAIN_AFTER: Duration = Duration::from_millis(2_500);

fn written_recently(doc_path: &ReviewPath) -> bool {
    let modified = doc_path
        .metadata()
        .and_then(|metadata| metadata.modified())
        .map(cap_std::time::SystemTime::into_std);
    match modified {
        // A time in the future by more than a clock's wobble is a file that
        // was stamped on purpose (a copy, a build tool), not a write in
        // progress: waiting for it would block settle for good.
        Ok(modified) => match SystemTime::now().duration_since(modified) {
            Ok(age) => age < QUIET_BEFORE_SETTLE,
            Err(ahead) => ahead.duration() <= FUTURE_MTIME_SLACK,
        },
        // A clock or a file system that cannot say: wait rather than guess.
        Err(_) => true,
    }
}

/// What settle did to the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Settled {
    Nothing,
    /// Only digests were stamped: nothing a reader or an agent would see.
    Stamps,
    /// A comment closed, reopened or moved.
    Changes,
}

/// A comment is closed by pdf-next only when its quote was seen in place at
/// some digest (`verifiedDigest`), is not there now, and the file looks
/// finished. A comment left open by mistake costs one click; a comment closed
/// by mistake costs the reader's work.
///
/// Per Markdown comment of the file:
/// - open: found unchanged, it follows its text and is verified; edited or
///   not found, it is closed if verified and otherwise marked unverifiable and
///   left open; a place that cannot be told leaves it as it is. A comment the
///   reader reopened is left alone on the text it was reopened on.
/// - closed by pdf-next: when its quote is found unchanged again, it is open
///   again. Comments closed by the reader or by `done` are never touched.
fn settle_reviews(store: &mut ReviewFile, source: &str, basename: &str) -> Settled {
    let digest = text_sha256(source);
    let mut text = None;
    let mut settled = Settled::Nothing;
    for review in store
        .reviews
        .iter_mut()
        .filter(|review| review.file == basename && review.kind == "markdown")
    {
        let placed_here = review
            .anchor
            .as_ref()
            .and_then(|anchor| anchor.document_revision.as_deref())
            == Some(digest.as_str());
        let auto_closed = review.status == "done" && review.closed_by.as_deref() == Some(CLOSED_BY);
        if review.status == "open" {
            if review.reopened_at.as_deref() == Some(digest.as_str()) {
                continue;
            }
            if placed_here && (review.verified_digest.is_some() || review.unverifiable) {
                continue;
            }
        } else if !auto_closed || placed_here {
            continue;
        }
        // The text moved on from the one the reader reopened it on.
        let was_held = review.reopened_at.take().is_some();
        let text = text.get_or_insert_with(|| review_locate::rendered(source));
        let place = place_review(text, review);
        // The renderer has no text for raw HTML: a quote still on the page
        // inside a tag is not gone.
        let place =
            if matches!(place, Place::Gone) && review_locate::quote_in_raw(source, &review.quote) {
                Place::Unsure
            } else {
                place
            };
        let stamp = |review: &mut Review| {
            review
                .anchor
                .get_or_insert_with(ReviewAnchor::default)
                .document_revision = Some(digest.clone());
        };
        let result = match place {
            Place::Intact(start, end) => {
                let moved = record_place(review, text, (start, end), Some(&digest));
                stamp(review);
                review.verified_digest = Some(digest.clone());
                review.unverifiable = false;
                if auto_closed {
                    review.status = "open".into();
                    review.closed_by = None;
                    review.resolution.clear();
                    Settled::Changes
                } else if moved {
                    Settled::Changes
                } else {
                    Settled::Stamps
                }
            }
            Place::Edited(..) | Place::Gone if auto_closed => {
                stamp(review);
                Settled::Stamps
            }
            Place::Edited(..) | Place::Gone if review.verified_digest.is_none() => {
                review.unverifiable = true;
                stamp(review);
                Settled::Stamps
            }
            Place::Edited(..) | Place::Gone => {
                review.status = "done".into();
                review.closed_by = Some(CLOSED_BY.into());
                review.resolution = if matches!(place, Place::Edited(..)) {
                    CLOSED_EDITED
                } else {
                    CLOSED_REMOVED
                }
                .into();
                stamp(review);
                Settled::Changes
            }
            Place::Unsure => Settled::Nothing,
        };
        settled = settled.max(if was_held {
            result.max(Settled::Stamps)
        } else {
            result
        });
    }
    settled
}

fn settle_markdown_if_quiet(
    doc_path: &ReviewPath,
    store: &mut ReviewFile,
    basename: &str,
) -> Result<Settled, String> {
    let source = read_markdown_source(doc_path)?;
    if source.trim().is_empty() || written_recently(doc_path) {
        return Ok(Settled::Nothing);
    }
    Ok(settle_reviews(store, &source, basename))
}

/// Bring a document's store up to date: move a store from before 0.19 to its
/// new place, and for Markdown close the comments whose text was edited or
/// removed (see `settle_reviews`). Runs when the app opens a file, when the
/// file changes (and again once it has been quiet), and at the start of every
/// CLI command. Writes only when something changed, and bumps the revision
/// only for a change a reader or an agent would see. True when it wrote.
fn settle_document(doc_path: &ReviewPath) -> Result<bool, String> {
    let sidecar = doc_path.sidecar();
    let any_store = sidecar.exists()
        || doc_path
            .sibling(
                legacy_review_sidecar(doc_path)
                    .file_name()
                    .unwrap_or_default(),
            )
            .exists()
        || doc_path.sibling(LEGACY_REVIEW_FILE).exists();
    if !any_store {
        return Ok(false);
    }
    let markdown = kind_for(doc_path) == "markdown";
    let basename = document_basename(doc_path)?;
    let has_work = |store: &ReviewFile| {
        markdown
            && store.reviews.iter().any(|review| {
                review.file == basename
                    && review.kind == "markdown"
                    && (review.status == "open"
                        || (review.status == "done"
                            && review.closed_by.as_deref() == Some(CLOSED_BY)))
            })
    };
    // Look first without the lock: a document with nothing to settle gets no
    // folder, no lock file and no inbox file.
    let preview = load_store(doc_path)?;
    if !preview.origin.old_files && !has_work(&preview) {
        return Ok(false);
    }
    // A folder that does not let us create the lock file cannot be written
    // to either: nothing to settle.
    let Some(_lock) = ReviewLock::acquire_for_read(&sidecar)? else {
        return Ok(false);
    };
    let mut store = load_store(doc_path)?;
    let mut settled = if store.origin.old_files {
        Settled::Changes
    } else {
        Settled::Nothing
    };
    if has_work(&store) {
        settled = settled.max(settle_markdown_if_quiet(doc_path, &mut store, &basename)?);
    }
    if settled == Settled::Nothing {
        return Ok(false);
    }
    save_store_as(doc_path, &mut store, settled == Settled::Changes)?;
    Ok(true)
}

fn write_atomic_bytes(destination: &ReviewPath, bytes: &[u8]) -> Result<(), String> {
    // Retry Windows sharing violations with a fresh temporary file.
    rename_with_retry(
        || destination.write_atomic(bytes),
        |error| cfg!(windows) && is_windows_replace_contention(error),
    )
    .map_err(|error| error.to_string())
}

fn is_windows_replace_contention(error: &std::io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

fn rename_with_retry(
    mut rename: impl FnMut() -> std::io::Result<()>,
    retryable: impl Fn(&std::io::Error) -> bool,
) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match rename() {
            Ok(()) => return Ok(()),
            Err(error) if retryable(&error) && std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => return Err(error),
        }
    }
}

fn review_fingerprint(review: &Review) -> String {
    format!(
        "{}|{}|{}|{:?}|{}",
        review.file, review.kind, review.quote, review.at, review.comment
    )
}

/// Load the store `.pdf-next/{stem}.json`; when there is none, the pre-0.19
/// `{stem}_review.json`; when there is neither, fold in the matching rows of
/// a leftover folder `_review.json`. What came from the old files is written
/// in the new place by the next save, which then removes them.
fn load_store(doc_path: &ReviewPath) -> Result<ReviewFile, String> {
    let sidecar = doc_path.sidecar();
    let old = doc_path.sibling(
        legacy_review_sidecar(doc_path)
            .file_name()
            .unwrap_or_default(),
    );
    let current = sidecar.exists();
    let from_old = !current && old.exists();
    let mut store = if current || from_old {
        let source = if current { &sidecar } else { &old };
        parse_store(&source.read_to_string().map_err(|error| error.to_string())?)?
    } else {
        empty_store()
    };
    store.origin.old_files = from_old;
    if let Ok(basename) = document_basename(doc_path) {
        adopt_reviews(&mut store, &basename, kind_for(doc_path));
    }
    // Format 3 and 4 are checked after adoption, so a record without `file`
    // or `kind` gets this document's values first, as format 2 always did.
    if (current || from_old) && !store.origin.lenient {
        for review in &store.reviews {
            validate_review(review).map_err(|error| format!("review {}: {error}", review.id))?;
        }
    }
    let legacy = doc_path.sibling(LEGACY_REVIEW_FILE);
    if !current && !from_old && legacy.exists() {
        let basename = doc_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let raw = legacy.read_to_string().map_err(|error| error.to_string())?;
        let old = parse_store(&raw)?;
        let old_format =
            serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}'))
                .ok()
                .and_then(|value| value.get("format").and_then(serde_json::Value::as_u64))
                .unwrap_or(2);
        let have: HashSet<String> = store.reviews.iter().map(review_fingerprint).collect();
        let mut merged = 0;
        for mut review in old.reviews {
            // A row from before names were written belongs to the document in
            // the folder, as the old folder-wide store did: adopt it so it is
            // shown to the agent, not left on disk unseen.
            if review.file.is_empty() {
                review.file = basename.to_string();
            }
            if review.kind.is_empty() {
                review.kind = kind_for(doc_path).to_string();
            }
            if review.file == basename && !have.contains(&review_fingerprint(&review)) {
                store.reviews.push(review);
                merged += 1;
            }
        }
        ensure_ids(&mut store.reviews)?;
        store.next_id = store
            .reviews
            .iter()
            .filter_map(|review| review.id.strip_prefix('r')?.parse::<u64>().ok())
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("review id limit reached")?;
        // A folder file with nothing of this document's is not this
        // document's to migrate or to remove.
        store.origin.old_files = merged > 0;
        store.origin.legacy_folder = merged > 0;
        store.origin.lenient = old_format < 3;
    }
    if kind_for(doc_path) == "pdf" {
        let basename = document_basename(doc_path)?;
        let tex_name = doc_path.with_extension("tex");
        let metadata = store.document.get_or_insert_with(ReviewDocument::default);
        metadata
            .task
            .get_or_insert_with(|| "pdf-review-latex-edit".into());
        metadata.pdf = Some(basename);
        metadata.project.get_or_insert_with(|| ".".into());
        if metadata.tex.is_none() && tex_name.is_file() {
            metadata.tex = tex_name
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string);
        }
    }
    Ok(store)
}

fn reviews_for_file(store: ReviewFile, basename: &str) -> ReviewFile {
    ReviewFile {
        format: store.format,
        revision: store.revision,
        next_id: store.next_id,
        document: store.document,
        reviews: store
            .reviews
            .into_iter()
            .filter(|review| review.file.is_empty() || review.file == basename)
            .collect(),
        stamped: store.stamped,
        extra: store.extra,
        inbox_warning: store.inbox_warning,
        origin: Origin::default(),
    }
}

fn read_snapshot(doc_path: &ReviewPath) -> Result<Option<ReviewFile>, String> {
    let sidecar = doc_path.sidecar();
    let old = doc_path.sibling(
        legacy_review_sidecar(doc_path)
            .file_name()
            .unwrap_or_default(),
    );
    let legacy = doc_path.sibling(LEGACY_REVIEW_FILE);
    if !sidecar.exists() && !old.exists() && !legacy.exists() {
        return Ok(None);
    }
    // Saves replace the store by rename, so an unlocked read never sees a
    // partial file. A read-only folder cannot hold the lock file.
    // A read does not create the hidden folder: with only the old files
    // present there is no lock to take, and the save that migrates them
    // takes it.
    let _lock = if sidecar.exists() {
        ReviewLock::acquire_for_read(&sidecar)?
    } else {
        None
    };
    let basename = document_basename(doc_path)?;
    let store = load_store(doc_path)?;
    Ok(Some(reviews_for_file(store, &basename)))
}

fn open_review_document(document: &str, allowed: &AllowedDocuments) -> Result<ReviewPath, String> {
    let doc_path =
        std::fs::canonicalize(PathBuf::from(document)).map_err(|error| error.to_string())?;
    if is_review_file(&doc_path) {
        return Err("cannot review a review file".into());
    }
    let kind = kind_for(&doc_path);
    if kind != "markdown" && kind != "pdf" {
        return Err("reviews are for markdown and pdf".into());
    }
    let admitted = allowed.get(&doc_path).ok_or("file was never opened")?;
    let metadata = admitted.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("document is not a regular file".into());
    }
    Ok(admitted.clone())
}

fn document_basename(doc_path: &Path) -> Result<String, String> {
    doc_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .ok_or_else(|| "could not read the file name".to_string())
}

/// Read-merge-write the store `.pdf-next/{stem}.json` of an open document.
fn write_review(
    document: &str,
    mut review: Review,
    allowed: &AllowedDocuments,
) -> Result<ReviewFile, String> {
    validate_review(&review)?;
    pdf_done_needs_build(&review)?;
    let doc_path = open_review_document(document, allowed)?;
    let kind = kind_for(&doc_path);
    if review.kind != kind {
        return Err("review kind does not match the document".into());
    }
    let basename = document_basename(&doc_path)?;
    if review.file != basename {
        return Err("review file does not match the document".into());
    }

    let sidecar_path = doc_path.sidecar();
    let _lock = ReviewLock::acquire(&sidecar_path)?;
    if review
        .anchor
        .as_ref()
        .is_none_or(|anchor| anchor.document_revision.is_none())
    {
        let digest = file_sha256(doc_path.open().map_err(|error| error.to_string())?)?;
        review
            .anchor
            .get_or_insert_with(ReviewAnchor::default)
            .document_revision = Some(digest);
    }
    let mut store = load_store(&doc_path)?;
    drop_redundant_end(&mut review);
    // Seen in place on this text, the comment may later be closed by pdf-next.
    if let Ok(source) = read_markdown_source(&doc_path) {
        verify_in_place(&mut review, &source);
    }
    review.id = next_review_id(&store)?;
    review.color = choose_review_color(&store, &review);
    store.next_id = store
        .next_id
        .checked_add(1)
        .ok_or("review id limit reached")?;
    store.reviews.push(review);
    save_store(&doc_path, &mut store)?;
    Ok(reviews_for_file(store, &basename))
}

fn list_reviews(document: &str, allowed: &AllowedDocuments) -> Result<ReviewFile, String> {
    let doc_path = open_review_document(document, allowed)?;
    let basename = document_basename(&doc_path)?;
    match read_snapshot(&doc_path)? {
        Some(snapshot) => Ok(snapshot),
        None => {
            let store = load_store(&doc_path)?;
            Ok(reviews_for_file(store, &basename))
        }
    }
}

fn change_review_comment(
    document: &str,
    id: &str,
    expected_comment: &str,
    comment: &str,
    allowed: &AllowedDocuments,
) -> Result<ReviewFile, String> {
    if comment.len() > 2_000 {
        return Err("comment is too long (max 2 000 chars)".into());
    }
    if id.is_empty() {
        return Err("review id is missing".into());
    }
    let doc_path = open_review_document(document, allowed)?;
    let basename = document_basename(&doc_path)?;
    let _lock = ReviewLock::acquire(&doc_path.sidecar())?;
    let mut store = load_store(&doc_path)?;
    let Some(review) = store
        .reviews
        .iter_mut()
        .find(|review| review.id == id && review.file == basename)
    else {
        return Err("review not found".into());
    };
    if review.comment != expected_comment {
        return Err("review conflict: comment changed on disk".into());
    }
    review.comment = comment.trim().to_string();
    // The document can change before the watcher runs. Save the updated
    // inbox in this revision, even if the source cannot be read right now.
    if kind_for(&doc_path) == "markdown" {
        let _ = settle_markdown_if_quiet(&doc_path, &mut store, &basename);
    }
    save_store(&doc_path, &mut store)?;
    Ok(reviews_for_file(store, &basename))
}

#[cfg(test)]
fn remove_review(
    document: &str,
    id: &str,
    allowed: &AllowedDocuments,
) -> Result<ReviewFile, String> {
    if id.is_empty() {
        return Err("review id is missing".into());
    }
    let doc_path = open_review_document(document, allowed)?;
    let basename = document_basename(&doc_path)?;
    let _lock = ReviewLock::acquire(&doc_path.sidecar())?;
    let mut store = load_store(&doc_path)?;
    let before = store.reviews.len();
    store
        .reviews
        .retain(|review| review.id != id || review.file != basename);
    if store.reviews.len() == before {
        return Err("review not found".into());
    }
    save_store(&doc_path, &mut store)?;
    Ok(reviews_for_file(store, &basename))
}

/// JSON equality that compares numbers by value. The webview sends a stored
/// `72.0` back as `72`, and serde_json treats those two as different.
fn same_json(first: &serde_json::Value, second: &serde_json::Value) -> bool {
    use serde_json::Value;

    match (first, second) {
        (Value::Number(a), Value::Number(b)) if a.is_f64() || b.is_f64() => {
            a.as_f64() == b.as_f64()
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_json(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| same_json(value, other)))
        }
        _ => first == second,
    }
}

fn remove_review_cas(
    document: &str,
    id: &str,
    expected_review: &serde_json::Value,
    allowed: &AllowedDocuments,
) -> Result<ReviewFile, String> {
    if id.is_empty() {
        return Err("review id is missing".into());
    }
    let doc_path = open_review_document(document, allowed)?;
    let basename = document_basename(&doc_path)?;
    let sidecar_path = doc_path.sidecar();
    let _lock = ReviewLock::acquire(&sidecar_path)?;
    let mut store = load_store(&doc_path)?;
    let index = store
        .reviews
        .iter()
        .position(|review| review.id == id && review.file == basename)
        .ok_or_else(|| "review not found".to_string())?;
    let current = serde_json::to_value(&store.reviews[index]).map_err(|error| error.to_string())?;
    if !same_json(&current, expected_review) {
        return Err("review conflict: record changed on disk".into());
    }
    store.reviews.remove(index);
    save_store(&doc_path, &mut store)?;
    Ok(reviews_for_file(store, &basename))
}

/// Put back a review that was removed: the same record, with the same ID.
///
/// IDs are never reused, so this is not a new review taking an old number;
/// it is the removed task returning. The ID must be one this store issued
/// (below `nextId`) and must be free. With `expected_revision`, the store must
/// still be at that revision.
fn restore_review_record(
    document: &str,
    review: Review,
    expected_revision: Option<u64>,
    allowed: &AllowedDocuments,
) -> Result<ReviewFile, String> {
    let number = review
        .id
        .strip_prefix('r')
        .and_then(|rest| rest.parse::<u64>().ok())
        .filter(|number| *number >= 1 && review.id == format!("r{number}"))
        .ok_or_else(|| "review id must look like r12".to_string())?;
    let doc_path = open_review_document(document, allowed)?;
    let basename = document_basename(&doc_path)?;
    if review.file != basename {
        return Err("review belongs to another document".into());
    }
    let sidecar_path = doc_path.sidecar();
    let _lock = ReviewLock::acquire(&sidecar_path)?;
    let mut store = load_store(&doc_path)?;
    if let Some(revision) = expected_revision {
        if revision != store.revision {
            return Err(format!(
                "review conflict: revision changed (expected {revision}, found {})",
                store.revision
            ));
        }
    }
    if number >= store.next_id {
        return Err(format!(
            "{} was never issued by this review store",
            review.id
        ));
    }
    if store
        .reviews
        .iter()
        .any(|existing| existing.id == review.id)
    {
        return Err(format!("{} already exists", review.id));
    }
    validate_review(&review)?;
    pdf_done_needs_build(&review)?;
    let mut review = review;
    drop_redundant_end(&mut review);
    let index = store
        .reviews
        .iter()
        .position(|existing| {
            existing
                .id
                .strip_prefix('r')
                .and_then(|rest| rest.parse::<u64>().ok())
                .is_some_and(|other| other > number)
        })
        .unwrap_or(store.reviews.len());
    store.reviews.insert(index, review);
    save_store(&doc_path, &mut store)?;
    Ok(reviews_for_file(store, &basename))
}

fn patch_review_record(
    document: &str,
    id: &str,
    patch: &serde_json::Value,
    expected: &serde_json::Value,
    allowed: &AllowedDocuments,
    dry_run: bool,
) -> Result<ReviewFile, String> {
    const PATCHABLE: &[&str] = &[
        "quote",
        "action",
        "status",
        "resolution",
        "source",
        "build",
        "color",
        "anchor",
        "at",
    ];
    let changes = patch
        .as_object()
        .ok_or_else(|| "patch must be a JSON object".to_string())?;
    let expected = expected
        .as_object()
        .ok_or_else(|| "expected must be a JSON object".to_string())?;
    if changes.is_empty() {
        return Err("patch must contain at least one field".into());
    }
    for key in changes.keys() {
        if !PATCHABLE.contains(&key.as_str()) {
            return Err(format!("unsupported review patch field: {key}"));
        }
        if !expected.contains_key(key) && !expected.contains_key("$revision") {
            return Err(format!(
                "expected value is required for patched field: {key}"
            ));
        }
    }
    let doc_path = open_review_document(document, allowed)?;
    let basename = document_basename(&doc_path)?;
    let sidecar_path = doc_path.sidecar();
    let _lock = ReviewLock::acquire(&sidecar_path)?;
    let mut store = load_store(&doc_path)?;
    if let Some(revision) = expected.get("$revision") {
        let revision = revision
            .as_u64()
            .ok_or_else(|| "expected $revision must be an unsigned integer".to_string())?;
        if revision != store.revision {
            return Err(format!(
                "review conflict: revision changed (expected {revision}, found {})",
                store.revision
            ));
        }
    }
    let review = store
        .reviews
        .iter_mut()
        .find(|review| review.id == id && review.file == basename)
        .ok_or_else(|| "review not found".to_string())?;
    let mut current = serde_json::to_value(&*review)
        .map_err(|error| error.to_string())?
        .as_object()
        .cloned()
        .ok_or_else(|| "could not serialize review".to_string())?;
    // Every expected field is checked, patched or not.
    for (key, expected_value) in expected {
        let actual = current.get(key).unwrap_or(&serde_json::Value::Null);
        if key != "$revision" && !same_json(expected_value, actual) {
            return Err(format!("review conflict: {key} changed on disk"));
        }
    }
    for (key, value) in changes {
        current.insert(key.clone(), value.clone());
    }
    let mut patched: Review = serde_json::from_value(serde_json::Value::Object(current))
        .map_err(|error| format!("invalid review patch: {error}"))?;
    // A build proves a PDF comment: it goes to done with one, and a done
    // comment does not take a failed build.
    if review.status != "done" || changes.contains_key("build") {
        pdf_done_needs_build(&patched)?;
    }
    // The reader reopens a done comment: it is looked at again only after
    // the text changes, and closed again only once its quote was seen in
    // place first. A comment pdf-next auto-closed on an edited quote is
    // reopened on the text that replaced it: re-read the quote there, so the
    // next fix closes it and an edit elsewhere leaves it.
    if review.status == "done" && patched.status == "open" {
        patched.closed_by = None;
        patched.verified_digest = None;
        patched.unverifiable = false;
        if review.closed_by.as_deref() == Some(CLOSED_BY) {
            patched.resolution.clear();
        }
        if patched.kind == "markdown" {
            if let Ok(source) = read_markdown_source(&doc_path) {
                let digest = text_sha256(&source);
                let text = review_locate::rendered(&source);
                // Only after pdf-next's own close: a comment the reader or
                // the agent closed keeps the quote as the reader made it.
                if review.closed_by.as_deref() == Some(CLOSED_BY) {
                    if let Place::Edited(start, end) = place_review(&text, &patched) {
                        let now: String = text.chars[start..end].iter().collect();
                        // A longer one would not pass `validate_review`.
                        if now.len() <= MAX_QUOTE_BYTES {
                            patched.quote = now;
                            let (prefix, suffix) =
                                review_locate::context_at(&text.chars, start, end);
                            let anchor = patched.anchor.get_or_insert_with(ReviewAnchor::default);
                            anchor.prefix = Some(prefix);
                            anchor.suffix = Some(suffix);
                        }
                    }
                }
                patched
                    .anchor
                    .get_or_insert_with(ReviewAnchor::default)
                    .document_revision = Some(digest.clone());
                patched.reopened_at = Some(digest);
                verify_in_place(&mut patched, &source);
            }
        }
    }
    // A new quote or place is a new comment as far as settle is concerned:
    // what was seen in place before says nothing about this one.
    if ["quote", "anchor", "at"]
        .iter()
        .any(|key| changes.contains_key(*key))
    {
        patched.verified_digest = None;
        patched.unverifiable = false;
        patched.reopened_at = None;
        patched.closed_by = None;
        if patched.kind == "markdown" {
            if let Ok(source) = read_markdown_source(&doc_path) {
                verify_in_place(&mut patched, &source);
            }
        }
    }
    // An explicit status or resolution is the reader's or the agent's own
    // close: pdf-next never reopens it.
    if changes.contains_key("status") || changes.contains_key("resolution") {
        patched.closed_by = None;
    }
    validate_review(&patched)?;
    drop_redundant_end(&mut patched);
    let index = store
        .reviews
        .iter()
        .position(|record| record.id == id)
        .unwrap();
    store.reviews[index] = patched;
    if dry_run {
        return Ok(reviews_for_file(store, &basename));
    }
    save_store(&doc_path, &mut store)?;
    Ok(reviews_for_file(store, &basename))
}

fn allowed_set(watched: &Watched) -> Result<AllowedDocuments, String> {
    let state = watched.0.lock().map_err(|error| error.to_string())?;
    Ok(state.allowed.clone())
}

/// Append one review record to the document's store.
#[tauri::command]
fn append_review(
    document: String,
    review: Review,
    watched: State<'_, Watched>,
) -> Result<ReviewFile, String> {
    let store = write_review(&document, review, &allowed_set(&watched)?)?;
    note_sidecar_written(&watched, &document);
    Ok(store)
}

#[tauri::command]
fn read_reviews(
    document: String,
    watched: State<'_, Watched>,
) -> Result<Option<ReviewFile>, String> {
    let doc_path = open_review_document(&document, &allowed_set(&watched)?)?;
    read_snapshot(&doc_path)
}

#[tauri::command]
fn update_review(
    document: String,
    id: String,
    expected_comment: String,
    comment: String,
    watched: State<'_, Watched>,
) -> Result<ReviewFile, String> {
    let store = change_review_comment(
        &document,
        &id,
        &expected_comment,
        &comment,
        &allowed_set(&watched)?,
    )?;
    note_sidecar_written(&watched, &document);
    Ok(store)
}

#[tauri::command]
async fn review_source_hint(
    document: String,
    position: serde_json::Value,
    watched: State<'_, Watched>,
) -> Result<Option<serde_json::Value>, String> {
    let path = open_review_document(&document, &allowed_set(&watched)?)?;
    if kind_for(&path) != "pdf" {
        return Ok(None);
    }
    tauri::async_runtime::spawn_blocking(move || review_source::hint(&path, &position))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
fn patch_review(
    document: String,
    id: String,
    patch: serde_json::Value,
    expected: serde_json::Value,
    watched: State<'_, Watched>,
) -> Result<ReviewFile, String> {
    let store = patch_review_record(
        &document,
        &id,
        &patch,
        &expected,
        &allowed_set(&watched)?,
        false,
    )?;
    note_sidecar_written(&watched, &document);
    Ok(store)
}

#[tauri::command]
fn delete_review(
    document: String,
    id: String,
    expected_record: serde_json::Value,
    watched: State<'_, Watched>,
) -> Result<ReviewFile, String> {
    let store = remove_review_cas(&document, &id, &expected_record, &allowed_set(&watched)?)?;
    note_sidecar_written(&watched, &document);
    Ok(store)
}

/// Undo a removal: put the removed record back under its own ID.
#[tauri::command]
fn restore_review(
    document: String,
    review: Review,
    watched: State<'_, Watched>,
) -> Result<ReviewFile, String> {
    let store = restore_review_record(&document, review, None, &allowed_set(&watched)?)?;
    note_sidecar_written(&watched, &document);
    Ok(store)
}

/// Open a link from a markdown file in the default browser.
///
/// Web only. A `file:` or an application's own scheme handed to the shell is a
/// way to run things, and a document must not have that. `mailto:` is refused
/// too: a click in a document must not start a mail program.
#[tauri::command]
fn open_link(url: String) -> Result<(), String> {
    let lower = url.to_ascii_lowercase();
    let web = lower.starts_with("http://") || lower.starts_with("https://");
    if !web || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("not a web link".into());
    }
    open::that_detached(&url).map_err(|error| error.to_string())
}

/// Whether `url` points into the project's own releases.
///
/// Kept apart from `open_download` so the allowlist can be tested, passes
/// included, without starting a browser.
///
/// The prefix fixes the scheme, the host and the first path segments. What
/// follows must be plain path segments. A release link never carries a query,
/// a fragment or an escape, and each of those is a way past a prefix check:
/// the browser decodes `%2e%2e` to `..` and reads `\` as `/`.
fn is_release_url(url: &str) -> bool {
    const RELEASES: &str = "https://github.com/machine-made/pdf-next/releases/";
    let Some(path) = url.strip_prefix(RELEASES) else {
        return false;
    };
    !path.is_empty()
        && !path.contains("..")
        && path.split('/').all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
        })
}

/// Open a release download in the default browser.
///
/// The URL comes from the webview, and "open any URL" is exactly the kind of
/// primitive an injected script would love — so only the project's own
/// releases pass, and nothing else is openable from the frontend.
#[tauri::command]
fn open_download(url: String) -> Result<(), String> {
    if !is_release_url(&url) {
        return Err("not a pdf-next release".into());
    }
    open::that_detached(&url).map_err(|error| error.to_string())
}

/// Hand the window to the operating system's own print dialog.
///
/// The dialog is the system's, not one of ours and not the browser's: the
/// print panel on macOS, the GTK print dialog on Linux, and on Windows the
/// print window every other application opens — not WebView2's in-page
/// preview, which is what `window.print()` would give you. Printer, page
/// range, copies, duplex, paper and quality are all the system's to offer, and
/// pdf-next has no print settings of its own to get wrong.
///
/// The frontend has already laid the document out for paper by the time this
/// is called; every platform prints what the webview holds.
#[tauri::command]
fn print_document(webview: tauri::Webview) -> Result<(), String> {
    open_print_dialog(&webview)
}

/// Name the window: the file being read, and which build is reading it.
///
/// The text is the frontend's to compose — it knows the file and the tab — but
/// the window is this side's to set, and WebView2 never passes document.title
/// to the frame. A command rather than `core:window:allow-set-title` so the
/// webview's permission list stays events and nothing else.
#[tauri::command]
fn set_title(title: String, window: tauri::Window) -> Result<(), String> {
    window.set_title(&title).map_err(|error| error.to_string())
}

/// Why Windows would not be able to show a print dialog, if it would not.
///
/// `ShowPrintUI` reports success and then displays nothing at all when there
/// is no working print service — the worst possible answer to Ctrl+P, and one
/// no error path can catch, because there is no error. Asking the spooler for
/// the list of printers first turns that silence into a sentence. It has to be
/// this call and not `GetDefaultPrinter`, which reads the registry and so
/// answers happily while the service behind it is stopped.
#[cfg(windows)]
fn printing_unavailable() -> Option<&'static str> {
    use windows_sys::Win32::Graphics::Printing::{
        EnumPrintersW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL,
    };

    // A zero-length buffer makes this a question rather than a fetch: with
    // printers to list it fails asking for room, and how else it fails — or
    // that it succeeds with nothing to report — is the answer.
    let mut needed: u32 = 0;
    let mut returned: u32 = 0;
    let listed = unsafe {
        EnumPrintersW(
            PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS,
            std::ptr::null_mut(),
            2,
            std::ptr::null_mut(),
            0,
            &mut needed,
            &mut returned,
        )
    };
    if listed != 0 {
        return if needed == 0 {
            Some("Windows has no printer installed")
        } else {
            None
        };
    }
    match std::io::Error::last_os_error().raw_os_error() {
        // "Your buffer is too small" — there are printers to name.
        Some(122) => None,
        // The spooler is not answering: stopped, or disabled outright.
        Some(1722) | Some(6) => Some("the Windows Print Spooler service is not running"),
        _ => Some("Windows has no printer installed"),
    }
}

/// WebView2 asked for the system print window rather than its own preview.
///
/// The two ways this can go wrong are not the same, and the difference is the
/// whole point: a runtime older than `ShowPrintUI` (it arrived in
/// ICoreWebView2_16, runtime 110) has no system window to offer, and its own
/// preview is better than a button that does nothing. A dialog that refuses to
/// open is a failure to report — falling back there would answer "print" with
/// the in-page preview this deliberately avoids, which is exactly what
/// Windows does when the print spooler is not running.
#[cfg(windows)]
fn open_print_dialog(webview: &tauri::Webview) -> Result<(), String> {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_16, COREWEBVIEW2_PRINT_DIALOG_KIND_SYSTEM,
    };
    use windows_core::Interface;

    enum Trouble {
        /// This runtime has never heard of the system print window.
        Unsupported,
        /// It has, and Windows would not open it.
        Refused(String),
    }

    // with_webview runs the closure on the UI thread, where the dialog has to
    // be opened, and swallows whatever it returns — so the outcome comes back
    // through here instead. Reading the slot straight after the call is sound
    // only because this is a synchronous command: Tauri dispatches those on
    // the UI thread, and with_webview runs the closure inline when it is
    // already there. Making this `async fn` would post the closure to the
    // event loop, and every failure would read as success.
    if let Some(reason) = printing_unavailable() {
        return Err(format!("Nothing to print to: {reason}."));
    }

    let trouble: std::sync::Arc<Mutex<Option<Trouble>>> = Default::default();
    let reported = trouble.clone();
    webview
        .with_webview(move |platform| {
            let show = || -> Result<(), Trouble> {
                let core = unsafe { platform.controller().CoreWebView2() }
                    .map_err(|error| Trouble::Refused(error.to_string()))?;
                let printable: ICoreWebView2_16 = core.cast().map_err(|_| Trouble::Unsupported)?;
                unsafe { printable.ShowPrintUI(COREWEBVIEW2_PRINT_DIALOG_KIND_SYSTEM) }
                    .map_err(|error| Trouble::Refused(error.to_string()))
            };
            if let Err(problem) = show() {
                if let Ok(mut slot) = reported.lock() {
                    *slot = Some(problem);
                }
            }
        })
        .map_err(|error| error.to_string())?;

    match trouble.lock().ok().and_then(|mut slot| slot.take()) {
        None => Ok(()),
        Some(Trouble::Unsupported) => webview.print().map_err(|error| error.to_string()),
        Some(Trouble::Refused(message)) => Err(format!(
            "Windows would not open the print dialog ({message}). Is the Print Spooler service running?"
        )),
    }
}

/// macOS runs an NSPrintOperation — the print panel, as a sheet on the window
/// — and Linux runs webkit2gtk's print operation, which is the GTK dialog.
/// Both are the system's own, so wry's own call is already the right one.
///
/// It cannot fail from here: tauri-runtime-wry discards wry's result, and wry
/// returns Ok on macOS even when the webview says it cannot print. The Err arm
/// is honest about the type, not a promise that a failure would reach it.
#[cfg(not(windows))]
fn open_print_dialog(webview: &tauri::Webview) -> Result<(), String> {
    webview.print().map_err(|error| error.to_string())
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
usage: pdf-next [files...] [flags]

  pdf-next paper.pdf --night --left        dark pages, filling the left half
  pdf-next NOTES.md --sepia --poll 3       markdown as warm paper, checked every 3s
  pdf-next paper.pdf supp.pdf fig1.png     three tabs, the first one showing
  pdf-next paper.pdf --page 12             open at page 12
  pdf-next notes.md --line 12              open at line 12 of the Markdown
  pdf-next paper.pdf --find \"Figure 3\"     open at the first match, highlighted
  pdf-next 'paper.pdf#page=7&search=wake'  the same, written as a link

files   .pdf  .png .jpg .jpeg .webp .avif .gif .bmp  .md .markdown
        `*_review.json` next to a document (the Review panel sidecar)
        A file may carry a fragment saying where to land in it, in the form
        PDF links use: page=N, nameddest=NAME, search=TEXT, joined by &, with
        spaces written %20. Markdown adds line=N, the counterpart of page=N.
        Quote it — a shell reads # as a comment.
        If pdf-next is already running, the files open there as new tabs and
        this command returns at once. A file that is already a tab is aimed at
        that page rather than opened twice. Each file opened is printed on
        stdout, with the fragment that was understood.

reviews
  pdf-next reviews list <PDF>         print review tasks as JSON without a window
  pdf-next reviews update --help      safe agent updates and examples

flags
  --left, --right, --top, --bottom   dock to that half of the screen
  --night, --sepia, --invert, --plain
                                     page appearance for this window only
  --mode <night|sepia|invert|clear>  the same, by name
  --page <n>                         open at that page
  --line <n>                         open at that source line (Markdown)
  --find <text>                      open at the first match, highlighted
  --dest <name>                      open at a named destination
                                     These four speak about the file named
                                     before them, or the first one when they
                                     come first.
  --no-focus                         hand the file over without raising the
                                     window
  --poll <seconds>                   watch interval; 0 turns watching off
  --wait                             stay attached to the terminal until the
                                     window closes (macOS and Linux; by default
                                     pdf-next returns as soon as it has launched)
  -h, --help                         this text
  -V, --version                      the version

exit status: 0 launched or already running, 1 a file was not found or is
             not a kind pdf-next can show,
             2 the command line could not be understood.
";

/// What the command line asked for.
enum Cli {
    Help,
    Version,
    // Boxed: a run carries the whole command line, and every `--help` would
    // otherwise pay for that much stack.
    Run(Box<Invocation>),
}

/// A launch: files to open (the first is the one the watcher follows), how the
/// window should come up, and whether to hold the terminal.
#[derive(Default)]
struct Invocation {
    files: Vec<(PathBuf, Target)>,
    launch: Launch,
    wait: bool,
    /// Set by `--no-focus`: open the file, leave the window where it is.
    no_focus: bool,
    /// A `--page`/`--line`/`--find`/`--dest` that arrived before any file,
    /// waiting for the one it speaks about.
    carry: Target,
}

/// Which target a `--page`, `--line`, `--find` or `--dest` is about: the file
/// named before it, or — when the flags come first — the one named next. Both
/// orders are natural to type, so both mean the same thing.
fn aimed_at(invocation: &mut Invocation) -> &mut Target {
    match invocation.files.last_mut() {
        Some((_, target)) => target,
        None => &mut invocation.carry,
    }
}

/// Resolve one argument the way the caller meant it, against the directory the
/// caller was in — which is not this process's own when a second instance
/// forwards its arguments.
fn against(path: PathBuf, cwd: Option<&Path>) -> PathBuf {
    match (path.is_absolute(), cwd) {
        (false, Some(cwd)) => cwd.join(path),
        _ => path,
    }
}

/// `pdf-next paper.pdf figure.png --night --left --poll 2`
///
/// Flags are deliberately few: appearance, docking, the watch interval and
/// `--wait` — the things you would otherwise have to click after every launch.
/// Anything else is answered, never swallowed: a program calling this must be
/// able to learn the contract from `--help`, and a mistyped path must fail
/// with an exit status instead of a blank window. `Err` carries that status
/// and a message for stderr. Relative paths resolve against `cwd`, because a
/// second instance forwards its arguments to a process with a different one.
fn parse_cli<I>(arguments: I, cwd: Option<&Path>) -> Result<Cli, (i32, String)>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let mut invocation = Invocation::default();
    let mut arguments = arguments.into_iter();

    while let Some(argument) = arguments.next() {
        let text = argument.to_string_lossy().to_string();
        match text.as_str() {
            "-h" | "--help" => return Ok(Cli::Help),
            "-V" | "--version" => return Ok(Cli::Version),
            "--wait" | "--foreground" => invocation.wait = true,
            "--left" | "--dock" | "--dock-left" => invocation.launch.dock = Some("left".into()),
            "--right" | "--dock-right" => invocation.launch.dock = Some("right".into()),
            "--top" | "--up" | "--dock-top" => invocation.launch.dock = Some("top".into()),
            "--bottom" | "--down" | "--dock-bottom" => {
                invocation.launch.dock = Some("bottom".into())
            }
            "--night" | "--dark" => invocation.launch.mode = Some("night".into()),
            "--sepia" | "--reader" => invocation.launch.mode = Some("sepia".into()),
            "--invert" => invocation.launch.mode = Some("invert".into()),
            "--plain" | "--light" => invocation.launch.mode = Some("clear".into()),
            "--mode" => match arguments.next() {
                Some(value) => invocation.launch.mode = Some(value.to_string_lossy().to_string()),
                None => {
                    return Err((
                        2,
                        "--mode needs a name: night, sepia, invert or clear".into(),
                    ))
                }
            },
            "--poll" => match arguments
                .next()
                .and_then(|v| v.to_string_lossy().parse().ok())
            {
                Some(seconds) => invocation.launch.poll = Some(seconds),
                None => return Err((2, "--poll needs a whole number of seconds".into())),
            },
            "--page" => match arguments
                .next()
                .and_then(|value| value.to_string_lossy().parse::<u32>().ok())
                .filter(|page| *page >= 1)
            {
                Some(page) => aimed_at(&mut invocation).page = Some(page),
                None => return Err((2, "--page needs a page number, counting from 1".into())),
            },
            "--line" => match arguments
                .next()
                .and_then(|value| value.to_string_lossy().parse::<u32>().ok())
                .filter(|line| *line >= 1)
            {
                Some(line) => aimed_at(&mut invocation).line = Some(line),
                None => return Err((2, "--line needs a line number, counting from 1".into())),
            },
            "--find" | "--search" => match arguments.next() {
                Some(value) if !value.is_empty() => {
                    aimed_at(&mut invocation).search = Some(value.to_string_lossy().to_string())
                }
                _ => return Err((2, "--find needs the text to look for".into())),
            },
            "--dest" | "--nameddest" => match arguments.next() {
                Some(value) if !value.is_empty() => {
                    aimed_at(&mut invocation).nameddest = Some(value.to_string_lossy().to_string())
                }
                _ => return Err((2, "--dest needs the name of a destination".into())),
            },
            "--no-focus" | "--background" => invocation.no_focus = true,
            // macOS used to pass a process serial number to launched apps.
            _ if text.starts_with("-psn_") => {}
            _ if text.starts_with('-') && text.len() > 1 => {
                return Err((2, format!("unknown flag {text} (try --help)")));
            }
            _ => {
                // `paper.pdf#page=12` is a path and a fragment — but only if
                // the part before the `#` is a file. A file whose name really
                // contains a `#` keeps its whole name, and keeps its OsString
                // too, which a lossy split would have flattened.
                let split = text.split_once('#').filter(|(before, _)| {
                    !before.is_empty() && against(PathBuf::from(before), cwd).is_file()
                });
                let (name, candidate, fragment) = match split {
                    Some((before, fragment)) => (
                        before.to_string(),
                        against(PathBuf::from(before), cwd),
                        parse_fragment(fragment),
                    ),
                    None => (
                        text.clone(),
                        against(PathBuf::from(&argument), cwd),
                        Target::default(),
                    ),
                };
                if !candidate.is_file() {
                    return Err((1, format!("no such file: {name}")));
                }
                if kind_for(&candidate) == "unknown" {
                    return Err((1, format!("not a file pdf-next can show: {name}")));
                }
                let mut target = std::mem::take(&mut invocation.carry);
                target.overridden_by(fragment);
                invocation.files.push((candidate, target));
            }
        }
    }

    Ok(Cli::Run(Box::new(invocation)))
}

/// Was this process started by LaunchServices — Finder, the Dock, `open`?
/// Then the file comes as an Apple Event to *this* process and it must stay
/// alive to receive it. Terminal.app also sets this variable, to its own
/// identifier, and shells inherit it — hence the exact comparison.
#[cfg(target_os = "macos")]
fn launched_by_launch_services(identifier: &str) -> bool {
    std::env::var("__CFBundleIdentifier").as_deref() == Ok(identifier)
}

/// A viewer launched from a command line should hand the prompt back, like
/// `code` or `open` do — a script (or an agent) that opens a PDF must not be
/// held hostage until someone closes the window, and a shell tool's timeout
/// must not take the window down with it. Re-run ourselves detached, in a
/// process group of our own, and let this process exit. `--wait` opts out;
/// debug builds never detach, because `tauri dev` is watching this process.
#[cfg(unix)]
fn detach(arguments: &[std::ffi::OsString]) -> bool {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    Command::new(executable)
        .args(arguments)
        .arg("--wait")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .is_ok()
}

/// The release binary is a Windows GUI executable: no console of its own, so
/// nothing it prints goes anywhere. If it was started from one, borrow it, so
/// `--help` and `opened …` reach the person (or program) that typed them.
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
    };
    // SAFETY: plain Win32 calls with no pointers. Only attach when stdout is
    // not already something — a pipe or file the caller redirected to must be
    // left alone, and attaching would replace it with the console.
    unsafe {
        if GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[tauri::command]
fn launch_options(launch: State<'_, Launch>) -> Launch {
    launch.inner().clone()
}

// ── Smoke mode ────────────────────────────────────────────────────────────
//
// A build can start, show a window, and still be useless: the webview is a
// second program, and nothing on the Rust side notices when it fails to draw
// the document. That is how 0.9.0 reached macOS users with a window that
// opened and stayed empty. `PDF_NEXT_SMOKE` closes the loop — the frontend
// says what it rendered, and the process exits on that answer, so a build
// server can tell a working viewer from a blank one.

/// Is this a smoke run? Set by `PDF_NEXT_SMOKE` in the environment.
fn smoke_enabled() -> bool {
    std::env::var_os("PDF_NEXT_SMOKE").is_some_and(|value| !value.is_empty())
}

/// How long the frontend gets to report, in seconds. A cold webview on a
/// loaded build machine is slow, so the default is generous; a run that
/// reaches it has hung, which is itself the answer.
fn smoke_timeout() -> u64 {
    std::env::var("PDF_NEXT_SMOKE_TIMEOUT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(90)
}

/// End a smoke run. Printed on one line, so a log tells the story without a
/// parser, and the exit status carries the verdict for the shell.
fn smoke_finish(ok: bool, detail: &str) -> ! {
    use std::io::Write;
    if ok {
        println!("smoke: ok {detail}");
    } else {
        println!("smoke: fail {detail}");
    }
    let _ = std::io::stdout().flush();
    std::process::exit(if ok { 0 } else { 1 });
}

/// The frontend's verdict on the launch file: did it render, and what went
/// wrong if it did not. Reachable in a normal run too, where it does nothing,
/// because the frontend only calls it when `launch.smoke` said to.
/// PDF_NEXT_SMOKE_HOLD keeps it running for external source-file checks.
#[tauri::command]
fn smoke_report(ok: bool, detail: String, launch: State<'_, Launch>) {
    if !launch.smoke {
        return;
    }
    if ok && std::env::var("PDF_NEXT_SMOKE_HOLD").as_deref() == Ok("1") {
        use std::io::Write;
        println!("smoke: ready {detail}");
        let _ = std::io::stdout().flush();
        return;
    }
    smoke_finish(ok, &detail);
}

/// The webview must never leave the app's own origin.
///
/// A malicious PDF can carry a link annotation pointing anywhere. Without this,
/// clicking it replaces the whole viewer with an attacker-controlled page — in a
/// window with no address bar — and a link to the asset protocol would even be
/// served back as HTML at a *local* origin, which Tauri trusts with IPC. This is
/// top-level navigation only: subresources, fetches and PDF.js range requests
/// are unaffected.
fn navigation_guard() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("nav-guard")
        .on_navigation(|_webview, url| {
            let host = url.host_str();
            match url.scheme() {
                "tauri" => host == Some("localhost"),
                "http" | "https" => host == Some("tauri.localhost"),
                _ => false,
            }
        })
        .build()
}

fn main() {
    #[cfg(windows)]
    attach_console();

    // The command line is answered before any window exists, so `--help`,
    // `--version` and a mistyped path cost nothing and block nothing.
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(status) = review_command::maybe_run(arguments.iter().cloned()) {
        std::process::exit(status);
    }
    let cwd = std::env::current_dir().ok();
    let invocation = match parse_cli(arguments.iter().cloned(), cwd.as_deref()) {
        Ok(Cli::Help) => {
            print!("pdf-next {VERSION} — tiny PDF, image and markdown viewer with live reload\n\n{USAGE}");
            return;
        }
        Ok(Cli::Version) => {
            println!("pdf-next {VERSION}");
            return;
        }
        Ok(Cli::Run(invocation)) => *invocation,
        Err((status, message)) => {
            eprintln!("pdf-next: {message}");
            std::process::exit(status);
        }
    };

    // Say what happened, in canonical form, so a caller can verify rather
    // than assume. Printed once, by the process the caller ran.
    for (file, target) in &invocation.files {
        let shown = std::fs::canonicalize(file).unwrap_or_else(|_| file.clone());
        let fragment = target.fragment();
        let separator = if fragment.is_empty() { "" } else { "#" };
        println!("opened {}{separator}{fragment}", display_path(&shown));
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());

    let context = tauri::generate_context!();

    #[cfg(unix)]
    {
        #[cfg(target_os = "macos")]
        let must_stay = launched_by_launch_services(&context.config().identifier);
        #[cfg(not(target_os = "macos"))]
        let must_stay = false;
        if !invocation.wait
            && !cfg!(debug_assertions)
            && !must_stay
            && !smoke_enabled()
            && detach(&arguments)
        {
            return;
        }
    }

    let Invocation {
        files, mut launch, ..
    } = invocation;
    let mut files = files.into_iter();
    let first = files.next();
    launch.rest = files
        .map(|(path, target)| Opening {
            path: path.to_string_lossy().to_string(),
            target,
        })
        .collect();
    if let Some((_, target)) = &first {
        launch.target = target.clone();
    }
    launch.version = VERSION.to_string();
    launch.platform = std::env::consts::OS.to_string();
    launch.smoke = smoke_enabled();

    let mut builder = tauri::Builder::default();
    // Must be the first plugin: a second launch hands its files to the
    // running window and exits before anything else initializes.
    //
    // A smoke run leaves it out. Handing over would make the second run exit 0
    // without ever opening a document, and a test that passes by not running
    // is worse than no test.
    if !smoke_enabled() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            let cwd = PathBuf::from(cwd);
            let arguments = argv.into_iter().skip(1).map(std::ffi::OsString::from);
            let (files, focus) = match parse_cli(arguments, Some(&cwd)) {
                Ok(Cli::Run(invocation)) => (invocation.files, !invocation.no_focus),
                _ => (Vec::new(), true),
            };
            deliver(app, files, focus);
        }));
    }
    builder
        .plugin(navigation_guard())
        .plugin(tauri_plugin_dialog::init())
        .manage(Watched::default())
        // The disk read runs off the UI thread: a slow file or network share
        // must not freeze the window.
        .register_asynchronous_uri_scheme_protocol("doc", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn_blocking(move || {
                responder.respond(serve_document(&app, &request).map(std::borrow::Cow::Owned));
            });
        })
        .invoke_handler(tauri::generate_handler![
            open_path,
            files_exist,
            close_document,
            watch_secondary,
            trash_document,
            trash_plan,
            initial_file,
            pending_files,
            pick_file,
            os_theme,
            fit_window,
            window_size,
            set_poll_seconds,
            launch_options,
            siblings,
            read_markdown,
            read_json,
            snap,
            open_download,
            open_link,
            print_document,
            set_title,
            smoke_report,
            append_review,
            read_reviews,
            update_review,
            delete_review,
            restore_review,
            patch_review,
            edit_markdown,
            review_source_hint,
            reduce_pdf
        ])
        .setup(move |app| {
            if let Some(seconds) = launch.poll {
                POLL_SECONDS.store(seconds.min(60), Ordering::Relaxed);
            }
            app.manage(launch);
            if let Some((path, _)) = first {
                let _ = adopt(&app.state::<Watched>(), path, true);
            }
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(target_os = "macos")]
                accept_file_url_drops(&window);
                let handle = app.handle().clone();
                window.on_window_event(move |event| match event {
                    WindowEvent::ThemeChanged(theme) => {
                        let _ = handle.emit("theme-changed", theme_name(*theme));
                    }
                    // A drop with no paths is not yet an empty drop. Look on
                    // the pasteboard first, and only then say there was
                    // nothing to open, because the frontend cannot tell the
                    // two apart and silence reads as a dead viewer.
                    WindowEvent::DragDrop(DragDropEvent::Drop { paths, .. })
                        if paths.is_empty() =>
                    {
                        let files: Vec<(PathBuf, Target)> = dropped_paths()
                            .into_iter()
                            .map(|path| (path, Target::default()))
                            .collect();
                        if files.is_empty() {
                            let _ = handle.emit("drop-empty", ());
                        } else {
                            deliver(&handle, files, true);
                        }
                    }
                    _ => {}
                });
            }
            spawn_watcher(app.handle().clone());
            if smoke_enabled() {
                // A frontend that never reports is the failure this mode is
                // for: a window that opens and draws nothing raises no error
                // anywhere else.
                let seconds = smoke_timeout();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(seconds));
                    smoke_finish(false, &format!("no report within {seconds}s"));
                });
            }
            Ok(())
        })
        .build(context)
        .expect("failed to start pdf-next")
        .run(|app, event| {
            // macOS delivers files opened from Finder, the Dock or `open -a`
            // as an Apple Event, not as arguments; without this arm a
            // double-clicked PDF opens an empty window.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = &event {
                let files = urls
                    .iter()
                    .filter_map(|url| url.to_file_path().ok())
                    .map(|path| (path, Target::default()))
                    .collect();
                deliver(app, files, true);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn display_environment_macros_survive_across_formulas() {
        let definition = r"$\newcommand{\foo}{\begin{align}a&=b\end{align}}x$";
        for second in [
            r"$\foo$",
            r"$\foo \begin{align}c&=d\end{align}$",
            r"$$\foo \begin{align}c&=d\end{align}$$",
            r"$\begin{align}\foo\end{align}$",
        ] {
            let html = render_html(&format!("{definition}\n\n{second}"));
            assert_eq!(html.matches("<math").count(), 2, "{second}: {html}");
            assert!(
                !html.contains("<code>") && !html.contains("<merror"),
                "{second}: {html}"
            );
        }
    }

    #[test]
    fn unused_display_environment_in_macro_keeps_inline_style() {
        let html = render_html(r"$\newcommand{\foo}{\begin{align}a&=b\end{align}}\lim_{x\to0}x$");
        let plain = render_html(r"$\lim_{x\to0}x$");
        assert!(html.contains("<math>"), "{html}");
        assert!(
            !html.contains("display=\"block\"") && !html.contains("width: 100%"),
            "{html}"
        );
        fn mathml(output: &str) -> &str {
            let start = output.find("<math").expect("MathML starts");
            let end = output.find("</math>").expect("MathML ends") + "</math>".len();
            &output[start..end]
        }
        assert_eq!(mathml(&html), mathml(&plain));
    }

    #[test]
    fn failed_display_mode_probe_does_not_leak_macro_state() {
        let html =
            render_html(r"$\newcommand{\foo}{z} x + \begin{align}a&=b\end{align}$ then $\foo$");
        assert!(html.contains("then <math><mi>z</mi></math>"), "{html}");
        assert!(!html.contains("<code>"), "{html}");
    }

    #[test]
    fn spaced_begin_align_renders_as_math() {
        let html = render_html(r"$\begin {align} a &= b \end {align}$");
        assert!(
            html.contains("<math>") && html.contains("width: 100%"),
            "{html}"
        );
        assert!(html.contains("(1)") && !html.contains("<code>"), "{html}");
    }

    #[test]
    fn malformed_equation_boundaries_do_not_disappear() {
        for source in [
            r"$x+\begin{equation}y$",
            r"$x+y\end{equation}$",
            r"$x+\begin{equation}y\end{equation*}$",
            r"$\begin{equation}\begin{matrix}a\end{equation}\end{matrix}$",
        ] {
            let html = render_html(source);
            assert!(
                html.contains("<code>") || html.contains("<merror"),
                "{html}"
            );
        }
    }

    #[test]
    fn inline_equation_boundaries_keep_control_words_separate() {
        let matrix = render_html(r"$\begin{equation}\begin{matrix}a\end{matrix}\end{equation}$");
        assert!(
            matrix.contains("<mtable") && matrix.contains("(1)"),
            "{matrix}"
        );
        for tex in [
            r"$\begin{equation}\alpha\end{equation}x$",
            r"$\sin\begin{equation*}x\end{equation*}$",
        ] {
            let html = render_html(tex);
            assert!(
                html.contains("<math") && html.contains("<mi>x</mi>"),
                "{html}"
            );
            assert!(
                !html.contains("<code>") && !html.contains("<merror"),
                "{html}"
            );
        }
    }

    #[test]
    fn display_layout_distinguishes_whole_blocks_from_macro_bodies() {
        use math_core::MathDisplay::{Block, Inline};
        let tex = r"\begin  {align} x &= 1 \end {align}";
        assert_eq!(super::math_layout(tex, Inline).1, Block);
        let mixed = format!("{tex} {tex}");
        let (prepared, mode) = super::math_layout(&mixed, Inline);
        assert_eq!(mode, Inline);
        assert_eq!(prepared.matches(r"\begin{aligned}").count(), 2);
        let definition = r"\newcommand{\foo}{\begin{align}a&=b\end{align}}x";
        let (prepared, mode) = super::math_layout(definition, Inline);
        assert_eq!(mode, Inline);
        assert!(prepared.contains(r"\begin{aligned}a&=b\end{aligned}"));
        let escaped = r"\\begin{align} % \begin{align}";
        assert_eq!(super::math_layout(escaped, Inline).0, escaped);
        let malformed = r"x\begin{align**}a&=b\end{align**}";
        assert_eq!(super::math_layout(malformed, Inline).0, malformed);
    }

    #[test]
    fn direct_windows_matches_webview2_com() {
        let lock = include_str!("../Cargo.lock");
        let package = |name: &str| {
            lock.split("[[package]]")
                .find(|section| {
                    section
                        .lines()
                        .any(|line| line == format!("name = \"{name}\""))
                })
                .unwrap_or_else(|| panic!("missing {name} in Cargo.lock"))
        };
        let interface_dependency = |name: &str| {
            let version = package(name)
                .lines()
                .find_map(|line| line.trim().strip_prefix("\"windows-core"))
                .and_then(|version| version.strip_suffix("\","))
                .unwrap_or_else(|| panic!("missing windows-core dependency for {name}"));
            if version.is_empty() {
                package("windows-core")
                    .lines()
                    .find_map(|line| line.strip_prefix("version = \""))
                    .and_then(|version| version.strip_suffix('"'))
                    .expect("windows-core version in Cargo.lock")
                    .to_string()
            } else {
                version.trim().to_string()
            }
        };
        assert_eq!(
            interface_dependency("pdf-next"),
            interface_dependency("webview2-com"),
            "the direct windows-core crate must share webview2-com's Interface trait"
        );
    }

    #[test]
    fn files_exist_reads_only_metadata_and_caps_the_list() {
        let dir = std::env::temp_dir().join(format!("pdf-next-exist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("paper.pdf");
        std::fs::write(&file, b"%PDF-1.4\n%%EOF\n").unwrap();
        let paths = vec![
            file.to_string_lossy().into_owned(),
            dir.join("gone.pdf").to_string_lossy().into_owned(),
            dir.to_string_lossy().into_owned(),
        ];
        assert_eq!(crate::files_exist(paths), vec![true, false, false]);
        assert_eq!(
            crate::files_exist(vec![String::new(); 40]).len(),
            crate::MAX_RECENT_PROBES
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    use super::{
        adopt, empty_store, legacy_review_sidecar, review_sidecar, save_store as save_bound_store,
        ReviewDocument, Watched, LEGACY_REVIEW_FILE,
    };
    use super::{
        change_review_comment, document_watch_due, is_network_path, is_release_url,
        is_windows_replace_contention, list_reviews, mark_review_done, natural_key, next_review_id,
        open_download, open_link, parse_cli, parse_store, patch_review_record,
        read_snapshot as read_bound_snapshot, reduced_pdf_path, remove_review, remove_review_cas,
        rename_with_retry, render_markdown, restore_review_record, shrink_pdf_bytes, sidecar_ready,
        trash_target, write_review, Cli, Review, ReviewAnchor, ReviewAt, ReviewPosition, Target,
    };
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::path::PathBuf;

    fn render_html(source: &str) -> String {
        render_markdown(source, std::path::Path::new("/nonexistent")).html
    }

    #[test]
    fn heading_links_find_their_heading() {
        let html =
            render_html("# Results\n\n## Results\n\n## Wake `Re` = 100!\n\n[see](#results-1)\n");
        assert!(html.contains(r#"<h1 id="md-results">"#), "{html}");
        assert!(html.contains(r#"<h2 id="md-results-1">"#), "{html}");
        assert!(html.contains(r#"id="md-wake-re--100""#), "{html}");
        assert!(html.contains(r##"href="#md-results-1""##), "{html}");
    }

    #[test]
    fn heading_ids_never_repeat() {
        let html = render_html("# Foo\n\n# Foo\n\n# Foo-1\n\n# Foo\n");
        for id in ["md-foo", "md-foo-1", "md-foo-1-1", "md-foo-2"] {
            assert_eq!(html.matches(&format!(r#"id="{id}""#)).count(), 1, "{html}");
        }
    }

    #[test]
    fn bare_addresses_are_found_in_linear_time() {
        let text = "https://a.b/ ".repeat(1024 * 1024 / 13);
        let started = std::time::Instant::now();
        let spans = super::bare_urls(&text);
        assert_eq!(spans.len(), 1024 * 1024 / 13);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn bare_web_addresses_become_links() {
        let html = render_html(
            "See https://example.org/a_b(c). Or (www.example.org), not `https://code.example`.\n\n\
             ```\nhttps://block.example\n```\n\n[named](https://named.example) and <a href=\"https://raw.example\">https://raw.example</a>\n",
        );
        assert!(
            html.contains(r#"<a href="https://example.org/a_b(c)""#),
            "{html}"
        );
        assert!(html.contains(">https://example.org/a_b(c)</a>."), "{html}");
        assert!(html.contains(r#"<a href="https://www.example.org" rel="noopener noreferrer">www.example.org</a>)"#), "{html}");
        assert!(!html.contains(r#"href="https://code.example""#), "{html}");
        assert!(!html.contains(r#"href="https://block.example""#), "{html}");
        assert_eq!(
            html.matches(r#"href="https://named.example""#).count(),
            1,
            "{html}"
        );
        assert_eq!(
            html.matches(r#"href="https://raw.example""#).count(),
            1,
            "{html}"
        );
    }

    #[test]
    fn address_like_words_stay_text() {
        let html =
            render_html("javascript:https://x.example and abchttps://y.example and https://\n");
        assert!(!html.contains("<a "), "{html}");
    }

    /// A folder with `pics/ok.png`, and a Markdown file `doc/notes.md` beside
    /// a `doc/figs/` folder.
    fn image_tree() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("doc");
        std::fs::create_dir_all(doc.join("figs")).unwrap();
        std::fs::create_dir_all(dir.path().join("pics")).unwrap();
        std::fs::write(doc.join("figs").join("a.png"), b"png").unwrap();
        std::fs::write(doc.join("figs").join("my pic.PNG"), b"png").unwrap();
        std::fs::write(dir.path().join("pics").join("ok.png"), b"png").unwrap();
        (dir, doc)
    }

    fn shown_in(source: &str, base: &std::path::Path) -> (String, Vec<PathBuf>) {
        let rendered = render_markdown(source, base);
        (rendered.html, rendered.shown)
    }

    #[test]
    fn local_images_are_shown_by_path() {
        let (dir, doc) = image_tree();
        let absolute = dir.path().join("pics").join("ok.png");
        let source = format!(
            "![one](figs/a.png \"t\")\n\n![two](../pics/ok.png)\n\n![three]({})\n\n\
             ![four](figs/my%20pic.PNG)\n\n<img src=figs/a.png alt=raw width=40 height=10%>",
            // Markdown reads `\.` in a Windows path such as `Temp\.tmpX` as
            // an escaped dot, so the path is written with forward slashes.
            absolute.display().to_string().replace('\\', "/")
        );
        let (html, shown) = shown_in(&source, &doc);
        assert_eq!(html.matches("<img data-doc=").count(), 5, "{html}");
        assert!(!html.contains("src="), "{html}");
        assert!(html.contains(r#"title="t""#), "{html}");
        assert!(
            html.contains(r#"alt="raw" width="40" height="10%""#),
            "{html}"
        );
        let canonical = |p: PathBuf| std::fs::canonicalize(p).unwrap();
        assert!(shown.contains(&canonical(doc.join("figs/a.png"))));
        assert!(shown.contains(&canonical(absolute)));
        assert!(shown.contains(&canonical(doc.join("figs/my pic.PNG"))));
        assert_eq!(shown.len(), 3, "{shown:?}");
    }

    #[test]
    fn pandoc_attributes_size_and_place_an_image() {
        let (_dir, doc) = image_tree();
        let (html, shown) = shown_in(
            "![Wake](figs/a.png){width=60% .left}\n\n![Two](figs/a.png \"t\"){width=5cm height=40} after\n\n\
             ![Kept](figs/a.png){not an attribute}\n\n![Odd](figs/a.png){width=12parsecs}",
            &doc,
        );
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            html.contains(r#"alt="Wake" data-align="left" width="60%""#),
            "{html}"
        );
        assert!(
            html.contains(r#"title="t" width="189" height="40""#),
            "{html}"
        );
        assert!(
            html.contains("> after"),
            "text after the block stays: {html}"
        );
        assert!(!html.contains("{width"), "the block is removed: {html}");
        assert!(
            html.contains("{not an attribute}"),
            "other braces stay text: {html}"
        );
        assert!(
            !html.contains("parsecs"),
            "an unknown unit is ignored: {html}"
        );
        assert_eq!(super::figure_size("120%"), None);
        assert_eq!(super::figure_size("2in").as_deref(), Some("192"));
        assert_eq!(super::figure_size("x"), None);
    }

    fn refused(source: &str, base: &std::path::Path) -> String {
        let (html, shown) = shown_in(source, base);
        assert!(shown.is_empty(), "{html}");
        assert!(!html.contains("<img"), "{html}");
        assert!(html.contains("md-image-refused"), "{html}");
        html
    }

    #[test]
    fn images_that_are_not_local_files_are_refused() {
        let (_dir, doc) = image_tree();
        for (source, reason) in [
            (
                "![x](http://example.com/a.png)",
                "remote images are not loaded",
            ),
            (
                "![x](https://example.com/a.png)",
                "remote images are not loaded",
            ),
            ("![x](//example.com/a.png)", "remote images are not loaded"),
            ("![x](figs/nope.png)", "not found"),
            ("![x](figs)", "not a regular file"),
            ("![x](../pics)", "not a regular file"),
            (
                "![x](data:image/png;base64,AAAA)",
                "only local image files are shown",
            ),
            (
                "![x](javascript:alert(1))",
                "only local image files are shown",
            ),
            (
                "![x](file:///etc/passwd)",
                "only local image files are shown",
            ),
            ("<img alt=x>", "only local image files are shown"),
        ] {
            let html = refused(source, &doc);
            assert!(
                html.contains(&format!("image not shown: {reason}")),
                "{source}: {html}"
            );
        }
    }

    #[test]
    fn images_are_judged_where_their_links_lead() {
        let (dir, doc) = image_tree();
        std::fs::write(dir.path().join("secret.txt"), b"text").unwrap();
        #[cfg(unix)]
        let made =
            std::os::unix::fs::symlink(dir.path().join("secret.txt"), doc.join("figs/text.png"))
                .and_then(|()| {
                    std::os::unix::fs::symlink(dir.path().join("pics"), doc.join("figs/dir.png"))
                });
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(
            dir.path().join("secret.txt"),
            doc.join("figs/text.png"),
        )
        .and_then(|()| {
            std::os::windows::fs::symlink_dir(dir.path().join("pics"), doc.join("figs/dir.png"))
        });
        // Windows makes symbolic links only with developer mode or admin rights.
        if made.is_err() {
            return;
        }
        let html = refused("![x](figs/text.png)", &doc);
        assert!(html.contains("not an image type"), "{html}");
        let html = refused("![x](figs/dir.png)", &doc);
        assert!(html.contains("not a regular file"), "{html}");
    }

    #[test]
    fn network_targets_are_told_by_their_resolved_prefix() {
        let local = std::path::Path::new(r"\\?\C:\doc");
        let share = std::path::Path::new(r"\\?\UNC\server\share\a.png");
        assert_eq!(super::network_target(share, local), cfg!(windows));
        assert!(!super::network_target(
            std::path::Path::new(r"\\?\D:\figs\a.png"),
            local
        ));
        assert!(!super::network_target(
            share,
            std::path::Path::new(r"\\?\UNC\server\share\doc")
        ));
        assert!(!super::network_target(
            std::path::Path::new("/srv/a.png"),
            std::path::Path::new("/home/doc")
        ));
    }

    #[test]
    fn drive_paths_follow_the_system() {
        assert!(super::drive_path("C:/figs/a.png"));
        assert!(super::drive_path(r"c:\figs\a.png"));
        assert!(!super::drive_path("C:figs"));
        assert!(!super::drive_path("http://x"));
        let (_dir, doc) = image_tree();
        let slash = "![x](C:/figs/a.png)";
        let back = r"![x](C:\figs\a.png)";
        let html_img = "<img src='C:/figs/a.png'>";
        if cfg!(windows) {
            // `figs` is not on the drive root, so the file is not there; the
            // verdict is "not found", which only a path can give.
            for source in [slash, back, html_img] {
                let html = refused(source, &doc);
                assert!(html.contains("not found"), "{source}: {html}");
            }
        } else {
            for source in [slash, back, html_img] {
                let html = refused(source, &doc);
                assert!(
                    html.contains("only local image files are shown"),
                    "{source}: {html}"
                );
            }
            let verdict = super::judge_image("C:/figs/a.png", &doc);
            assert!(matches!(
                verdict,
                super::ImageVerdict::Refused { watch: None, .. }
            ));
        }
    }

    #[test]
    fn network_share_sources_are_refused_without_touching_the_disk() {
        let (_dir, doc) = image_tree();
        for source in [
            "//host/share/a.png",
            r"\\host\share\a.png",
            r"/\host/share/a.png",
            r"\/host/share/a.png",
            "%2F%5Chost/share/a.png",
            "%5C%5Chost%5Cshare%5Ca.png",
        ] {
            assert!(
                matches!(
                    super::judge_image(source, &doc),
                    super::ImageVerdict::Refused {
                        reason: "remote images are not loaded",
                        watch: None
                    }
                ),
                "{source}"
            );
            let rendered = render_markdown(&format!("<img src=\"{source}\">"), &doc);
            assert!(
                rendered.shown.is_empty() && rendered.watch.is_empty(),
                "{source}"
            );
        }
    }

    #[test]
    fn image_with_wrong_extension_is_refused() {
        let (_dir, doc) = image_tree();
        std::fs::write(doc.join("figs/data.txt"), b"x").unwrap();
        let html = refused("![x](figs/data.txt)", &doc);
        assert!(html.contains("not an image type"), "{html}");
    }

    #[test]
    fn oversize_image_is_refused() {
        let (_dir, doc) = image_tree();
        let big = std::fs::File::create(doc.join("figs/big.png")).unwrap();
        big.set_len(super::IMAGE_LIMIT + 1).unwrap();
        let html = refused("![x](figs/big.png)", &doc);
        assert!(html.contains("larger than 64 MB"), "{html}");
        big.set_len(super::IMAGE_LIMIT).unwrap();
        let (_, shown) = shown_in("![x](figs/big.png)", &doc);
        assert_eq!(shown.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn image_symlink_is_followed_and_its_target_checked() {
        let (_dir, doc) = image_tree();
        std::os::unix::fs::symlink(doc.join("figs/a.png"), doc.join("link.png")).unwrap();
        let (_, shown) = shown_in("![x](link.png)", &doc);
        assert_eq!(
            shown,
            vec![std::fs::canonicalize(doc.join("figs/a.png")).unwrap()]
        );
        std::fs::write(doc.join("secret.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(doc.join("secret.txt"), doc.join("sneaky.png")).unwrap();
        let html = refused("![x](sneaky.png)", &doc);
        assert!(html.contains("not an image type"), "{html}");
    }

    #[cfg(unix)]
    #[test]
    fn fifo_named_like_an_image_is_refused() {
        let (_dir, doc) = image_tree();
        let fifo = doc.join("x.png");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let html = refused("![x](x.png)", &doc);
        assert!(html.contains("not a regular file"), "{html}");
        assert!(super::read_image(&fifo).is_none());
    }

    #[test]
    fn raw_image_keeps_no_event_handler() {
        let (_dir, doc) = image_tree();
        let (html, shown) = shown_in(
            "<img src=figs/a.png onerror=x style=\"x:y\" class=c alt=a>",
            &doc,
        );
        assert_eq!(shown.len(), 1);
        assert!(html.contains("<img data-doc="), "{html}");
        for banned in ["onerror", "style", "class", "src="] {
            assert!(!html.contains(banned), "{banned}: {html}");
        }
    }

    #[test]
    fn hostile_alt_text_stays_text() {
        let (_dir, doc) = image_tree();
        let html = refused("<img src=nope.png alt='<b onclick=x>\"&'>", &doc);
        assert!(!html.contains("<b"), "{html}");
        let html = render_markdown("<a title='<img src=x>'>t</a>", &doc).html;
        assert!(html.contains(">t</a>"), "{html}");
        assert!(!html.contains("md-image-refused"), "{html}");
    }

    #[test]
    fn images_beyond_the_count_cap_are_refused() {
        let (_dir, doc) = image_tree();
        let source = "![x](figs/a.png)\n\n".repeat(super::MARKDOWN_IMAGE_COUNT + 1);
        let html = render_markdown(&source, &doc).html;
        assert_eq!(html.matches("<img").count(), super::MARKDOWN_IMAGE_COUNT);
        assert!(html.contains("too many images"), "{html}");
    }

    #[test]
    fn missing_images_are_reported_for_the_watcher() {
        let (_dir, doc) = image_tree();
        let rendered = render_markdown("![x](figs/later.png)", &doc);
        assert_eq!(rendered.watch, vec![(doc.join("figs/later.png"), None)]);
    }

    fn watching(
        doc: &std::path::Path,
        watch: Vec<(PathBuf, Option<super::Stamp>)>,
    ) -> super::Watched {
        let watched = super::Watched::default();
        {
            let mut state = watched.0.lock().unwrap();
            state.path = Some(doc.to_path_buf());
            state.images = watch;
        }
        watched
    }

    #[test]
    fn figure_created_after_it_was_judged_counts_as_a_change() {
        let (_dir, doc) = image_tree();
        let notes = doc.join("notes.md");
        let rendered = render_markdown("![x](figs/later.png)", &doc);
        // The figure appears after judging but before anything else stats it.
        std::fs::write(doc.join("figs/later.png"), b"png").unwrap();
        let watched = watching(&notes, rendered.watch);
        assert!(super::embedded_images_changed(
            &watched,
            &notes,
            super::stat
        ));
        assert!(!super::embedded_images_changed(
            &watched,
            &notes,
            super::stat
        ));
    }

    #[test]
    fn shown_image_keeps_the_stat_it_was_judged_with() {
        let (_dir, doc) = image_tree();
        let rendered = render_markdown("![x](figs/a.png)", &doc);
        let image = std::fs::canonicalize(doc.join("figs/a.png")).unwrap();
        assert_eq!(rendered.watch, vec![(image.clone(), super::stat(&image))]);
        std::fs::write(&image, b"changed").unwrap();
        let notes = doc.join("notes.md");
        let watched = watching(&notes, rendered.watch);
        assert!(super::embedded_images_changed(
            &watched,
            &notes,
            super::stat
        ));
    }

    #[test]
    fn shown_and_missing_images_share_one_cap() {
        let (_dir, doc) = image_tree();
        let source: String = (0..super::MARKDOWN_IMAGE_COUNT + 500)
            .map(|n| {
                let name = if n % 2 == 0 {
                    "a".to_string()
                } else {
                    format!("gone{n}")
                };
                format!("![x](figs/{name}.png)\n\n")
            })
            .collect();
        let rendered = render_markdown(&source, &doc);
        assert!(rendered.watch.len() <= super::MARKDOWN_IMAGE_COUNT);
        assert!(rendered.watch.len() > 500, "{}", rendered.watch.len());
    }

    #[test]
    fn watcher_stats_a_bounded_batch_per_tick_and_covers_every_image() {
        let (_dir, doc) = image_tree();
        let notes = doc.join("notes.md");
        let images: Vec<_> = (0..600)
            .map(|n| (doc.join(format!("figs/{n}.png")), None))
            .collect();
        let watched = watching(&notes, images.clone());
        let seen = std::cell::RefCell::new(std::collections::HashSet::new());
        let counted = |path: &std::path::Path| {
            seen.borrow_mut().insert(path.to_path_buf());
            None
        };
        let mut most = 0;
        for _ in 0..3 {
            let before = seen.borrow().len();
            assert!(!super::embedded_images_changed(&watched, &notes, counted));
            most = most.max(seen.borrow().len() - before);
        }
        assert!(most <= super::IMAGES_PER_TICK, "{most}");
        assert_eq!(seen.borrow().len(), images.len());
        // One of the last images changes; it is found within a few ticks.
        let late = images[599].0.clone();
        std::fs::write(&late, b"png").unwrap();
        let found = (0..3).any(|_| super::embedded_images_changed(&watched, &notes, super::stat));
        assert!(found);
    }

    #[test]
    fn embedded_images_are_served_but_only_the_allow_set_is_acted_on() {
        let (dir, doc) = image_tree();
        let notes = doc.join("notes.md");
        std::fs::write(&notes, "![x](figs/a.png)").unwrap();
        let notes = std::fs::canonicalize(notes).unwrap();
        let shown = std::fs::canonicalize(doc.join("figs/a.png")).unwrap();
        let beside = std::fs::canonicalize(dir.path().join("pics/ok.png")).unwrap();

        let mut state = super::WatchState::default();
        state.allowed.insert(notes.clone()).unwrap();
        state.embedded.insert(shown.clone());
        assert_eq!(super::serving(&state, &notes), Some(super::Served::Opened));
        assert_eq!(
            super::serving(&state, &shown),
            Some(super::Served::Embedded)
        );
        assert_eq!(super::serving(&state, &beside), None);
        assert_eq!(super::read_image(&shown).unwrap(), b"png");
        // Every other use of `embedded` is ruled out by tools/check_frontend.mjs.
    }

    #[test]
    fn embedded_responses_are_sandboxed_and_opened_ones_are_not() {
        let png = std::path::Path::new("a.png");
        let embedded = super::document_response(&super::Served::Embedded, png, b"x".to_vec());
        let opened = super::document_response(&super::Served::Opened, png, b"x".to_vec());
        for response in [&embedded, &opened] {
            assert_eq!(response.headers()["X-Content-Type-Options"], "nosniff");
            assert_eq!(response.headers()["Cache-Control"], "no-store");
        }
        assert_eq!(
            embedded.headers()["Content-Security-Policy"],
            "sandbox; default-src 'none'; style-src 'unsafe-inline'"
        );
        assert!(opened.headers().get("Content-Security-Policy").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn fifo_swapped_in_after_judging_does_not_block_the_read() {
        let (_dir, doc) = image_tree();
        let (_, shown) = shown_in("![x](figs/a.png)", &doc);
        let image = shown[0].clone();
        std::fs::remove_file(&image).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(&image)
            .status()
            .unwrap()
            .success());
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || sender.send(super::read_image(&image)).unwrap());
        let read = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("read_image blocked on a FIFO");
        assert!(read.is_none());
    }

    #[test]
    fn svg_is_served_as_an_image() {
        assert_eq!(
            super::mime_for(std::path::Path::new("a.SVG")),
            "image/svg+xml"
        );
    }

    fn admitted<const N: usize>(paths: [PathBuf; N]) -> super::AllowedDocuments {
        let mut allowed = super::AllowedDocuments::default();
        for path in paths {
            allowed.insert(path).unwrap();
        }
        allowed
    }

    fn save_store(path: &std::path::Path, store: &mut super::ReviewFile) -> Result<(), String> {
        save_bound_store(&super::ReviewPath::new(path.to_path_buf())?, store)
    }

    fn read_snapshot(path: &std::path::Path) -> Result<Option<super::ReviewFile>, String> {
        read_bound_snapshot(&super::ReviewPath::new(path.to_path_buf())?)
    }

    fn cli(words: &[&str]) -> Result<Cli, (i32, String)> {
        parse_cli(words.iter().map(OsString::from), None)
    }

    #[test]
    fn help_and_version_are_answered_not_swallowed() {
        assert!(matches!(cli(&["--help"]), Ok(Cli::Help)));
        assert!(matches!(cli(&["-h"]), Ok(Cli::Help)));
        assert!(matches!(cli(&["--version"]), Ok(Cli::Version)));
        assert!(matches!(cli(&["-V"]), Ok(Cli::Version)));
    }

    #[test]
    fn mistakes_have_exit_codes() {
        assert_eq!(cli(&["--nope"]).err().map(|e| e.0), Some(2));
        assert_eq!(cli(&["--poll", "soon"]).err().map(|e| e.0), Some(2));
        assert_eq!(cli(&["--mode"]).err().map(|e| e.0), Some(2));
        let missing = cli(&["definitely-not-here.pdf"]).err().unwrap();
        assert_eq!(missing.0, 1);
        assert!(missing.1.contains("definitely-not-here.pdf"));
    }

    #[test]
    fn files_resolve_against_the_callers_directory() {
        let dir = std::env::temp_dir().join(format!("pdf-next-cli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.pdf"), b"%PDF-1.7\n%%EOF\n").unwrap();
        std::fs::write(dir.join("b.md"), b"# hi\n").unwrap();
        std::fs::write(dir.join("c.txt"), b"plain\n").unwrap();

        // A file that exists but cannot be shown is answered, not swallowed.
        let refused = parse_cli(["c.txt"].map(OsString::from), Some(&dir))
            .err()
            .unwrap();
        assert_eq!(refused.0, 1);
        assert!(refused.1.contains("c.txt"));

        let parsed = parse_cli(
            ["a.pdf", "--night", "b.md", "--wait", "-psn_0_1"].map(OsString::from),
            Some(&dir),
        );
        let Ok(Cli::Run(invocation)) = parsed else {
            panic!("expected a run");
        };
        assert_eq!(
            invocation.files,
            vec![
                (dir.join("a.pdf"), Target::default()),
                (dir.join("b.md"), Target::default()),
            ]
        );
        assert_eq!(invocation.launch.mode.as_deref(), Some("night"));
        assert!(invocation.wait);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_page_can_be_asked_for_by_flag_or_by_fragment() {
        let dir = std::env::temp_dir().join(format!("pdf-next-aim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.pdf"), b"%PDF-1.7\n%%EOF\n").unwrap();
        std::fs::write(dir.join("b.pdf"), b"%PDF-1.7\n%%EOF\n").unwrap();
        // A name that really contains a `#` keeps all of it.
        std::fs::write(dir.join("odd#name.pdf"), b"%PDF-1.7\n%%EOF\n").unwrap();

        let aim = |words: &[&str]| {
            let parsed = parse_cli(words.iter().map(OsString::from), Some(&dir));
            let Ok(Cli::Run(invocation)) = parsed else {
                panic!("expected a run");
            };
            invocation
        };

        // A flag speaks about the file before it, and about the next one when
        // it comes first.
        let before = aim(&["a.pdf", "--page", "12", "b.pdf", "--find", "wake"]);
        assert_eq!(before.files[0].1.page, Some(12));
        assert_eq!(before.files[1].1.search.as_deref(), Some("wake"));
        assert_eq!(before.files[0].1.search, None);
        let after = aim(&["--page", "3", "a.pdf"]);
        assert_eq!(after.files[0].1.page, Some(3));

        // The fragment is the RFC 8118 one, spaces and all, and it wins over a
        // flag aimed at the same file.
        let linked = aim(&["--page", "3", "a.pdf#page=7&search=Figure%203&zoom=150"]);
        let target = &linked.files[0].1;
        assert_eq!(target.page, Some(7));
        assert_eq!(target.search.as_deref(), Some("Figure 3"));
        assert_eq!(target.fragment(), "page=7&search=Figure%203");
        assert_eq!(linked.files[0].0, dir.join("a.pdf"));

        let odd = aim(&["odd#name.pdf"]);
        assert_eq!(odd.files[0].0, dir.join("odd#name.pdf"));
        assert_eq!(odd.files[0].1, Target::default());

        assert!(!aim(&["a.pdf"]).no_focus);
        assert!(aim(&["a.pdf", "--no-focus"]).no_focus);
        assert_eq!(cli(&["--page", "0"]).err().map(|e| e.0), Some(2));
        assert_eq!(cli(&["--find"]).err().map(|e| e.0), Some(2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_line_can_be_asked_for_by_flag_or_by_fragment() {
        let dir = std::env::temp_dir().join(format!("pdf-next-line-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.md"), b"# notes\n").unwrap();
        std::fs::write(dir.join("other.md"), b"# other\n").unwrap();

        let aim = |words: &[&str]| {
            let parsed = parse_cli(words.iter().map(OsString::from), Some(&dir));
            let Ok(Cli::Run(invocation)) = parsed else {
                panic!("expected a run");
            };
            invocation
        };

        let before = aim(&["notes.md", "--line", "12", "other.md", "--find", "wake"]);
        assert_eq!(before.files[0].1.line, Some(12));
        assert_eq!(before.files[0].1.fragment(), "line=12");
        assert_eq!(before.files[1].1.search.as_deref(), Some("wake"));
        assert_eq!(before.files[0].1.search, None);
        let after = aim(&["--line", "12", "notes.md"]);
        assert_eq!(after.files[0].1.line, Some(12));
        assert_eq!(after.files[0].1.fragment(), "line=12");

        let linked = aim(&["--line", "3", "notes.md#line=12&search=wake"]);
        let target = &linked.files[0].1;
        assert_eq!(target.line, Some(12));
        assert_eq!(target.search.as_deref(), Some("wake"));
        assert_eq!(target.fragment(), "line=12&search=wake");
        assert_eq!(linked.files[0].0, dir.join("notes.md"));

        let refused = cli(&["--line", "0"]).err().unwrap();
        assert_eq!(refused.0, 2);
        assert!(
            refused
                .1
                .contains("--line needs a line number, counting from 1"),
            "{}",
            refused.1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reduced_pdf_path_sits_beside_the_source() {
        let path = PathBuf::from("/papers/wake.pdf");
        assert_eq!(
            reduced_pdf_path(&path).unwrap(),
            PathBuf::from("/papers/wake_reduced.pdf")
        );
    }

    #[cfg(windows)]
    #[test]
    fn reduced_pdf_path_preserves_the_windows_folder() {
        let windows = PathBuf::from(r"C:\a\b.pdf");
        assert_eq!(
            reduced_pdf_path(&windows).unwrap(),
            PathBuf::from(r"C:\a\b_reduced.pdf")
        );
    }

    #[test]
    fn shrink_pdf_bytes_never_grows_a_minimal_pdf() {
        let input = b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n";
        let out = shrink_pdf_bytes(input);
        assert_eq!(out, input);
    }

    fn pdf_with_object_stream(padding: usize) -> Vec<u8> {
        let mut doc =
            lopdf::Document::load_mem(include_bytes!("../../tests/fixtures/hello.pdf")).unwrap();
        doc.add_object(lopdf::Object::string_literal("x".repeat(padding)));
        let mut pdf = Vec::new();
        doc.save_modern(&mut pdf).unwrap();
        pdf
    }

    #[test]
    fn shrink_pdf_bytes_declines_oversized_object_streams() {
        let input = pdf_with_object_stream(16 * 1024);
        let loaded = lopdf::Document::load_mem(&input).unwrap();
        // lopdf 0.48 leaves the original compressed bytes in the document.
        // Measure decoded contents with a bounded read before testing refusal.
        let stream = loaded
            .objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .find(|stream| stream.dict.has_type(b"ObjStm"))
            .expect("object stream");
        assert!(
            stream
                .get_plain_content_with_limit(32 * 1024)
                .unwrap()
                .len()
                > 4096
        );
        assert!(matches!(
            lopdf::Document::load_mem_with_options(
                &input,
                lopdf::LoadOptions::with_max_decompressed_size(4096),
            ),
            Err(lopdf::Error::Decompress(
                lopdf::DecompressError::MemoryLimitExceeded { .. }
            ))
        ));
        // This input can shrink without the preflight, making passthrough a
        // meaningful regression check rather than the optimizer's fallback.
        assert!(shrink_pdf_bytes(&input).len() < input.len());
        assert_eq!(super::shrink_pdf_bytes_with_limit::<4096>(&input), input);
    }

    #[test]
    fn shrink_pdf_bytes_preserves_optimization_under_the_limit() {
        let input = pdf_with_object_stream(1024);
        let expected = picamatl::optimize_with_options(
            &input,
            picamatl::OptimizeOptions::default().with_target_dpi(200.0),
        );
        let output = super::shrink_pdf_bytes_with_limit::<4096>(&input);
        assert_eq!(output, expected);
        let before = lopdf::Document::load_mem(&input).unwrap();
        let after = lopdf::Document::load_mem(&output).unwrap();
        assert_eq!(before.get_pages().len(), after.get_pages().len());
        assert_eq!(
            before.extract_text(&[1]).unwrap(),
            after.extract_text(&[1]).unwrap()
        );
    }

    #[test]
    fn shrink_pdf_bytes_declines_oversized_xref_streams() {
        // save_modern emits an uncompressed xref, so construct a compressed
        // one explicitly. Only the first entry is used, but the loader must
        // inflate the entire payload before it can read that entry.
        let mut stream = lopdf::Stream::new(lopdf::Dictionary::new(), vec![0; 16 * 1024]);
        stream.compress().unwrap();
        let mut input = b"%PDF-1.5\n".to_vec();
        let xref_start = input.len();
        input.extend_from_slice(
            format!(
                "1 0 obj\n<< /Type /XRef /Size 1 /W [1 1 1] /Filter /FlateDecode /Length {} >>\nstream\n",
                stream.content.len()
            )
            .as_bytes(),
        );
        input.extend_from_slice(&stream.content);
        input.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{xref_start}\n%%EOF\n").as_bytes(),
        );
        assert!(lopdf::Document::load_mem(&input).is_ok());
        assert!(lopdf::Document::load_mem_with_options(
            &input,
            lopdf::LoadOptions::with_max_decompressed_size(4096),
        )
        .is_err());
        assert_eq!(super::shrink_pdf_bytes_with_limit::<4096>(&input), input);
    }

    #[test]
    fn shrink_pdf_bytes_checks_streams_without_an_object_stream_type() {
        let mut doc =
            lopdf::Document::load_mem(include_bytes!("../../tests/fixtures/hello.pdf")).unwrap();
        let mut stream = lopdf::Stream::new(lopdf::Dictionary::new(), vec![b'x'; 16 * 1024]);
        stream.compress().unwrap();
        doc.add_object(stream);
        let mut input = Vec::new();
        doc.save_to(&mut input).unwrap();
        assert!(shrink_pdf_bytes(&input).len() < input.len());
        assert_eq!(super::shrink_pdf_bytes_with_limit::<4096>(&input), input);
    }

    #[test]
    fn shrink_pdf_bytes_declines_encrypted_documents_that_bypass_the_filter() {
        let mut doc =
            lopdf::Document::load_mem(include_bytes!("../../tests/fixtures/hello.pdf")).unwrap();
        doc.trailer.set(
            "ID",
            vec![
                lopdf::Object::string_literal("synthetic-file-id"),
                lopdf::Object::string_literal("synthetic-file-id"),
            ],
        );
        let encryption = lopdf::EncryptionState::try_from(lopdf::EncryptionVersion::V2 {
            document: &doc,
            owner_password: "owner",
            user_password: "",
            key_length: 128,
            permissions: lopdf::Permissions::all(),
        })
        .unwrap();
        doc.encrypt(&encryption).unwrap();
        let mut input = Vec::new();
        doc.save_to(&mut input).unwrap();
        // Empty-password encryption is automatically decrypted during load;
        // checking only is_encrypted() after loading would miss this path.
        assert!(!lopdf::Document::load_mem(&input).unwrap().is_encrypted());
        assert_eq!(shrink_pdf_bytes(&input), input);
    }

    #[test]
    fn hostile_markdown_is_inert() {
        let html = render_html(
            "# Hi\n\n<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n\
             [link](javascript:alert(1))\n\n<p onclick=\"alert(1)\">text</p>",
        );
        assert!(html.contains(r#"<h1 id="md-hi">"#));
        assert!(!html.contains("<script"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("onerror"));
    }

    #[test]
    fn links_are_kept_for_the_frontend_to_route() {
        let html = render_html(
            "[here](other.md) [site](https://example.com/x) [run](javascript:alert(1)) note[^1]\n\n[^1]: the note",
        );
        // Relative and web links survive as written; the click handler decides.
        assert!(html.contains("href=\"other.md\""), "{html}");
        assert!(html.contains("href=\"https://example.com/x\""));
        assert!(!html.contains("javascript:"), "{html}");
        // Footnotes keep working: the reference points at the prefixed id.
        assert!(html.contains("href=\"#md-1\""), "{html}");
        assert!(html.contains("id=\"md-1\""), "{html}");
        assert!(!html.contains("id=\"1\""));
        assert!(html.contains("class=\"footnote-definition\""), "{html}");
    }

    /// Equations that every document may use: the converter must handle each
    /// one, and the sanitizer must keep what it writes.
    const MATH_PROBES: &[&str] = &[
        r"\begin{align} a &= b \\ c &= d \end{align}",
        r"\begin{cases} 1 & x>0 \\ 0 & \text{otherwise} \end{cases}",
        r"\mathbf{u}, \boldsymbol{\omega}, \mathrm{Re}, \mathcal{L}, \mathbb{R}^n, \operatorname{tr}",
        r"\underbrace{a+b}_{c} \overbrace{d}^{e}",
        r"\xrightarrow{f} \Rightarrow \iff \mapsto",
        r"\begin{gather} a \\ b \end{gather}",
        r"\begin{multline} a \\ b \end{multline}",
        r"\begin{equation} a = b \label{eq:1} \end{equation}",
        r"\boxed{x}",
        r"\color{red}{x}",
        r"\mathscr{F} \mathfrak{g}",
        r"\begin{vmatrix} a & b \\ c & d \end{vmatrix}",
        r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
        r"\left( \frac{a}{b} \right) \bigg[ x \bigg]",
        r"\langle u, v \rangle \| u \|_2 \lvert x \rvert",
        r"\dot{x} \ddot{x} \vec{v} x' x'' \hat{x} \bar{x} \overline{x}",
        r"\partial_t \mathbf{u} + \mathbf{u}\cdot\nabla\mathbf{u} = -\nabla p + \frac{1}{\mathit{Re}}\Delta\mathbf{u}",
        r"\sqrt{x} \sqrt[3]{y} \binom{n}{k} \sum_{i=0}^{n} \int_a^b \lim_{x\to 0} \prod_i",
        r"{}^{a}_{b}x x_a^b \phantom{x} \hphantom{y} \vphantom{z}",
        r"\text{abc } \textbf{b} \textit{i} \textsf{s} \textrm{r} \textsc{c} \quad \qquad \, \; \!",
        r"\cancel{x} \bcancel{x} \xcancel{x} \phase{45} \not= \displaystyle x",
        r"\begin{array}{c|cc} a & b & c \\ \hline d & e & f \end{array}",
        r"\begin{align*} a &= b \end{align*} \begin{aligned} a &= b \end{aligned}",
        r"\sideset{_a^b}{_c^d}\sum \overset{a}{b} \underset{a}{b} \overleftarrow{x} \widehat{xy} \tfrac12 \dfrac12 \pmod{n}",
        r"\cfrac12 \raisebox{1em}{x} \mathstrut \mathop{x} \textstyle y \scriptstyle z",
        r"\genfrac{(}{)}{0pt}{}{a}{b} \Big\| \hspace{1em} \mspace{3mu} \sum\limits_a",
        r"\begin{subarray}{c} a \end{subarray} \left\{ x \right. \begin{bmatrix} 1 \end{bmatrix}",
        r"\begin{equation}\begin{aligned} a &= b \\ &= c \end{aligned}\end{equation}",
    ];

    fn html_names(markup: &str) -> Vec<(String, String, String)> {
        // (tag, attribute, value) for every tag, `("tag", "", "")` when it has none.
        let mut found = Vec::new();
        let mut rest = markup;
        while let Some(at) = rest.find('<') {
            rest = &rest[at + 1..];
            let end = rest.find('>').expect("tag closes");
            let (inside, after) = (&rest[..end], &rest[end..]);
            rest = after;
            if inside.starts_with('/') {
                continue;
            }
            let tag: String = inside
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect();
            found.push((tag.clone(), String::new(), String::new()));
            let mut attributes = &inside[tag.len()..];
            while let Some(eq) = attributes.find("=\"") {
                let name = attributes[..eq].rsplit(' ').next().unwrap().to_string();
                let value_and_rest = &attributes[eq + 2..];
                let close = value_and_rest.find('"').expect("value closes");
                found.push((tag.clone(), name, value_and_rest[..close].to_string()));
                attributes = &value_and_rest[close + 1..];
            }
        }
        found
    }

    #[test]
    fn mathml_allowlist_matches_the_converter() {
        use std::collections::BTreeSet;
        let html_tags = ammonia::Builder::default().clone_tags();
        let mut tags = BTreeSet::new();
        let mut attributes = BTreeSet::new();
        let mut classes = BTreeSet::new();
        let mut properties = BTreeSet::new();
        let converter = super::math_converter();
        for tex in MATH_PROBES.iter().copied().chain([r"\notacommand{x}"]) {
            for mode in [
                math_core::MathDisplay::Block,
                math_core::MathDisplay::Inline,
            ] {
                let (prepared, mode) = super::math_layout(tex, mode);
                let mathml = converter
                    .convert_with_local_state(&prepared, mode)
                    .unwrap_or_else(|error| panic!("{tex}: {error:?}"))
                    .mathml;
                for (tag, name, value) in html_names(&mathml) {
                    if name.is_empty() {
                        if !html_tags.contains(tag.as_str()) {
                            tags.insert(tag);
                        }
                    } else if name == "class" {
                        classes.insert((tag, value));
                    } else if html_tags.contains(tag.as_str()) {
                        // Text styling writes HTML: `a`, `span`.
                        if name == "style" {
                            assert_eq!(value, "font-variant-caps: small-caps");
                        } else {
                            assert_eq!((tag.as_str(), name.as_str()), ("a", "href"), "{tex}");
                        }
                    } else {
                        if name == "style" {
                            for declaration in value.split(';').filter(|d| !d.is_empty()) {
                                let (property, _) = declaration.split_once(':').unwrap();
                                properties.insert(property.trim().to_string());
                            }
                        }
                        attributes.insert((tag, name));
                    }
                }
            }
        }
        let allowed_tags: BTreeSet<_> = super::MATHML.iter().map(|(t, _)| t.to_string()).collect();
        assert_eq!(tags, allowed_tags, "the converter writes other elements");
        let allowed_attributes: BTreeSet<_> = super::MATHML
            .iter()
            .flat_map(|(t, names)| names.iter().map(move |n| (t.to_string(), n.to_string())))
            .collect();
        assert_eq!(
            attributes, allowed_attributes,
            "the converter writes other attributes"
        );
        let allowed_classes: BTreeSet<_> = super::MATHML_CLASSES
            .iter()
            .flat_map(|(t, names)| names.iter().map(move |n| (t.to_string(), n.to_string())))
            .collect();
        assert_eq!(
            classes, allowed_classes,
            "the converter writes other classes"
        );
        let allowed_properties: BTreeSet<_> = super::MATH_STYLE_PROPERTIES
            .iter()
            .map(|p| p.to_string())
            .collect();
        // `margin-left` and the borders belong to constructs outside this list.
        assert!(properties.is_subset(&allowed_properties), "{properties:?}");
    }

    #[test]
    fn equations_become_mathml() {
        let html = render_html("mass $E = mc^2$ and\n\n$$\\int_0^1 x\\,dx$$\n");
        assert!(html.contains("<math"), "{html}");
        assert!(html.contains("display=\"block\""), "{html}");
        assert!(html.contains("<msup>"), "{html}");
        assert!(!html.contains("<annotation"), "{html}");
        // A colour the converter wrote survives the style filter.
        let colour = render_html("$\\color{red}{x}$");
        assert!(colour.contains("style=\"color:#FF0000;\""), "{colour}");
    }

    #[test]
    fn fence_tag_class_survives_for_coloured_languages_only() {
        for class in super::CODE_CLASSES {
            let tag = class.strip_prefix("language-").expect("prefix");
            let html = render_html(&format!("```{tag}\nx = 1\n```"));
            assert!(
                html.contains(&format!("<pre><code class=\"{class}\">")),
                "{tag}: {html}"
            );
        }
        for tag in ["ruby", "math2", "python-x", "Python"] {
            let html = render_html(&format!("```{tag}\nx = 1\n```"));
            assert!(!html.contains("language-"), "{tag}: {html}");
        }
        let html = render_html("<code class=\"language-python evil\">x</code>");
        assert!(!html.contains("evil"), "{html}");
        assert!(render_html("```python title=a\nx\n```").contains("language-python"));
    }

    #[test]
    fn probe_equations_render_inline_and_display() {
        for tex in MATH_PROBES {
            for markdown in [format!("${tex}$"), format!("$$ {tex} $$")] {
                let html = render_html(&markdown);
                assert!(html.contains("<math"), "{markdown}: {html}");
                assert!(!html.contains("<code>"), "{markdown}: {html}");
                assert!(!html.contains("<merror"), "{markdown}: {html}");
            }
        }
    }

    #[test]
    fn a_macro_defined_in_one_equation_serves_the_next() {
        let html = render_html(
            "$$\\newcommand{\\Rey}{\\mathit{Re}} \\Rey$$\n\nlater $\\frac{1}{\\Rey}$ and \\def:\n\n$$\\def\\x{y} \\x$$\n",
        );
        assert_eq!(html.matches("<math").count(), 3, "{html}");
        assert!(!html.contains("<code>"), "{html}");
        assert!(!html.contains("<merror"), "{html}");
        // Another document starts with nothing defined.
        let other = render_html("$\\Rey$");
        assert!(other.contains("math-core-unknown-cmd"), "{other}");
    }

    #[test]
    fn runaway_macros_end_as_source_within_the_budget() {
        let doubling: String = (b'A'..b'Y')
            .map(|c| {
                format!(
                    r"\newcommand{{\m{0}}}{{\m{1}\m{1}}}",
                    c as char,
                    (c + 1) as char
                )
            })
            .collect::<String>()
            + r"\mA";
        for tex in [r"\newcommand{\a}{\a\a} \a".to_string(), doubling] {
            let start = std::time::Instant::now();
            let html = render_html(&format!("$${tex}$$"));
            assert!(
                start.elapsed() < std::time::Duration::from_secs(1),
                "{:?}",
                start.elapsed()
            );
            assert!(html.contains(&super::math_source(&tex)), "{html}");
            assert!(!html.contains("<math"), "{html}");
        }
        // A definition longer than a body may be is refused before any work.
        let tex = format!(
            r"\newcommand{{\blob}}{{{}}}{}",
            "x".repeat(12000),
            r"\blob".repeat(99)
        );
        assert!(tex.len() < super::MATH_EXPRESSION_LIMIT);
        let mut budget = super::MathBudget::default();
        let start = std::time::Instant::now();
        let shown = super::render_math(&mut super::math_converter(), &tex, true, &mut budget);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(shown, super::math_source(&tex));
        assert_eq!(budget.output, super::MATH_OUTPUT_BUDGET);
        // The longest allowed body, used again and again in equation after
        // equation, writes more markup than the document may hold.
        let mut converter = super::math_converter();
        let mut budget = super::MathBudget::default();
        let define = format!(
            r"\newcommand{{\blob}}{{{}}}",
            "x".repeat(super::MATH_BODY_LIMIT)
        );
        assert!(super::render_math(&mut converter, &define, true, &mut budget).contains("<math"));
        let uses = r"\blob".repeat(100);
        assert!(super::render_math(&mut converter, &uses, true, &mut budget).contains("<math"));
        let mut equations = 1;
        while budget.output > 0 {
            let shown = super::render_math(&mut converter, &uses, true, &mut budget);
            equations += 1;
            assert!(equations < 100, "the output budget never ran out");
            if budget.output == 0 {
                assert_eq!(shown, super::math_source(&uses));
            }
        }

        // Copying an argument thousands of times is refused before conversion;
        // a macro with a parameter or two is ordinary.
        let tex = format!(
            r"\newcommand{{\blob}}[1]{{{}}}\blob{{{}}}",
            "#1".repeat(4000),
            "x".repeat(4000)
        );
        let mut budget = super::MathBudget::default();
        let shown = super::render_math(&mut super::math_converter(), &tex, true, &mut budget);
        assert_eq!(shown, super::math_source(&tex));
        assert_eq!(budget.output, super::MATH_OUTPUT_BUDGET);
        let html = render_html(r"$$\newcommand{\vect}[1]{\mathbf{#1}} \vect{u} + \vect{v}$$");
        assert!(html.contains("<math"), "{html}");
    }

    #[test]
    fn equation_boundaries_cannot_join_separate_macro_bodies() {
        use math_core::MathDisplay::Inline;
        for tex in [
            r"\newcommand{\beq}{\begin{equation*}}\newcommand{\eeq}{\end{equation*}}\beq x\eeq",
            r"\newcommand{\beq}{\begin{equation*}\begingroup}\newcommand{\eeq}{\endgroup\end{equation*}}\beq x\eeq",
        ] {
            assert_eq!(super::math_layout(tex, Inline).0, tex);
            let html = render_html(&format!("${tex}$"));
            assert!(html.contains(&super::math_source(tex)), "{html}");
        }
    }

    #[test]
    fn nested_equations_keep_fraction_scope() {
        let expected = render_html(r"$x+{a\over b}+y$");
        assert!(expected.contains("<mfrac"), "{expected}");
        for tex in [
            r"$x+\begin{equation*}a\over b\end{equation*}+y$",
            r"$x+\begin{equation}a\over b\end{equation}+y$",
        ] {
            assert_eq!(render_html(tex), expected, "{tex}");
        }
    }

    #[test]
    fn outer_equation_keeps_its_number_when_a_macro_contains_an_equation() {
        for inner in ["equation", "equation*"] {
            let html = render_html(&format!(
                r"$$\begin{{equation}}\newcommand{{\foo}}{{\begin{{{inner}}}a\end{{{inner}}}}}y\label{{eq:y}}\end{{equation}}$$

See $\eqref{{eq:y}}$

$$\begin{{equation}}z\label{{eq:z}}\end{{equation}}$$

See $\eqref{{eq:z}}$"
            ));
            for (label, number) in [("y", 1), ("z", 2)] {
                assert!(
                    html.contains(&format!("id=\"md-math:eq:{label}\"")),
                    "{html}"
                );
                assert!(
                    html.contains(&format!("href=\"#md-math:eq:{label}\"")),
                    "{html}"
                );
                assert!(html.contains(&format!("({number})</a>")), "{html}");
            }
        }
    }

    #[test]
    fn definitions_before_equations_preserve_numbers_and_links() {
        for definition in [
            r"\newcommand{\foo}{x}",
            r"\def\foo{x}",
            r"\newcommand{\foo}{\begin{equation*}x\end{equation*}}",
        ] {
            let html = render_html(&format!(
                "$${definition}\\begin{{equation}}\\foo\\label{{eq:x}}\\end{{equation}}$$\n\nsee $\\eqref{{eq:x}}$"
            ));
            assert!(html.contains("<mi>x</mi>"), "{html}");
            assert!(html.contains("id=\"md-math:eq:x\""), "{html}");
            assert!(html.contains("href=\"#md-math:eq:x\""), "{html}");
            assert!(html.contains("(1)</a>"), "{html}");
        }
    }

    #[test]
    fn comments_around_equations_preserve_the_number_and_link() {
        for (before, after) in [
            ("% before\n", ""),
            ("", "% after"),
            ("% before\n", " % after\n% last"),
        ] {
            let html = render_html(&format!(
                "$${before}\\begin{{equation}}x\\label{{eq:x}}\\end{{equation}}{after}$$\n\nsee $\\eqref{{eq:x}}$"
            ));
            assert!(html.contains("id=\"md-math:eq:x\""), "{html}");
            assert!(html.contains("href=\"#md-math:eq:x\""), "{html}");
            assert!(html.contains("<mtext>(1)</mtext>"), "{html}");
        }
    }

    #[test]
    fn equation_numbers_and_references_link_after_sanitizing() {
        let html = render_html(
            "$$\\begin{equation} a = b \\label{eq:one} \\end{equation}$$\n\nsee $\\eqref{eq:one}$ and [^1]\n\n[^1]: note\n",
        );
        assert!(html.contains("id=\"md-math:eq:one\""), "{html}");
        assert!(html.contains("href=\"#md-math:eq:one\""), "{html}");
        assert!(html.contains("<mtext>(1)</mtext>"), "{html}");
        assert!(html.contains("(1)</a>"), "{html}");
        // The footnote keeps its own id; the label cannot take it.
        assert!(html.contains("id=\"md-1\""), "{html}");
        // A reference to nothing is a visible placeholder, not a live link out.
        let hostile = render_html(
            "$\\eqref{javascript:alert(1)}$ $\\eqref{x\" onclick=\"y}$ $\\href{javascript:alert(1)}{x}$ $\\url{javascript:alert(1)}{x}$",
        );
        assert!(
            html_names(&hostile)
                .iter()
                .all(|(_, name, _)| !name.starts_with("on")),
            "{hostile}"
        );
        assert!(!hostile.contains("href=\"javascript"), "{hostile}");
        assert!(!hostile.contains("href=\"http"), "{hostile}");
        assert!(
            hostile.matches("href=\"#md-math:").count() <= 2,
            "{hostile}"
        );
        assert!(hostile.contains("(??)"), "{hostile}");
    }

    #[test]
    fn split_is_laid_out_as_aligned() {
        let html = render_html("$$\\begin{split} a &= b \\\\ &= c \\end{split}$$");
        assert!(html.contains("<mtable"), "{html}");
        assert!(!html.contains("<code>"), "{html}");
        assert_eq!(html.matches("<mtr>").count(), 2, "{html}");
    }

    #[test]
    fn a_math_fence_is_display_math_and_other_fences_stay_code() {
        let html = render_html("text\n\n```math\n\\int_0^1 x\\,dx\n```\n\nafter");
        assert!(html.contains("display=\"block\""), "{html}");
        assert!(html.contains("<msubsup>"), "{html}");
        assert!(!html.contains("<pre>"), "{html}");
        assert!(html.contains("data-line=\"3\""), "{html}");
        assert!(html.contains("after"), "{html}");
        let code = render_html("```\n$$x$$\n```\n\n```text\n$y$\n```\n\n`$z$`\n");
        assert!(!code.contains("<math"), "{code}");
        assert!(
            code.contains("$$x$$") && code.contains("$y$") && code.contains("$z$"),
            "{code}"
        );
        // A math fence that does not convert is shown as its source.
        let broken = render_html("```math\n\\frac{\n```\n");
        assert!(broken.contains("<code>"), "{broken}");
    }

    #[test]
    fn an_unknown_command_does_not_lose_the_equation() {
        let html = render_html("$\\notacommand{x} + y$");
        assert!(html.contains("class=\"math-core-unknown-cmd\""), "{html}");
        assert!(html.contains("<mo>+</mo>"), "{html}");
        assert!(html.contains("<mi>y</mi>"), "{html}");
        assert!(!html.contains("<code>"), "{html}");
    }

    #[test]
    fn equations_that_fail_are_shown_as_escaped_source() {
        for tex in [
            r"\frac{",
            r"\tag{1 a = b",
            r"\begin{nothing} x \end{nothing}",
            "<img src=x onerror=x> \\frac{",
        ] {
            // A fence, because `$$…$$` itself ends at the unbalanced brace.
            let html = render_html(&format!("```math\n{tex}\n```"));
            assert!(html.contains(&super::math_source(tex)), "{html}");
            assert!(!html.contains("<math"), "{html}");
            assert!(!html.contains("<img"), "{html}");
        }
        let tagged = render_html("$$\\tag{1} a = b$$\n\n$$c = d \\label{eq:two}$$\n\n\\begin{equation}\ne = f\n\\end{equation}\n");
        assert!(tagged.contains("<mtext>(1)</mtext>"), "{tagged}");
        assert!(tagged.contains("id=\"md-math:eq:two\""), "{tagged}");
        assert!(tagged.contains("<mtext>(2)</mtext>"), "{tagged}");
    }

    #[test]
    fn hostile_macros_cannot_smuggle_markup_or_work() {
        for tex in [
            r"\def\dup#1{#1#1}\dup{x}",
            r"\let\alias=x\alias",
            r"\let\alias=\def\alias\dup#1{#1#1}\dup{x}",
            r"\sqrt{\def\dup#1{#1#1}\dup{x}}",
            r"\text{\\def\dup#1{<img src=x onerror=x>}}",
            r"\newcommand{\a}{<img src=x onerror=x>}\a",
            "% comment\n\\def\\dup#1{#1#1}\\dup{x}",
        ] {
            for delimiter in ["$", "$$"] {
                let html = render_html(&format!("{delimiter}{tex}{delimiter}"));
                assert!(!html.contains("<img"), "{tex}: {html}");
                assert!(!html.contains("onerror=x>"), "{tex}: {html}");
                assert!(!html.contains("<script"), "{tex}: {html}");
                assert!(!html.contains("javascript:"), "{tex}: {html}");
                assert!(
                    html_names(&html).iter().all(|(_, name, _)| {
                        let event = name.strip_prefix("on").unwrap_or("");
                        event.is_empty() || !event.bytes().all(|b| b.is_ascii_lowercase())
                    }),
                    "{tex}: {html}"
                );
                assert!(
                    html.match_indices("href=")
                        .all(|(at, _)| html[at..].starts_with("href=\"#md-math:")),
                    "{tex}: {html}"
                );
            }
        }
    }

    #[test]
    fn definitions_are_read_before_conversion() {
        let body = |len: usize| format!(r"\newcommand{{\a}}{{{}}}", "x".repeat(len));
        let allowed = [
            r"\newcommand{\vect}[1]{\mathbf{#1}} \vect{u}".to_string(),
            r"\renewcommand\frac[2]{#2/#1}".into(),
            r"\providecommand{\x}{y}".into(),
            r"\def\swap#1#2{#2#1}".into(),
            r"\def\x {y}".into(),
            r"\newcommand{\a}[2]{\frac{#1}{#2}} \newcommand{\b}{\a{1}{2}}".into(),
            r"\\def \text{\%def} x".into(),
            "% \\let\\a=b\nx".into(),
            body(super::MATH_BODY_LIMIT),
        ];
        for tex in &allowed {
            assert!(super::math_definitions_are_bounded(tex), "{tex}");
        }
        let refused = [
            r"\newcommand{\a}[1]{\a{#1#1}}\a{x}".to_string(),
            r"\def\dup#1{#1#1}".into(),
            r"\def\a#1{##1}".into(),
            r"\newcommand{\a}[1]{#2}".into(),
            r"\newcommand{\a}[1]{#0}".into(),
            r"\newcommand{\a}[0]{x}".into(),
            r"\def\a#2{#2}".into(),
            r"\def\a#1#1{#1}".into(),
            r"\let\a=b".into(),
            r"\gdef\a{b}".into(),
            r"\edef\a{b}".into(),
            r"\xdef\a{b}".into(),
            r"\global\def\a{b}".into(),
            r"\futurelet\a\b\c".into(),
            r"\newenvironment{a}{b}{c}".into(),
            r"\renewenvironment{a}{b}{c}".into(),
            r"\DeclareMathOperator{\tr}{tr}".into(),
            r"\newcommand*{\a}{b}".into(),
            r"\newcommand\a b".into(),
            r"\newcommand{\a}[1][x]{#1}".into(),
            r"\newcommand{\a}{\def\b{c}}".into(),
            r"\newcommand{\a}{x".into(),
            r"\newcommand{a}{x}".into(),
            r"\newcommand{\a}[1]{\}#1#1}".into(),
            // A comment hides the `}` that seems to close the body.
            "\\newcommand{\\a}[1]{%}\n#1#1}".into(),
            body(super::MATH_BODY_LIMIT + 1),
        ];
        for tex in &refused {
            assert!(!super::math_definitions_are_bounded(tex), "{tex}");
            let html = render_html(&format!("$${tex}$$"));
            assert!(!html.contains("<math"), "{html}");
        }
    }

    #[test]
    fn hostile_definitions_end_quickly() {
        let letter = |i: u8| (b'a' + i) as char;
        let chain = (0..20)
            .map(|i| {
                format!(
                    r"\def\c{}{{\c{}\c{}}}",
                    letter(i),
                    letter(i + 1),
                    letter(i + 1)
                )
            })
            .collect::<String>()
            + r"\ca";
        // A body of 256 `{` around `#1`, then nested 100 deep in the next equation.
        let nest = format!(
            "$$\\newcommand{{\\nest}}[1]{{{}#1{}}}$$\n\n$${}x{}$$",
            "{".repeat(256),
            "}".repeat(256),
            r"\nest{".repeat(100),
            "}".repeat(100)
        );
        for markdown in [
            r"$$\newcommand{\a}[1]{\a{#1#1}}\a{x}$$".to_string(),
            format!("$${chain}$$"),
            nest,
        ] {
            let start = std::time::Instant::now();
            let html = render_html(&markdown);
            assert!(
                start.elapsed() < std::time::Duration::from_secs(1),
                "{:?}",
                start.elapsed()
            );
            // The equation with the definition is shown as its source.
            let source = html.find("<code>").expect("source shown");
            assert!(
                html.find("<math").is_none_or(|math| math > source),
                "{html}"
            );
        }
    }

    #[test]
    fn equation_links_match_their_target_after_sanitizing() {
        for label in ["eq a", "a<b", "a?b"] {
            let html = render_html(&format!(
                "$$\\begin{{equation}} x \\label{{{label}}} \\end{{equation}}$$\n\nsee $\\eqref{{{label}}}$\n"
            ));
            let names = html_names(&html);
            let value = |attribute: &str, prefix: &str| {
                names
                    .iter()
                    .find(|(_, name, value)| name == attribute && value.starts_with(prefix))
                    .map(|(_, _, value)| value.clone())
                    .unwrap_or_else(|| panic!("{label}: {html}"))
            };
            let id = value("id", "md-math:");
            let href = value("href", "#md-math:");
            assert_eq!(href[1..], id, "{label}: {html}");
        }
        // The converter takes only ASCII labels; another label leaves the
        // equation as source rather than a link to nowhere.
        let html = render_html("$$\\begin{equation} x \\label{é} \\end{equation}$$");
        assert!(!html.contains("<math"), "{html}");
    }

    #[test]
    fn deep_nesting_cannot_crash_the_viewer() {
        let limit = super::MATH_EXPRESSION_LIMIT;
        let braces = format!(
            "{}x{}",
            "{".repeat(limit / 2 - 1),
            "}".repeat(limit / 2 - 1)
        );
        let fractions = format!(
            "{}x{}",
            r"\frac{1}{".repeat(limit / 10),
            "}".repeat(limit / 10)
        );
        let roots = format!(r"{}x", r"\sqrt".repeat(limit / 5));
        let fences = format!(
            "{}x{}",
            r"\left(".repeat(limit / 13),
            r"\right)".repeat(limit / 13)
        );
        for tex in [braces, fractions, roots, fences] {
            assert!(tex.len() <= limit);
            let start = std::time::Instant::now();
            let html = render_html(&format!("$${tex}$$"));
            assert!(
                start.elapsed() < std::time::Duration::from_secs(2),
                "{:?}",
                start.elapsed()
            );
            assert!(
                html.contains("<math") || html.contains("<code>"),
                "{}",
                &html[..200]
            );
        }
    }

    #[test]
    fn equation_source_size_is_bounded() {
        let mut converter = super::math_converter();
        let at_limit = format!(r"\text{{{}}}", "x".repeat(super::MATH_EXPRESSION_LIMIT - 7));
        assert_eq!(at_limit.len(), super::MATH_EXPRESSION_LIMIT);
        let mut budget = super::MathBudget::default();
        assert!(
            super::render_math(&mut converter, &at_limit, false, &mut budget).contains("<math")
        );
        let over_limit = format!("{at_limit}é");
        assert_eq!(
            super::render_math(&mut converter, &over_limit, true, &mut budget),
            super::math_source(&over_limit)
        );
        // Prose resembling a command name is ordinary math without a backslash.
        assert!(
            super::render_math(&mut converter, "default", false, &mut budget).contains("<math")
        );
    }

    #[test]
    fn equations_share_a_document_work_budget() {
        let allowed = super::MATH_SOURCE_BUDGET / super::MATH_MIN_CHARGE;
        // Alternate inline and display math to check that both share a budget.
        let source = (0..allowed)
            .map(|i| if i % 2 == 0 { "$x$\n\n" } else { "$$x$$\n\n" })
            .collect::<String>()
            + "$y$\n\n$$z$$\n\nend";
        let html = render_html(&source);
        assert_eq!(html.matches("<math").count(), allowed);
        assert!(html.contains("<code>y</code>"), "{html}");
        assert!(html.contains("<code>z</code>"), "{html}");
        assert!(html.contains("end"));
        // A new document gets its own budget.
        assert!(render_html("$y$").contains("<math"));
    }

    #[test]
    fn equation_output_is_bounded() {
        let mut converter = super::math_converter();
        let expected = super::render_math(
            &mut converter,
            "x",
            false,
            &mut super::MathBudget::default(),
        );
        let mut shared = super::MathBudget {
            source: super::MATH_SOURCE_BUDGET,
            output: expected.len(),
        };
        assert_eq!(
            super::render_math(&mut converter, "x", false, &mut shared),
            expected
        );
        assert_eq!(shared.output, 0);
        assert_eq!(
            super::render_math(&mut converter, "y", true, &mut shared),
            "<code>y</code>"
        );

        // Markup larger than what is left is discarded, and the work counts.
        let mut budget = super::MathBudget {
            source: super::MATH_SOURCE_BUDGET,
            output: 100,
        };
        let tex = "x".repeat(100);
        assert_eq!(
            super::render_math(&mut converter, &tex, false, &mut budget),
            super::math_source(&tex)
        );
        assert_eq!(budget.output, 0);
    }

    #[test]
    fn equations_cannot_smuggle_markup() {
        let html = render_html("$\\text{<b onclick=x>hi</b>}$ and $x < 1$");
        // The tag is text, not an element.
        assert!(!html.contains("<b"), "{html}");
        // The converter turns the space into a no-break space.
        assert!(
            html.replace('\u{a0}', "&nbsp;")
                .contains("<mtext>&lt;b&nbsp;onclick=x&gt;hi&lt;/b&gt;</mtext>"),
            "{html}"
        );
        // A bare `<` in an operator is re-serialized escaped.
        assert!(html.contains("<mo>&lt;</mo>"), "{html}");
        // MathML written straight into the document meets the same allowlist:
        // the elements stay, a style the converter would never write does not.
        let raw = render_html("<math><mi style=\"background: url(x)\">x</mi></math>");
        assert!(raw.contains("<math><mi>x</mi></math>"), "{raw}");
        // An element or class the converter never writes does not pass either.
        let raw = render_html("<math><semantics><mrow class=\"x\">y</mrow></semantics></math>");
        assert!(
            !raw.contains("semantics") && !raw.contains("class=\"x\""),
            "{raw}"
        );
    }

    #[test]
    fn matrices_and_spaces_survive_the_sanitizer() {
        let html = render_html(
            "$$\\begin{pmatrix} A & B \\\\ C & D \\end{pmatrix}$$\n\nand $\\text{a b } x$\n",
        );
        assert!(html.contains("<mtable"), "{html}");
        assert!(html.contains("<mtr><mtd>"), "{html}");
        // The renderer's `&nbsp;` is one character by the time it is served,
        // not five that would show as text.
        assert!(!html.contains("&amp;nbsp;"), "{html}");
        // Every space in the text is kept, as a no-break space.
        assert!(
            html.replace('\u{a0}', "&nbsp;")
                .contains("<mtext>a&nbsp;b&nbsp;</mtext>"),
            "{html}"
        );
    }

    #[test]
    fn table_columns_keep_their_alignment() {
        let html = render_html("| a | b |\n|:--|--:|\n| 1 | 2 |\n");
        assert!(html.contains("style=\"text-align: right\""), "{html}");
        let html = render_html("<p style=\"color: red\">x</p>");
        assert!(!html.contains("style="), "{html}");
    }

    #[test]
    fn windows_paths_are_shown_the_way_people_type_them() {
        use super::display_path;
        use std::path::Path;
        assert_eq!(display_path(Path::new(r"\\?\C:\a\b.pdf")), r"C:\a\b.pdf");
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share\b.pdf")),
            r"\\server\share\b.pdf"
        );
        assert_eq!(display_path(Path::new("/home/x/b.pdf")), "/home/x/b.pdf");
    }

    #[test]
    fn folders_sort_the_way_people_read_them() {
        let mut names = vec!["fig10", "fig2", "fig1", "Fig02"];
        names.sort_by_key(|name| natural_key(name));
        assert_eq!(names, vec!["fig1", "fig2", "Fig02", "fig10"]);
        let long = "1234567890123456789012345";
        assert!(natural_key(long) > natural_key("999"));
        assert!(natural_key(long) < natural_key("1234567890123456789012346"));
    }

    #[test]
    fn github_extras_render() {
        let html =
            render_html("| a | b |\n| - | - |\n| 1 | 2 |\n\n- [x] done\n- [ ] not yet\n\n~~gone~~");
        assert!(html.contains("<table>"));
        assert!(html.contains("checkbox"));
        assert!(html.contains("<del>"));
    }
    #[test]
    fn only_pdf_next_releases_are_openable() {
        // `open_download` is only called with refusals: a pass would open a
        // browser. The passes are checked on `is_release_url`, which it uses.
        for url in [
            "https://github.com/someone-else/pdf-next/releases/download/v1/x.exe",
            "https://github.com/ricardofrantz/pdf-next/releases/download/v1/x.exe",
            "https://evil.example/pdf-next/releases/x.exe",
            "https://evil.example/machine-made/pdf-next/releases/download/v1/x.exe",
            "https://github.com.evil.example/machine-made/pdf-next/releases/download/v1/x.exe",
            "https://github.com@evil.example/machine-made/pdf-next/releases/download/v1/x.exe",
            "http://github.com/machine-made/pdf-next/releases/download/v1/x.exe",
            "ftp://github.com/machine-made/pdf-next/releases/download/v1/x.exe",
            "https://github.com/machine-made/pdf-next/releases/",
            "https://github.com/machine-made/pdf-next/releases/../../settings",
            "https://github.com/machine-made/pdf-next/releases/%2e%2e/settings",
            "https://github.com/machine-made/pdf-next/releases/%2E%2e/settings",
            "https://github.com/machine-made/pdf-next/releases/download%2fv1%2fx.exe",
            "https://github.com/machine-made/pdf-next/releases/download//x.exe",
            "https://github.com/machine-made/pdf-next/releases/download\\v1\\x.exe",
            "https://github.com/machine-made/pdf-next/releases/download/v1/x.exe?raw=1",
            "https://github.com/machine-made/pdf-next/releases/download/v1/x.exe#top",
            "https://github.com/machine-made/pdf-next/releases/x.exe --flag",
            "https://github.com/machine-made/pdf-next/releases/x.exe\n",
            "file:///etc/passwd",
        ] {
            assert!(!is_release_url(url), "{url} must be refused");
            assert!(open_download(url.into()).is_err(), "{url} must be refused");
        }
        for url in [
            "https://github.com/machine-made/pdf-next/releases/download/v0.15.1/pdf-next_0.15.1_x64-setup.exe",
            "https://github.com/machine-made/pdf-next/releases/tag/v0.15.1",
        ] {
            assert!(is_release_url(url), "{url} must be allowed");
        }
    }

    #[test]
    fn only_web_links_leave_for_the_browser() {
        // Same as above: no success path, it would open a browser.
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ms-msdt:/id x",
            "https://example.com/a b",
            "http://example.com/\u{7}",
            "other.md",
            "mailto:someone@example.com",
        ] {
            assert!(open_link(url.into()).is_err(), "{url} must be refused");
        }
    }

    /// The pasteboard state the recovery is for: the name of a dropped file
    /// carried only as a file URL, with the older type the webview reads
    /// absent. Writing it here is what a drop does, so the reader runs against
    /// the real AppKit pasteboard rather than a stand-in.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_file_url_on_the_drag_pasteboard_is_a_dropped_file() {
        use objc2_app_kit::{NSPasteboard, NSPasteboardNameDrag, NSPasteboardTypeFileURL};
        use objc2_foundation::{NSString, NSURL};

        let dir = std::env::temp_dir().join(format!("pdf-next-drop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A space in the name: a file URL escapes it, and a path must not.
        let file = dir.join("a b.pdf");
        std::fs::write(
            &file,
            b"%PDF-1.7
%%EOF
",
        )
        .unwrap();

        // SAFETY: the pasteboard names and types are AppKit's own, and the
        // drag pasteboard is not in use while no drag is happening.
        let written = unsafe {
            let board = NSPasteboard::pasteboardWithName(NSPasteboardNameDrag);
            board.clearContents();
            assert!(
                super::dropped_paths().is_empty(),
                "an empty pasteboard names no file"
            );

            let path = NSString::from_str(file.to_str().unwrap());
            let url = NSURL::fileURLWithPath(&path);
            board.setString_forType(&url.absoluteString().unwrap(), NSPasteboardTypeFileURL)
        };
        assert!(written, "the drag pasteboard refused the file URL");

        let found = super::dropped_paths();
        assert_eq!(found.len(), 1, "one file was written, {found:?} came back");
        assert_eq!(
            std::fs::canonicalize(&found[0]).unwrap(),
            std::fs::canonicalize(&file).unwrap(),
        );

        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn three_paragraphs_carry_line_numbers() {
        let html = render_html("para1\n\npara2\n\npara3");
        assert!(html.contains(r#"data-line="1""#), "{html}");
        assert!(html.contains(r#"data-line="3""#), "{html}");
        assert!(html.contains(r#"data-line="5""#), "{html}");
        // Only three data-line attributes; no others.
        let count = html.matches(r#"data-line=""#).count();
        assert_eq!(count, 3, "expected 3 data-line attributes, found {count}");
    }

    #[test]
    fn display_math_and_list_get_line_anchors() {
        let html = render_html("text\n\n$$E = mc^2$$\n\n- item");
        assert!(
            html.contains(r#"data-line="3""#),
            "DisplayMath on line 3: {html}"
        );
        assert!(
            html.contains(r#"data-line="5""#),
            "List item on line 5: {html}"
        );
    }

    #[test]
    fn crlf_line_endings_yield_same_line_numbers() {
        let html_lf = render_html("para1\n\npara2\n\npara3");
        let html_crlf = render_html("para1\r\n\r\npara2\r\n\r\npara3");
        assert!(html_lf.contains(r#"data-line="1""#));
        assert!(html_lf.contains(r#"data-line="3""#));
        assert!(html_lf.contains(r#"data-line="5""#));
        assert!(html_crlf.contains(r#"data-line="1""#));
        assert!(html_crlf.contains(r#"data-line="3""#));
        assert!(html_crlf.contains(r#"data-line="5""#));
    }

    #[test]
    fn literal_data_line_in_source_is_escaped() {
        let html = render_html(r#"para with <span class="src" data-line="99"></span> literal"#);
        // The literal span should be escaped to text, so it won't contain a real data-line="99".
        // The paragraph itself should have exactly one data-line="1".
        let count = html.matches(r#"data-line="1""#).count();
        assert_eq!(
            count, 1,
            "only the real paragraph anchor should have data-line: {html}"
        );
        // The literal HTML should be escaped; check for the escaped form.
        assert!(
            html.contains("&lt;span"),
            "literal span should be escaped: {html}"
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pdf_next_{name}_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn markdown_review() -> Review {
        Review {
            id: String::new(),
            file: "collab.md".into(),
            kind: "markdown".into(),
            at: ReviewAt {
                line: Some(12),
                end: Some(18),
                page: None,
                extra: serde_json::Map::new(),
            },
            quote: "the selected passage".into(),
            comment: "tighten this".into(),
            action: "improve".into(),
            status: "open".into(),
            resolution: String::new(),
            color: 1,
            anchor: None,
            before: String::new(),
            source: None,
            build: None,
            requests: Vec::new(),
            rev: None,
            closed_by: None,
            reopened_at: None,
            verified_digest: None,
            unverifiable: false,
            extra: serde_json::Map::new(),
        }
    }

    fn pdf_review() -> Review {
        Review {
            id: String::new(),
            file: "paper.pdf".into(),
            kind: "pdf".into(),
            at: ReviewAt {
                page: Some(7),
                line: None,
                end: None,
                extra: serde_json::Map::new(),
            },
            quote: "the selected passage".into(),
            comment: "does the figure still match?".into(),
            action: "improve".into(),
            status: "open".into(),
            resolution: String::new(),
            color: 1,
            anchor: None,
            before: String::new(),
            source: None,
            build: None,
            requests: Vec::new(),
            rev: None,
            closed_by: None,
            reopened_at: None,
            verified_digest: None,
            unverifiable: false,
            extra: serde_json::Map::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn review_transactions_keep_admitted_directory_after_ancestor_replacement() {
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("selected");
        let nested = selected.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let doc = nested.join("collab.md");
        std::fs::write(&doc, "# admitted\n").unwrap();
        let original = r#"{"format":2,"reviews":[{"id":"r8","file":"collab.md","kind":"markdown","at":{"line":1},"quote":"original"}]}"#;
        std::fs::write(legacy_review_sidecar(&doc), original).unwrap();
        let watched = Watched::default();
        adopt(&watched, doc.clone(), true).unwrap();
        let pdf = nested.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\noriginal\n%%EOF\n").unwrap();
        std::fs::write(nested.join("paper.tex"), "original source").unwrap();
        adopt(&watched, pdf.clone(), false).unwrap();

        let retained = root.path().join("retained");
        std::fs::rename(&selected, &retained).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(&doc, "# replacement\n").unwrap();
        std::fs::write(&pdf, b"%PDF-1.1\nreplacement\n%%EOF\n").unwrap();
        let replacement = r#"{"format":3,"revision":90,"nextId":100,"reviews":[{"id":"r99","file":"collab.md","kind":"markdown","at":{"line":1},"quote":"replacement"}]}"#;
        std::fs::write(legacy_review_sidecar(&doc), replacement).unwrap();
        let before: Vec<_> = std::fs::read_dir(&nested)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();

        // Tab activation must not replace the original admission handle.
        adopt(&watched, doc.clone(), false).unwrap();
        let allowed = super::allowed_set(&watched).unwrap();
        // The canonical pathname still matches, but it now names another directory.
        let written = write_review(doc.to_str().unwrap(), markdown_review(), &allowed).unwrap();
        assert_eq!(written.reviews[1].id, "r9");
        let listed = list_reviews(doc.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(listed.reviews[0].quote, "original");
        let changed = change_review_comment(
            doc.to_str().unwrap(),
            "r9",
            "tighten this",
            "updated",
            &allowed,
        )
        .unwrap();
        let patch = serde_json::json!({"resolution":"checked"});
        let expected = serde_json::json!({"$revision":changed.revision});
        let patched = patch_review_record(
            doc.to_str().unwrap(),
            "r9",
            &patch,
            &expected,
            &allowed,
            false,
        )
        .unwrap();
        let expected = serde_json::to_value(&patched.reviews[1]).unwrap();
        remove_review_cas(doc.to_str().unwrap(), "r9", &expected, &allowed).unwrap();

        let pdf_store = write_review(pdf.to_str().unwrap(), pdf_review(), &allowed).unwrap();
        assert_eq!(
            pdf_store.document.unwrap().tex.as_deref(),
            Some("paper.tex")
        );
        assert_eq!(
            pdf_store.reviews[0]
                .anchor
                .as_ref()
                .unwrap()
                .document_revision
                .as_deref(),
            Some(
                super::document_sha256(&retained.join("nested/paper.pdf"))
                    .unwrap()
                    .as_str()
            ),
        );
        let saved = retained.join("nested/.pdf-next/collab.json");
        assert_eq!(
            parse_store(&std::fs::read_to_string(&saved).unwrap())
                .unwrap()
                .reviews
                .len(),
            1
        );
        assert!(saved.with_extension("json.lock").is_file());
        assert!(
            !retained.join("nested/collab_review.json").exists(),
            "the migrated old store is gone from the admitted folder"
        );
        assert_eq!(
            std::fs::read_to_string(legacy_review_sidecar(&doc)).unwrap(),
            replacement,
            "the replacement folder is untouched"
        );
        let after: Vec<_> = std::fs::read_dir(&nested)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            before, after,
            "no store, lock, or temporary file may reach the replacement directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn review_atomic_writes_preserve_private_defaults_and_existing_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let doc = dir.path().join("paper.pdf");
        let sidecar = review_sidecar(&doc);
        let mut store = empty_store();
        save_store(&doc, &mut store).unwrap();
        assert_eq!(std::fs::metadata(&sidecar).unwrap().mode() & 0o777, 0o600);
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o640)).unwrap();
        save_store(&doc, &mut store).unwrap();
        assert_eq!(std::fs::metadata(&sidecar).unwrap().mode() & 0o777, 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn review_save_keeps_directory_when_ancestor_changes_after_loading() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("selected");
        let nested = selected.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let doc = nested.join("collab.md");
        std::fs::write(&doc, "# admitted\n").unwrap();
        let legacy = r#"{"format":2,"reviews":[{"id":"r8","file":"collab.md","kind":"markdown","at":{"line":1},"quote":"legacy"}]}"#;
        let watched = Watched::default();
        adopt(&watched, doc.clone(), true).unwrap();
        std::fs::write(nested.join(LEGACY_REVIEW_FILE), legacy).unwrap();
        let allowed = super::allowed_set(&watched).unwrap();
        let authorized = super::open_review_document(doc.to_str().unwrap(), &allowed).unwrap();
        let mut store = super::load_store(&authorized).unwrap();
        assert_eq!(store.reviews[0].quote, "legacy");

        let retained = root.path().join("retained");
        std::fs::rename(&selected, &retained).unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir_all(victim.join("nested")).unwrap();
        symlink(&victim, &selected).unwrap();
        // Locking and saving must still use the directory that supplied the legacy data.
        let lock = super::ReviewLock::acquire(&authorized.sidecar()).unwrap();
        save_bound_store(&authorized, &mut store).unwrap();
        drop(lock);
        assert_eq!(
            super::read_snapshot(&authorized).unwrap().unwrap().reviews[0].quote,
            "legacy"
        );
        let saved = retained.join("nested/.pdf-next/collab.json");
        assert!(saved.is_file());
        assert!(
            !retained.join("nested").join(LEGACY_REVIEW_FILE).exists(),
            "the merged folder file is removed once its only document is migrated"
        );
        assert_eq!(std::fs::read_dir(victim.join("nested")).unwrap().count(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn admitted_review_directory_prevents_ancestor_replacement() {
        let root = tempfile::tempdir().unwrap();
        let selected = root.path().join("selected");
        std::fs::create_dir_all(selected.join("nested")).unwrap();
        let doc = selected.join("nested/collab.md");
        std::fs::write(&doc, "# admitted\n").unwrap();
        let watched = Watched::default();
        adopt(&watched, doc.clone(), true).unwrap();
        assert!(std::fs::rename(&selected, root.path().join("moved")).is_err());
        let allowed = super::allowed_set(&watched).unwrap();
        write_review(doc.to_str().unwrap(), markdown_review(), &allowed).unwrap();
        drop(allowed);
        drop(watched);
        std::fs::rename(&selected, root.path().join("moved")).unwrap();
    }

    #[test]
    fn write_review_refuses_outside_open_set() {
        let dir = scratch("review_denied");
        let doc = dir.join("collab.md");
        std::fs::write(&doc, "# hi\n").unwrap();

        let err = write_review(
            &doc.display().to_string(),
            markdown_review(),
            &super::AllowedDocuments::default(),
        )
        .unwrap_err();
        assert!(err.contains("never opened"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_review_refuses_review_file() {
        let dir = scratch("review_self");
        let sidecar = dir.join("collab_review.json");
        std::fs::write(&sidecar, "{}\n").unwrap();
        let canonical = std::fs::canonicalize(&sidecar).unwrap();
        let mut allowed = super::AllowedDocuments::default();
        allowed.insert(canonical).unwrap();

        let err =
            write_review(&sidecar.display().to_string(), markdown_review(), &allowed).unwrap_err();
        assert!(err.contains("review file"), "{err}");

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_review_refuses_missing_file() {
        let err = write_review(
            "/tmp/nonexistent_file_xyz_12345.md",
            markdown_review(),
            &super::AllowedDocuments::default(),
        )
        .unwrap_err();
        assert!(!err.is_empty());
    }

    #[test]
    fn write_review_refuses_quote_over_cap() {
        let mut review = markdown_review();
        review.quote = "x".repeat(20_001);
        let err =
            write_review("/tmp/test.md", review, &super::AllowedDocuments::default()).unwrap_err();
        assert!(err.contains("quote"), "{err}");
    }

    #[test]
    fn write_review_refuses_comment_over_cap() {
        let mut review = markdown_review();
        review.comment = "x".repeat(2_001);
        let err =
            write_review("/tmp/test.md", review, &super::AllowedDocuments::default()).unwrap_err();
        assert!(err.contains("comment"), "{err}");
    }

    #[test]
    fn write_review_appends_markdown_and_pdf_with_the_same_keys() {
        let dir = scratch("review_append");
        let md = dir.join("collab.md");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&md, "# hi\n").unwrap();
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();

        let mut allowed = super::AllowedDocuments::default();
        allowed.insert(std::fs::canonicalize(&md).unwrap()).unwrap();
        allowed
            .insert(std::fs::canonicalize(&pdf).unwrap())
            .unwrap();

        let first = write_review(&md.display().to_string(), markdown_review(), &allowed).unwrap();
        let second = write_review(&pdf.display().to_string(), pdf_review(), &allowed).unwrap();
        assert_eq!(first.reviews.len(), 1);
        assert_eq!(second.reviews.len(), 1);
        assert!(dir.join(".pdf-next/collab.json").exists());
        assert!(dir.join(".pdf-next/paper.json").exists());
        assert!(dir.join("collab_review.txt").exists());
        assert!(dir.join("paper_review.txt").exists());
        assert!(!dir.join("_review.json").exists());

        let md_store: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".pdf-next/collab.json")).unwrap(),
        )
        .unwrap();
        let pdf_store: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".pdf-next/paper.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(md_store["format"], 4);
        assert_eq!(pdf_store["format"], 4);
        let md_keys: HashSet<_> = md_store["reviews"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let pdf_keys: HashSet<_> = pdf_store["reviews"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert!(md_keys.is_subset(&pdf_keys));
        for key in ["id", "file", "kind", "at", "quote", "comment"] {
            assert!(md_keys.contains(key), "missing {key}");
            assert!(pdf_keys.contains(key), "missing PDF {key}");
        }
        assert_eq!(md_store["reviews"][0]["id"], "r1");
        assert_eq!(md_store["reviews"][0]["kind"], "markdown");
        assert_eq!(pdf_store["reviews"][0]["kind"], "pdf");
        assert_eq!(pdf_store["reviews"][0]["at"]["page"], 7);
        assert!(pdf_store["reviews"][0]["anchor"]["documentRevision"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_review_gets_the_document_digest() {
        let dir = scratch("review_md_digest");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\r\n\u{feff}caf\u{e9}\n").unwrap();
        let mut allowed = super::AllowedDocuments::default();
        allowed.insert(std::fs::canonicalize(&md).unwrap()).unwrap();
        assert_eq!(
            super::text_sha256("abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let digest = super::text_sha256(&std::fs::read_to_string(&md).unwrap());
        assert_eq!(
            digest,
            super::file_sha256(std::fs::File::open(&md).unwrap()).unwrap(),
            "the text digest equals the file digest"
        );

        let store = write_review(&md.display().to_string(), markdown_review(), &allowed).unwrap();
        let anchor = store.reviews[0].anchor.as_ref().unwrap();
        assert_eq!(anchor.document_revision.as_deref(), Some(digest.as_str()));

        let mut review = markdown_review();
        review.anchor = Some(ReviewAnchor {
            document_revision: Some("sha256:chosen".into()),
            ..ReviewAnchor::default()
        });
        let store = write_review(&md.display().to_string(), review, &allowed).unwrap();
        assert_eq!(
            store.reviews[1]
                .anchor
                .as_ref()
                .unwrap()
                .document_revision
                .as_deref(),
            Some("sha256:chosen"),
            "a digest the viewer captured at selection time is kept"
        );

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn markdown_review_keeps_its_context_anchor() {
        let dir = scratch("review_md_anchor");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let mut allowed = super::AllowedDocuments::default();
        allowed.insert(std::fs::canonicalize(&md).unwrap()).unwrap();

        let mut review = markdown_review();
        review.anchor = Some(ReviewAnchor {
            prefix: Some("text before".into()),
            suffix: Some("text after".into()),
            ..ReviewAnchor::default()
        });
        write_review(&md.display().to_string(), review.clone(), &allowed).unwrap();
        let stored: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(".pdf-next/collab.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["reviews"][0]["anchor"]["prefix"], "text before");
        assert_eq!(stored["reviews"][0]["anchor"]["suffix"], "text after");

        review.anchor.as_mut().unwrap().suffix = Some("x".repeat(2_001));
        let err = write_review(&md.display().to_string(), review, &allowed).unwrap_err();
        assert!(err.contains("suffix"), "{err}");

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_reviews_reads_legacy_folder_sidecar() {
        let dir = scratch("review_legacy");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        std::fs::write(
            dir.join("_review.json"),
            r#"{
              "format": 1,
              "reviews": [
                {
                  "file": "paper.pdf",
                  "kind": "pdf",
                  "at": { "page": 7 },
                  "quote": "legacy quote",
                  "comment": "from 0.10"
                },
                {
                  "file": "other.md",
                  "kind": "markdown",
                  "at": { "line": 1 },
                  "quote": "other",
                  "comment": "skip"
                }
              ]
            }"#,
        )
        .unwrap();
        let mut allowed = super::AllowedDocuments::default();
        allowed
            .insert(std::fs::canonicalize(&pdf).unwrap())
            .unwrap();

        let listed = list_reviews(&pdf.display().to_string(), &allowed).unwrap();
        assert_eq!(listed.reviews.len(), 1);
        assert_eq!(listed.reviews[0].file, "paper.pdf");
        assert_eq!(listed.reviews[0].quote, "legacy quote");
        assert_eq!(listed.reviews[0].id, "r1");
        assert!(!dir.join("paper_review.json").exists());
        assert!(
            !dir.join(".pdf-next/paper.json").exists(),
            "listing writes nothing"
        );

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_review_changes_only_that_comment() {
        let dir = scratch("review_update");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let mut allowed = super::AllowedDocuments::default();
        allowed.insert(std::fs::canonicalize(&md).unwrap()).unwrap();
        let path = md.display().to_string();

        write_review(&path, markdown_review(), &allowed).unwrap();
        let mut second = markdown_review();
        second.quote = "another passage".into();
        second.comment = "second".into();
        let stored = write_review(&path, second, &allowed).unwrap();
        assert_eq!(stored.reviews.len(), 2);

        let updated =
            change_review_comment(&path, "r1", "tighten this", "edited", &allowed).unwrap();
        assert_eq!(updated.reviews.len(), 2);
        let first = updated
            .reviews
            .iter()
            .find(|review| review.id == "r1")
            .unwrap();
        let other = updated
            .reviews
            .iter()
            .find(|review| review.id == "r2")
            .unwrap();
        assert_eq!(first.comment, "edited");
        assert_eq!(other.comment, "second");

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_reviews_stay_deleted_or_updated_after_migration() {
        let dir = scratch("legacy_mutation");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let mut legacy = empty_store();
        let mut review = pdf_review();
        review.id = "r1".into();
        legacy.reviews.push(review);
        legacy.next_id = 2;
        std::fs::write(
            dir.join(LEGACY_REVIEW_FILE),
            super::store_json(&legacy).unwrap(),
        )
        .unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let document = pdf.to_str().unwrap();
        let listed = list_reviews(document, &allowed).unwrap();
        let id = listed.reviews[0].id.clone();
        change_review_comment(
            document,
            &id,
            "does the figure still match?",
            "updated",
            &allowed,
        )
        .unwrap();
        let updated = list_reviews(document, &allowed).unwrap();
        assert_eq!(
            updated.reviews.len(),
            1,
            "legacy rows must not be merged again"
        );
        assert_eq!(updated.reviews[0].comment, "updated");
        remove_review(document, &id, &allowed).unwrap();
        assert!(list_reviews(document, &allowed).unwrap().reviews.is_empty());
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn registering_a_background_tab_keeps_the_active_file_watched() {
        let dir = scratch("background_watch");
        let active = dir.join("active.pdf");
        let background = dir.join("background.pdf");
        std::fs::write(&active, b"%PDF-1.1\n%%EOF\n").unwrap();
        std::fs::write(&background, b"%PDF-1.1\n%%EOF\n").unwrap();
        let watched = Watched::default();
        adopt(&watched, active.clone(), true).unwrap();
        adopt(&watched, background.clone(), false).unwrap();
        let state = watched.0.lock().unwrap();
        assert_eq!(state.path, Some(std::fs::canonicalize(&active).unwrap()));
        assert!(state
            .allowed
            .contains(&std::fs::canonicalize(&background).unwrap()));
        drop(state);
        drop(watched);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_mutations_cannot_change_another_documents_rows() {
        let dir = scratch("review_scope");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let mut foreign = pdf_review();
        foreign.id = "r1".into();
        foreign.file = "other.pdf".into();
        let mut store = empty_store();
        store.reviews.push(foreign.clone());
        store.next_id = 2;
        save_store(&pdf, &mut store).unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let document = pdf.to_str().unwrap();
        assert!(change_review_comment(document, "r1", "", "changed", &allowed).is_err());
        assert!(remove_review(document, "r1", &allowed).is_err());
        let saved = parse_store(&std::fs::read_to_string(review_sidecar(&pdf)).unwrap()).unwrap();
        foreign.rev = Some(1);
        assert_eq!(saved.reviews, vec![foreign]);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saving_reviews_preserves_an_open_snapshot_of_the_old_file() {
        use std::io::Read;
        let dir = scratch("atomic_review_save");
        let doc = dir.join("paper.pdf");
        let sidecar = review_sidecar(&doc);
        let old = b"{\"format\":4,\"reviews\":[]}\n";
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, old).unwrap();
        let mut snapshot = std::fs::File::open(&sidecar).unwrap();
        let mut store = empty_store();
        let mut review = pdf_review();
        review.id = "r1".into();
        store.reviews.push(review);
        store.next_id = 2;
        save_store(&doc, &mut store).unwrap();
        let mut bytes = Vec::new();
        snapshot.read_to_end(&mut bytes).unwrap();
        assert_eq!(
            bytes, old,
            "the existing file must be replaced, not truncated"
        );
        assert_eq!(
            parse_store(&std::fs::read_to_string(&sidecar).unwrap())
                .unwrap()
                .reviews
                .len(),
            1
        );
        drop(snapshot);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn oversized_review_ids_return_an_error_instead_of_panicking() {
        assert!(parse_store(r#"{"reviews":[{"id":"r18446744073709551615"},{}]}"#).is_err());
    }

    #[test]
    fn reduced_copy_does_not_replace_an_existing_file() {
        let dir = scratch("reduced_copy");
        let source = dir.join("paper.pdf");
        std::fs::write(&source, b"original").unwrap();
        let dest = super::write_reduced_copy(&source, b"reduced").unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"original");
        assert_eq!(std::fs::read(&dest).unwrap(), b"reduced");
        assert!(super::write_reduced_copy(&source, b"replacement").is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"reduced");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn splice_utf16_edits_on_character_boundaries_only() {
        let raw = "naïve 🌊 wake\r\nnext";
        // "🌊" is two UTF-16 units; "wake" starts at unit 9.
        let edited = super::splice_utf16(raw, 9, "wake", "**wake**").unwrap();
        assert_eq!(edited, "naïve 🌊 **wake**\r\nnext");
        assert!(
            super::splice_utf16(raw, 9, "wade", "x").is_err(),
            "text must match"
        );
        assert!(
            super::splice_utf16(raw, 7, "x", "y").is_err(),
            "inside a surrogate pair"
        );
        assert!(super::splice_utf16(raw, 999, "", "y").is_err());
        assert_eq!(super::splice_utf16("ab", 2, "", "c").unwrap(), "abc");
    }

    #[test]
    fn edit_markdown_file_refuses_a_changed_file_and_round_trips() {
        let dir = scratch("md_edit");
        let md = dir.join("notes.md");
        std::fs::write(&md, "The wake is long.\n").unwrap();
        let digest = super::text_sha256("The wake is long.\n");
        let next = super::edit_markdown_file(&md, &digest, 4, "wake", "**wake**").unwrap();
        assert_eq!(
            std::fs::read_to_string(&md).unwrap(),
            "The **wake** is long.\n"
        );
        let stale = super::edit_markdown_file(&md, &digest, 4, "wake", "x").unwrap_err();
        assert!(stale.contains("changed"), "{stale}");
        super::edit_markdown_file(&md, &next, 4, "**wake**", "wake").unwrap();
        assert_eq!(std::fs::read_to_string(&md).unwrap(), "The wake is long.\n");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF").unwrap();
        assert!(super::edit_markdown_file(&pdf, &digest, 0, "", "x").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn direct_edit_formats_survive_the_sanitizer() {
        let html = render_markdown(
            "**b** *i* <u>u</u> ~~s~~ `c`",
            std::path::Path::new("/nonexistent"),
        )
        .html;
        for tag in ["<strong>", "<em>", "<u>", "<del>", "<code>"] {
            assert!(html.contains(tag), "{tag} missing from {html}");
        }
    }

    #[test]
    fn review_actions_accept_the_request_kinds() {
        for action in [
            "polish", "clarify", "shorten", "expand", "check", "define", "gloss", "bold", "italic",
        ] {
            let mut review = markdown_review();
            review.action = action.into();
            assert!(super::validate_review(&review).is_ok(), "{action}");
        }
        let mut review = markdown_review();
        review.action = "rewrite-everything".into();
        assert!(super::validate_review(&review).is_err());
    }

    #[test]
    fn review_requests_are_checked_and_spelled_out_for_the_agent() {
        let mut ok = markdown_review();
        ok.action = "request".into();
        ok.comment = String::new();
        ok.requests = vec!["ask:why".into(), "ask:how".into(), "scope:paragraph".into()];
        assert!(super::validate_review(&ok).is_ok());

        let mut empty = ok.clone();
        empty.requests.clear();
        assert!(
            super::validate_review(&empty).is_err(),
            "a request needs a button"
        );
        let mut unknown = ok.clone();
        unknown.requests.push("ask:vibes".into());
        assert!(super::validate_review(&unknown).is_err());
        let mut twice = ok.clone();
        twice.requests.push("ask:why".into());
        assert!(super::validate_review(&twice).is_err());
        let mut two_scopes = ok.clone();
        two_scopes.requests.push("scope:section".into());
        assert!(super::validate_review(&two_scopes).is_err());

        let mut r1 = ok;
        r1.id = "r1".into();
        let mut r2 = markdown_review();
        r2.id = "r2".into();
        r2.action = "request".into();
        r2.comment = "keep the equation".into();
        r2.requests = vec!["change:shorten".into(), "tone:jfm".into()];
        let mut r3 = markdown_review();
        r3.id = "r3".into();
        r3.action = "polish".into();
        r3.comment = String::new();
        r3.requests = vec!["scope:section".into()];
        let store = super::ReviewFile {
            format: 3,
            revision: 1,
            next_id: 4,
            document: None,
            reviews: vec![r1, r2, r3],
            stamped: None,
            inbox_warning: None,
            origin: super::Origin::default(),
            extra: serde_json::Map::new(),
        };
        let view = super::agent_view(&store, "notes.md");
        assert!(
            view.contains("means the text is unclear: rewrite it so it answers that"),
            "{view}"
        );
        assert!(!view.contains("answer as the done note"), "{view}");
        assert!(
            view.contains(
                "r1 L12-18 make the text say why; make the text say how; scope: whole paragraph | \""
            ),
            "{view}"
        );
        assert!(
            view.contains("r2 L12-18 shorten; tone: Journal of Fluid Mechanics style; note \"keep the equation\" |"),
            "{view}"
        );
        assert!(
            view.contains("r3 L12-18 polish (scope: whole section) |"),
            "{view}"
        );
        let mut changes_only = store.clone();
        changes_only.reviews.remove(0);
        let view = super::agent_view(&changes_only, "notes.md");
        assert!(
            !view.contains("rewrite it so it answers"),
            "the Ask rule shows only with an Ask: {view}"
        );

        let json = serde_json::to_value(&store.reviews[0]).unwrap();
        assert_eq!(json["requests"][0], "ask:why");
        let plain = serde_json::to_value(markdown_review()).unwrap();
        assert!(plain.get("requests").is_none(), "no requests, no field");
    }

    #[test]
    fn agent_view_renders_define_and_gloss_requests_and_suggestions() {
        let mut r1 = markdown_review();
        r1.id = "r1".into();
        r1.action = "define".into();
        r1.quote = "obrigado".into();
        r1.comment = "".into();

        let mut r2 = markdown_review();
        r2.id = "r2".into();
        r2.action = "define".into();
        r2.quote = "obrigado".into();
        r2.comment = "thank you".into();

        let mut r3 = markdown_review();
        r3.id = "r3".into();
        r3.action = "gloss".into();
        r3.quote = "saudade".into();
        r3.comment = "longing".into();

        let store = super::ReviewFile {
            format: 3,
            revision: 1,
            next_id: 4,
            document: None,
            reviews: vec![r1, r2, r3],
            stamped: None,
            inbox_warning: None,
            origin: super::Origin::default(),
            extra: serde_json::Map::new(),
        };
        let view = super::agent_view(&store, "notes.md");
        assert!(
            view.contains(
                "r1 L12-18 define: add parenthetical definition () after term | \"obrigado\""
            ),
            "{view}"
        );
        assert!(
            view.contains(
                "r2 L12-18 define: suggestion \"thank you\" (parenthetical definition () after term) | \"obrigado\""
            ),
            "{view}"
        );
        assert!(
            view.contains(
                "r3 L12-18 gloss: suggestion \"longing\" (brief gloss in text) | \"saudade\""
            ),
            "{view}"
        );
    }

    /// A synthetic document for the agent-facing store tests. Nothing in it
    /// comes from a real review.
    fn demo_tree() -> (PathBuf, PathBuf, super::AllowedDocuments) {
        let dir = scratch("demo_store");
        let md = dir.join("demo.md");
        let mut lines: Vec<String> = (1..=50)
            .map(|n| format!("Line {n} of plain prose."))
            .collect();
        lines[6] = "See the table below for the cases.".into();
        lines[11] = "We take the exit speed $v^*$ of the gas as known.".into();
        lines[39] = "In the second case the slab burns from both faces at once, so the".into();
        lines[40] = "burning area stays flat until the two fronts meet near the middle".into();
        lines[41] = "of the web and the area then falls to zero within one cell.".into();
        std::fs::write(&md, lines.join("\n") + "\n").unwrap();
        let store = r#"{
  "format": 3,
  "revision": 12,
  "nextId": 4,
  "reviews": [
    {
      "id": "r1",
      "file": "demo.md",
      "kind": "markdown",
      "at": { "line": 12 },
      "quote": "the exit speed \n𝑣\n∗ of the gas",
      "comment": "say this is an ideal value",
      "action": "improve",
      "status": "open",
      "resolution": "",
      "color": 1,
      "anchor": { "prefix": "we take", "suffix": "as known.", "documentRevision": "sha256:demo" }
    },
    {
      "id": "r2",
      "file": "demo.md",
      "kind": "markdown",
      "at": { "line": 40, "end": 42 },
      "quote": "the slab burns from both faces at once, so the burning area stays flat until the two fronts meet near the middle of the web and the area then falls to zero within one cell",
      "action": "delete",
      "status": "open",
      "resolution": "",
      "color": 2,
      "anchor": { "prefix": "in the second case", "suffix": ".", "documentRevision": "sha256:demo" }
    },
    {
      "id": "r3",
      "file": "demo.md",
      "kind": "markdown",
      "at": { "line": 7 },
      "quote": "the table below",
      "comment": "move this before the table",
      "action": "improve",
      "status": "open",
      "resolution": "",
      "color": 3,
      "anchor": { "prefix": "see", "suffix": "for the cases.", "documentRevision": "sha256:demo" }
    }
  ]
}
"#;
        std::fs::write(dir.join("demo_review.json"), store).unwrap();
        let canonical = std::fs::canonicalize(&md).unwrap();
        let allowed = admitted([canonical.clone()]);
        (dir, canonical, allowed)
    }

    const DEMO_VIEW: &str = "\
r3 L7 move this before the table | \"the table below\"
r1 L12 say this is an ideal value | \"the exit speed v ∗ of the gas\"
r2 L40-42 delete | \"the slab burns from both faces at once, so the burning area stays flat until…\"
";

    #[test]
    fn store_is_written_one_item_per_line_with_every_key() {
        let (dir, md, allowed) = demo_tree();
        let doc = allowed.get(&md).unwrap().clone();
        let pretty = std::fs::read_to_string(dir.join("demo_review.json")).unwrap();
        // Any write rewrites the layout; restoring nothing is not possible, so
        // patch one field to its own value.
        let mut store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        for review in &mut store.reviews {
            review.quote = review
                .quote
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
        }
        patch_review_record(
            md.to_str().unwrap(),
            "r3",
            &serde_json::json!({ "color": 3 }),
            &serde_json::json!({ "color": 3 }),
            &allowed,
            false,
        )
        .unwrap();
        let written = std::fs::read_to_string(dir.join(".pdf-next/demo.json")).unwrap();
        assert!(
            written.len() * 10 < pretty.len() * 9,
            "the compact layout is smaller: {} vs {}",
            written.len(),
            pretty.len()
        );
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 5, "header, three items, closing: {written}");
        assert!(
            lines[0]
                .starts_with(r#"{"format":4,"revision":13,"nextId":4,"stamped":13,"reviews":["#),
            "{}",
            lines[0]
        );
        let r2 = lines
            .iter()
            .find(|line| line.contains(r#""id":"r2""#))
            .unwrap();
        assert!(r2.starts_with(r#"{"id":"r2","at":{"line":40,"end":42},"action":"delete","status":"open","comment":"","resolution":"","color":2,"file":"demo.md""#), "{r2}");
        assert!(
            r2.contains(r#""anchor":{"prefix""#),
            "one line holds the whole item: {r2}"
        );
        let reread = super::parse_store(&written).unwrap();
        for review in &mut store.reviews {
            review.rev = Some(13);
        }
        assert_eq!(
            reread.reviews, store.reviews,
            "the layout changes no field but the quote's line breaks, and unstamped items get a stamp"
        );
        assert_eq!(
            super::store_json(&reread).unwrap(),
            written,
            "writing the same store gives the same bytes"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn agent_view_lists_open_items_in_reading_order() {
        let (dir, md, allowed) = demo_tree();
        let doc = allowed.get(&md).unwrap().clone();
        let view = super::review_brief(&doc, None).unwrap();
        let (header, body) = view.split_once('\n').unwrap();
        assert_eq!(header, "# demo.md rev 12: 3 open. Read the open items, edit demo.md. pdf-next marks a Markdown item done when its quoted text is edited or removed, once the file has been quiet for 2 seconds, and only for an item it has seen in place. Any other item (words kept: bold, italic, define, gloss, check, expand, a request) stays open: close it with pdf-next reviews done demo.md <id> \"<what you changed>\". Ask the reader in your terminal, not through pdf-next");
        assert!(
            header.contains("pdf-next reviews done demo.md"),
            "the header names the command that closes an item"
        );
        assert_eq!(body, DEMO_VIEW);
        // Every store write leaves the same view on disk.
        mark_review_done(&doc, "r3", "moved the sentence before the table", None).unwrap();
        let file = std::fs::read_to_string(dir.join("demo_review.txt")).unwrap();
        assert!(file.starts_with("# demo.md rev 13: 2 open."), "{file}");
        assert!(
            !file.contains("r3 L7"),
            "a closed item leaves the view: {file}"
        );
        assert_eq!(super::view_quote("a\u{1D463}\n\u{2217}  b", 120), "av ∗ b");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn done_needs_a_build_for_a_pdf() {
        let dir = scratch("done_pdf");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let mut review = markdown_review();
        review.file = "paper.pdf".into();
        review.kind = "pdf".into();
        review.at = ReviewAt {
            page: Some(1),
            ..ReviewAt::default()
        };
        write_review(canonical.to_str().unwrap(), review, &allowed).unwrap();
        let doc = allowed.get(&canonical).unwrap().clone();
        let refused = mark_review_done(&doc, "r1", "fixed", None).unwrap_err();
        assert!(refused.contains("--built"), "{refused}");
        let store = mark_review_done(&doc, "r1", "fixed", Some("latexmk -pdf paper.tex")).unwrap();
        assert_eq!(store.reviews[0].status, "done");
        let view = std::fs::read_to_string(dir.join("paper_review.txt")).unwrap();
        assert_eq!(view, "# paper.pdf rev 2: nothing open\n");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restore_review_puts_the_removed_record_back_in_place() {
        let dir = scratch("review_restore");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let mut allowed = super::AllowedDocuments::default();
        allowed.insert(std::fs::canonicalize(&md).unwrap()).unwrap();
        let path = md.display().to_string();

        for quote in ["first passage", "second passage", "third passage"] {
            let mut review = markdown_review();
            review.quote = quote.into();
            write_review(&path, review, &allowed).unwrap();
        }
        let before = list_reviews(&path, &allowed).unwrap();
        let removed = before.reviews[1].clone();
        remove_review(&path, "r2", &allowed).unwrap();

        let restored = restore_review_record(&path, removed.clone(), None, &allowed).unwrap();
        let ids: Vec<_> = restored
            .reviews
            .iter()
            .map(|review| review.id.as_str())
            .collect();
        assert_eq!(ids, ["r1", "r2", "r3"], "the record returns to its place");
        assert_eq!(
            restored.reviews[1].rev,
            Some(restored.revision),
            "a restore is a change"
        );
        assert_eq!(
            super::Review {
                rev: removed.rev,
                ..restored.reviews[1].clone()
            },
            removed,
            "the record returns unchanged"
        );
        assert_eq!(
            restored.next_id, before.next_id,
            "no ID is issued by a restore"
        );

        let again = restore_review_record(&path, removed.clone(), None, &allowed).unwrap_err();
        assert!(again.contains("already exists"), "{again}");

        let mut unissued = removed.clone();
        unissued.id = "r9".into();
        let error = restore_review_record(&path, unissued, None, &allowed).unwrap_err();
        assert!(error.contains("never issued"), "{error}");

        let mut foreign = removed.clone();
        foreign.file = "other.md".into();
        let error = restore_review_record(&path, foreign, None, &allowed).unwrap_err();
        assert!(error.contains("another document"), "{error}");

        remove_review(&path, "r2", &allowed).unwrap();
        let stale = restore_review_record(&path, removed.clone(), Some(0), &allowed).unwrap_err();
        assert!(stale.contains("revision changed"), "{stale}");
        let added = write_review(&path, markdown_review(), &allowed).unwrap();
        assert_eq!(
            added.reviews.last().unwrap().id,
            "r4",
            "a removed ID is never reused"
        );

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_review_drops_one_object() {
        let dir = scratch("review_delete");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let mut allowed = super::AllowedDocuments::default();
        allowed.insert(std::fs::canonicalize(&md).unwrap()).unwrap();
        let path = md.display().to_string();

        write_review(&path, markdown_review(), &allowed).unwrap();
        let mut second = markdown_review();
        second.quote = "another passage".into();
        let stored = write_review(&path, second, &allowed).unwrap();
        assert_eq!(stored.reviews.len(), 2);

        let left = remove_review(&path, "r1", &allowed).unwrap();
        assert_eq!(left.reviews.len(), 1);
        assert_eq!(left.reviews[0].id, "r2");
        let added = write_review(&path, markdown_review(), &allowed).unwrap();
        assert_eq!(added.reviews.last().unwrap().id, "r3");

        drop(allowed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidecar_ready_rejects_truncated_json() {
        let dir = scratch("sidecar_trunc");
        let path = dir.join("paper_review.json");
        std::fs::write(&path, "{\"format\":2,\"reviews\":[").unwrap();
        assert!(!sidecar_ready(&path));
        std::fs::write(&path, "{\"format\":2,\"reviews\":[]}\n").unwrap();
        assert!(sidecar_ready(&path));
        assert!(parse_store("{\"format\":2,\"reviews\":[").is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn document_poll_off_does_not_block_sidecar_ticks() {
        use std::time::Duration;
        assert!(!document_watch_due(0, Duration::from_secs(30)));
        assert!(document_watch_due(1, Duration::from_secs(1)));
        assert!(!document_watch_due(2, Duration::from_millis(500)));
    }

    #[test]
    fn parse_store_accepts_agent_json() {
        let store = parse_store(
            "{\n  \"reviews\": [\n    {\n      \"id\": \"r1\",\n      \"quote\": \"three words here\",\n      \"at\": { \"page\": 1 },\n      \"comment\": \"fix\"\n    },\n  ]\n}\n",
        )
        .unwrap();
        assert_eq!(store.format, 4);
        assert_eq!(store.reviews.len(), 1);
        assert_eq!(store.reviews[0].id, "r1");
        assert_eq!(store.reviews[0].comment, "fix");
        assert_eq!(store.reviews[0].quote, "three words here");
    }

    #[test]
    fn format_three_roundtrips_review_and_store_extensions() {
        let raw = r#"{"format":3,"revision":8,"nextId":22,"storeExtra":{"ok":true},"document":{"pdf":"paper.pdf","project":".","tex":"paper.tex","extra":9},"reviews":[{"id":"r21","file":"paper.pdf","kind":"pdf","at":{"page":2,"atExtra":"kept"},"quote":"quote","comment":"note","action":"delete","status":"applied","resolution":"removed in tex","color":7,"anchor":{"prefix":"before","suffix":"after","documentRevision":"sha256:abc","position":{"page":2,"x":1.5,"y":3.0,"boxExtra":true},"anchorExtra":[1]},"source":{"path":"chapter.tex"},"build":{"success":true},"recordExtra":{"x":1}}]}"#;
        let parsed = parse_store(raw).unwrap();
        let encoded = serde_json::to_value(parsed).unwrap();
        assert_eq!(encoded["format"], 4);
        assert_eq!(
            encoded["reviews"][0]["status"], "done",
            "applied reads as done"
        );
        assert_eq!(encoded["revision"], 8);
        assert_eq!(encoded["nextId"], 22);
        assert_eq!(encoded["storeExtra"]["ok"], true);
        assert_eq!(encoded["document"]["extra"], 9);
        assert_eq!(encoded["reviews"][0]["action"], "delete");
        assert_eq!(encoded["reviews"][0]["recordExtra"]["x"], 1);
        assert_eq!(encoded["reviews"][0]["at"]["atExtra"], "kept");
        assert_eq!(encoded["reviews"][0]["anchor"]["anchorExtra"][0], 1);
        assert_eq!(
            encoded["reviews"][0]["anchor"]["position"]["boxExtra"],
            true
        );
    }

    #[test]
    fn format_three_rejects_duplicate_or_missing_ids() {
        let duplicate = r#"{"format":3,"reviews":[{"id":"r1"},{"id":"r1"}]}"#;
        let missing = r#"{"format":3,"reviews":[{}]}"#;
        assert!(parse_store(duplicate).is_err());
        assert!(parse_store(missing).is_err());
    }

    #[test]
    fn empty_review_sidecar_is_not_an_empty_store() {
        assert!(parse_store("").is_err());
        assert!(parse_store(" \n\t").is_err());
        assert!(parse_store(r#"{"format":3,"reviews":[]}"#).is_ok());
    }

    #[test]
    fn empty_sidecar_is_never_overwritten_as_a_clear_store() {
        let dir = scratch("empty_review_sidecar");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let sidecar = review_sidecar(&md);
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(&sidecar, "\n\t").unwrap();
        let before = std::fs::read(&sidecar).unwrap();
        let allowed = admitted([std::fs::canonicalize(&md).unwrap()]);
        assert!(write_review(md.to_str().unwrap(), markdown_review(), &allowed).is_err());
        assert_eq!(std::fs::read(&sidecar).unwrap(), before);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_snapshot_distinguishes_missing_empty_partial_and_legacy_sidecars() {
        let dir = scratch("review_snapshot_presence");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let path = std::fs::canonicalize(&pdf).unwrap();
        assert!(read_snapshot(&path).unwrap().is_none());

        let sidecar = review_sidecar(&pdf);
        std::fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        std::fs::write(
            &sidecar,
            r#"{"format":4,"revision":4,"nextId":1,"reviews":[]}"#,
        )
        .unwrap();
        let empty = read_snapshot(&path).unwrap().unwrap();
        assert!(empty.reviews.is_empty());
        assert_eq!(empty.revision, 4);

        std::fs::write(&sidecar, "{\"format\":4,\"reviews\":[").unwrap();
        assert!(read_snapshot(&path).is_err());
        std::fs::remove_file(&sidecar).unwrap();
        std::fs::write(
            dir.join(LEGACY_REVIEW_FILE),
            r#"{"format":1,"reviews":[{"id":"r1","file":"paper.pdf","kind":"pdf","at":{"page":2},"quote":"legacy"}]}"#,
        )
        .unwrap();
        let legacy = read_snapshot(&path).unwrap().unwrap();
        assert_eq!(legacy.reviews.len(), 1);
        assert_eq!(legacy.reviews[0].quote, "legacy");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn remove_review_cas_protects_a_changed_record() {
        let dir = scratch("review_remove_cas");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&md).unwrap()]);
        let path = md.to_str().unwrap();
        let initial = write_review(path, markdown_review(), &allowed).unwrap();
        change_review_comment(path, "r1", "tighten this", "newer comment", &allowed).unwrap();
        let expected = serde_json::to_value(&initial.reviews[0]).unwrap();
        let error = remove_review_cas(path, "r1", &expected, &allowed).unwrap_err();
        assert!(error.starts_with("review conflict:"), "{error}");
        assert_eq!(list_reviews(path, &allowed).unwrap().reviews.len(), 1);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// JSON.parse then JSON.stringify writes `72.0` as `72`.
    fn as_javascript_sends(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Number(number) => match number.as_f64() {
                Some(float) if number.is_f64() && float.fract() == 0.0 && float >= 0.0 => {
                    serde_json::Value::from(float as u64)
                }
                _ => serde_json::Value::Number(number),
            },
            serde_json::Value::Array(items) => items.into_iter().map(as_javascript_sends).collect(),
            serde_json::Value::Object(map) => map
                .into_iter()
                .map(|(key, value)| (key, as_javascript_sends(value)))
                .collect(),
            other => other,
        }
    }

    #[test]
    fn only_the_document_on_screen_can_be_moved_to_the_trash() {
        let dir = scratch("trash_target");
        let shown = dir.join("figure.png");
        let other = dir.join("other.png");
        std::fs::write(&shown, b"png").unwrap();
        std::fs::write(&other, b"png").unwrap();
        let canonical = std::fs::canonicalize(&shown).unwrap();
        assert_eq!(
            trash_target(shown.to_str().unwrap(), Some(&canonical)).unwrap(),
            canonical
        );
        assert!(trash_target(other.to_str().unwrap(), Some(&canonical)).is_err());
        assert!(trash_target(shown.to_str().unwrap(), None).is_err());
        assert!(trash_target(dir.join("gone.png").to_str().unwrap(), Some(&canonical)).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn network_and_wsl_paths_have_no_recycle_bin() {
        assert!(is_network_path(r"\\wsl.localhost\Ubuntu\home\me\fig.png"));
        assert!(is_network_path(r"\\server\share\fig.png"));
        assert!(!is_network_path(r"C:\Users\me\fig.png"));
        assert!(!is_network_path("/home/me/fig.png"));
    }

    #[test]
    fn whole_number_positions_from_javascript_still_match_the_stored_record() {
        let dir = scratch("review_cas_whole_numbers");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let path = pdf.to_str().unwrap();
        let mut review = pdf_review();
        review.anchor = Some(ReviewAnchor {
            position: Some(ReviewPosition {
                page: Some(7),
                x: Some(0.0),
                y: Some(72.0),
                extra: serde_json::Map::new(),
            }),
            ..ReviewAnchor::default()
        });
        write_review(path, review.clone(), &allowed).unwrap();
        write_review(path, review, &allowed).unwrap();
        let listed = list_reviews(path, &allowed).unwrap();

        let anchor = as_javascript_sends(serde_json::to_value(&listed.reviews[0].anchor).unwrap());
        assert_eq!(anchor["position"]["x"], serde_json::json!(0));
        let mut moved = anchor.clone();
        moved["position"]["x"] = serde_json::json!(10.5);
        patch_review_record(
            path,
            "r1",
            &serde_json::json!({ "anchor": moved }),
            &serde_json::json!({ "anchor": anchor }),
            &allowed,
            false,
        )
        .unwrap();

        let expected = as_javascript_sends(serde_json::to_value(&listed.reviews[1]).unwrap());
        let left = remove_review_cas(path, "r2", &expected, &allowed).unwrap();
        assert_eq!(left.reviews.len(), 1);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reading_reviews_creates_no_lock_file_when_no_sidecar_exists() {
        let dir = scratch("review_read_no_lock");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let path = std::fs::canonicalize(&pdf).unwrap();
        assert!(read_snapshot(&path).unwrap().is_none());
        assert!(list_reviews(pdf.to_str().unwrap(), &allowed)
            .unwrap()
            .reviews
            .is_empty());
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [OsString::from("paper.pdf")]);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reviews_in_a_read_only_folder_can_still_be_read() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch("review_read_only_folder");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let store = r#"{"format":4,"revision":1,"nextId":2,"reviews":[{"id":"r1","file":"paper.pdf","kind":"pdf","at":{"page":1},"quote":"kept"}]}"#;
        let path = std::fs::canonicalize(&pdf).unwrap();
        // A store from before 0.19 in a folder that cannot be written.
        std::fs::write(legacy_review_sidecar(&pdf), store).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let read = read_snapshot(&path);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(read.unwrap().unwrap().reviews[0].quote, "kept");
        // A store in the hidden folder, which cannot be written either.
        std::fs::remove_file(legacy_review_sidecar(&pdf)).unwrap();
        let hidden = review_sidecar(&pdf).parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(review_sidecar(&pdf), store).unwrap();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o555)).unwrap();
        let read = read_snapshot(&path);
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(read.unwrap().unwrap().reviews[0].quote, "kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn format_three_records_without_file_or_kind_are_adopted() {
        let dir = scratch("review_format_three_adopt");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        std::fs::write(
            legacy_review_sidecar(&pdf),
            r#"{"format":3,"revision":1,"nextId":2,"reviews":[{"id":"r1","at":{"page":1},"quote":"minimal","comment":"fix"}]}"#,
        )
        .unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let listed = list_reviews(pdf.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(listed.reviews[0].file, "paper.pdf");
        assert_eq!(listed.reviews[0].kind, "pdf");
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_invalid_format_three_record_is_named_in_the_error() {
        let dir = scratch("review_format_three_invalid");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        std::fs::write(
            legacy_review_sidecar(&pdf),
            r#"{"format":3,"revision":1,"nextId":3,"reviews":[{"id":"r1","at":{"page":1},"quote":"ok"},{"id":"r2","at":{"page":1},"quote":"bad","status":"waiting"}]}"#,
        )
        .unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let error = list_reviews(pdf.to_str().unwrap(), &allowed).unwrap_err();
        assert!(error.starts_with("review r2: status must be"), "{error}");
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn deleted_review_ids_are_not_reused() {
        let mut store = empty_store();
        let mut first = pdf_review();
        first.id = "r1".into();
        let mut second = pdf_review();
        second.id = "r2".into();
        store.reviews.extend([first, second]);
        store.next_id = 3;
        store.reviews.remove(1);
        assert_eq!(next_review_id(&store).unwrap(), "r3");
    }

    #[test]
    fn legacy_format_migrates_losslessly_and_the_old_file_goes_after_the_first_write() {
        let dir = scratch("review_migration");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let old = legacy_review_sidecar(&pdf);
        let original = r#"{"format":2,"reviews":[{"id":"r8","file":"paper.pdf","kind":"pdf","at":{"page":3,"oldAt":true},"quote":"keep me","comment":"note","oldField":{"v":1}}],"oldStore":42}"#;
        std::fs::write(&old, original).unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let path = pdf.to_str().unwrap();
        let listed = list_reviews(path, &allowed).unwrap();
        assert_eq!(listed.reviews[0].action, "improve");
        assert_eq!(listed.reviews[0].status, "open");
        assert_eq!(
            serde_json::to_value(&listed.reviews[0]).unwrap()["oldField"]["v"],
            1
        );
        assert!(old.exists(), "reading changes nothing on disk");
        change_review_comment(path, "r8", "note", "updated", &allowed).unwrap();
        assert!(
            !old.exists(),
            "the old store goes once the new one is read back"
        );
        let migrated =
            parse_store(&std::fs::read_to_string(review_sidecar(&pdf)).unwrap()).unwrap();
        assert_eq!(migrated.format, 4);
        assert_eq!(migrated.reviews[0].extra["oldField"]["v"], 1);
        assert_eq!(migrated.extra["oldStore"], 42);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn comment_cas_rejects_stale_text_and_keeps_the_new_value() {
        let dir = scratch("review_comment_cas");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&md).unwrap()]);
        let path = md.to_str().unwrap();
        write_review(path, markdown_review(), &allowed).unwrap();
        patch_review_record(
            path,
            "r1",
            &serde_json::json!({"resolution":"source updated"}),
            &serde_json::json!({"resolution":""}),
            &allowed,
            false,
        )
        .unwrap();
        change_review_comment(path, "r1", "tighten this", "agent edit", &allowed).unwrap();
        let error =
            change_review_comment(path, "r1", "tighten this", "stale draft", &allowed).unwrap_err();
        assert!(error.starts_with("review conflict:"), "{error}");
        assert_eq!(
            list_reviews(path, &allowed).unwrap().reviews[0].comment,
            "agent edit"
        );
        assert_eq!(
            list_reviews(path, &allowed).unwrap().reviews[0].resolution,
            "source updated"
        );
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn patch_review_merges_independent_fields_and_rejects_stale_field() {
        let dir = scratch("review_patch_cas");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let path = pdf.to_str().unwrap();
        let initial = write_review(path, pdf_review(), &allowed).unwrap();
        assert_eq!(
            serde_json::to_value(&initial.reviews[0]).unwrap()["resolution"],
            ""
        );
        let changed = patch_review_record(
            path,
            "r1",
            &serde_json::json!({"resolution":"removed in chapter.tex"}),
            &serde_json::json!({"resolution":""}),
            &allowed,
            false,
        )
        .unwrap();
        assert_eq!(changed.reviews[0].comment, initial.reviews[0].comment);
        assert_eq!(changed.reviews[0].resolution, "removed in chapter.tex");
        let stale = patch_review_record(
            path,
            "r1",
            &serde_json::json!({"resolution":"stale"}),
            &serde_json::json!({"resolution":null}),
            &allowed,
            false,
        )
        .unwrap_err();
        assert!(stale.starts_with("review conflict:"), "{stale}");
        let build_required = patch_review_record(
            path,
            "r1",
            &serde_json::json!({"status":"done"}),
            &serde_json::json!({"status":"open"}),
            &allowed,
            false,
        )
        .unwrap_err();
        assert!(
            build_required.contains("successful build"),
            "{build_required}"
        );
        let applied = patch_review_record(
            path,
            "r1",
            &serde_json::json!({"status":"done","build":{"success":true,"command":"latexmk"}}),
            &serde_json::json!({"status":"open","build":null}),
            &allowed,
            false,
        )
        .unwrap();
        assert_eq!(applied.reviews[0].status, "done");
        assert_eq!(applied.reviews[0].build.as_ref().unwrap()["success"], true);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn patch_review_moves_at_and_validates_it_like_a_new_review() {
        let dir = scratch("review_patch_at");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&md).unwrap()]);
        let path = md.to_str().unwrap();
        let initial = write_review(path, markdown_review(), &allowed).unwrap();
        let old = serde_json::to_value(&initial.reviews[0]).unwrap()["at"].clone();
        let patch = |at: serde_json::Value, expected: serde_json::Value| {
            patch_review_record(
                path,
                "r1",
                &serde_json::json!({ "at": at }),
                &serde_json::json!({ "at": expected }),
                &allowed,
                false,
            )
        };
        for (bad, why) in [
            (
                serde_json::json!({"line": 9, "end": 4}),
                "at.end is before at.line",
            ),
            (
                serde_json::json!({"page": 2}),
                "markdown review needs at.line",
            ),
            (
                serde_json::json!({"line": 0}),
                "markdown review needs at.line",
            ),
            (
                serde_json::json!({"line": 2, "page": 1}),
                "must not have at.page",
            ),
        ] {
            let error = patch(bad, old.clone()).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        let stale = patch(
            serde_json::json!({"line": 3}),
            serde_json::json!({"line": 1}),
        )
        .unwrap_err();
        assert!(stale.starts_with("review conflict:"), "{stale}");
        let moved = patch(serde_json::json!({"line": 30, "end": 30}), old).unwrap();
        let at = serde_json::to_value(&moved.reviews[0]).unwrap()["at"].clone();
        assert_eq!(
            at,
            serde_json::json!({"line": 30}),
            "a one-line range keeps no end"
        );
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_appends_get_unique_monotonic_ids() {
        let dir = scratch("review_concurrent_append");
        let md = dir.join("collab.md");
        std::fs::write(&md, "# hi\n").unwrap();
        let path = md.to_str().unwrap().to_string();
        let allowed = admitted([std::fs::canonicalize(&md).unwrap()]);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = path.clone();
                let allowed = allowed.clone();
                std::thread::spawn(move || {
                    write_review(&path, markdown_review(), &allowed).unwrap()
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let listed = list_reviews(&path, &allowed).unwrap();
        let ids: HashSet<_> = listed
            .reviews
            .iter()
            .map(|review| review.id.as_str())
            .collect();
        assert_eq!(ids.len(), 8);
        let colors: HashSet<_> = listed.reviews.iter().map(|review| review.color).collect();
        assert_eq!(colors.len(), 8);
        assert_eq!(listed.next_id, 9);
        assert_eq!(listed.revision, 8);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn thirty_same_page_reviews_keep_stable_ids_and_balance_sixteen_colors() {
        let dir = scratch("review_many_colors");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let path = pdf.to_str().unwrap();
        let mut previous_colors = Vec::new();
        for count in 1..=30 {
            let listed = write_review(path, pdf_review(), &allowed).unwrap();
            assert_eq!(listed.reviews.len(), count);
            let ids: HashSet<_> = listed
                .reviews
                .iter()
                .map(|review| review.id.as_str())
                .collect();
            assert_eq!(ids.len(), count);
            assert!(listed
                .reviews
                .iter()
                .all(|review| (1..=16).contains(&review.color)));
            if count == 16 {
                previous_colors = listed.reviews.iter().map(|review| review.color).collect();
            } else if count > 16 {
                assert_eq!(
                    listed.reviews[..16]
                        .iter()
                        .map(|review| review.color)
                        .collect::<Vec<_>>(),
                    previous_colors
                );
            }
        }
        let final_store = list_reviews(path, &allowed).unwrap();
        let mut counts = [0; 17];
        for review in &final_store.reviews {
            counts[usize::from(review.color)] += 1;
        }
        assert!(counts[1..].iter().all(|count| (1..=2).contains(count)));
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pdf_review_metadata_uses_only_an_existing_matching_tex_entry() {
        let dir = scratch("review_tex_metadata");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let missing = list_reviews(pdf.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            missing.document.as_ref().unwrap().pdf.as_deref(),
            Some("paper.pdf")
        );
        assert_eq!(missing.document.as_ref().unwrap().tex, None);
        std::fs::write(dir.join("paper.tex"), "\\documentclass{article}").unwrap();
        let found = list_reviews(pdf.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            found.document.as_ref().unwrap().tex.as_deref(),
            Some("paper.tex")
        );
        let mut established = empty_store();
        established.document = Some(ReviewDocument {
            task: Some("preserved-task".into()),
            pdf: Some("paper.pdf".into()),
            project: Some("latex-project".into()),
            tex: Some("chapters/main.tex".into()),
            extra: serde_json::Map::new(),
        });
        save_store(&pdf, &mut established).unwrap();
        std::fs::remove_file(dir.join("paper.tex")).unwrap();
        let retained = list_reviews(pdf.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            retained.document.as_ref().unwrap().task.as_deref(),
            Some("preserved-task")
        );
        assert_eq!(
            retained.document.as_ref().unwrap().project.as_deref(),
            Some("latex-project")
        );
        assert_eq!(
            retained.document.as_ref().unwrap().tex.as_deref(),
            Some("chapters/main.tex")
        );
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_store_writes_no_backup_and_rejects_bad_replacements() {
        let dir = scratch("review_last_valid_backup");
        let doc = dir.join("paper.pdf");
        let sidecar = review_sidecar(&doc);
        let mut store = empty_store();
        let mut review = pdf_review();
        review.id = "r1".into();
        store.reviews.push(review);
        store.next_id = 2;
        save_store(&doc, &mut store).unwrap();
        save_store(&doc, &mut store).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(sidecar.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["paper.json"]);

        let current = std::fs::read(&sidecar).unwrap();
        store.reviews[0].status = "unsupported".into();
        assert!(save_store(&doc, &mut store).is_err());
        assert_eq!(std::fs::read(&sidecar).unwrap(), current);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn appended_pdf_captures_sha256_and_releases_its_file_handle() {
        use sha2::{Digest, Sha256};

        let dir = scratch("review_pdf_digest");
        let pdf = dir.join("paper.pdf");
        let bytes = b"%PDF-1.1\nsmall stable fixture\n%%EOF\n";
        std::fs::write(&pdf, bytes).unwrap();
        let expected = format!("sha256:{}", super::hex_lower(&Sha256::digest(bytes)));
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let stored = write_review(pdf.to_str().unwrap(), pdf_review(), &allowed).unwrap();
        assert_eq!(
            stored.reviews[0]
                .anchor
                .as_ref()
                .unwrap()
                .document_revision
                .as_deref(),
            Some(expected.as_str())
        );
        let renamed = dir.join("moved.pdf");
        std::fs::rename(&pdf, &renamed).unwrap();
        std::fs::remove_file(renamed).unwrap();
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_missing_colors_retain_the_six_color_id_cycle() {
        let dir = scratch("review_legacy_colors");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let sidecar = legacy_review_sidecar(&pdf);
        std::fs::write(
            &sidecar,
            r#"{"format":2,"reviews":[{"id":"r1","file":"paper.pdf","kind":"pdf","at":{"page":7},"quote":"one"},{"id":"r2","file":"paper.pdf","kind":"pdf","at":{"page":7},"quote":"two"},{"id":"r7","file":"paper.pdf","kind":"pdf","at":{"page":7},"quote":"seven"},{"id":"r4","file":"paper.pdf","kind":"pdf","at":{"page":7},"quote":"explicit","color":5}]}"#,
        )
        .unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let listed = list_reviews(pdf.to_str().unwrap(), &allowed).unwrap();
        let colors: Vec<_> = listed.reviews.iter().map(|review| review.color).collect();
        assert_eq!(colors, [1, 2, 1, 5]);
        let updated = write_review(pdf.to_str().unwrap(), pdf_review(), &allowed).unwrap();
        assert_eq!(
            updated.reviews[..4]
                .iter()
                .map(|review| review.color)
                .collect::<Vec<_>>(),
            colors
        );
        assert_eq!(updated.reviews[4].color, 8);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn atomic_rename_retry_only_retries_windows_sharing_errors() {
        use std::io;

        assert!(is_windows_replace_contention(
            &io::Error::from_raw_os_error(5)
        ));
        assert!(is_windows_replace_contention(
            &io::Error::from_raw_os_error(32)
        ));
        assert!(is_windows_replace_contention(
            &io::Error::from_raw_os_error(33)
        ));
        assert!(!is_windows_replace_contention(
            &io::Error::from_raw_os_error(2)
        ));

        let mut attempts = 0;
        rename_with_retry(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok(())
                }
            },
            is_windows_replace_contention,
        )
        .unwrap();
        assert_eq!(attempts, 3);

        let mut permanent_attempts = 0;
        assert!(rename_with_retry(
            || {
                permanent_attempts += 1;
                Err(io::Error::from_raw_os_error(2))
            },
            is_windows_replace_contention,
        )
        .is_err());
        assert_eq!(permanent_attempts, 1);
    }

    /// Make a file look an hour old: settle leaves a file written in the last
    /// two seconds alone, as it may be half written.
    fn age(path: &std::path::Path) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3_600))
            .unwrap();
    }

    /// Write a document the way an editor would, an hour ago.
    fn edit(path: &std::path::Path, text: &str) {
        std::fs::write(path, text).unwrap();
        age(path);
    }

    /// A key of a review as the store file holds it, or Null.
    fn field(store: &super::ReviewFile, id: &str, key: &str) -> serde_json::Value {
        let review = store.reviews.iter().find(|r| r.id == id).unwrap();
        serde_json::to_value(review).unwrap()[key].clone()
    }

    /// A Markdown document and its store, from text: (folder, document, allowed).
    fn markdown_tree(
        name: &str,
        source: &str,
        store: &str,
    ) -> (PathBuf, PathBuf, super::AllowedDocuments) {
        let dir = scratch(name);
        let md = dir.join("wake.md");
        std::fs::write(&md, source).unwrap();
        age(&md);
        if !store.is_empty() {
            std::fs::write(dir.join("wake_review.json"), store).unwrap();
        }
        let canonical = std::fs::canonicalize(&md).unwrap();
        let allowed = admitted([canonical.clone()]);
        (dir, canonical, allowed)
    }

    #[test]
    fn every_write_stamps_what_it_changed_and_brief_since_lists_only_that() {
        let (dir, md, allowed) = demo_tree();
        let doc = allowed.get(&md).unwrap().clone();
        let document = md.to_str().unwrap();
        // A store from before 0.17 has no stamps: everything counts as changed.
        let view = super::review_brief(&doc, Some(12)).unwrap();
        assert!(
            view.starts_with("# demo.md rev 12: 3 open (3 changed since rev 12)"),
            "{view}"
        );
        mark_review_done(&doc, "r3", "moved the sentence", None).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert!(
            store.reviews.iter().all(|r| r.rev == Some(13)),
            "the first write stamps every item"
        );
        patch_review_record(
            document,
            "r1",
            &serde_json::json!({ "color": 5 }),
            &serde_json::json!({ "$revision": 13 }),
            &allowed,
            false,
        )
        .unwrap();
        mark_review_done(&doc, "r2", "deleted the passage", None).unwrap();
        let mut extra = markdown_review();
        extra.file = "demo.md".into();
        write_review(document, extra, &allowed).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        let rev = |id: &str| store.reviews.iter().find(|r| r.id == id).unwrap().rev;
        assert_eq!(
            (rev("r1"), rev("r2"), rev("r3"), rev("r4")),
            (Some(14), Some(15), Some(13), Some(16))
        );
        let view = super::review_brief(&doc, Some(14)).unwrap();
        let lines: Vec<&str> = view.lines().collect();
        assert!(
            lines[0].starts_with("# demo.md rev 16: 2 open (1 changed since rev 14)"),
            "{view}"
        );
        assert_eq!(lines.len(), 2, "{view}");
        assert!(lines[1].starts_with("r4 L12-18 tighten this"), "{view}");
        // An older app rewrites the store without stamping: all are listed again.
        let sidecar = dir.join(".pdf-next/demo.json");
        let text = std::fs::read_to_string(&sidecar).unwrap();
        std::fs::write(&sidecar, text.replace("\"revision\":16", "\"revision\":17")).unwrap();
        let view = super::review_brief(&doc, Some(16)).unwrap();
        assert!(view.contains("(2 changed since rev 16)"), "{view}");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn next_prints_the_first_open_item_with_its_source_lines() {
        let (dir, md, allowed) = demo_tree();
        let doc = allowed.get(&md).unwrap().clone();
        let next = super::review_next(&doc).unwrap();
        assert_eq!(
            next,
            "# demo.md: 3 open. Edit the quoted text, then close it: pdf-next reviews done demo.md r3 \"<what you changed>\" (Ask the reader in your terminal, not through pdf-next)\n\
             r3 L7 move this before the table | \"the table below\"\n\
             7| See the table below for the cases.\n"
        );
        for id in ["r3", "r1"] {
            mark_review_done(&doc, id, "done", None).unwrap();
        }
        let next = super::review_next(&doc).unwrap();
        assert!(
            next.ends_with(
                "40| In the second case the slab burns from both faces at once, so the\n\
                 41| burning area stays flat until the two fronts meet near the middle\n\
                 42| of the web and the area then falls to zero within one cell.\n"
            ),
            "{next}"
        );
        mark_review_done(&doc, "r2", "deleted the clause", None).unwrap();
        assert_eq!(super::review_next(&doc).unwrap(), "# demo.md: nothing open");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn next_on_a_pdf_gives_the_page_and_a_longer_quote() {
        let dir = scratch("next_pdf");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let mut review = pdf_review();
        review.quote = "word ".repeat(40).trim().into();
        write_review(canonical.to_str().unwrap(), review, &allowed).unwrap();
        let next = super::review_next(allowed.get(&canonical).unwrap()).unwrap();
        let (header, item) = next.split_once('\n').unwrap();
        assert!(header.contains("--built \"<build command>\""), "{header}");
        assert!(
            item.starts_with("r1 p7 does the figure still match? | \"word word"),
            "{item}"
        );
        assert!(
            item.len() > 150,
            "a PDF item shows more of its quote: {item}"
        );
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_store_too_large_to_read_back_is_never_written() {
        let dir = scratch("review_store_limit");
        let doc = dir.join("paper.pdf");
        let sidecar = review_sidecar(&doc);
        let mut store = empty_store();
        let mut review = markdown_review();
        review.quote = "q".repeat(20_000);
        review.before = "b".repeat(20_000);
        for number in 1..=110 {
            store.reviews.push(Review {
                id: format!("r{number}"),
                ..review.clone()
            });
        }
        let error = save_store(&doc, &mut store).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        assert!(!sidecar.exists(), "nothing was written");
        store.reviews.truncate(50);
        save_store(&doc, &mut store).unwrap();
        let written = std::fs::read(&sidecar).unwrap();
        store.reviews.extend((51..=110).map(|number| Review {
            id: format!("r{number}"),
            ..review.clone()
        }));
        assert!(save_store(&doc, &mut store).is_err());
        assert_eq!(
            std::fs::read(&sidecar).unwrap(),
            written,
            "the store on disk stays readable"
        );
        parse_store(&String::from_utf8(written).unwrap()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_documented_sidecar_is_a_valid_store() {
        let store = parse_store(include_str!("../../docs/_review.json")).unwrap();
        for review in &store.reviews {
            super::validate_review(review).unwrap();
        }
        assert!(super::stamps_current(&store));
        let view = super::agent_view(&store, "paper.pdf");
        assert!(view.contains("\nr1 p7 "), "{view}");
        assert!(view.contains("\nr3 p9 "), "{view}");
        assert!(
            !view.contains("\nr2 "),
            "a done comment is not listed: {view}"
        );
    }

    #[test]
    fn before_is_checked_and_kept_and_empty_fields_are_left_out() {
        let mut review = markdown_review();
        review.before = "b".repeat(20_001);
        assert!(super::validate_review(&review).is_err());
        review.before = "The source lines.\n".into();
        review.rev = Some(4);
        review.id = "r1".into();
        let line = serde_json::to_string(&review).unwrap();
        assert!(line.contains(r#""before":"The source lines.\n""#), "{line}");
        let back: Review = serde_json::from_str(&line).unwrap();
        assert_eq!(back, review);
        let mut store = empty_store();
        store.revision = 3;
        store.reviews.push(review);
        let view = super::agent_view(&store, "collab.md");
        assert!(
            !view.contains("The source lines"),
            "before is never in the agent view: {view}"
        );
        let plain = serde_json::to_value(markdown_review()).unwrap();
        for key in ["question", "reply", "before", "rev"] {
            assert!(plain.get(key).is_none(), "{key} is left out when empty");
        }
        assert!(parse_store(r#"{"format":3,"reviews":[{"id":"r1","status":"waiting"}]}"#).is_ok());
    }

    #[test]
    fn add_files_a_review_with_context_from_the_source() {
        let (dir, md, allowed) = markdown_tree(
            "add_review",
            "# Wake\n\nThe wake grows here.\n\nLater the wake grows again.\n",
            "",
        );
        let document = md.to_str().unwrap();
        let mut review: Review = serde_json::from_value(serde_json::json!({
            "at": { "line": 5 },
            "quote": "the wake grows",
            "action": "request",
            "requests": ["ask:why", "scope:paragraph"],
        }))
        .unwrap();
        let (id, store) = super::add_review_record(document, review.clone(), &allowed).unwrap();
        assert_eq!(id, "r1");
        let added = &store.reviews[0];
        assert_eq!(
            (added.file.as_str(), added.kind.as_str()),
            ("wake.md", "markdown")
        );
        let anchor = added.anchor.as_ref().unwrap();
        assert_eq!(
            (anchor.prefix.as_deref(), anchor.suffix.as_deref()),
            (Some("wake the wake grows here. later"), Some("again.")),
            "the repeat nearest the line given"
        );
        assert!(anchor.document_revision.is_some());
        review.requests = vec!["ask:vibes".into()];
        assert!(super::add_review_record(document, review.clone(), &allowed).is_err());
        review.requests.clear();
        assert!(
            super::add_review_record(document, review, &allowed).is_err(),
            "a request review needs a request"
        );
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    const RELOCATE_BASE: &str = include_str!("../../tests/fixtures/relocate/base.md");

    /// Reviews on base.md, made as the app makes them, plus one applied.
    fn relocate_store() -> String {
        let text = super::review_locate::rendered(RELOCATE_BASE);
        let joined: String = text.chars.iter().collect();
        let review = |id: &str, quote: &str, status: &str| {
            let start =
                joined.chars().count() - joined[joined.find(quote).unwrap()..].chars().count();
            let end = start + quote.chars().count();
            let (prefix, suffix) = super::review_locate::context_at(&text.chars, start, end);
            let line = text.block_lines[start];
            let last = text.block_lines[end - 1];
            let mut at = serde_json::json!({ "line": line });
            if last > line {
                at["end"] = serde_json::json!(last);
            }
            serde_json::json!({
                "id": id, "at": at, "action": "polish", "status": status, "comment": "",
                "resolution": if status == "open" { "" } else { "done" }, "color": 1,
                "file": "wake.md", "kind": "markdown", "quote": quote,
                "anchor": { "prefix": prefix, "suffix": suffix, "documentRevision": "sha256:base" },
            })
        };
        serde_json::json!({
            "format": 3, "revision": 5, "nextId": 6,
            "reviews": [
                review("r1", "the wake becomes unstable", "open"),
                review("r2", "the flow is incompressible", "open"),
                review("r3", "measured with a hot wire placed downstream", "open"),
                review("r4", "the leading eigenvalue", "open"),
                review("r5", "the strouhal number", "applied"),
            ],
        })
        .to_string()
    }

    fn relocate_report(edit: &str) -> (Vec<(String, super::Relocated)>, super::ReviewFile) {
        let (dir, md, allowed) = markdown_tree("relocate", RELOCATE_BASE, &relocate_store());
        std::fs::write(&md, edit).unwrap();
        let result =
            super::relocate_reviews(md.to_str().unwrap(), Some(5), &allowed, false).unwrap();
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
        result
    }

    fn outcome(report: &[(String, super::Relocated)], id: &str) -> String {
        match &report.iter().find(|(seen, _)| seen == id).unwrap().1 {
            super::Relocated::Moved { from, to } => format!("moved {from} -> {to}"),
            super::Relocated::Unchanged => "unchanged".into(),
            super::Relocated::NotFound => "not found".into(),
        }
    }

    #[test]
    fn relocate_follows_lines_inserted_above() {
        let (report, store) =
            relocate_report(include_str!("../../tests/fixtures/relocate/inserted.md"));
        assert_eq!(outcome(&report, "r1"), "moved L3 -> L6");
        assert_eq!(outcome(&report, "r2"), "moved L6 -> L9");
        assert_eq!(outcome(&report, "r3"), "moved L9 -> L12");
        assert_eq!(outcome(&report, "r4"), "moved L12 -> L15");
        assert!(
            report.iter().all(|(id, _)| id != "r5"),
            "applied items are left alone"
        );
        let r5 = store.reviews.iter().find(|r| r.id == "r5").unwrap();
        assert_eq!(r5.at.line, Some(9));
        assert_eq!(store.revision, 6);
        let r2 = store.reviews.iter().find(|r| r.id == "r2").unwrap();
        assert_ne!(
            r2.anchor.as_ref().unwrap().document_revision.as_deref(),
            Some("sha256:base")
        );
    }

    #[test]
    fn relocate_keeps_a_quote_whose_neighbours_were_reworded() {
        let (report, store) =
            relocate_report(include_str!("../../tests/fixtures/relocate/reworded.md"));
        assert_eq!(
            outcome(&report, "r2"),
            "unchanged",
            "same lines; only the context moved"
        );
        let r2 = store.reviews.iter().find(|r| r.id == "r2").unwrap();
        assert_eq!(
            r2.anchor
                .as_ref()
                .unwrap()
                .prefix
                .as_deref()
                .map(|p| p.ends_with("we assume")),
            Some(true)
        );
        assert_eq!(outcome(&report, "r1"), "unchanged");
    }

    #[test]
    fn relocate_reports_a_deleted_paragraph_as_not_found() {
        let (report, _) = relocate_report(include_str!("../../tests/fixtures/relocate/deleted.md"));
        assert_eq!(outcome(&report, "r2"), "not found");
        assert_eq!(outcome(&report, "r3"), "moved L9 -> L6");
        assert_eq!(outcome(&report, "r4"), "moved L12 -> L9");
    }

    #[test]
    fn relocate_finds_a_quote_edited_inside() {
        let (report, store) = relocate_report(include_str!(
            "../../tests/fixtures/relocate/edited-quote.md"
        ));
        assert_eq!(
            outcome(&report, "r3"),
            "unchanged",
            "found on its line though its words changed"
        );
        // "the wake becomes unstable" is now "the wake turns unstable", and the
        // words before it changed too: only the fuzzy search finds it.
        let text = super::review_locate::rendered(include_str!(
            "../../tests/fixtures/relocate/edited-quote.md"
        ));
        let r1 = store.reviews.iter().find(|r| r.id == "r1").unwrap();
        let anchor = r1.anchor.as_ref().unwrap();
        assert_eq!(outcome(&report, "r1"), "unchanged");
        assert!(
            anchor
                .prefix
                .as_deref()
                .unwrap()
                .ends_with("beyond a critical value,"),
            "{anchor:?}"
        );
        assert_eq!(
            super::review_locate::resolve(
                &text.chars,
                "the wake becomes unstable",
                "past a critical value",
                "and sheds vortices."
            ),
            super::review_locate::Found::Unlocated,
            "the app's own rules lose it"
        );
        let r3 = store.reviews.iter().find(|r| r.id == "r3").unwrap();
        assert_eq!(
            r3.quote, "measured with a hot wire placed downstream",
            "the reader's quote is kept"
        );
    }

    #[test]
    fn relocate_checks_the_revision_and_writes_nothing_when_nothing_moved() {
        let (dir, md, allowed) = markdown_tree("relocate_cas", RELOCATE_BASE, &relocate_store());
        let document = md.to_str().unwrap();
        let stale = super::relocate_reviews(document, Some(4), &allowed, false).unwrap_err();
        assert!(stale.contains("conflict"), "{stale}");
        let (report, store) = super::relocate_reviews(document, None, &allowed, false).unwrap();
        assert!(
            report
                .iter()
                .all(|(_, outcome)| *outcome == super::Relocated::Unchanged),
            "{report:?}"
        );
        assert_eq!(store.revision, 5, "nothing moved, nothing written");
        std::fs::write(
            &md,
            include_str!("../../tests/fixtures/relocate/inserted.md"),
        )
        .unwrap();
        let (_, dry) = super::relocate_reviews(document, None, &allowed, true).unwrap();
        assert_eq!(dry.reviews[0].at.line, Some(6));
        let saved =
            parse_store(&std::fs::read_to_string(dir.join("wake_review.json")).unwrap()).unwrap();
        assert_eq!(
            (saved.revision, saved.reviews[0].at.line),
            (5, Some(3)),
            "a dry run writes nothing"
        );
        assert!(
            !dir.join(".pdf-next/wake.json").exists(),
            "and migrates nothing"
        );
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ── The inbox (0.19): format 4, the hidden store, the inbox file ─────────

    /// Close what the source no longer holds, on a copy of base.md edited to
    /// `edit`. Returns the document, the folder and the store after.
    fn settled(edited: &str) -> (PathBuf, PathBuf, super::ReviewFile) {
        let (dir, md, allowed) = markdown_tree("inbox_settle", RELOCATE_BASE, &relocate_store());
        let doc = allowed.get(&md).unwrap().clone();
        // The first settle migrates the store and sees every quote in place.
        assert!(super::settle_document(&doc).unwrap());
        edit(&md, edited);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        (dir, md, store)
    }

    /// base.md with its store migrated and every quote seen in place:
    /// (folder, document, allowed, admitted document).
    fn verified_tree(name: &str) -> (PathBuf, PathBuf, super::AllowedDocuments, super::ReviewPath) {
        let (dir, md, allowed) = markdown_tree(name, RELOCATE_BASE, &relocate_store());
        let doc = allowed.get(&md).unwrap().clone();
        super::settle_document(&doc).unwrap();
        (dir, md, allowed, doc)
    }

    fn status_of<'a>(store: &'a super::ReviewFile, id: &str) -> &'a str {
        &store.reviews.iter().find(|r| r.id == id).unwrap().status
    }

    #[test]
    fn inbox_migrates_format3_and_removes_old_files_after_write() {
        let (dir, md, allowed) = markdown_tree("inbox_migrate", RELOCATE_BASE, &relocate_store());
        for (name, text) in [
            ("wake_review.json.bak", "{}"),
            ("wake_review.json.pre-v3.bak", "{}"), // legacy backup
            ("wake_review.agent.txt", "# old view\n"),
            ("wake_review.done", "# nothing pending\n"),
            ("wake_review.json.lock", ""),
        ] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let doc = allowed.get(&md).unwrap().clone();
        assert!(super::settle_document(&doc).unwrap());
        let store = parse_store(&std::fs::read_to_string(dir.join(".pdf-next/wake.json")).unwrap())
            .unwrap();
        assert_eq!(store.format, 4);
        let ids: Vec<&str> = store.reviews.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["r1", "r2", "r3", "r4", "r5"], "none lost");
        assert_eq!(status_of(&store, "r5"), "done", "applied reads as done");
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [".pdf-next", "wake.md", "wake_review.txt"]);
        let inbox = std::fs::read_to_string(dir.join("wake_review.txt")).unwrap();
        assert_eq!(
            inbox.lines().count(),
            5,
            "header and four open items: {inbox}"
        );
        assert!(!super::settle_document(&doc).unwrap(), "nothing left to do");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inbox_failed_write_keeps_old_files() {
        let (dir, md, allowed) = markdown_tree("inbox_failed", RELOCATE_BASE, &relocate_store());
        std::fs::write(dir.join("wake_review.agent.txt"), "# old view\n").unwrap();
        // A file where the hidden folder should be: the new store cannot be written.
        std::fs::write(dir.join(".pdf-next"), "in the way").unwrap();
        let before: Vec<(String, Vec<u8>)> = ["wake_review.json", "wake_review.agent.txt"]
            .iter()
            .map(|name| (name.to_string(), std::fs::read(dir.join(name)).unwrap()))
            .collect();
        let doc = allowed.get(&md).unwrap().clone();
        let error = super::settle_document(&doc).unwrap_err();
        assert!(!error.is_empty());
        for (name, bytes) in before {
            assert_eq!(std::fs::read(dir.join(&name)).unwrap(), bytes, "{name}");
        }
        assert!(!dir.join("wake_review.txt").exists());
        // The old store is still what is read.
        assert_eq!(super::load_store(&doc).unwrap().reviews.len(), 5);
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_legacy_folder_file_stays_while_it_holds_another_document() {
        let dir = scratch("inbox_legacy_folder");
        let md = dir.join("wake.md");
        std::fs::write(&md, "The wake grows downstream.\n").unwrap();
        std::fs::write(
            dir.join(LEGACY_REVIEW_FILE),
            r#"{"format":2,"reviews":[{"file":"wake.md","kind":"markdown","at":{"line":1},"quote":"the wake grows"},{"file":"other.md","kind":"markdown","at":{"line":1},"quote":"other"}]}"#,
        )
        .unwrap();
        let allowed = admitted([std::fs::canonicalize(&md).unwrap()]);
        let doc = allowed
            .get(&std::fs::canonicalize(&md).unwrap())
            .unwrap()
            .clone();
        assert!(super::settle_document(&doc).unwrap());
        assert!(
            dir.join(LEGACY_REVIEW_FILE).exists(),
            "the other document's row is not lost"
        );
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(store.reviews.len(), 1);
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_question_folds_into_comment() {
        let raw = r#"{"format":3,"revision":3,"nextId":5,"reviews":[
            {"id":"r1","file":"a.md","kind":"markdown","at":{"line":1},"quote":"one","comment":"tighten","status":"question","question":"Which one?","reply":"This one."},
            {"id":"r2","file":"a.md","kind":"markdown","at":{"line":2},"quote":"two","status":"question","question":"Keep it?"},
            {"id":"r3","file":"a.md","kind":"markdown","at":{"line":3},"quote":"three","comment":"fix","status":"open","question":"Why?","reply":"Because."},
            {"id":"r4","file":"a.md","kind":"markdown","at":{"line":4},"quote":"four","comment":"fine"}]}"#;
        let store = parse_store(raw).unwrap();
        let comments: Vec<(&str, &str)> = store
            .reviews
            .iter()
            .map(|r| (r.status.as_str(), r.comment.as_str()))
            .collect();
        assert_eq!(
            comments,
            [
                ("open", "tighten | asked: Which one? | answer: This one."),
                ("open", "asked: Keep it?"),
                ("open", "fix | asked: Why? | answer: Because."),
                ("open", "fine"),
            ]
        );
        let written = super::store_json(&store).unwrap();
        assert!(!written.contains("\"question\""), "{written}");
        assert!(!written.contains("\"reply\""), "{written}");
        super::validate_review(&store.reviews[0]).unwrap();
    }

    #[test]
    fn inbox_long_folded_question_is_folded_whole() {
        let raw = format!(
            r#"{{"format":3,"reviews":[{{"id":"r1","file":"a.md","kind":"markdown","at":{{"line":1}},"quote":"one","status":"question","question":"{}","reply":"{}"}}]}}"#,
            "é".repeat(1_500),
            "ü".repeat(1_500)
        );
        let store = parse_store(&raw).unwrap();
        let comment = &store.reviews[0].comment;
        assert_eq!(
            comment,
            &format!(
                "asked: {} | answer: {}",
                "é".repeat(1_500),
                "ü".repeat(1_500)
            ),
            "nothing of the question or the answer is cut"
        );
        super::validate_review(&store.reviews[0]).unwrap();
        let dir = scratch("inbox_long_fold_saves");
        let doc = dir.join("a.md");
        std::fs::write(&doc, "one\n").unwrap();
        let mut store = store;
        store.reviews[0].file = "a.md".into();
        save_store(&doc, &mut store).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_applied_and_resolved_become_done() {
        let raw = r#"{"format":3,"revision":3,"nextId":4,"reviews":[
            {"id":"r1","file":"a.md","kind":"markdown","at":{"line":1},"quote":"one","status":"applied","resolution":"reworded"},
            {"id":"r2","file":"a.md","kind":"markdown","at":{"line":2},"quote":"two","status":"resolved","resolution":"kept"},
            {"id":"r3","file":"a.md","kind":"markdown","at":{"line":3},"quote":"three","status":"open"}]}"#;
        let store = parse_store(raw).unwrap();
        let seen: Vec<(&str, &str)> = store
            .reviews
            .iter()
            .map(|r| (r.status.as_str(), r.resolution.as_str()))
            .collect();
        assert_eq!(seen, [("done", "reworded"), ("done", "kept"), ("open", "")]);
        assert_eq!(store.format, 4);
        assert_eq!(super::REVIEW_STATUSES, ["open", "done"]);
        let mut review = store.reviews[0].clone();
        review.status = "applied".into();
        assert!(
            super::validate_review(&review).is_err(),
            "the old words are not written"
        );
    }

    #[test]
    fn inbox_relocate_unchanged_stays_open() {
        let (dir, md, allowed) = markdown_tree("inbox_unchanged", RELOCATE_BASE, &relocate_store());
        let doc = allowed.get(&md).unwrap().clone();
        assert!(super::settle_document(&doc).unwrap(), "the store moves");
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        for id in ["r1", "r2", "r3", "r4"] {
            assert_eq!(status_of(&store, id), "open", "{id}");
        }
        // Lines inserted above: the comments stay open and follow their text.
        edit(
            &md,
            include_str!("../../tests/fixtures/relocate/inserted.md"),
        );
        assert!(super::settle_document(&doc).unwrap());
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        for (id, line) in [("r1", 6), ("r2", 9), ("r3", 12), ("r4", 15)] {
            let review = store.reviews.iter().find(|r| r.id == id).unwrap();
            assert_eq!(
                (review.status.as_str(), review.at.line),
                ("open", Some(line)),
                "{id}"
            );
        }
        assert!(
            !super::settle_document(&doc).unwrap(),
            "the same text is not looked at again"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_comment_edit_settles_a_changed_quote_in_the_same_revision() {
        let (dir, md, allowed, doc) = verified_tree("inbox_edit_settle");
        let path = md.to_str().unwrap();
        let before = list_reviews(path, &allowed).unwrap();
        edit(
            &md,
            include_str!("../../tests/fixtures/relocate/edited-quote.md"),
        );
        assert!(change_review_comment(path, "r1", "stale", "lost", &allowed).is_err());
        assert_eq!(super::load_store(&doc).unwrap().revision, before.revision);
        let saved = change_review_comment(path, "r1", "", " updated ", &allowed).unwrap();
        assert_eq!(saved.revision, before.revision + 1);
        assert_eq!(status_of(&saved, "r1"), "done");
        assert_eq!(status_of(&saved, "r2"), "open");
        let stored = super::load_store(&doc).unwrap();
        assert_eq!(field(&stored, "r1", "comment"), "updated");
        assert_eq!(field(&stored, "r1", "resolution"), super::CLOSED_EDITED);
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_comment_edit_waits_for_a_finished_document() {
        let (dir, md, allowed, doc) = verified_tree("inbox_edit_quiet");
        let path = md.to_str().unwrap();
        let changed = include_str!("../../tests/fixtures/relocate/edited-quote.md");
        edit(&md, "   ");
        let empty = change_review_comment(path, "r1", "", "first", &allowed).unwrap();
        assert_eq!(status_of(&empty, "r1"), "open");
        std::fs::write(&md, changed).unwrap();
        assert!(super::written_recently(&doc));
        let recent = change_review_comment(path, "r1", "first", "second", &allowed).unwrap();
        assert_eq!(status_of(&recent, "r1"), "open");
        edit(&md, changed);
        super::settle_document(&doc).unwrap();
        let stored = super::load_store(&doc).unwrap();
        assert_eq!(status_of(&stored, "r1"), "done");
        assert_eq!(field(&stored, "r1", "comment"), "second");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_edited_quote_becomes_done() {
        let (dir, _md, store) = settled(include_str!(
            "../../tests/fixtures/relocate/edited-quote.md"
        ));
        for id in ["r1", "r3"] {
            let review = store.reviews.iter().find(|r| r.id == id).unwrap();
            assert_eq!(review.status, "done", "{id}");
            assert_eq!(review.resolution, super::CLOSED_EDITED);
        }
        for id in ["r2", "r4"] {
            assert_eq!(status_of(&store, id), "open", "{id}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_deleted_quote_becomes_done() {
        let (dir, _md, store) = settled(include_str!("../../tests/fixtures/relocate/deleted.md"));
        let r2 = store.reviews.iter().find(|r| r.id == "r2").unwrap();
        assert_eq!(
            (r2.status.as_str(), r2.resolution.as_str()),
            ("done", super::CLOSED_REMOVED)
        );
        for id in ["r1", "r3", "r4"] {
            assert_eq!(status_of(&store, id), "open", "{id}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_a_document_that_did_not_change_closes_nothing() {
        // A comment made on text the renderer cannot place is not closed by
        // a store that was written for this very document, nor by a later change.
        let source = "# Title\n\nA line with $x^2$ and a word.\n";
        let dir = scratch("inbox_same_document");
        let md = dir.join("wake.md");
        edit(&md, source);
        let canonical = std::fs::canonicalize(&md).unwrap();
        let allowed = admitted([canonical.clone()]);
        let mut review = markdown_review();
        review.file = "wake.md".into();
        review.quote = "text that is not in the document".into();
        review.at.line = Some(3);
        review.at.end = None;
        write_review(canonical.to_str().unwrap(), review, &allowed).unwrap();
        let doc = allowed.get(&canonical).unwrap().clone();
        let revision = list_reviews(canonical.to_str().unwrap(), &allowed)
            .unwrap()
            .revision;
        // It may mark the record unverifiable, which no reader would see.
        super::settle_document(&doc).unwrap();
        let store = list_reviews(canonical.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            (store.revision, store.reviews[0].status.as_str()),
            (revision, "open")
        );
        edit(&md, &format!("{source}More.\n"));
        super::settle_document(&doc).unwrap();
        let store = list_reviews(canonical.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            store.reviews[0].status, "open",
            "a quote that was never seen in place is not closed"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_a_quote_too_short_to_search_for_stays_open() {
        let (dir, md, allowed) = markdown_tree("inbox_short", "Word.\n\nMore words.\n", "");
        let mut review = markdown_review();
        review.file = "wake.md".into();
        review.quote = "x".into();
        review.at.line = Some(1);
        review.at.end = None;
        write_review(md.to_str().unwrap(), review, &allowed).unwrap();
        edit(&md, "Other.\n");
        let doc = allowed.get(&md).unwrap().clone();
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(store.reviews[0].status, "open");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_no_backup_files() {
        let dir = scratch("inbox_no_backup");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let allowed = admitted([std::fs::canonicalize(&pdf).unwrap()]);
        let path = pdf.to_str().unwrap();
        write_review(path, pdf_review(), &allowed).unwrap();
        change_review_comment(
            path,
            "r1",
            "does the figure still match?",
            "edited",
            &allowed,
        )
        .unwrap();
        let doc = allowed
            .get(&std::fs::canonicalize(&pdf).unwrap())
            .unwrap()
            .clone();
        mark_review_done(&doc, "r1", "fixed", Some("latexmk -pdf paper.tex")).unwrap();
        let mut top: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        top.sort();
        assert_eq!(top, [".pdf-next", "paper.pdf", "paper_review.txt"]);
        let mut hidden: Vec<_> = std::fs::read_dir(dir.join(".pdf-next"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        hidden.sort();
        assert_eq!(hidden, ["paper.json", "paper.json.lock"]);
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_done_file_is_not_read() {
        let (dir, md, allowed) = demo_tree();
        std::fs::write(dir.join("demo_review.done"), "r1 closed by an old line\n").unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert!(store.reviews.iter().all(|r| r.status == "open"));
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_file_lists_only_open() {
        let (dir, md, allowed) = demo_tree();
        let doc = allowed.get(&md).unwrap().clone();
        mark_review_done(&doc, "r3", "moved it", None).unwrap();
        let file = std::fs::read_to_string(dir.join("demo_review.txt")).unwrap();
        let lines: Vec<&str> = file.lines().collect();
        assert_eq!(lines.len(), 3, "{file}");
        assert!(
            lines[0].starts_with("# demo.md rev 13: 2 open. Read the open items, edit demo.md"),
            "{file}"
        );
        assert!(
            lines[0].contains("Ask the reader in your terminal"),
            "{file}"
        );
        assert!(
            lines[1].starts_with("r1 L12 say this is an ideal value"),
            "{file}"
        );
        assert!(lines[2].starts_with("r2 L40-42 delete"), "{file}");
        for id in ["r1", "r2"] {
            mark_review_done(&doc, id, "done", None).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(dir.join("demo_review.txt")).unwrap(),
            "# demo.md rev 15: nothing open\n"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_format4_documented_contract_parses() {
        let text = include_str!("../../docs/_review.json");
        let store = parse_store(text).unwrap();
        assert_eq!(store.format, 4);
        assert!(!store.reviews.is_empty());
        for review in &store.reviews {
            super::validate_review(review).unwrap();
            assert!(["open", "done"].contains(&review.status.as_str()));
        }
        assert!(store.reviews.iter().any(|r| r.status == "open"));
        assert!(store.reviews.iter().any(|r| r.status == "done"));
        let raw: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(raw["format"], 4);
        assert!(!text.contains("\"question\":") && !text.contains("\"reply\":"));
    }

    #[test]
    fn inbox_pdf_comment_stays_open_until_built() {
        let dir = scratch("inbox_pdf_open");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let path = canonical.to_str().unwrap();
        write_review(path, pdf_review(), &allowed).unwrap();
        let doc = allowed.get(&canonical).unwrap().clone();
        // A change to the PDF settles nothing: a build proves a PDF comment.
        std::fs::write(&pdf, b"%PDF-1.1\nchanged\n%%EOF\n").unwrap();
        assert!(!super::settle_document(&doc).unwrap());
        let view = std::fs::read_to_string(dir.join("paper_review.txt")).unwrap();
        assert!(view.contains("--built \"<build command>\""), "{view}");
        assert!(view.contains("\nr1 p7 "), "{view}");
        let by_patch = patch_review_record(
            path,
            "r1",
            &serde_json::json!({"status":"done"}),
            &serde_json::json!({"status":"open"}),
            &allowed,
            false,
        )
        .unwrap_err();
        assert!(by_patch.contains("successful build"), "{by_patch}");
        assert!(mark_review_done(&doc, "r1", "fixed", None).is_err());
        assert_eq!(
            list_reviews(path, &allowed).unwrap().reviews[0].status,
            "open"
        );
        let store = mark_review_done(&doc, "r1", "fixed", Some("latexmk -pdf paper.tex")).unwrap();
        assert_eq!(store.reviews[0].status, "done");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An agent that has only the inbox text and the Markdown file: it reads
    /// each item's quote, rewrites those words in the file, and nothing else.
    #[test]
    fn inbox_scripted_agent_ends_with_all_done() {
        let dir = scratch("inbox_scripted_agent");
        let md = dir.join("wake.md");
        edit(&md, RELOCATE_BASE);
        let canonical = std::fs::canonicalize(&md).unwrap();
        let allowed = admitted([canonical.clone()]);
        let document = canonical.to_str().unwrap();
        let quotes = [
            ("the wake becomes unstable", 4),
            ("the flow is incompressible", 6),
            ("a hot wire placed downstream", 9),
            ("the Strouhal number", 10),
            ("The leading eigenvalue", 13),
        ];
        for (quote, line) in quotes {
            let review = serde_json::from_value(serde_json::json!({
                "at": { "line": line }, "quote": quote, "comment": "reword this",
                "file": "", "kind": "",
            }))
            .unwrap();
            super::add_review_record(document, review, &allowed).unwrap();
        }
        let doc = allowed.get(&canonical).unwrap().clone();
        let inbox = dir.join("wake_review.txt");
        let mut open = 5;
        loop {
            // settle runs as the app or any CLI command would run it
            super::settle_document(&doc).unwrap();
            let text = std::fs::read_to_string(&inbox).unwrap();
            let items: Vec<&str> = text.lines().skip(1).collect();
            assert!(items.len() <= open, "an item came back: {text}");
            open = items.len();
            let Some(item) = items.first() else {
                break;
            };
            // `r3 L9 reword this | "a hot wire placed downstream"`
            let quote = item.split_once(" | \"").unwrap().1.trim_end_matches('"');
            let source = std::fs::read_to_string(&md).unwrap();
            assert!(source.contains(quote), "the quote is in the file: {quote}");
            let mut words: Vec<&str> = quote.split(' ').collect();
            let last = words.len() - 1;
            words[last] = "reworded";
            edit(&md, &source.replace(quote, &words.join(" ")));
        }
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(store.reviews.len(), 5, "none lost");
        assert!(
            store.reviews.iter().all(|r| r.status == "done"),
            "{store:?}"
        );
        assert_eq!(
            std::fs::read_to_string(&inbox).unwrap().lines().count(),
            1,
            "one line: nothing open"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // ── Round 2: a comment is never closed or lost by mistake ────────────────

    const DELETED: &str = include_str!("../../tests/fixtures/relocate/deleted.md");

    #[test]
    fn inbox_empty_source_closes_nothing() {
        let (dir, md, allowed, doc) = verified_tree("inbox_empty_source");
        edit(&md, "");
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        for id in ["r1", "r2", "r3", "r4"] {
            assert_eq!(status_of(&store, id), "open", "{id}");
        }
        edit(&md, "  \n\n");
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert!(store
            .reviews
            .iter()
            .filter(|r| r.id != "r5")
            .all(|r| r.status == "open"));
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_recent_write_defers_settle() {
        let (dir, md, allowed, doc) = verified_tree("inbox_recent_write");
        // Written just now: it may be half written, so nothing is closed.
        std::fs::write(&md, DELETED).unwrap();
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r2"),
            "open",
            "a file written a moment ago"
        );
        age(&md);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r2"),
            "done",
            "the same file, once it is quiet"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_auto_closed_comment_reopens_when_quote_returns() {
        let (dir, md, allowed, doc) = verified_tree("inbox_reopens");
        edit(&md, DELETED);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(status_of(&store, "r2"), "done");
        assert_eq!(field(&store, "r2", "closedBy"), "pdf-next");
        assert!(field(&store, "r2", "resolution")
            .as_str()
            .unwrap()
            .contains("removed"));
        // The text is back (a branch switch, an undo): the comment is open again.
        edit(&md, RELOCATE_BASE);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(status_of(&store, "r2"), "open");
        assert!(field(&store, "r2", "closedBy").is_null());
        assert_eq!(field(&store, "r2", "resolution"), "");
        // A comment closed with `done` is never reopened.
        mark_review_done(&doc, "r1", "reworded it", None).unwrap();
        edit(&md, &format!("{RELOCATE_BASE}\nAn added line.\n"));
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done");
        assert!(field(&store, "r1", "closedBy").is_null());
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_user_reopen_holds_until_quote_changes() {
        let (dir, md, allowed, doc) = verified_tree("inbox_user_reopen");
        let document = md.to_str().unwrap();
        edit(&md, DELETED);
        super::settle_document(&doc).unwrap();
        let reopen = || {
            patch_review_record(
                document,
                "r2",
                &serde_json::json!({ "status": "open" }),
                &serde_json::json!({ "status": "done" }),
                &allowed,
                false,
            )
        };
        reopen().unwrap();
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r2"),
            "open",
            "same text: the reopen holds"
        );
        // The next edit elsewhere does not close it again.
        edit(&md, &format!("{DELETED}\nAn added line.\n"));
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r2"),
            "open",
            "an unrelated edit does not undo the reopen"
        );
        // The quote comes back and is seen; removing it again then closes it.
        edit(&md, RELOCATE_BASE);
        super::settle_document(&doc).unwrap();
        edit(&md, DELETED);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r2"), "done");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_unverifiable_quote_never_auto_closes() {
        // Raw HTML has no text in the renderer: its quote is never found.
        let source =
            "<div>raw html with a quotable sentence</div>\n\nA plain paragraph follows here.\n";
        let (dir, md, allowed) = markdown_tree("inbox_unverifiable", source, "");
        let mut review = markdown_review();
        review.file = "wake.md".into();
        review.quote = "a quotable sentence".into();
        review.at.line = Some(1);
        review.at.end = None;
        write_review(md.to_str().unwrap(), review, &allowed).unwrap();
        let doc = allowed.get(&md).unwrap().clone();
        for text in [
            "A plain paragraph follows here.\n",
            "A plain paragraph follows here, changed.\n\nMore.\n",
        ] {
            edit(&md, text);
            super::settle_document(&doc).unwrap();
            let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
            assert_eq!(status_of(&store, "r1"), "open", "{text}");
        }
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(field(&store, "r1", "unverifiable"), true);
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_migrated_record_is_not_closed_at_migration() {
        // The store is from 0.18 and the text under r2 is already gone: the
        // renderer never saw the quote in place, so nothing is closed.
        let (dir, md, allowed) = markdown_tree("inbox_migrated_open", DELETED, &relocate_store());
        let doc = allowed.get(&md).unwrap().clone();
        assert!(super::settle_document(&doc).unwrap(), "the store moves");
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(store.reviews.len(), 5);
        assert_eq!(status_of(&store, "r2"), "open");
        assert_eq!(field(&store, "r2", "unverifiable"), true);
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_short_unique_quote_stays_open() {
        let before = "# Results\n\nAlpha beta gamma delta epsilon zeta.\n\nEta theta iota kappa lambda mu.\n";
        let after = "# Results\n\nSomething else was written here instead.\n\nAnd the next paragraph is new too.\n";
        let (dir, md, allowed) = markdown_tree("inbox_short_unique", before, "");
        let document = md.to_str().unwrap();
        let review = serde_json::from_value(serde_json::json!({
            "at": { "line": 1 }, "quote": "Results", "comment": "name the case",
            "file": "", "kind": "",
        }))
        .unwrap();
        super::add_review_record(document, review, &allowed).unwrap();
        let doc = allowed.get(&md).unwrap().clone();
        edit(&md, after);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r1"),
            "open",
            "the heading is still there"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_legacy_rows_without_file_are_adopted() {
        let dir = scratch("inbox_legacy_no_file");
        let md = dir.join("wake.md");
        edit(&md, "The wake grows downstream.\n");
        std::fs::write(
            dir.join(LEGACY_REVIEW_FILE),
            r#"{"format":2,"reviews":[{"file":"wake.md","kind":"markdown","at":{"line":1},"quote":"the wake grows"},{"kind":"markdown","at":{"line":1},"quote":"a row nobody can place"}]}"#,
        )
        .unwrap();
        let canonical = std::fs::canonicalize(&md).unwrap();
        let allowed = admitted([canonical.clone()]);
        let doc = allowed.get(&canonical).unwrap().clone();
        assert!(super::settle_document(&doc).unwrap());
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            store.reviews.len(),
            2,
            "a row without a file name is this document's"
        );
        assert!(
            store.reviews.iter().all(|review| review.file == "wake.md"),
            "every adopted row names this document"
        );
        assert!(
            !dir.join(LEGACY_REVIEW_FILE).exists(),
            "the folder file goes once its rows are this document's"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_comment_saved_with_a_stale_digest_still_closes() {
        // The panel showed an older version of the file when the reader made
        // the comment: its anchor digest is not the one on disk, but its words
        // are. It is seen in place, so an edit closes it.
        let source =
            "# Wake\n\nThe wake becomes unstable above a critical value.\n\nA closing line.\n";
        let (dir, md, allowed) = markdown_tree("inbox_stale_digest", source, "");
        let mut review = markdown_review();
        review.file = "wake.md".into();
        review.quote = "the wake becomes unstable".into();
        review.at.line = Some(3);
        review.at.end = None;
        review.anchor = Some(ReviewAnchor {
            document_revision: Some("sha256:the-panel-showed-an-older-version".into()),
            ..ReviewAnchor::default()
        });
        write_review(md.to_str().unwrap(), review, &allowed).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert!(
            field(&store, "r1", "verifiedDigest").is_string(),
            "a quote in the file is verified even from an old digest"
        );
        let doc = allowed.get(&md).unwrap().clone();
        edit(
            &md,
            &source.replace("The wake becomes unstable", "The wake grows"),
        );
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done", "the edit closes it");
        assert_eq!(field(&store, "r1", "closedBy"), "pdf-next");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_relocating_a_just_edited_quote_does_not_hold_it_open() {
        // A script runs `reviews relocate` within the 2 s quiet period. An
        // edited quote is recorded where it follows but not placed on this
        // text, so the next settle still closes it.
        let (dir, md, allowed, doc) = verified_tree("inbox_relocate_edit");
        edit(
            &md,
            include_str!("../../tests/fixtures/relocate/edited-quote.md"),
        );
        super::relocate_reviews(md.to_str().unwrap(), None, &allowed, false).unwrap();
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done");
        assert_eq!(field(&store, "r1", "resolution"), super::CLOSED_EDITED);
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_reopening_a_comment_the_reader_closed_keeps_its_quote() {
        let (dir, md, allowed, doc) = verified_tree("inbox_reopen_reader_closed");
        let document = md.to_str().unwrap();
        let done = serde_json::json!({ "status": "done" });
        let open = serde_json::json!({ "status": "open" });
        patch_review_record(document, "r1", &done, &open, &allowed, false).unwrap();
        let before = list_reviews(document, &allowed).unwrap();
        edit(
            &md,
            include_str!("../../tests/fixtures/relocate/edited-quote.md"),
        );
        patch_review_record(document, "r1", &open, &done, &allowed, false).unwrap();
        let after = list_reviews(document, &allowed).unwrap();
        assert_eq!(field(&after, "r1", "quote"), field(&before, "r1", "quote"));
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_a_reopened_edited_quote_closes_on_its_next_fix() {
        // r1 is auto-closed on an edited quote; the reader reopens it on the
        // text that replaced the quote; the agent's second fix then closes it,
        // while an edit elsewhere leaves it open.
        let (dir, md, allowed, doc) = verified_tree("inbox_reopen_second_fix");
        let document = md.to_str().unwrap();
        edit(
            &md,
            include_str!("../../tests/fixtures/relocate/edited-quote.md"),
        );
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done");
        patch_review_record(
            document,
            "r1",
            &serde_json::json!({ "status": "open" }),
            &serde_json::json!({ "status": "done" }),
            &allowed,
            false,
        )
        .unwrap();
        // An edit elsewhere leaves the reopened comment alone: its quote,
        // re-read from the text that replaced the original, is still there.
        edit(
            &md,
            &format!(
                "{}\nA closing line about nothing.\n",
                include_str!("../../tests/fixtures/relocate/edited-quote.md")
            ),
        );
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r1"),
            "open",
            "an edit elsewhere does not close it"
        );
        // The agent's second fix edits the replacement text once more.
        edit(
            &md,
            &include_str!("../../tests/fixtures/relocate/edited-quote.md")
                .replace("the wake turns unstable", "the wake grows unstable"),
        );
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done", "the second fix closes it");
        assert_eq!(field(&store, "r1", "closedBy"), "pdf-next");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_pending_done_is_applied_not_dropped() {
        let (dir, md, allowed) =
            markdown_tree("inbox_pending_done", RELOCATE_BASE, &relocate_store());
        std::fs::write(
            dir.join("wake_review.done"),
            "# agent\nr1 reworded the claim\n",
        )
        .unwrap();
        let doc = allowed.get(&md).unwrap().clone();
        assert!(super::settle_document(&doc).unwrap());
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done");
        assert_eq!(field(&store, "r1", "resolution"), "reworded the claim");
        assert!(
            !dir.join("wake_review.done").exists(),
            "applied, then removed"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();

        // A line that cannot be applied leaves the file where it is.
        let (dir, md, allowed) =
            markdown_tree("inbox_pending_done_left", RELOCATE_BASE, &relocate_store());
        std::fs::write(
            dir.join("wake_review.done"),
            "r1 reworded it\nr2 ? which one?\nr99 gone\n",
        )
        .unwrap();
        let doc = allowed.get(&md).unwrap().clone();
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done");
        assert_eq!(status_of(&store, "r2"), "open");
        assert!(
            dir.join("wake_review.done").exists(),
            "{:?}",
            std::fs::read_dir(&dir).unwrap().count()
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_foreign_review_txt_is_not_overwritten() {
        let dir = scratch("inbox_foreign_txt");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        std::fs::write(dir.join("paper_review.txt"), "my own notes on the paper\n").unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let path = canonical.to_str().unwrap();
        let store = write_review(path, pdf_review(), &allowed).unwrap();
        assert_eq!(store.reviews.len(), 1, "the store is saved");
        assert_eq!(
            std::fs::read_to_string(dir.join("paper_review.txt")).unwrap(),
            "my own notes on the paper\n"
        );
        let doc = allowed.get(&canonical).unwrap().clone();
        let error = super::write_inbox(&doc, &store).unwrap_err();
        assert!(
            error.contains("paper_review.txt") && error.contains("move"),
            "{error}"
        );
        // Its own file is written again.
        std::fs::remove_file(dir.join("paper_review.txt")).unwrap();
        super::write_inbox(&doc, &store).unwrap();
        super::write_inbox(&doc, &store).unwrap();
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_pdf_done_needs_build_on_restore() {
        let dir = scratch("inbox_pdf_restore");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let path = canonical.to_str().unwrap();
        let mut done = pdf_review();
        done.status = "done".into();
        assert!(
            write_review(path, done.clone(), &allowed).is_err(),
            "no build, no done on append"
        );
        write_review(path, pdf_review(), &allowed).unwrap();
        let mut record = list_reviews(path, &allowed).unwrap().reviews[0].clone();
        remove_review(path, "r1", &allowed).unwrap();
        record.status = "done".into();
        let error = restore_review_record(path, record.clone(), None, &allowed).unwrap_err();
        assert!(error.contains("successful build"), "{error}");
        record.build = Some(serde_json::json!({ "success": true, "command": "latexmk" }));
        restore_review_record(path, record, None, &allowed).unwrap();
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_header_names_the_done_command() {
        let (dir, md, allowed) = demo_tree();
        let doc = allowed.get(&md).unwrap().clone();
        let view = super::review_brief(&doc, None).unwrap();
        let header = view.lines().next().unwrap();
        assert!(
            header.contains("pdf-next reviews done demo.md <id>"),
            "an item that keeps its words is closed with done: {header}"
        );
        assert!(
            header.contains("bold") && header.contains("stays open"),
            "{header}"
        );
        let next = super::review_next(&doc).unwrap();
        assert!(
            next.lines()
                .next()
                .unwrap()
                .contains("pdf-next reviews done demo.md r3"),
            "{next}"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_inbox_write_failure_keeps_the_save() {
        let dir = scratch("inbox_write_failure");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        // A directory where the inbox file should be.
        std::fs::create_dir(dir.join("paper_review.txt")).unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let path = canonical.to_str().unwrap();
        let saved = write_review(path, pdf_review(), &allowed).expect("the comment is saved");
        assert_eq!(saved.reviews.len(), 1);
        assert_eq!(list_reviews(path, &allowed).unwrap().reviews.len(), 1);
        // A retry would have filed it twice.
        assert_eq!(
            write_review(path, pdf_review(), &allowed)
                .unwrap()
                .reviews
                .len(),
            2
        );
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_settle_does_not_bump_revision_for_digest_only() {
        let (dir, md, allowed, doc) = verified_tree("inbox_quiet_stamps");
        let document = md.to_str().unwrap();
        let revision = list_reviews(document, &allowed).unwrap().revision;
        // A paragraph added at the end: every quote is where it was.
        edit(
            &md,
            &format!("{RELOCATE_BASE}\nA closing line about nothing.\n"),
        );
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(store.revision, revision, "only digests were stamped");
        // The agent's compare-and-swap still works after the edit.
        patch_review_record(
            document,
            "r1",
            &serde_json::json!({ "color": 5 }),
            &serde_json::json!({ "$revision": revision }),
            &allowed,
            false,
        )
        .unwrap();
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_no_files_for_a_document_without_comments() {
        let dir = scratch("inbox_no_comments");
        let md = dir.join("wake.md");
        edit(&md, "Nothing is reviewed here.\n");
        // The folder's old shared file holds only another document's row.
        std::fs::write(
            dir.join(LEGACY_REVIEW_FILE),
            r#"{"format":2,"reviews":[{"file":"other.md","kind":"markdown","at":{"line":1},"quote":"other"}]}"#,
        )
        .unwrap();
        let names = |dir: &PathBuf| {
            let mut names: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let before = names(&dir);
        let watched = Watched::default();
        adopt(&watched, md.clone(), true).unwrap();
        let allowed = super::allowed_set(&watched).unwrap();
        let canonical = std::fs::canonicalize(&md).unwrap();
        let doc = allowed.get(&canonical).unwrap().clone();
        assert!(!super::settle_document(&doc).unwrap());
        assert!(list_reviews(canonical.to_str().unwrap(), &allowed)
            .unwrap()
            .reviews
            .is_empty());
        assert_eq!(names(&dir), before, "no folder, lock or inbox file");
        drop((doc, allowed, watched));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_quote_patch_resets_verification() {
        let (dir, md, allowed, doc) = verified_tree("inbox_quote_patch");
        let document = md.to_str().unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert!(
            !field(&store, "r1", "verifiedDigest").is_null(),
            "seen in place first"
        );
        let old = field(&store, "r1", "quote");
        // Reattach: the reader pins the comment to other text.
        patch_review_record(
            document,
            "r1",
            &serde_json::json!({ "quote": "a sentence the page never shows" }),
            &serde_json::json!({ "quote": old }),
            &allowed,
            false,
        )
        .unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert!(
            field(&store, "r1", "verifiedDigest").is_null(),
            "the old verification says nothing about the new quote"
        );
        edit(&md, DELETED);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "open");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_quote_inside_raw_html_stays_open() {
        let (dir, md, allowed, doc) = verified_tree("inbox_raw_html");
        let document = md.to_str().unwrap();
        // The last paragraph goes into a raw HTML block: the renderer shows
        // no text there, but the words are still on the page.
        let wrapped = RELOCATE_BASE.replace(
            "A global mode analysis then gives the growth rate of each perturbation.\nThe leading eigenvalue crosses the axis at the critical Reynolds number.",
            "<div>A global mode analysis then gives the growth rate of each perturbation.\nThe <em>leading</em> eigenvalue crosses the axis at the critical Reynolds number.</div>",
        );
        assert_ne!(wrapped, RELOCATE_BASE);
        edit(&md, &wrapped);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r4"), "open", "the words are still there");
        assert!(
            field(&store, "r4", "unverifiable").is_null()
                || field(&store, "r4", "unverifiable") == serde_json::json!(false),
            "and it is not marked unverifiable"
        );
        // Removed for real, it closes.
        let removed = RELOCATE_BASE.replace(
            "A global mode analysis then gives the growth rate of each perturbation.\nThe leading eigenvalue crosses the axis at the critical Reynolds number.\n",
            "",
        );
        edit(&md, &removed);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r4"), "done");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_quote_left_only_in_alt_text_closes() {
        let (dir, md, allowed, doc) = verified_tree("inbox_alt_text");
        let document = md.to_str().unwrap();
        // The paragraph becomes an image: its words are the alt text, which the
        // page does not show. They are not raw HTML, so the comment is not held open.
        let image = RELOCATE_BASE.replace(
            "A global mode analysis then gives the growth rate of each perturbation.\nThe leading eigenvalue crosses the axis at the critical Reynolds number.",
            "![A global mode analysis then gives the growth rate of each perturbation. The leading eigenvalue crosses the axis at the critical Reynolds number.](figure.png)",
        );
        assert_ne!(image, RELOCATE_BASE);
        edit(&md, &image);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r4"),
            "done",
            "the words are not on the page"
        );
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_future_mtime_does_not_block_settle() {
        let (dir, md, allowed, doc) = verified_tree("inbox_future_mtime");
        std::fs::write(&md, DELETED).unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(&md).unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3_600))
            .unwrap();
        super::settle_document(&doc).unwrap();
        let store = list_reviews(md.to_str().unwrap(), &allowed).unwrap();
        assert_eq!(
            status_of(&store, "r2"),
            "done",
            "a time in the future is not a write in progress"
        );
        // A time a moment ahead is still a write in progress.
        std::fs::write(&md, RELOCATE_BASE).unwrap();
        file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(1))
            .unwrap();
        assert!(super::written_recently(&doc));
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_header_check_accepts_names_with_rev() {
        for name in [
            "notes.md",
            "draft rev 2.md",
            "a rev 2 b rev 12.md",
            "rev 3: final rev.md",
        ] {
            let header = super::inbox_header_start(name, 7, 1);
            assert!(super::is_inbox_header(&header), "{header}");
        }
        assert!(!super::is_inbox_header("# my notes rev two"));
        assert!(!super::is_inbox_header("my own notes"));
        // Its own file is written again, whatever the document is called.
        let dir = scratch("inbox_rev_name");
        let pdf = dir.join("draft rev 2.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let path = canonical.to_str().unwrap();
        let mut review = pdf_review();
        review.file = "draft rev 2.pdf".into();
        write_review(path, review.clone(), &allowed).unwrap();
        let second = write_review(path, review, &allowed).unwrap();
        assert!(second.inbox_warning.is_none(), "{:?}", second.inbox_warning);
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_foreign_inbox_warning_is_returned() {
        let dir = scratch("inbox_warning");
        let pdf = dir.join("paper.pdf");
        std::fs::write(&pdf, b"%PDF-1.1\n%%EOF\n").unwrap();
        std::fs::write(dir.join("paper_review.txt"), "my own notes\n").unwrap();
        let canonical = std::fs::canonicalize(&pdf).unwrap();
        let allowed = admitted([canonical.clone()]);
        let path = canonical.to_str().unwrap();
        let saved = write_review(path, pdf_review(), &allowed).unwrap();
        assert_eq!(
            saved.inbox_warning.as_deref(),
            Some("paper_review.txt is not pdf-next's inbox; move it so the agent can read the comments")
        );
        let json = serde_json::to_value(&saved).unwrap();
        assert_eq!(json["inboxWarning"], saved.inbox_warning.clone().unwrap());
        let on_disk = std::fs::read_to_string(dir.join(".pdf-next/paper.json")).unwrap();
        assert!(!on_disk.contains("inboxWarning"), "never in the store file");
        assert!(list_reviews(path, &allowed)
            .unwrap()
            .inbox_warning
            .is_none());
        // Moved away, the next save writes the inbox and the warning is gone.
        std::fs::remove_file(dir.join("paper_review.txt")).unwrap();
        let again = write_review(path, pdf_review(), &allowed).unwrap();
        assert!(again.inbox_warning.is_none());
        drop(allowed);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_patch_clears_closed_by() {
        let (dir, md, allowed, doc) = verified_tree("inbox_patch_closed_by");
        let document = md.to_str().unwrap();
        edit(&md, DELETED);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(field(&store, "r2", "closedBy"), "pdf-next");
        let resolution = field(&store, "r2", "resolution");
        // The agent puts its own words on the close.
        patch_review_record(
            document,
            "r2",
            &serde_json::json!({ "resolution": "removed the paragraph on purpose" }),
            &serde_json::json!({ "resolution": resolution }),
            &allowed,
            false,
        )
        .unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert!(field(&store, "r2", "closedBy").is_null());
        // The text comes back: an explicit close is not undone.
        edit(&md, RELOCATE_BASE);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r2"), "done");
        // The reader's Done button: a status patch on an open comment.
        patch_review_record(
            document,
            "r1",
            &serde_json::json!({ "status": "done" }),
            &serde_json::json!({ "status": "open" }),
            &allowed,
            false,
        )
        .unwrap();
        edit(&md, DELETED);
        edit(&md, RELOCATE_BASE);
        super::settle_document(&doc).unwrap();
        let store = list_reviews(document, &allowed).unwrap();
        assert_eq!(status_of(&store, "r1"), "done");
        assert!(field(&store, "r1", "closedBy").is_null());
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_opening_and_changing_arm_one_settle_per_path() {
        use std::time::{Duration, Instant};
        let mut state = super::WatchState::default();
        let now = Instant::now();
        let a = PathBuf::from("/tmp/a.md");
        let b = PathBuf::from("/tmp/b.md");
        state.settle_again(&a, now);
        state.settle_again(&b, now);
        state.settle_again(&a, now + Duration::from_secs(1));
        state.settle_again(std::path::Path::new("/tmp/c.pdf"), now);
        assert_eq!(state.settle_later.len(), 2, "one per path, none for a PDF");
        assert!(state
            .take_due_settles(now + Duration::from_secs(1))
            .is_empty());
        let due = state.take_due_settles(now + Duration::from_millis(2_600));
        assert_eq!(due, vec![b.clone()], "a later change pushed a back");
        let due = state.take_due_settles(now + Duration::from_secs(4));
        assert_eq!(due, vec![a]);
        assert!(state.settle_later.is_empty());

        // Opening a file arms it.
        let (dir, md, _allowed) =
            markdown_tree("inbox_adopt_arms", RELOCATE_BASE, &relocate_store());
        let watched = Watched::default();
        adopt(&watched, md.clone(), true).unwrap();
        assert!(watched.0.lock().unwrap().settle_later.contains_key(&md));
        drop((watched, _allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn inbox_header_says_when_pdf_next_closes_an_item() {
        let (dir, md, allowed) = demo_tree();
        let doc = allowed.get(&md).unwrap().clone();
        let view = super::review_brief(&doc, None).unwrap();
        let header = view.lines().next().unwrap();
        assert!(header.contains("reviews done"), "{header}");
        assert!(header.contains("quiet for 2 seconds"), "{header}");
        assert!(header.contains("seen in place"), "{header}");
        drop((doc, allowed));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
