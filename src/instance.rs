//! One GUI state writer per data directory. The OS releases the lock even when
//! Inkling crashes. A private, per-owner inbox forwards paths without asking
//! the desktop session to start a second GUI or exposing a network listener.

use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use crate::durability::{self, AtomicWriteOptions, ParentSync};

const LOCK: &str = "instance.lock";
const INBOX: &str = "instance.inbox";
const INBOX_PREFIX: &str = ".inkling-launch-";
const REQUEST_PREFIX: &str = "open-";
const ACK_PREFIX: &str = "accepted-";
const MAGIC: &[u8] = b"inkling-open\0";
const MAX_REQUEST: u64 = 1024 * 1024;
const MAX_PATHS: usize = 4096;
const WAIT: Duration = Duration::from_secs(8);
const RETRY: Duration = Duration::from_millis(50);
pub(crate) const POLL: Duration = Duration::from_millis(250);

pub(crate) enum Launch {
    Primary(Primary),
    Forwarded,
}

pub(crate) struct Primary {
    // Drop the owner inbox before releasing the OS lock.
    inbox: tempfile::TempDir,
    _lock: File,
}

pub(crate) fn launch(data_dir: &Path, paths: &[PathBuf]) -> io::Result<Launch> {
    let request = encode_request(paths)?;
    fs::create_dir_all(data_dir)?;
    let data_dir = data_dir.canonicalize()?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join(LOCK))?;
    let deadline = Instant::now() + WAIT;
    let mut pending = None::<Pending>;
    loop {
        if pending.as_ref().is_some_and(Pending::accepted) {
            return Ok(Launch::Forwarded);
        }

        match lock.try_lock() {
            Ok(()) => {
                // The previous owner may have acknowledged just before exit.
                if pending.as_ref().is_some_and(Pending::accepted) {
                    return Ok(Launch::Forwarded);
                }
                drop(pending);
                return Primary::create(&data_dir, lock).map(Launch::Primary);
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }

        let inbox = match read_inbox(&data_dir) {
            Ok(path) => Some(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(inbox) = inbox
            && pending.as_ref().is_none_or(|old| old.inbox != inbox)
        {
            match Pending::publish(inbox, &request) {
                Ok(request) => pending = Some(request),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                tr!(
                    "正在运行的轻墨窗口没有接受本次打开请求",
                    "The running Inkling window did not accept this launch request"
                ),
            ));
        }
        thread::sleep(RETRY);
    }
}

impl Primary {
    fn create(data_dir: &Path, lock: File) -> io::Result<Self> {
        if let Ok(stale) = read_inbox(data_dir) {
            // A crashed owner leaves its private directory behind. Never
            // reuse the directory: a delayed sender may still hold its name.
            let _ = fs::remove_dir_all(stale);
        }
        let inbox = crate::platform::fs::private_tempdir_in(data_dir, INBOX_PREFIX)?;
        let name = inbox
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::other(tr!("单实例通信目录名称无效", "Invalid instance inbox name"))
            })?;
        // The pointer is replaced atomically, but this historical path does
        // not fsync the file or its parent directory.
        let _ = durability::write_atomic(
            &data_dir.join(INBOX),
            name.as_bytes(),
            &AtomicWriteOptions {
                sync_file: false,
                parent_sync: ParentSync::Skip,
                ..AtomicWriteOptions::default()
            },
        )?;
        Ok(Self { inbox, _lock: lock })
    }

    pub(crate) fn inbox(&self) -> &Path {
        self.inbox.path()
    }

    pub(crate) fn data_dir(&self) -> &Path {
        self.inbox.path().parent().expect("inbox has a parent")
    }
}

fn read_inbox(data_dir: &Path) -> io::Result<PathBuf> {
    let file = File::open(data_dir.join(INBOX))?;
    let mut name = String::new();
    file.take(128).read_to_string(&mut name)?;
    if !name.strip_prefix(INBOX_PREFIX).is_some_and(valid_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("单实例通信目录名称无效", "Invalid instance inbox name"),
        ));
    }
    Ok(data_dir.join(name))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

struct Pending {
    inbox: PathBuf,
    ready: PathBuf,
    ack: PathBuf,
}

impl Pending {
    fn publish(inbox: PathBuf, payload: &[u8]) -> io::Result<Self> {
        let mut file = tempfile::Builder::new().prefix("").tempfile_in(&inbox)?;
        file.write_all(payload)?;
        let id = file
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                io::Error::other(tr!("打开请求名称无效", "Invalid launch request name"))
            })?;
        let ready = inbox.join(format!("{REQUEST_PREFIX}{id}"));
        let ack = inbox.join(format!("{ACK_PREFIX}{id}"));
        file.persist_noclobber(&ready)?;
        Ok(Self { inbox, ready, ack })
    }

    fn accepted(&self) -> bool {
        self.ack.is_file()
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.ready);
        let _ = fs::remove_file(&self.ack);
    }
}

pub(crate) struct Incoming {
    ready: PathBuf,
    ack: PathBuf,
    paths: Vec<PathBuf>,
}

impl Incoming {
    pub(crate) fn acknowledge(self) -> Vec<PathBuf> {
        if fs::rename(self.ready, self.ack).is_ok() {
            self.paths
        } else {
            // The sender may have timed out and withdrawn the request.
            Vec::new()
        }
    }
}

pub(crate) fn collect(inbox: &Path) -> io::Result<Vec<Incoming>> {
    let mut requests = Vec::new();
    for entry in fs::read_dir(inbox)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(REQUEST_PREFIX))
            .filter(|id| valid_id(id))
        else {
            continue;
        };
        if !entry.file_type()?.is_file() {
            continue;
        }
        let ready = entry.path();
        let paths = match File::open(&ready).and_then(|file| {
            let mut data = Vec::new();
            file.take(MAX_REQUEST + 1).read_to_end(&mut data)?;
            decode_request(&data)
        }) {
            Ok(paths) => paths,
            Err(error) => {
                crate::diagnostics::log_error(&format!(
                    "discarding invalid launch request: {error}"
                ));
                let _ = fs::remove_file(ready);
                continue;
            }
        };
        requests.push(Incoming {
            ready,
            ack: inbox.join(format!("{ACK_PREFIX}{id}")),
            paths,
        });
        if requests.len() == 32 {
            break;
        }
    }
    Ok(requests)
}

fn encode_request(paths: &[PathBuf]) -> io::Result<Vec<u8>> {
    if paths.len() > MAX_PATHS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            tr!("一次打开的路径过多", "Too many launch paths"),
        ));
    }
    let mut data = MAGIC.to_vec();
    for path in paths {
        let bytes = encode_path(path);
        if !path.is_absolute() || (data.len() + 4 + bytes.len()) as u64 > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                tr!("打开路径无效", "Invalid launch path"),
            ));
        }
        data.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        data.extend_from_slice(&bytes);
    }
    Ok(data)
}

fn decode_request(data: &[u8]) -> io::Result<Vec<PathBuf>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            tr!("打开请求无效", "Invalid launch request"),
        )
    };
    if data.len() as u64 > MAX_REQUEST {
        return Err(invalid());
    }
    let mut data = data.strip_prefix(MAGIC).ok_or_else(invalid)?;
    let mut paths = Vec::new();
    while !data.is_empty() {
        let (len, rest) = data.split_first_chunk::<4>().ok_or_else(invalid)?;
        let len = u32::from_le_bytes(*len) as usize;
        let (bytes, rest) = rest.split_at_checked(len).ok_or_else(invalid)?;
        let path = decode_path(bytes).ok_or_else(invalid)?;
        if paths.len() == MAX_PATHS || !path.is_absolute() {
            return Err(invalid());
        }
        paths.push(path);
        data = rest;
    }
    Ok(paths)
}

#[cfg(unix)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt as _;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt as _;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(unix)]
fn decode_path(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    (!bytes.contains(&0)).then(|| OsString::from_vec(bytes.to_vec()).into())
}

#[cfg(windows)]
fn decode_path(bytes: &[u8]) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt as _;
    let (units, remainder) = bytes.as_chunks::<2>();
    let units: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
    (remainder.is_empty() && !units.contains(&0)).then(|| OsString::from_wide(&units).into())
}

#[cfg(any(target_os = "macos", all(unix, test)))]
pub(crate) fn file_url_path(url: &str) -> Option<PathBuf> {
    let local = url.strip_prefix("file://")?;
    let path = if local.starts_with('/') {
        local
    } else {
        local.strip_prefix("localhost")?
    };
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return None;
    }
    let mut bytes = path.bytes();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = (bytes.next()? as char).to_digit(16)? as u8;
            let low = (bytes.next()? as char).to_digit(16)? as u8;
            (high << 4) | low
        } else {
            byte
        });
    }
    decode_path(&decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::{Command, Stdio},
        sync::mpsc,
    };

    const CHILD_DATA: &str = "INKLING_INSTANCE_TEST_CHILD_DATA";
    const CHILD_READY: &str = "test-owner-ready";

    fn primary(data_dir: &Path) -> Primary {
        match launch(data_dir, &[]).unwrap() {
            Launch::Primary(primary) => primary,
            Launch::Forwarded => panic!("unexpected secondary"),
        }
    }

    #[test]
    fn secondary_forwards_native_paths_without_touching_app_state() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("state");
        let paths = vec![
            dir.path().join("space and 中文.md"),
            dir.path().join("notes"),
            {
                #[cfg(unix)]
                let name = {
                    use std::os::unix::ffi::OsStringExt as _;
                    OsString::from_vec(b"not-utf8-\xff.md".to_vec())
                };
                #[cfg(windows)]
                let name = {
                    use std::os::windows::ffi::OsStringExt as _;
                    OsString::from_wide(&[b'a' as u16, 0xd800, b'.' as u16, b'm' as u16])
                };
                dir.path().join(name)
            },
        ];
        let owner = primary(&data);
        let first = primary(&dir.path().join("separate"));
        assert_ne!(owner.inbox(), first.inbox());
        let state = [
            ("recovery.recover", b"unsaved draft".as_slice()),
            ("session.recover", b"two tabs".as_slice()),
            (
                "preferences.config",
                b"restore workspace and tabs".as_slice(),
            ),
            ("workspaces.recent", b"several roots".as_slice()),
        ];
        for (name, contents) in state {
            fs::write(data.join(name), contents).unwrap();
        }
        let alias = data.join("..").join("state");
        let (tx, rx) = mpsc::channel();
        let requested = paths.clone();
        let sender = thread::spawn(move || tx.send(launch(&alias, &requested)).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let received = loop {
            if let Some(request) = collect(owner.inbox()).unwrap().pop() {
                break request.acknowledge();
            }
            assert!(
                Instant::now() < deadline,
                "secondary did not publish a launch"
            );
            thread::sleep(RETRY);
        };
        assert_eq!(received, paths);
        assert!(matches!(
            rx.recv_timeout(WAIT).unwrap().unwrap(),
            Launch::Forwarded
        ));
        sender.join().unwrap();
        for (name, contents) in state {
            assert_eq!(fs::read(data.join(name)).unwrap(), contents, "{name}");
        }
    }

    #[test]
    fn child_owner() {
        let Some(data) = std::env::var_os(CHILD_DATA).map(PathBuf::from) else {
            return;
        };
        let _owner = primary(&data);
        fs::write(data.join(CHILD_READY), b"ready").unwrap();
        // The parent kills this process without running the owner's Drop.
        thread::sleep(Duration::from_secs(15));
    }

    #[test]
    fn operating_system_releases_crashed_owner_and_a_waiting_launch_takes_over() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().to_path_buf();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "instance::tests::child_owner"])
            .env(CHILD_DATA, &data)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !data.join(CHILD_READY).is_file() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("child did not acquire a primary lock");
            }
            thread::sleep(RETRY);
        }
        let stale = read_inbox(&data).unwrap();
        let draft = data.join("recovery.recover");
        fs::write(&draft, b"unsaved draft").unwrap();
        let sender_data = data.clone();
        let sender = thread::spawn(move || primary(&sender_data));
        while collect(&stale).unwrap().is_empty() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("secondary did not wait on the child owner");
            }
            thread::sleep(RETRY);
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let next = sender.join().unwrap();
        assert_ne!(next.inbox(), stale);
        assert!(!stale.exists());
        assert_eq!(fs::read(draft).unwrap(), b"unsaved draft");
    }

    #[cfg(unix)]
    #[test]
    fn file_urls_round_trip_unicode_spaces_and_non_utf8_but_ignore_remote_requests() {
        use std::os::unix::ffi::OsStrExt as _;
        let path =
            file_url_path("file://localhost/tmp/hello%20%E7%AC%94%E8%AE%B0%23%FF.md").unwrap();
        assert_eq!(
            path.as_os_str().as_bytes(),
            b"/tmp/hello \xe7\xac\x94\xe8\xae\xb0#\xff.md"
        );
        for bad in [
            "https://example.org/note.md",
            "file://example.org/tmp/note.md",
            "file:///tmp/note%0.md",
            "file:///tmp/note%00.md",
            "file:///tmp/note.md?query",
        ] {
            assert!(file_url_path(bad).is_none(), "{bad}");
        }
    }
}
