//! The clipboard history: text only, on this Mac only, and encrypted on disk.
//!
//! Nothing here touches the network or prints what was copied. The key lives in the
//! keychain. If it cannot be read, or the file cannot be decrypted, new items stay in memory
//! and the file is left alone: only the person can throw it away.

use crate::model;
use chacha20poly1305::aead::{Aead as _, KeyInit as _, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The choices for how long an item is kept.
pub const DAYS: [u32; 3] = [1, 7, 30];
const MAX_ITEMS: usize = 200;
const MAX_TEXT: usize = 64 * 1024;
const MAX_TOTAL: usize = 4 * 1024 * 1024;
/// Several copies in a row cost one write.
const SAVE_AFTER: Duration = Duration::from_secs(1);
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// Items also run out while nothing is copied.
const LOOK_AGAIN: Duration = Duration::from_secs(600);

/// The start of the file. It is authenticated along with the contents.
const HEADER: &[u8; 8] = b"SHIZIH\x00\x01";
const NONCE: usize = 24;

/// Where the key is kept.
pub trait Keys: Send + Sync {
    fn read(&self) -> Result<Option<Vec<u8>>, String>;
    fn write(&self, key: &[u8]) -> Result<(), String>;
    fn delete(&self) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Stays the same while the app runs, wherever the item moves in the list.
    pub number: u32,
    /// When it was last copied, in seconds since 1970.
    pub at: u64,
    pub text: Arc<str>,
    /// The start of the text on one line.
    pub line: Arc<str>,
}

#[derive(Serialize, Deserialize)]
struct SavedItem {
    at: u64,
    text: String,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    items: Vec<SavedItem>,
}

/// How the history on disk is doing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Health {
    /// Not looked at yet, or being opened.
    #[default]
    Closed,
    Ready,
    /// The keychain or the disk said no. Trying again may help.
    Refused(String),
    /// The file is there, but not with this key.
    Unreadable,
}

#[derive(Default)]
struct State {
    /// The newest first.
    items: Vec<Item>,
    last_number: u32,
    /// Changes whenever the list or the health does.
    revision: u64,
    recording: bool,
    days: u32,
    health: Health,
    cipher: Option<XChaCha20Poly1305>,
    /// What the worker has to do.
    open: bool,
    erase: bool,
    /// Clearing did not work. The old file must not come back as if nothing had happened.
    erase_failed: bool,
    /// The change count of the clipboard when the history was last cleared.
    cleared: i64,
    unsaved: Option<Instant>,
    hurry: bool,
    retry_at: Option<Instant>,
    busy: bool,
    running: bool,
    /// The worker ends and lets go of the file. Only tests need more than one in a process.
    leave: bool,
    waker: Option<egui::Context>,
}

impl State {
    fn touch(&mut self) {
        self.revision += 1;
        if let Some(ctx) = &self.waker {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
    }

    /// Try again what did not work.
    fn again(&mut self) {
        self.health = Health::Closed;
        if self.erase || self.erase_failed {
            self.erase = true;
        } else {
            self.open = true;
        }
    }

    /// Put an item first. One with the same text moves up instead.
    fn put(&mut self, text: &str, at: u64) {
        let known = self.items.iter().position(|item| &*item.text == text);
        let mut item = match known {
            Some(place) => self.items.remove(place),
            None => self.make(text, at),
        };
        item.at = at;
        self.items.insert(0, item);
        self.trim();
        self.unsaved.get_or_insert_with(Instant::now);
    }

    fn make(&mut self, text: &str, at: u64) -> Item {
        self.last_number += 1;
        Item {
            number: self.last_number,
            at,
            text: text.into(),
            line: one_line(text, 120).into(),
        }
    }

    fn trim(&mut self) {
        let mut total = 0;
        self.items.truncate(MAX_ITEMS);
        self.items.retain(|item| {
            total += item.text.len();
            total <= MAX_TOTAL
        });
    }

    /// Forget what is older than the person wants.
    fn expire(&mut self, now: u64) {
        let keep = u64::from(self.days.max(1)) * 24 * 60 * 60;
        let before = self.items.len();
        self.items.retain(|item| now.saturating_sub(item.at) < keep);
        if self.items.len() != before {
            self.unsaved.get_or_insert_with(Instant::now);
            self.touch();
        }
    }

    /// Add what was on disk below what has been copied since.
    fn join(&mut self, saved: Vec<SavedItem>) {
        for old in saved {
            if !self.items.iter().any(|item| *item.text == *old.text) {
                let item = self.make(&old.text, old.at);
                self.items.push(item);
            }
        }
        // Something copied while the file was being opened is not in it yet.
        self.items.sort_by_key(|item| std::cmp::Reverse(item.at));
        self.trim();
    }
}

struct Shared {
    /// `None` keeps everything in memory, for tests and captures.
    file: Option<PathBuf>,
    keys: Box<dyn Keys>,
    /// How long to wait for another process to let go of the file.
    patience: Duration,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Clone)]
pub struct History(Arc<Shared>);

enum Trouble {
    Refused(String),
    Unreadable,
}

impl History {
    /// The person's own history.
    pub fn open(ctx: egui::Context, recording: bool, days: u32) -> Self {
        let history = Self::at(file(), Box::new(crate::secrets::HistoryKey));
        let mut state = history.lock();
        state.waker = Some(ctx);
        // Known before the file is read: nothing may run out by any other number of days.
        state.recording = recording;
        state.days = days;
        // What was kept before stays within reach when recording is off.
        state.open = recording || history.0.file.as_deref().is_some_and(Path::exists);
        history.start(&mut state);
        drop(state);
        history
    }

    /// Made-up items that never leave memory, for captures and tests.
    pub fn sample() -> Self {
        const TEXTS: [(u64, &str); 6] = [
            (20, "周末去看海，顺路逛一家书店"),
            (6 * 60, "Tides and Harbor: a short walk along the old pier"),
            (48 * 60, "https://github.com/hubblevolume/shizi"),
            (
                3 * 3600,
                "会议改到周四下午三点，地点不变，记得带上打印好的材料和投影转接头，结束后一起吃饭",
            ),
            (9 * 3600, "cargo test --locked"),
            (2 * 86_400, "收件人：海边书店\n营业时间：10:00–21:00"),
        ];
        let history = Self::at(None, Box::new(crate::secrets::HistoryKey));
        let mut state = history.lock();
        state.recording = true;
        for (age, text) in TEXTS.iter().rev() {
            state.put(text, now().saturating_sub(*age));
        }
        state.unsaved = None;
        drop(state);
        history
    }

    fn at(file: Option<PathBuf>, keys: Box<dyn Keys>) -> Self {
        let state = State {
            days: DAYS[1],
            health: if file.is_none() {
                Health::Ready
            } else {
                Health::Closed
            },
            ..State::default()
        };
        Self(Arc::new(Shared {
            file,
            keys,
            patience: if cfg!(test) {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(5)
            },
            state: Mutex::new(state),
            changed: Condvar::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock()
    }

    /// Hand the worker what is waiting, and start it the first time there is something.
    fn start(&self, state: &mut State) {
        if self.0.file.is_none() {
            state.open = false;
            state.erase = false;
            state.unsaved = None;
            return;
        }
        if !state.running && (state.open || state.erase || state.unsaved.is_some()) {
            let shared = Arc::clone(&self.0);
            state.running = std::thread::Builder::new()
                .name("shizi-history".into())
                .spawn(move || shared.run())
                .is_ok();
        }
        self.0.changed.notify_all();
    }

    /// Follow the settings. Cheap when nothing has changed.
    pub fn configure(&self, recording: bool, days: u32) {
        let mut state = self.lock();
        if (state.recording, state.days) == (recording, days) {
            return;
        }
        let closed = matches!(state.health, Health::Closed | Health::Refused(_));
        if recording && !state.recording && closed {
            state.again();
        }
        state.recording = recording;
        state.days = days;
        state.expire(now());
        state.touch();
        self.start(&mut state);
    }

    pub fn recording(&self) -> bool {
        self.lock().recording
    }

    /// Remember a text the person has copied, with the change count of that copy.
    pub fn add_copy(&self, count: i64, text: &str) {
        if !worth_keeping(text) {
            return;
        }
        let mut state = self.lock();
        // Clearing is meant for a copy that was still on its way, too.
        if !state.recording || count <= state.cleared {
            return;
        }
        state.put(text, now());
        state.touch();
        self.start(&mut state);
    }

    pub fn remove(&self, number: u32) {
        let mut state = self.lock();
        state.items.retain(|item| item.number != number);
        state.unsaved.get_or_insert_with(Instant::now);
        state.touch();
        self.start(&mut state);
    }

    /// Forget everything copied up to the change count `count`: the list, the file and its key.
    pub fn clear(&self, count: i64) {
        let mut state = self.lock();
        state.items.clear();
        state.cipher = None;
        state.unsaved = None;
        state.open = false;
        state.erase = true;
        state.cleared = count;
        if self.0.file.is_some() {
            state.health = Health::Closed;
        }
        state.touch();
        self.start(&mut state);
    }

    /// Ask the keychain again.
    pub fn retry(&self) {
        let mut state = self.lock();
        if matches!(state.health, Health::Refused(_)) {
            state.again();
            state.touch();
            self.start(&mut state);
        }
    }

    pub fn revision(&self) -> u64 {
        self.lock().revision
    }

    pub fn health(&self) -> Health {
        self.lock().health.clone()
    }

    pub fn items(&self) -> Vec<Item> {
        self.lock().items.clone()
    }

    pub fn text(&self, number: u32) -> Option<Arc<str>> {
        let state = self.lock();
        let item = state.items.iter().find(|item| item.number == number)?;
        Some(Arc::clone(&item.text))
    }

    /// Finish writing before the process ends. Returns whether everything that can be saved
    /// has been; a keychain question that is still open is not waited for.
    pub fn flush(&self, limit: Duration) -> bool {
        let mut state = self.lock();
        if !state.running {
            return state.unsaved.is_none();
        }
        state.hurry = true;
        self.0.changed.notify_all();
        // Set for as long as a file is being written or deleted, but not while it is opened.
        let at_work = |state: &State| state.erase || state.busy && !state.open;
        let pending = |state: &mut State| {
            let saving = state.cipher.is_some() && state.unsaved.is_some() && state.hurry;
            at_work(state) || saving
        };
        let (state, _) = self
            .0
            .changed
            .wait_timeout_while(state, limit, pending)
            .unwrap_or_else(PoisonError::into_inner);
        !at_work(&state)
            && !state.erase_failed
            && (state.unsaved.is_none() || state.cipher.is_none())
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self) {
        let Some(file) = &self.file else { return };
        // Held until the process ends: another one would write back what is cleared here.
        let mut claim = None;
        let mut state = self.lock();
        while !state.leave {
            state.expire(now());
            if state.erase {
                state.busy = true;
                drop(state);
                let erased = self.claim(file, &mut claim).and_then(|()| self.erase(file));
                state = self.lock();
                state.busy = false;
                state.erase = false;
                state.cipher = None;
                state.erase_failed = erased.is_err();
                match erased {
                    // A new key for whatever comes next.
                    Ok(()) => {
                        state.health = Health::Closed;
                        state.open = state.recording;
                    }
                    Err(message) => {
                        state.health = Health::Refused(message);
                        state.open = false;
                    }
                }
                state.touch();
            } else if state.open {
                // `open` stays set meanwhile, so that quitting does not wait for an answer.
                state.busy = true;
                drop(state);
                let opened = self
                    .claim(file, &mut claim)
                    .and_then(|()| leave_out_of_backups(file))
                    .map_err(Trouble::Refused)
                    .and_then(|()| self.read(file));
                state = self.lock();
                state.busy = false;
                state.open = false;
                if state.erase {
                    continue;
                }
                match opened {
                    Ok((cipher, saved)) => {
                        state.join(saved);
                        state.cipher = Some(cipher);
                        state.health = Health::Ready;
                    }
                    Err(Trouble::Refused(message)) => state.health = Health::Refused(message),
                    Err(Trouble::Unreadable) => state.health = Health::Unreadable,
                }
                state.touch();
            } else if let Some((cipher, since)) = state.cipher.clone().zip(state.unsaved) {
                let due = (since + SAVE_AFTER).max(state.retry_at.unwrap_or(since));
                let wait = due.saturating_duration_since(Instant::now());
                if !state.hurry && !wait.is_zero() {
                    state = self.wait(state, wait);
                    continue;
                }
                let items = state.items.clone();
                state.unsaved = None;
                state.busy = true;
                drop(state);
                // Somebody may have moved the folder away, and the lock with it.
                let held = claim.as_ref().is_some_and(|lock| is_at(lock, file));
                let written = held && save(file, &cipher, &items).is_ok();
                state = self.lock();
                state.busy = false;
                state.retry_at = None;
                if state.erase {
                    continue;
                }
                if !written {
                    state.unsaved.get_or_insert(since);
                    state.hurry = false;
                    if held {
                        state.retry_at = Some(Instant::now() + RETRY_AFTER);
                    } else {
                        // Start over with whatever is there now.
                        claim = None;
                        state.cipher = None;
                        state.open = true;
                    }
                } else if state.unsaved.is_none() {
                    state.hurry = false;
                }
            } else {
                state.hurry = false;
                state = self.wait(state, LOOK_AGAIN);
                continue;
            }
            self.changed.notify_all();
        }
        drop(claim);
        state.running = false;
        self.changed.notify_all();
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, limit: Duration) -> MutexGuard<'a, State> {
        self.changed
            .wait_timeout(state, limit)
            .unwrap_or_else(PoisonError::into_inner)
            .0
    }

    /// Make the folder ready and keep other processes out of it.
    fn claim(&self, file: &Path, claim: &mut Option<std::fs::File>) -> Result<(), String> {
        // The app that is making way for this one may still be on its way out.
        const TRIES: u32 = 50;
        if claim.as_ref().is_some_and(|lock| is_at(lock, file)) {
            return Ok(());
        }
        *claim = None;
        let lock = open_lock(file).map_err(|_| "无法准备历史文件夹")?;
        for _ in 0..TRIES {
            match lock.try_lock() {
                Ok(()) => {
                    *claim = Some(lock);
                    return Ok(());
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    std::thread::sleep(self.patience / TRIES);
                }
                Err(_) => return Err("无法锁定历史文件夹".into()),
            }
        }
        Err("另一个拾字正在使用历史".into())
    }

    fn read(&self, file: &Path) -> Result<(XChaCha20Poly1305, Vec<SavedItem>), Trouble> {
        let sealed = match std::fs::read(file) {
            Ok(sealed) => Some(sealed),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(Trouble::Refused("无法读取历史文件".into())),
        };
        let key = self.keys.read().map_err(Trouble::Refused)?;
        let known = key.and_then(|key| XChaCha20Poly1305::new_from_slice(&key).ok());
        match (known, sealed) {
            (Some(cipher), Some(sealed)) => {
                let items = unseal(&cipher, &sealed).ok_or(Trouble::Unreadable)?;
                Ok((cipher, items))
            }
            (Some(cipher), None) => Ok((cipher, Vec::new())),
            (None, Some(_)) => Err(Trouble::Unreadable),
            (None, None) => {
                let random = |_| Trouble::Refused("系统没有给出随机数".into());
                let mut key = [0u8; 32];
                getrandom::fill(&mut key).map_err(random)?;
                self.keys.write(&key).map_err(Trouble::Refused)?;
                let cipher = XChaCha20Poly1305::new(&key.into());
                Ok((cipher, Vec::new()))
            }
        }
    }

    fn erase(&self, file: &Path) -> Result<(), String> {
        // The key goes last, and only when the file is known to be gone.
        remove_files(file).map_err(|_| "没能删除历史文件")?;
        self.keys
            .delete()
            .map_err(|error| format!("历史已删除，但它的密钥还在：{error}"))
    }
}

/// The folder, for this account only, and the file in it that is locked.
fn open_lock(file: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    if let Some(dir) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(file.with_extension("lock"))
}

/// Whether the lock that is held is still the one beside the file.
fn is_at(lock: &std::fs::File, file: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let place = |data: std::fs::Metadata| (data.dev(), data.ino());
    let held = lock.metadata().map(place).ok();
    held.is_some()
        && held
            == std::fs::metadata(file.with_extension("lock"))
                .map(place)
                .ok()
}

/// Without this nothing is saved: backups would keep what has been cleared.
fn leave_out_of_backups(file: &Path) -> Result<(), String> {
    let done = file.parent().is_some_and(crate::mac::exclude_from_backup);
    done.then_some(())
        .ok_or_else(|| "没能把历史排除在备份之外".into())
}

/// The history and what a save that was cut short has left beside it.
fn remove_files(file: &Path) -> std::io::Result<()> {
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return Ok(());
    };
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ours = entry.file_name();
        if ours.as_encoded_bytes().starts_with(name.as_encoded_bytes()) {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn save(file: &Path, cipher: &XChaCha20Poly1305, items: &[Item]) -> std::io::Result<()> {
    let sealed = seal(cipher, items).ok_or(std::io::ErrorKind::InvalidData)?;
    model::replace_file(file, &sealed, 0o600)
}

fn seal(cipher: &XChaCha20Poly1305, items: &[Item]) -> Option<Vec<u8>> {
    let saved = Saved {
        items: items
            .iter()
            .map(|item| SavedItem {
                at: item.at,
                text: item.text.as_ref().into(),
            })
            .collect(),
    };
    let mut nonce = [0u8; NONCE];
    getrandom::fill(&mut nonce).ok()?;
    let payload = Payload {
        msg: &serde_json::to_vec(&saved).ok()?,
        aad: HEADER,
    };
    let body = cipher.encrypt(&XNonce::from(nonce), payload).ok()?;
    Some([HEADER.as_slice(), &nonce, &body].concat())
}

fn unseal(cipher: &XChaCha20Poly1305, sealed: &[u8]) -> Option<Vec<SavedItem>> {
    let rest = sealed.strip_prefix(HEADER.as_slice())?;
    let (nonce, body) = rest.split_first_chunk::<NONCE>()?;
    let payload = Payload {
        msg: body,
        aad: HEADER,
    };
    let text = cipher.decrypt(&XNonce::from(*nonce), payload).ok()?;
    serde_json::from_slice::<Saved>(&text).ok().map(|s| s.items)
}

fn file() -> Option<PathBuf> {
    // As for the settings, tests must not find the real one. Spotlight skips such folders.
    if cfg!(test) {
        return None;
    }
    Some(
        model::support_dir()?
            .join("History.noindex")
            .join("history.bin"),
    )
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs())
}

/// The first `limit` characters with every run of white space made one space.
pub fn one_line(text: &str, limit: usize) -> String {
    let mut line = String::new();
    let mut length = 0;
    let mut gap = false;
    for c in text.trim_start().chars() {
        if c.is_whitespace() || c.is_control() {
            gap = true;
            continue;
        }
        if length + usize::from(gap) >= limit {
            line.push('…');
            break;
        }
        if std::mem::take(&mut gap) {
            line.push(' ');
            length += 1;
        }
        line.push(c);
        length += 1;
    }
    line
}

fn worth_keeping(text: &str) -> bool {
    !one_line(text, 1).is_empty()
        && text.len() <= MAX_TEXT
        && !text.contains('\0')
        && !holds_a_secret(text)
}

/// Whether there is an access key in the text, going by the prefixes that services give them.
/// Ordinary passwords look like any other word and cannot be told apart.
fn holds_a_secret(text: &str) -> bool {
    const PREFIXES: [&str; 25] = [
        "sk-",
        "sk_live_",
        "sk_test_",
        "rk_live_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxs-",
        "xapp-",
        "AKIA",
        "ASIA",
        "AIza",
        "ya29.",
        "hf_",
        "npm_",
        "pypi-",
        "dop_v1_",
        "eyJ",
    ];
    if text.contains("-----BEGIN") && text.contains("PRIVATE KEY") {
        return true;
    }
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "-_.".contains(c)))
        .filter(|word| word.len() >= 20 && word.bytes().any(|b| b.is_ascii_digit()))
        .any(|word| PREFIXES.iter().any(|prefix| word.starts_with(prefix)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone, Default)]
    struct Fake {
        key: Arc<Mutex<Option<Vec<u8>>>>,
        locked: Arc<AtomicBool>,
    }

    impl Keys for Fake {
        fn read(&self) -> Result<Option<Vec<u8>>, String> {
            if self.locked.load(Ordering::SeqCst) {
                return Err("没有许可".into());
            }
            Ok(self.key.lock().unwrap().clone())
        }
        fn write(&self, key: &[u8]) -> Result<(), String> {
            *self.key.lock().unwrap() = Some(key.to_vec());
            Ok(())
        }
        fn delete(&self) -> Result<(), String> {
            if self.locked.load(Ordering::SeqCst) {
                return Err("没有许可".into());
            }
            *self.key.lock().unwrap() = None;
            Ok(())
        }
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new() -> Self {
            let name = format!("shizi-history-{}", crate::ai::new_id());
            Self(std::env::temp_dir().join(name))
        }
        fn file(&self) -> PathBuf {
            self.0.join("History.noindex").join("history.bin")
        }
        /// A start of the app, waiting until the file has been looked at.
        fn start(&self, keys: &Fake) -> History {
            let history = History::at(Some(self.file()), Box::new(keys.clone()));
            history.configure(true, 7);
            wait_for(|| history.health() != Health::Closed);
            history
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn wait_for(done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(10), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    impl History {
        fn add(&self, text: &str) {
            self.add_copy(i64::MAX, text);
        }

        /// The app has quit.
        fn quit(&self) {
            self.flush(SOON);
            self.lock().leave = true;
            self.0.changed.notify_all();
            wait_for(|| !self.lock().running);
        }
    }

    fn texts(history: &History) -> Vec<String> {
        history.items().iter().map(|i| i.text.to_string()).collect()
    }

    const SOON: Duration = Duration::from_secs(10);

    #[test]
    fn a_history_survives_a_restart_and_the_file_says_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let (folder, keys) = (Folder::new(), Fake::default());
        let history = folder.start(&keys);
        assert_eq!(history.health(), Health::Ready);
        history.add("周末去看海");
        history.add("Tides and Harbor");
        history.add("周末去看海");
        assert_eq!(texts(&history), ["周末去看海", "Tides and Harbor"]);
        assert!(history.flush(SOON));

        let sealed = std::fs::read(folder.file()).unwrap();
        let find = |needle: &[u8]| sealed.windows(needle.len()).any(|w| w == needle);
        assert!(!find("看海".as_bytes()) && !find(b"Harbor") && !find(b"items"));
        let key = keys.key.lock().unwrap().clone().unwrap();
        assert!(key.len() == 32 && !find(&key));
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder.file()), 0o600);
        assert_eq!(mode(folder.file().parent().unwrap()), 0o700);

        history.quit();
        let again = folder.start(&keys);
        assert_eq!(texts(&again), ["周末去看海", "Tides and Harbor"]);
        // The same contents never give the same file.
        again.add("Tides and Harbor");
        again.add("周末去看海");
        assert!(again.flush(SOON));
        assert_ne!(std::fs::read(folder.file()).unwrap(), sealed);
    }

    #[test]
    fn a_file_that_cannot_be_opened_is_never_overwritten() {
        let (folder, keys) = (Folder::new(), Fake::default());
        let history = folder.start(&keys);
        history.add("旧内容");
        assert!(history.flush(SOON));
        history.quit();
        let sealed = std::fs::read(folder.file()).unwrap();

        // The keychain says no: new items stay in memory until it says yes.
        keys.locked.store(true, Ordering::SeqCst);
        let refused = folder.start(&keys);
        assert_eq!(refused.health(), Health::Refused("没有许可".into()));
        refused.add("新内容");
        refused.flush(SOON);
        assert_eq!(texts(&refused), ["新内容"]);
        assert_eq!(std::fs::read(folder.file()).unwrap(), sealed);
        keys.locked.store(false, Ordering::SeqCst);
        refused.retry();
        wait_for(|| refused.health() == Health::Ready);
        let mut both = texts(&refused);
        both.sort();
        assert_eq!(both, ["新内容", "旧内容"]);

        // One changed byte anywhere is noticed.
        assert!(refused.flush(SOON));
        refused.quit();
        let sealed = std::fs::read(folder.file()).unwrap();
        for place in [0, 7, 8, 40, sealed.len() - 1] {
            let mut damaged = sealed.clone();
            damaged[place] ^= 1;
            std::fs::write(folder.file(), &damaged).unwrap();
            let broken = folder.start(&keys);
            assert_eq!(broken.health(), Health::Unreadable, "byte {place}");
            broken.add("还能用");
            broken.flush(SOON);
            broken.quit();
            assert_eq!(std::fs::read(folder.file()).unwrap(), damaged);
        }

        // A lost key must not be replaced while the file is there.
        std::fs::write(folder.file(), &sealed).unwrap();
        *keys.key.lock().unwrap() = None;
        let lost = folder.start(&keys);
        assert_eq!(lost.health(), Health::Unreadable);
        assert!(keys.key.lock().unwrap().is_none());
        assert_eq!(std::fs::read(folder.file()).unwrap(), sealed);
    }

    #[test]
    fn clearing_removes_the_file_and_the_key_and_starts_afresh() {
        let (folder, keys) = (Folder::new(), Fake::default());
        let history = folder.start(&keys);
        history.add("要忘掉的");
        assert!(history.flush(SOON));
        let first = keys.key.lock().unwrap().clone();
        let leftover = folder.file().with_file_name("history.bin.tmp.1");
        std::fs::write(&leftover, "cut short").unwrap();

        history.configure(false, 7);
        history.clear(0);
        assert!(history.items().is_empty());
        assert!(history.flush(SOON));
        assert!(!folder.file().exists() && !leftover.exists());
        assert!(keys.key.lock().unwrap().is_none());

        history.configure(true, 7);
        wait_for(|| history.health() == Health::Ready);
        history.add("新的");
        assert!(history.flush(SOON));
        assert_ne!(keys.key.lock().unwrap().clone(), first);
        history.quit();
        let again = folder.start(&keys);
        assert_eq!(texts(&again), ["新的"]);
        again.quit();

        // Clearing also gets rid of a file nobody can read.
        std::fs::write(folder.file(), "damaged").unwrap();
        let broken = folder.start(&keys);
        assert_eq!(broken.health(), Health::Unreadable);
        broken.clear(0);
        wait_for(|| broken.health() == Health::Ready);
        broken.add("又能存了");
        broken.quit();
        let again = folder.start(&keys);
        assert_eq!(texts(&again), ["又能存了"]);

        // A copy on its way when the history is cleared belongs to what is cleared.
        again.clear(41);
        again.add_copy(41, "清空前拷贝的");
        assert!(again.items().is_empty());
        again.add_copy(42, "清空后拷贝的");
        assert_eq!(texts(&again), ["清空后拷贝的"]);
    }

    #[test]
    fn clearing_that_failed_is_not_forgotten() {
        let (folder, keys) = (Folder::new(), Fake::default());
        let history = folder.start(&keys);
        history.add("要忘掉的");
        assert!(history.flush(SOON));
        keys.locked.store(true, Ordering::SeqCst);
        history.clear(0);
        wait_for(|| matches!(history.health(), Health::Refused(_)));
        assert!(!history.flush(SOON), "quitting must say so");
        // Neither the switch nor another try brings the old items back.
        history.configure(false, 7);
        history.configure(true, 7);
        keys.locked.store(false, Ordering::SeqCst);
        wait_for(|| {
            history.retry();
            history.health() == Health::Ready
        });
        assert!(history.items().is_empty() && history.flush(SOON));
    }

    #[test]
    fn only_one_process_writes_the_file() {
        let (folder, keys) = (Folder::new(), Fake::default());
        let first = folder.start(&keys);
        first.add("第一个");
        assert!(first.flush(SOON));
        let sealed = std::fs::read(folder.file()).unwrap();
        let second = folder.start(&keys);
        assert_eq!(
            second.health(),
            Health::Refused("另一个拾字正在使用历史".into())
        );
        second.add("第二个");
        second.flush(SOON);
        second.clear(0);
        // Not even the switch, pressed while the clearing waits, opens the old file.
        second.configure(false, 7);
        second.configure(true, 7);
        wait_for(|| matches!(second.health(), Health::Refused(_)));
        assert_eq!(std::fs::read(folder.file()).unwrap(), sealed);
        assert!(keys.key.lock().unwrap().is_some());
        // The first one goes away: now clearing works.
        first.quit();
        second.retry();
        wait_for(|| second.health() == Health::Ready);
        assert!(!folder.file().exists() && second.items().is_empty());
    }

    #[test]
    fn a_folder_that_was_moved_away_is_made_again_with_its_lock() {
        let (folder, keys) = (Folder::new(), Fake::default());
        let history = folder.start(&keys);
        history.add("之前");
        assert!(history.flush(SOON));
        let dir = folder.file().parent().unwrap().to_owned();
        std::fs::rename(&dir, folder.0.join("elsewhere")).unwrap();
        history.add("之后");
        wait_for(|| history.flush(SOON) && folder.file().exists());
        let other = folder.start(&keys);
        assert!(matches!(other.health(), Health::Refused(_)));
        history.quit();
        let again = folder.start(&keys);
        assert_eq!(texts(&again), ["之后", "之前"]);
    }

    #[test]
    fn the_key_stays_while_the_file_cannot_be_deleted() {
        use std::os::unix::fs::PermissionsExt as _;
        let (folder, keys) = (Folder::new(), Fake::default());
        let history = folder.start(&keys);
        history.add("还在");
        assert!(history.flush(SOON));
        // A folder in the place of a leftover cannot be removed as a file.
        let stuck = folder.file().with_file_name("history.bin.tmp.2");
        std::fs::create_dir(&stuck).unwrap();
        history.clear(0);
        wait_for(|| matches!(history.health(), Health::Refused(_)));
        assert!(!history.flush(SOON) && keys.key.lock().unwrap().is_some());
        std::fs::remove_dir(&stuck).unwrap();

        // Nor does a folder that cannot be looked into count as empty.
        let dir = folder.file().parent().unwrap().to_owned();
        let allow = |mode| {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o300);
        assert!(remove_files(&folder.file()).is_err());
        allow(0o700);
        history.retry();
        wait_for(|| history.health() == Health::Ready);
        assert!(!folder.file().exists() && history.flush(SOON));
    }

    #[test]
    fn nothing_is_kept_or_created_while_recording_is_off() {
        let (folder, keys) = (Folder::new(), Fake::default());
        let history = History::at(Some(folder.file()), Box::new(keys.clone()));
        history.configure(false, 7);
        history.add("不该记下");
        assert!(history.items().is_empty() && history.flush(SOON));
        assert!(!folder.0.exists() && keys.key.lock().unwrap().is_none());
    }

    #[test]
    fn old_items_run_out_and_the_list_has_limits() {
        let mut state = State {
            days: 7,
            ..State::default()
        };
        const DAY: u64 = 24 * 60 * 60;
        state.put("八天前", 100 * DAY);
        state.put("昨天", 107 * DAY);
        state.expire(108 * DAY);
        assert_eq!(state.items.len(), 1);
        assert_eq!(&*state.items[0].text, "昨天");
        // A clock that was set back does not throw anything away.
        state.expire(5 * DAY);
        assert_eq!(state.items.len(), 1);

        for n in 0..MAX_ITEMS + 20 {
            state.put(&format!("第 {n} 条"), 108 * DAY);
        }
        assert_eq!(state.items.len(), MAX_ITEMS);
        assert_eq!(*state.items[0].text, format!("第 {} 条", MAX_ITEMS + 19));
        for n in 0..100 {
            state.put(&format!("{n}{}", "长".repeat(20_000)), 108 * DAY);
        }
        let total: usize = state.items.iter().map(|item| item.text.len()).sum();
        assert!(total <= MAX_TOTAL && state.items[0].text.starts_with("99"));

        // A repeated text keeps its number, which an open menu may still refer to.
        let number = state.items[3].number;
        let text = state.items[3].text.clone();
        state.put(&text, 109 * DAY);
        assert_eq!(state.items[0].number, number);
    }

    #[test]
    fn keys_and_oversized_texts_are_not_kept() {
        for text in ["", " \n\t", "a\0b"] {
            assert!(!worth_keeping(text), "{text}");
        }
        // Put together here, so that no scanner takes this file for a leak.
        let body = "Ab12Cd34Ef56Gh78";
        for start in ["sk-", "sk-proj-", "ghp_", "AKIA", "eyJ"] {
            assert!(!worth_keeping(&format!("{start}{body}{body}")), "{start}");
            let line = format!("export KEY=\"{start}{body}{body}\"\n");
            assert!(!worth_keeping(&line), "{start}");
        }
        let pem = format!("-----BEGIN OPENSSH {} KEY-----\n{body}", "PRIVATE");
        assert!(!worth_keeping(&pem));
        for text in [
            "周末去看海，顺路逛一家书店",
            "sk-fading-circle-wrapper-inner",
            "https://github.com/hubblevolume/shizi/releases/tag/v0.8.2",
            "sk-8 个",
            "123456",
        ] {
            assert!(worth_keeping(text), "{text}");
        }
        assert!(!worth_keeping(&"a".repeat(MAX_TEXT + 1)));
        assert!(worth_keeping(&"a".repeat(MAX_TEXT)));
    }

    /// Run by hand: `cargo test --features preview-b -- --ignored keychain`. It uses the
    /// preview build's own item, never the real one.
    #[cfg(feature = "preview-b")]
    #[test]
    #[ignore = "touches the login keychain"]
    fn the_keychain_keeps_and_forgets_the_key() {
        let keys = crate::secrets::HistoryKey;
        keys.delete().unwrap();
        assert_eq!(keys.read(), Ok(None));
        let folder = Folder::new();
        let start = || {
            let history = History::at(Some(folder.file()), Box::new(crate::secrets::HistoryKey));
            history.configure(true, 7);
            wait_for(|| history.health() != Health::Closed);
            history
        };
        let history = start();
        history.add("钥匙串");
        history.quit();
        let history = start();
        assert_eq!(texts(&history), ["钥匙串"]);
        history.configure(false, 7);
        history.clear(0);
        assert!(history.flush(SOON));
        assert_eq!(keys.read(), Ok(None));
        assert!(!folder.file().exists());
    }

    #[test]
    fn a_summary_is_one_short_line() {
        assert_eq!(one_line("  第一行\n\n\t第二行  ", 120), "第一行 第二行");
        assert_eq!(one_line("abcdef", 4), "abcd…");
        assert_eq!(one_line("abcd", 4), "abcd");
        assert_eq!(one_line("ab  cd", 4), "ab c…");
        assert_eq!(one_line("", 4), "");
    }
}
