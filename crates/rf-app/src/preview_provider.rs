use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const ID: &str = "gridthumb";

pub fn new_pane() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub fn candidate(path: &Path) -> bool {
    cfg!(windows) && path.is_absolute()
        && path.to_str().is_some_and(|s| !s.starts_with(['\\', '/']) && !s.as_bytes()[2..].contains(&b':'))
        && !path.components().any(|c| c == std::path::Component::ParentDir)
        && path.extension().and_then(|e| e.to_str()).is_some_and(|ext|
            ["mp4", "mkv", "mov", "avi", "webm"].iter().any(|v| ext.eq_ignore_ascii_case(v)))
}

#[cfg(windows)]
pub use client::{epoch, load, lock_for_addon_change, shutdown};

#[cfg(not(windows))]
pub fn lock_for_addon_change(_: &str) {}
#[cfg(not(windows))]
pub fn epoch() -> u64 { 0 }
#[cfg(not(windows))]
pub fn shutdown() {}
#[cfg(not(windows))]
pub fn load(_: &Path, _: u64, _: u64, _: &AtomicBool) -> Option<image::RgbaImage> { None }

#[cfg(windows)]
mod client {
    use super::*;
    use parking_lot::Mutex;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use std::fs::{self, File};
    use std::io::{BufRead, BufReader, Cursor, Read, Write};
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle, process::CommandExt};
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, Instant, SystemTime};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

    const MAX_BODY: u64 = 65536;
    const MAX_IMAGE: u64 = 16 * 1024 * 1024;
    const START: Duration = Duration::from_secs(3);
    const WAIT: Duration = Duration::from_millis(250);
    static SERVICE: Mutex<Option<Arc<Session>>> = Mutex::new(None);
    static EPOCH: AtomicU64 = AtomicU64::new(0);
    static CALL: AtomicU64 = AtomicU64::new(0);

    pub fn epoch() -> u64 { EPOCH.load(Ordering::Acquire) }

    pub fn lock_for_addon_change(id: &str) -> Option<impl Drop> {
        if id != ID { return None; }
        let mut slot = SERVICE.lock();
        EPOCH.fetch_add(1, Ordering::AcqRel);
        if let Some(session) = slot.take() { session.stop(); }
        Some(slot)
    }

    pub fn shutdown() {
        let old = EPOCH.fetch_add(1, Ordering::AcqRel);
        std::thread::spawn(move || {
            let mut slot = SERVICE.lock();
            if slot.as_ref().is_some_and(|s| s.epoch <= old) && let Some(s) = slot.take() { s.stop(); }
        });
    }

    fn random_hex(bytes: usize) -> Option<String> {
        let mut buf = vec![0; bytes];
        unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok().ok()?; }
        Some(buf.iter().map(|b| format!("{b:02x}")).collect())
    }

    fn local(path: &Path) -> Option<(u64, SystemTime, u32, u32, u32)> {
        use rf_core::attrs::{OFFLINE, RECALL_ON_DATA_ACCESS, RECALL_ON_OPEN, REPARSE_POINT};
        if !candidate(path) || rf_win::localized::is_network(path) { return None; }
        for p in path.ancestors().skip(1).collect::<Vec<_>>().into_iter().rev() {
            if fs::symlink_metadata(p).ok()?.file_attributes() & REPARSE_POINT != 0 { return None; }
        }
        let m = fs::symlink_metadata(path).ok()?;
        if !m.is_file() || m.file_attributes() & (REPARSE_POINT | OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0 {
            return None;
        }
        let file = File::open(path).ok()?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info).ok()?; }
        Some((m.len(), m.modified().ok()?, info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
    }

    struct Process(Child);

    impl Drop for Process {
        fn drop(&mut self) {
            self.0.stdin.take();
            let until = Instant::now() + Duration::from_secs(1);
            while Instant::now() < until {
                if let Ok(Some(_)) = self.0.try_wait() { return; }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct Cache(PathBuf);

    impl Drop for Cache {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    fn new_cache(root: &Path, session: &str) -> Option<Cache> {
        fs::create_dir_all(root).ok()?;
        for entry in fs::read_dir(root).ok()?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
            let path = entry.path();
            if !entry.metadata().is_ok_and(|m| m.is_dir() && m.file_attributes() & rf_core::attrs::REPARSE_POINT == 0
                && m.modified().is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(60)))) { continue; }
            if let Ok(lock) = File::options().read(true).write(true).open(path.join(".gridthumb.lock"))
                && lock.try_lock().is_ok()
            {
                let _ = fs::remove_dir_all(path);
            }
        }
        let dir = root.join(session);
        fs::create_dir(&dir).ok()?;
        Some(Cache(dir))
    }

    struct Session {
        epoch: u64,
        process: Mutex<Option<Process>>,
        cache: Cache,
        endpoint: String,
        auth: String,
    }

    impl Session {
        fn stop(&self) { self.process.lock().take(); }

        fn running(&self) -> bool {
            self.process.lock().as_mut().is_some_and(|p| matches!(p.0.try_wait(), Ok(None)))
        }

        fn start(cmd: &mut Command, root: &Path, epoch: u64) -> Option<Self> {
            let end = Instant::now() + START;
            let session = random_hex(16)?;
            let token = random_hex(32)?;
            let cache = new_cache(root, &session)?;
            let init = json!({"protocolMajor":1, "session":session, "token":token, "cacheDir":cache.0});
            let mut process = Process(cmd.args(["serve", "--transport", "http"])
                .creation_flags(0x08000000).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?);
            let out = process.0.stdout.take()?;
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut line = Vec::new();
                if BufReader::new(out).take(MAX_BODY + 1).read_until(b'\n', &mut line).is_ok()
                    && line.len() <= MAX_BODY as usize && line.last() == Some(&b'\n')
                {
                    let _ = tx.send(line);
                }
            });
            writeln!(process.0.stdin.as_mut()?, "{init}").ok()?;
            let hello: Value = serde_json::from_slice(&rx.recv_timeout(end.saturating_duration_since(Instant::now())).ok()?).ok()?;
            if hello["session"] != session || hello["protocolMajor"] != 1 { return None; }
            let port = u16::try_from(hello["port"].as_u64()?).ok()?;
            if port == 0 { return None; }
            let client = Self {
                epoch, process: Mutex::new(Some(process)), cache,
                endpoint: format!("http://127.0.0.1:{port}/rpc"), auth: format!("Bearer {token}"),
            };
            let caps = client.call("capabilities", json!({"protocolMajor":1}), end)?;
            (caps["protocolMajor"] == 1 && !caps["version"].as_str()?.is_empty()
                && caps["formats"].as_array()?.iter().any(|f| f == "image/jpeg")).then_some(client)
        }

        fn call(&self, method: &str, params: Value, end: Instant) -> Option<Value> {
            let id = format!("call-{}", CALL.fetch_add(1, Ordering::Relaxed));
            let body = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}).to_string();
            if body.len() as u64 > MAX_BODY { return None; }
            let timeout = end.checked_duration_since(Instant::now())?.min(Duration::from_millis(1500));
            let agent: ureq::Agent = ureq::Agent::config_builder().proxy(None).max_redirects(0)
                .timeout_global(Some(timeout)).build().into();
            let response = agent.post(&self.endpoint).header("Authorization", &self.auth)
                .header("Content-Type", "application/json").header("Accept-Encoding", "identity")
                .header("Connection", "close").send(body).ok()?;
            if response.status() != 200
                || !response.headers().get("Content-Type")?.to_str().ok()?.split(';').next()?.trim().eq_ignore_ascii_case("application/json")
            { return None; }
            let data = response.into_body().into_with_config().limit(MAX_BODY).read_to_vec().ok()?;
            let reply: Value = serde_json::from_slice(&data).ok()?;
            if reply["jsonrpc"] != "2.0" || reply["id"] != id || reply.get("error").is_some() { return None; }
            reply.get("result").cloned()
        }

        fn preview(&self, path: &Path, pane: u64, seq: u64, cancelled: &AtomicBool, end: Instant) -> Option<image::RgbaImage> {
            let ticket = random_hex(16)?;
            let mut params = json!({"pane":pane.to_string(), "seq":seq, "ticket":ticket});
            let cancel = params.clone();
            params["path"] = json!(path.to_str()?);
            params["mode"] = json!("static");
            params["formats"] = json!(["image/jpeg"]);
            crate::preview_trace::grid(pane, seq, "submit");
            let result = (|| {
                if self.call("preview.submit", params, end)?["accepted"] != true { return None; }
                let mut after = 0;
                while !cancelled.load(Ordering::Acquire) && epoch() == self.epoch && Instant::now() < end {
                    let wait = json!({"ticket":ticket, "after":after, "waitMs":WAIT.as_millis()});
                    let state = self.call("preview.wait", wait, end)?;
                    if cancelled.load(Ordering::Acquire) { return None; }
                    match status(&state, &ticket, seq, after)? {
                        Status::Pending(rev) => after = rev,
                        Status::Ready(artifact) => {
                            if state["cacheHit"] == true { crate::preview_trace::grid(pane, seq, "cache_hit"); }
                            return artifact.decode(&self.cache.0);
                        }
                    }
                }
                None
            })();
            let _ = self.call("preview.cancel", cancel, Instant::now() + WAIT);
            result
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Artifact {
        relative_path: String,
        format: String,
        width: u32,
        height: u32,
    }

    enum Status { Pending(u64), Ready(Artifact) }

    fn status(v: &Value, ticket: &str, seq: u64, after: u64) -> Option<Status> {
        if v["ticket"] != ticket || v["seq"].as_u64()? != seq || seq > (1 << 53) - 1 { return None; }
        let rev = v["rev"].as_u64()?;
        if rev < after || rev > (1 << 53) - 1 { return None; }
        match v["state"].as_str()? {
            "queued" | "running" if v["final"] == false && v["artifact"].is_null() => Some(Status::Pending(rev)),
            "ready" if rev > after && v["final"] == true => {
                let a: Artifact = serde_json::from_value(v["artifact"].clone()).ok()?;
                if a.format != "image/jpeg" || !(1..=8192).contains(&a.width) || !(1..=8192).contains(&a.height)
                    || u64::from(a.width) * u64::from(a.height) > MAX_IMAGE
                    || !a.relative_path.starts_with("assets/") || !a.relative_path.ends_with(".jpg")
                    || a.relative_path.split('/').any(|p| p.is_empty() || p.starts_with('.') || p.ends_with('.')
                        || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)))
                { return None; }
                Some(Status::Ready(a))
            }
            _ => None,
        }
    }

    impl Artifact {
        fn decode(&self, dir: &Path) -> Option<image::RgbaImage> {
            let mut path = dir.to_path_buf();
            for component in self.relative_path.split('/') {
                path.push(component);
                if fs::symlink_metadata(&path).ok()?.file_attributes() & rf_core::attrs::REPARSE_POINT != 0 { return None; }
            }
            use windows::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED};
            let expected = dir.canonicalize().ok()?.join(&self.relative_path);
            let file = File::open(path).ok()?;
            let handle = HANDLE(file.as_raw_handle());
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let mut name = vec![0u16; 32768];
            let len = unsafe {
                GetFileInformationByHandle(handle, &mut info).ok()?;
                GetFinalPathNameByHandleW(handle, &mut name, FILE_NAME_NORMALIZED) as usize
            };
            if info.nNumberOfLinks != 1 || len == 0 || len >= name.len()
                || Path::new(&String::from_utf16(&name[..len]).ok()?) != expected { return None; }
            let metadata = file.metadata().ok()?;
            if !metadata.is_file() || metadata.len() > MAX_IMAGE { return None; }
            let mut bytes = Vec::new();
            file.take(MAX_IMAGE + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 != metadata.len() || !bytes.ends_with(&[0xff, 0xd9]) { return None; }
            let jpeg = image::ImageFormat::Jpeg;
            if image::ImageReader::with_format(Cursor::new(&bytes), jpeg).into_dimensions().ok()? != (self.width, self.height) {
                return None;
            }
            Some(image::load_from_memory_with_format(&bytes, jpeg).ok()?.into_rgba8())
        }
    }

    pub fn load(path: &Path, pane: u64, seq: u64, cancelled: &AtomicBool) -> Option<image::RgbaImage> {
        let end = Instant::now() + Duration::from_millis(7900);
        let version = local(path)?;
        let generation = epoch();
        for _ in 0..2 {
            let session = {
                let mut slot = SERVICE.try_lock_until(end)?;
                if generation != epoch() || cancelled.load(Ordering::Acquire) || Instant::now() >= end { return None; }
                if !slot.as_ref().is_some_and(|s| s.epoch == generation && s.running()) {
                    if let Some(old) = slot.take() { old.stop(); }
                    let exe = crate::addons::program(ID)?;
                    if exe.file_name()? != "gridthumb.exe" { return None; }
                    let dir = crate::settings::local_data_dir()?.join("gridthumb");
                    *slot = Some(Arc::new(Session::start(&mut Command::new(exe), &dir, generation)?));
                }
                slot.clone()?
            };
            let image = session.preview(path, pane, seq, cancelled, end);
            if generation != epoch() || cancelled.load(Ordering::Acquire) || Instant::now() >= end || local(path)? != version {
                return None;
            }
            if session.running() { return image; }
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn gridthumb_routes_only_unambiguous_drive_paths() {
            for ext in ["MP4", "mKv", "MOV", "avi", "webm"] {
                assert!(candidate(Path::new(&format!(r"C:\中文 目录\film.{ext}"))));
            }
            for path in [r"\\nas\share\a.mp4", r"\\?\UNC\nas\a.mp4", r"C:\a.mp4:other.mp4",
                r"C:\..\a.mp4", "a.mp4", "https://host/a.mp4", r"C:\a.ts", r"C:\a.pdf", r"C:\a.mp3", r"C:\a.jpg"]
            {
                assert!(!candidate(Path::new(path)), "{path}");
            }
        }

        #[test]
        fn gridthumb_v1_rejects_old_or_invalid_artifacts() {
            let v: Value = serde_json::from_str(include_str!("../../../tests/gridthumb/v1.json")).unwrap();
            let ready = &v["ready"]["result"];
            assert!(matches!(status(ready, "t-42", 42, 1), Some(Status::Ready(_))));
            assert!(status(ready, "t-42", 42, 2).is_none());
            for patch in v["invalidReady"].as_array().unwrap() {
                let mut bad = ready.clone();
                if let Some(artifact) = patch.get("artifact") {
                    bad["artifact"].as_object_mut().unwrap().extend(artifact.as_object().unwrap().clone());
                } else {
                    bad.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
                }
                assert!(status(&bad, "t-42", 42, 1).is_none(), "{patch}");
            }
        }

        #[test]
        #[ignore = "requires Node and GRID_MOCK_IMAGE pointing to a JPEG"]
        fn gridthumb_mock_transport() {
            let image = PathBuf::from(std::env::var_os("GRID_MOCK_IMAGE").unwrap());
            let (w, h) = image::image_dimensions(&image).unwrap();
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            let mock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/gridthumb/mock.mjs");
            for case in ["normal", "bad-version", "exit", "error", "oversize", "redirect", "traversal", "slow"] {
                let mut cmd = Command::new("node");
                cmd.arg(&mock).env("GRID_MOCK_CASE", case);
                let session = Session::start(&mut cmd, &root.0, epoch());
                let result = session.and_then(|s| {
                    s.preview(Path::new(r"C:\test.mp4"), 1, 1, &AtomicBool::new(false), Instant::now() + Duration::from_secs(2))
                });
                assert_eq!(result.map(|i| i.dimensions()), (case == "normal").then_some((w,h)), "{case}");
            }
        }

        #[test]
        #[ignore = "requires RF_GRID_TEST_PROGRAM and RF_GRID_TEST_VIDEO"]
        fn gridthumb_real_session() {
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            let program = std::env::var_os("RF_GRID_TEST_PROGRAM").unwrap();
            let video = PathBuf::from(std::env::var_os("RF_GRID_TEST_VIDEO").unwrap());
            assert!(local(&video).is_some());
            let s = Session::start(&mut Command::new(program), &root.0, epoch()).unwrap();
            let load = |seq| s.preview(&video, 1, seq, &AtomicBool::new(false), Instant::now() + Duration::from_secs(8)).unwrap();
            let image = load(1);
            assert_eq!(image.height(), 480);
            assert_eq!(image, load(2));
            s.stop();
            assert!(!s.running());
        }
    }
}
