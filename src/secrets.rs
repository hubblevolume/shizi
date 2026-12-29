//! Secrets, kept in the macOS keychain and nowhere else: the API keys, and the key that the
//! clipboard history is encrypted with.
//!
//! All API keys share one keychain item: PopBar has no Apple developer signature, so macOS may
//! ask for permission again after an update, and one item means one question.

use std::collections::BTreeMap;
use std::ffi::{c_char, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

/// A key belongs to the address it was typed for and is never handed out for another.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Entry {
    origin: String,
    key: String,
}

type Keys = BTreeMap<String, Entry>;

static CACHE: Mutex<Option<Keys>> = Mutex::new(None);
static MEMORY_ONLY: AtomicBool = AtomicBool::new(false);

const NOT_FOUND: i32 = -25300;

/// Captures never touch the real keychain.
pub fn use_memory_only() {
    MEMORY_ONLY.store(true, Ordering::Relaxed);
}

pub fn memory_only() -> bool {
    cfg!(test) || MEMORY_ONLY.load(Ordering::Relaxed)
}

/// One item of the keychain.
struct Slot {
    service: &'static CStr,
    account: &'static CStr,
    /// The name macOS shows when it asks for permission.
    label: &'static CStr,
}

const API_KEYS: Slot = Slot {
    service: if crate::PREVIEW_BUILD {
        c"com.popbar.app.preview.ai-keys"
    } else {
        c"com.popbar.app.ai-keys"
    },
    account: c"api-keys",
    label: c"PopBar AI 接口密钥",
};

const HISTORY_KEY: Slot = Slot {
    service: if crate::PREVIEW_BUILD {
        c"com.popbar.app.preview.history-key"
    } else {
        c"com.popbar.app.history-key"
    },
    account: c"history",
    label: c"拾字 剪贴板历史密钥",
};

impl Slot {
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        let (mut bytes, mut length) = (std::ptr::null_mut(), 0usize);
        let status = unsafe {
            pb_secret_read(
                self.service.as_ptr(),
                self.account.as_ptr(),
                &mut bytes,
                &mut length,
            )
        };
        if status == NOT_FOUND {
            return Ok(None);
        }
        if status != 0 || bytes.is_null() {
            return Err(explain(status));
        }
        let data = unsafe { std::slice::from_raw_parts(bytes, length) }.to_vec();
        unsafe { pb_secret_free(bytes, length) };
        Ok(Some(data))
    }

    fn write(&self, data: &[u8]) -> Result<(), String> {
        let status = unsafe {
            pb_secret_write(
                self.service.as_ptr(),
                self.account.as_ptr(),
                self.label.as_ptr(),
                data.as_ptr(),
                data.len(),
            )
        };
        (status == 0).then_some(()).ok_or_else(|| explain(status))
    }

    fn delete(&self) -> Result<(), String> {
        match unsafe { pb_secret_delete(self.service.as_ptr(), self.account.as_ptr()) } {
            0 | NOT_FOUND => Ok(()),
            status => Err(explain(status)),
        }
    }
}

/// The key of the clipboard history. May wait for the person to answer a keychain question.
pub struct HistoryKey;

impl crate::history::Keys for HistoryKey {
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        HISTORY_KEY.read()
    }
    fn write(&self, key: &[u8]) -> Result<(), String> {
        HISTORY_KEY.write(key)
    }
    fn delete(&self) -> Result<(), String> {
        HISTORY_KEY.delete()
    }
}

fn explain(status: i32) -> String {
    match status {
        -128 | -25293 | -25308 => "没有获得钥匙串许可，无法读取密钥".into(),
        _ => format!("钥匙串出错（{status}）"),
    }
}

fn read() -> Result<Keys, String> {
    if memory_only() {
        return Ok(Keys::new());
    }
    let Some(data) = API_KEYS.read()? else {
        return Ok(Keys::new());
    };
    serde_json::from_slice(&data).map_err(|_| "钥匙串里的密钥记录已损坏".to_owned())
}

fn write(keys: &Keys) -> Result<(), String> {
    if memory_only() {
        return Ok(());
    }
    if keys.is_empty() {
        API_KEYS.delete()
    } else {
        API_KEYS.write(&serde_json::to_vec(keys).map_err(|e| e.to_string())?)
    }
}

/// The key of interface `id`, for requests to `origin` only.
/// May wait for the person to answer a keychain question: not for the interface thread.
pub fn get(id: &str, origin: &str) -> Result<Option<String>, String> {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.is_none() {
        *cache = Some(read()?);
    }
    match cache.as_ref().and_then(|keys| keys.get(id)) {
        Some(entry) if entry.origin == origin => Ok(Some(entry.key.clone())),
        Some(_) => Err("这个接口的地址已经改过，请重新打开结果窗，或重新填写密钥".into()),
        None => Ok(None),
    }
}

/// Save, replace or (with `None`) forget one key, given with its origin. Same caution as
/// [`get`].
pub fn set(id: &str, key: Option<(&str, &str)>) -> Result<(), String> {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    // Without the other keys in hand, writing would erase them.
    let mut keys = match cache.take() {
        Some(keys) => keys,
        None => read()?,
    };
    let before = keys.clone();
    match key {
        Some((origin, key)) => keys.insert(
            id.to_owned(),
            Entry {
                origin: origin.to_owned(),
                key: key.to_owned(),
            },
        ),
        None => keys.remove(id),
    };
    if keys == before {
        *cache = Some(keys);
        return Ok(());
    }
    let written = write(&keys);
    *cache = Some(if written.is_ok() { keys } else { before });
    written
}

/// Forget every key. Works even when macOS will not let PopBar read them.
pub fn clear() -> Result<(), String> {
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    write(&Keys::new())?;
    *cache = Some(Keys::new());
    Ok(())
}

extern "C" {
    fn pb_secret_read(
        service: *const c_char,
        account: *const c_char,
        bytes: *mut *mut u8,
        length: *mut usize,
    ) -> i32;
    fn pb_secret_write(
        service: *const c_char,
        account: *const c_char,
        label: *const c_char,
        bytes: *const u8,
        length: usize,
    ) -> i32;
    fn pb_secret_delete(service: *const c_char, account: *const c_char) -> i32;
    fn pb_secret_free(bytes: *mut u8, length: usize);
}
