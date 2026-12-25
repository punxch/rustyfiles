use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use gpui::{ImageFrame, RenderImage};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const ID: &str = "gridthumb";

pub enum Output {
    Paused(std::time::Duration),
    Still(image::RgbaImage),
    Animation { frames: Vec<image::RgbaImage>, frame_time: std::time::Duration },
    SourceChanged,
}

#[derive(Clone)]
pub struct Frames {
    pub image: Arc<RenderImage>,
    pub differs: Vec<bool>,
}

pub enum Update {
    Decoded(Frames),
    Paused(Duration),
    SourceChanged,
}

impl Frames {
    pub fn prepare(output: Output, cancelled: &AtomicBool) -> Option<Self> {
        let mut differs = vec![false];
        let image = match output {
            Output::SourceChanged | Output::Paused(_) => return None,
            Output::Still(rgba) => RenderImage::from_frames([ImageFrame::from_rgba(rgba, Duration::ZERO).ok()?]),
            Output::Animation { mut frames, frame_time } => {
                if frames.len() != 30 || frame_time.is_zero() { return None; }
                differs.extend(frames.iter().skip(1).map(|frame| frame != &frames[0]));
                if !differs.iter().any(|&d| d) {
                    frames.truncate(1);
                    differs.truncate(1);
                }
                let mut ready = Vec::with_capacity(frames.len());
                for frame in frames {
                    if cancelled.load(Ordering::Acquire) { return None; }
                    ready.push(ImageFrame::from_rgba(frame, frame_time).ok()?);
                }
                RenderImage::from_frames(ready)
            }
        };
        Some(Self { image: Arc::new(image), differs })
    }
}

#[cfg(windows)]
#[path = "preview_sequence.rs"]
mod sequence;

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
pub use client::{after_run, cached, clean_sessions, epoch, load, lock_for_addon_change, shutdown};

#[cfg(not(windows))]
pub fn lock_for_addon_change(_: &str) {}
#[cfg(not(windows))]
pub fn epoch() -> u64 { 0 }
#[cfg(not(windows))]
pub fn shutdown() {}
#[cfg(not(windows))]
pub fn cached(_: &Path, _: bool) -> Option<(Frames, bool)> { None }
#[cfg(not(windows))]
pub fn load(_: &Path, _: u64, _: u64, _: &AtomicBool, _: bool, _: impl FnMut(Update) -> bool) {}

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
    const AVIF: &str = "image/avif-sequence";
    const JPEG: &str = "image/jpeg";
    const START: Duration = Duration::from_secs(3);
    const WAIT: Duration = Duration::from_millis(250);
    static SERVICE: Mutex<Option<Arc<Session>>> = Mutex::new(None);
    // Once the panel owns previews, quitting or restarting it must not
    // silently start an uncontrolled renderer in this RustyFiles process.
    static MANAGED: AtomicBool = AtomicBool::new(false);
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
        std::thread::spawn(move || stop_through(old));
    }

    pub fn after_run() {
        // A detached cleanup can be cut off as soon as main returns.
        stop_through(EPOCH.fetch_add(1, Ordering::AcqRel));
    }

    fn stop_through(old: u64) {
        let mut slot = SERVICE.lock();
        if slot.as_ref().is_some_and(|s| s.epoch <= old) && let Some(s) = slot.take() { s.stop(); }
    }

    fn random_hex(bytes: usize) -> Option<String> {
        let mut buf = vec![0; bytes];
        unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG).ok().ok()?; }
        Some(buf.iter().map(|b| format!("{b:02x}")).collect())
    }

    #[derive(Clone, PartialEq)]
    struct Version {
        length: u64,
        modified: SystemTime,
        volume: u32,
        index: u64,
    }

    fn local(path: &Path) -> Option<Version> {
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
        Some(Version {
            length: m.len(), modified: m.modified().ok()?, volume: info.dwVolumeSerialNumber,
            index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        })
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

    fn plain_dir(dir: &Path) -> bool {
        fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.file_attributes() & rf_core::attrs::REPARSE_POINT == 0)
    }

    fn discard_cache(dir: &Path) {
        if !plain_dir(dir) { return; }
        // Leave the session lock on disk until the last image has gone, so a crash can be recovered.
        if let Err(e) = fs::remove_dir_all(dir.join("assets")) && e.kind() != std::io::ErrorKind::NotFound {
            return;
        }
        let _ = fs::remove_dir_all(dir);
    }

    impl Drop for Cache {
        fn drop(&mut self) { discard_cache(&self.0); }
    }

    fn private_cache_dir(parent: &Path, session: &str) -> Option<Cache> {
        use rf_win::wide::wide;
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        use windows::Win32::Storage::FileSystem::{CreateDirectoryW, GetVolumeInformationW, GetVolumePathNameW};
        use windows::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
        use windows::core::PCWSTR;

        let mut volume = [0u16; 261];
        let mut flags = 0;
        unsafe {
            GetVolumePathNameW(PCWSTR(wide(parent).as_ptr()), &mut volume).ok()?;
            GetVolumeInformationW(PCWSTR(volume.as_ptr()), None, None, None, Some(&mut flags), None).ok()?;
        }
        if flags & FILE_PERSISTENT_ACLS == 0 { return None; }
        let sid = rf_win::dock::startuser::current_sid()?;
        let access = wide(format!("D:P(A;OICI;FA;;;{sid})"));
        let path = parent.join(session);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(access.as_ptr()), SDDL_REVISION_1, &mut sd, None).ok()?;
            let attrs = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: false.into(),
            };
            let created = CreateDirectoryW(PCWSTR(wide(&path).as_ptr()), Some(&attrs));
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            created.ok()?;
        }
        Some(Cache(path))
    }

    fn session_root() -> Option<PathBuf> {
        Some(crate::settings::local_data_dir()?.join("gridthumb"))
    }

    pub fn clean_sessions() {
        if let Some(root) = session_root() { sweep(&root); }
    }

    fn abandoned(dir: &Path) -> Option<Vec<File>> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE};

        let mut locks = Vec::new();
        let mut host = false;
        for entry in fs::read_dir(dir).ok()? {
            let entry = entry.ok()?;
            match entry.file_name().to_str()? {
                "assets" if plain_dir(&entry.path()) => continue,
                ".client" => host = true,
                ".gridthumb.lock" => {}
                _ => return None,
            }
            // The service may outlive its host. Deny concurrent opens only
            // during cleanup, as the shared service needs to read the lease.
            let file = File::options().read(true).write(true).share_mode(FILE_SHARE_DELETE.0)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0).open(entry.path()).ok()?;
            let m = file.metadata().ok()?;
            if !m.is_file() || m.len() != 0 || m.file_attributes() & rf_core::attrs::REPARSE_POINT != 0 { return None; }
            locks.push(file);
        }
        // Older private sessions had only the service lock. Allow time for startup.
        if !host && (locks.is_empty() || fs::symlink_metadata(dir).ok()?.modified().ok()?.elapsed().ok()? < Duration::from_secs(60)) {
            return None;
        }
        Some(locks)
    }

    fn sweep(root: &Path) {
        if !plain_dir(root) { return; }
        let Ok(entries) = fs::read_dir(root) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.len() != 32 || !name.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
            let path = entry.path();
            if plain_dir(&path) && let Some(_locks) = abandoned(&path) {
                discard_cache(&path);
            }
        }
    }

    fn new_cache(root: &Path, session: &str) -> Option<(Cache, File)> {
        fs::create_dir_all(root).ok()?;
        if !plain_dir(root) { return None; }
        sweep(root);
        let cache = private_cache_dir(root, session)?;
        let lease = File::options().read(true).write(true).create_new(true).open(cache.0.join(".client")).ok()?;
        lease.try_lock().ok()?;
        Some((cache, lease))
    }

    #[derive(Deserialize, PartialEq)]
    #[serde(rename_all = "camelCase")]
    struct Endpoint {
        protocol_major: u32,
        port: u16,
        token: String,
    }

    impl Endpoint {
        fn directory() -> Option<PathBuf> {
            std::env::var_os("GRIDTHUMB_RUNTIME_DIR").map(PathBuf::from)
                .or_else(|| std::env::var_os("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Gridthumb")))
                .filter(|p| p.is_absolute())
        }

        fn discover() -> std::io::Result<Option<Self>> {
            use std::io::{ErrorKind, Error};
            let dir = Self::directory().ok_or(ErrorKind::NotFound)?;
            let file = dir.join("service-v1.json");
            let metadata = match fs::symlink_metadata(&file) {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            if !dir.is_absolute() || !metadata.is_file() || metadata.len() > 4096
                || (metadata.file_attributes() | fs::symlink_metadata(dir)?.file_attributes()) & rf_core::attrs::REPARSE_POINT != 0 {
                return Err(ErrorKind::InvalidData.into());
            }
            let service: Self = serde_json::from_reader(File::open(file)?.take(4096)).map_err(Error::other)?;
            if service.protocol_major != 1 || service.port == 0 || service.token.len() != 64
                || !service.token.bytes().all(|b| b.is_ascii_hexdigit()) { return Err(ErrorKind::InvalidData.into()); }
            Ok(Some(service))
        }
    }

    enum Owner {
        Private { process: Process, _lease: File },
        Desktop { endpoint: Endpoint, _lease: File },
    }

    struct Session {
        epoch: u64,
        process: Mutex<Option<Owner>>,
        cache: Cache,
        endpoint: String,
        auth: String,
        decoder: Option<Mutex<sequence::Decoder>>,
        frames: Mutex<FrameCache>,
        posters: Mutex<std::collections::VecDeque<Poster>>,
    }

    struct Poster {
        path: PathBuf,
        version: Version,
        jpeg: Arc<[u8]>,
    }

    #[derive(Deserialize)]
    struct CacheSettings {
        frames_mb: u32,
        epoch: u64,
    }

    struct CachedImage {
        path: PathBuf,
        version: Version,
        animated: bool,
        frames: Frames,
        size: usize,
    }

    struct FrameCache {
        entries: std::collections::VecDeque<CachedImage>,
        limit: usize,
        epoch: u64,
    }

    impl Default for FrameCache {
        fn default() -> Self {
            Self { entries: Default::default(), limit: 128 * 1024 * 1024, epoch: 0 }
        }
    }

    impl FrameCache {
        // Still grids keep their own small budget, even with animation turned off.
        fn budget(&self, animated: bool) -> usize {
            if animated { self.limit } else { 16 * 1024 * 1024 }
        }

        fn reserve(&mut self, animated: bool, bytes: usize) {
            let mut used: usize = self.entries.iter().filter(|m| m.animated == animated).map(|m| m.size).sum();
            while used + bytes > self.budget(animated) {
                let Some(i) = self.entries.iter().rposition(|m| m.animated == animated) else { break };
                used -= self.entries.remove(i).unwrap().size;
            }
        }

        fn configure(&mut self, settings: CacheSettings) -> bool {
            let clear = self.epoch != settings.epoch;
            if clear { self.entries.clear(); }
            self.epoch = settings.epoch;
            self.limit = settings.frames_mb.min(1024) as usize * 1024 * 1024;
            self.reserve(true, 0);
            clear
        }

        fn get(&mut self, path: &Path, version: &Version, animated: bool) -> Option<Frames> {
            let i = self.entries.iter().position(|m| m.animated == animated && m.path == path && m.version == *version)?;
            let found = self.entries.remove(i)?;
            let frames = found.frames.clone();
            self.entries.push_front(found);
            Some(frames)
        }

        fn store(&mut self, path: &Path, version: &Version, animated: bool, frames: &Frames, epoch: u64) {
            if epoch != self.epoch { return; }
            let size = (0..frames.image.frame_count()).filter_map(|i| frames.image.as_bytes(i)).map(<[u8]>::len).sum();
            if size > self.budget(animated) { return; }
            self.entries.retain(|m| m.path != path || (m.version == *version && m.animated != animated));
            self.reserve(animated, size);
            self.entries.push_front(CachedImage {
                path: path.to_owned(), version: version.clone(), animated, frames: frames.clone(), size,
            });
        }
    }

    // Probe memory before debouncing. Validate identity off the UI thread,
    // without starting a session or submitting a job for a hit.
    pub fn cached(path: &Path, animated: bool) -> Option<(Frames, bool)> {
        let session = SERVICE.try_lock()?.clone()?;
        if session.epoch != epoch() || !session.frames.lock().entries.iter().any(|m| m.path == path) { return None; }
        let version = local(path)?;
        session.sync_memory();
        if !session.running() { return None; }
        let mut cache = session.frames.lock();
        if let Some(frames) = cache.get(path, &version, animated) { return Some((frames, true)); }
        if animated { return cache.get(path, &version, false).map(|frames| (frames, false)); }
        // A direct AVIF hit after restart may not have delivered a separate JPEG.
        let image = cache.get(path, &version, true)?.image;
        let size = image.size(0);
        let first = ImageFrame::from_bgra(size.width.0 as u32, size.height.0 as u32, image.as_bytes(0)?.to_vec(), Duration::ZERO).ok()?;
        let still = Frames { image: Arc::new(RenderImage::from_frames([first])), differs: vec![false] };
        let generation = cache.epoch;
        cache.store(path, &version, false, &still, generation);
        Some((still, true))
    }

    impl Session {
        fn sync_memory(&self) {
            let Some(dir) = Endpoint::directory() else { return };
            let Ok(file) = File::open(dir.join("cache-v1.json")) else { return };
            let Ok(settings) = serde_json::from_reader::<_, CacheSettings>(file.take(4096)) else { return };
            if self.frames.lock().configure(settings) { self.posters.lock().clear(); }
        }

        fn stop(&self) {
            self.process.lock().take();
            // Windows won't replace the bundled executables until the decoder has exited.
            if let Some(decoder) = &self.decoder { drop(decoder.lock()); }
            discard_cache(&self.cache.0);
        }

        fn running(&self) -> bool {
            match self.process.lock().as_mut() {
                Some(Owner::Private { process, .. }) => matches!(process.0.try_wait(), Ok(None)),
                Some(Owner::Desktop { endpoint, .. }) => Endpoint::discover().ok().flatten().as_ref() == Some(endpoint),
                None => false,
            }
        }

        fn attach(endpoint: Endpoint, exe: &Path, root: &Path, epoch: u64) -> Option<Self> {
            let end = Instant::now() + START;
            let session = random_hex(16)?;
            let token = random_hex(32)?;
            let (cache, lease) = new_cache(root, &session)?;
            let mut client = Self {
                epoch, endpoint: format!("http://127.0.0.1:{}/rpc", endpoint.port),
                auth: format!("Bearer {}", endpoint.token), decoder: None, posters: Mutex::default(), frames: Mutex::default(),
                process: Mutex::new(Some(Owner::Desktop { endpoint, _lease: lease })), cache,
            };
            let hello = client.call("session.open", json!({
                "protocolMajor":1, "session":session, "token":token, "cacheDir":client.cache.0
            }), end)?;
            if hello["session"] != session || hello["protocolMajor"] != 1 { return None; }
            client.auth = format!("Bearer {token}");
            client.negotiate(exe, end)
        }

        fn start(cmd: &mut Command, root: &Path, epoch: u64) -> Option<Self> {
            let end = Instant::now() + START;
            let session = random_hex(16)?;
            let token = random_hex(32)?;
            let (cache, lease) = new_cache(root, &session)?;
            let init = json!({"protocolMajor":1, "session":session, "token":token, "cacheDir":cache.0, "persistentCache":true});
            let mut process = Process(cmd.args(["serve", "--transport", "http"])
                .creation_flags(0x08000000).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?);
            let mut diagnostics = process.0.stderr.take()?;
            std::thread::Builder::new().spawn(move || {
                if let Ok(bytes) = std::io::copy(&mut diagnostics, &mut std::io::sink()) && bytes > 0 {
                    log::debug!("Gridthumb wrote {bytes} diagnostic bytes");
                }
            }).ok()?;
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
                epoch, process: Mutex::new(Some(Owner::Private { process, _lease: lease })), cache,
                decoder: None,
                frames: Mutex::default(),
                posters: Mutex::default(),
                endpoint: format!("http://127.0.0.1:{port}/rpc"), auth: format!("Bearer {token}"),
            };
            client.negotiate(Path::new(cmd.get_program()), end)
        }

        fn negotiate(mut self, exe: &Path, end: Instant) -> Option<Self> {
            let caps = self.call("capabilities", json!({"protocolMajor":1}), end)?;
            let formats = caps["formats"].as_array()?;
            if caps["protocolMajor"] != 1 || caps["version"].as_str()?.is_empty()
                || !formats.iter().any(|f| f == JPEG) { return None; }
            if formats.iter().any(|f| f == AVIF) {
                self.decoder = sequence::Decoder::bundled(exe).map(Mutex::new);
            }
            Some(self)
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

        fn shared(request: &Request) -> Option<Arc<Self>> {
            let mut slot = SERVICE.try_lock_until(request.end)?;
            if !request.active(request.end) { return None; }
            let endpoint = Endpoint::discover().ok()?;
            if endpoint.is_some() { MANAGED.store(true, Ordering::Release); }
            if !slot.as_ref().is_some_and(|s| s.epoch == request.epoch && s.running()
                && (endpoint.is_none() || matches!(*s.process.lock(), Some(Owner::Desktop { .. })))) {
                if let Some(old) = slot.take() { old.stop(); }
                let exe = crate::addons::program(ID)?;
                if exe.file_name()? != "gridthumb.exe" { return None; }
                let dir = session_root()?;
                let service = match endpoint {
                    Some(endpoint) => Self::attach(endpoint, &exe, &dir, request.epoch)?,
                    None if MANAGED.load(Ordering::Acquire) => return None,
                    None => Self::start(&mut Command::new(exe), &dir, request.epoch)?,
                };
                let service = Arc::new(service);
                let watching = Arc::downgrade(&service);
                // A clear from the panel also applies while no selection is changing.
                std::thread::spawn(move || loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let Some(service) = watching.upgrade() else { break };
                    if !service.frames.lock().entries.is_empty() || !service.posters.lock().is_empty() {
                        service.sync_memory();
                    }
                });
                *slot = Some(service);
            }
            slot.clone()
        }

        fn preview(&self, request: &Request, animated: bool, send: &mut impl FnMut(Output) -> bool) -> Option<()> {
            let mut animate = animated && self.decoder.is_some();
            for retry in 0..=1 {
                let seq = request.seq.checked_mul(2)?.checked_add(retry)?;
                let ticket = random_hex(16)?;
                let mut params = json!({"pane":request.pane.to_string(), "seq":seq, "ticket":ticket});
                let cancel = params.clone();
                params["path"] = json!(request.path.to_str()?);
                params["mode"] = if animate { json!("auto") } else { json!("static") };
                params["formats"] = if animate { json!([JPEG, AVIF]) } else { json!([JPEG]) };
                if !request.active(request.end) || !self.running() { return None; }
                request.trace("submit");
                let result = (|| {
                    if self.call("preview.submit", params, request.end)?["accepted"] != true { return None; }
                    let mut end = request.end;
                    let mut after = 0;
                    let mut shown = false;
                    while request.active(end) {
                        let wait = json!({"ticket":ticket, "after":after, "waitMs":WAIT.as_millis()});
                        let waiting = Instant::now();
                        let state = self.call("preview.wait", wait, end)?;
                        if state["paused"] == true && state["final"] == false
                            && matches!(*self.process.lock(), Some(Owner::Desktop { .. })) {
                            let delay = waiting.elapsed();
                            end += delay;
                            if !send(Output::Paused(delay)) { return None; }
                        }
                        if !request.active(end) { return None; }
                        let status = status(&state, &ticket, seq, after, animate)?;
                        after = state["rev"].as_u64()?;
                        let hit = state["cacheHit"] == true;
                        match status {
                            Status::Pending => continue,
                            Status::SourceChanged => {
                                send(Output::SourceChanged);
                                return Some(Stage::Done);
                            }
                            Status::Still(artifact, final_image) if !shown => {
                                if hit { request.trace("cache_hit"); }
                                let bytes = artifact.bytes(&self.cache.0)?;
                                let image = artifact.decode_jpeg(&bytes)?;
                                if !request.current(end) || !self.running() { return None; }
                                if animate && bytes.len() <= 256 * 1024 {
                                    let mut posters = self.posters.lock();
                                    posters.retain(|p| p.path != request.path);
                                    posters.truncate(63);
                                    posters.push_front(Poster {
                                        path: request.path.to_owned(), version: request.version.clone(), jpeg: bytes.into(),
                                    });
                                }
                                if !send(Output::Still(image)) || final_image { return Some(Stage::Done); }
                                shown = true;
                                end = Instant::now() + Duration::from_secs(12);
                            }
                            Status::Animation(artifact) => {
                                request.trace(if hit { "animation_hit" } else { "animation_ready" });
                                if hit && !shown {
                                    let cached = self.posters.lock().iter()
                                        .find(|p| p.path == request.path && p.version == request.version)
                                        .map(|p| p.jpeg.clone());
                                    if let Some(image) = cached.and_then(|bytes| artifact.decode_jpeg(&bytes)) {
                                        if !request.current(end) || !self.running() || !send(Output::Still(image)) { return None; }
                                        request.trace("poster_hit");
                                        shown = true;
                                        end = Instant::now() + Duration::from_secs(12);
                                    }
                                }
                                let decoded = artifact.bytes(&self.cache.0).and_then(|bytes| {
                                    let decoder = self.decoder.as_ref()?.try_lock_until(end)?;
                                    request.trace("frames_decode");
                                    decoder.decode(&bytes, artifact.width, artifact.height, || request.active(end))
                                });
                                if !request.current(end) || !self.running() { return None; }
                                if let Some(image) = decoded {
                                    send(image);
                                } else {
                                    request.trace("animation_decode_failed");
                                    if !shown { return Some(Stage::RetryStatic); }
                                }
                                return Some(Stage::Done);
                            }
                            _ => return None,
                        }
                    }
                    None
                })();
                let _ = self.call("preview.cancel", cancel, Instant::now() + WAIT);
                match result? {
                    Stage::Done => return Some(()),
                    Stage::RetryStatic => animate = false,
                }
            }
            None
        }
    }

    enum Stage { Done, RetryStatic }

    struct Request<'a> {
        path: &'a Path,
        pane: u64,
        seq: u64,
        epoch: u64,
        version: Version,
        cancelled: &'a AtomicBool,
        end: Instant,
    }

    impl Request<'_> {
        fn active(&self, end: Instant) -> bool {
            !self.cancelled.load(Ordering::Acquire) && epoch() == self.epoch && Instant::now() < end
        }

        fn current(&self, end: Instant) -> bool {
            local(self.path).is_some_and(|v| v == self.version) && self.active(end)
        }

        fn trace(&self, event: &'static str) { crate::preview_trace::grid(self.pane, self.seq, event); }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Artifact {
        relative_path: String,
        format: String,
        width: u32,
        height: u32,
    }


    enum Status {
        Pending,
        SourceChanged,
        Still(Artifact, bool),
        Animation(Artifact),
    }

    fn status(v: &Value, ticket: &str, seq: u64, after: u64, animated: bool) -> Option<Status> {
        if v["ticket"] != ticket || v["seq"].as_u64()? != seq || seq > (1 << 53) - 1 { return None; }
        let rev = v["rev"].as_u64()?;
        if rev < after || rev > (1 << 53) - 1 { return None; }
        let done = v["final"].as_bool()?;
        match v["state"].as_str()? {
            "failed" if done && rev > after && v["reason"] == "source_changed" => Some(Status::SourceChanged),
            "queued" | "running" if !done && v["artifact"].is_null() => Some(Status::Pending),
            "ready" if animated && !done && rev == after && rev > 0 => Some(Status::Pending),
            "ready" if rev > after => {
                let a: Artifact = serde_json::from_value(v["artifact"].clone()).ok()?;
                if !(1..=8192).contains(&a.width) || !(1..=8192).contains(&a.height)
                    || u64::from(a.width) * u64::from(a.height) > MAX_IMAGE
                    || !a.relative_path.starts_with("assets/")
                    || a.relative_path.split('/').any(|p| p.is_empty() || p.starts_with('.') || p.ends_with('.')
                        || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)))
                { return None; }
                match a.format.as_str() {
                    JPEG if (done || animated) && a.relative_path.ends_with(".jpg") => Some(Status::Still(a, done)),
                    AVIF if done && animated && a.relative_path.ends_with(".avif") => Some(Status::Animation(a)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    impl Artifact {
        fn bytes(&self, dir: &Path) -> Option<Vec<u8>> {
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
            (bytes.len() as u64 == metadata.len()).then_some(bytes)
        }

        fn decode_jpeg(&self, bytes: &[u8]) -> Option<image::RgbaImage> {
            if !bytes.ends_with(&[0xff, 0xd9]) { return None; }
            let jpeg = image::ImageFormat::Jpeg;
            if image::ImageReader::with_format(Cursor::new(bytes), jpeg).into_dimensions().ok()? != (self.width, self.height) {
                return None;
            }
            Some(image::load_from_memory_with_format(bytes, jpeg).ok()?.into_rgba8())
        }
    }


    pub fn load(path: &Path, pane: u64, seq: u64, cancelled: &AtomicBool, animated: bool, mut send: impl FnMut(Update) -> bool) {
        let end = Instant::now() + Duration::from_millis(7900);
        let Some(version) = local(path) else { return };
        let request = Request { path, pane, seq, epoch: epoch(), version, cancelled, end };
        for _ in 0..2 {
            let Some(session) = Session::shared(&request) else { return };
            session.sync_memory();
            let generation = session.frames.lock().epoch;
            let mut sent = false;
            let result = session.preview(&request, animated, &mut |output| {
                if cancelled.load(Ordering::Acquire) { return false; }
                match output {
                    Output::Paused(delay) => send(Update::Paused(delay)),
                    Output::SourceChanged => { sent = true; send(Update::SourceChanged) }
                    image => {
                        let motion = matches!(image, Output::Animation { .. });
                        let Some(frames) = Frames::prepare(image, cancelled) else { return false };
                        if cancelled.load(Ordering::Acquire) || request.epoch != epoch() { return false; }
                        session.frames.lock().store(path, &request.version, motion, &frames, generation);
                        sent = true;
                        send(Update::Decoded(frames))
                    }
                }
            });
            if result.is_none() && sent && !cancelled.load(Ordering::Acquire) && epoch() == request.epoch
                && local(path).as_ref() != Some(&request.version)
            {
                send(Update::SourceChanged);
            }
            if sent || session.running() || !request.current(end) { break; }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn gridthumb_prepared_frames_match_version_respect_budget_and_clear_inflight() {
            let mut cache = FrameCache { limit: 240, ..Default::default() };
            let version = Version { length: 1024, modified: SystemTime::now(), volume: 3, index: 42 };
            let paths = [Path::new("a.mp4"), Path::new("b.mp4"), Path::new("c.mp4")];
            let output = Output::Animation {
                frames: (0..30).map(|i| image::RgbaImage::from_pixel(1, 1, image::Rgba([i, 0, 0, 255]))).collect(),
                frame_time: Duration::from_millis(50),
            };
            let movie = Frames::prepare(output, &AtomicBool::new(false)).unwrap();
            for path in &paths[..2] { cache.store(path, &version, true, &movie, 0); }
            let hit = cache.get(paths[0], &version, true).unwrap();
            assert!(Arc::ptr_eq(&hit.image, &movie.image));
            let replacement = Version { index: 43, ..version.clone() };
            assert!(cache.get(paths[0], &replacement, true).is_none());
            assert!(cache.get(paths[0], &version, false).is_none());
            cache.store(paths[2], &version, true, &movie, 0);
            assert!(cache.get(paths[1], &version, true).is_none());
            assert!(cache.get(paths[0], &version, true).is_some());
            assert!(cache.configure(CacheSettings { frames_mb: 128, epoch: 1 }));
            cache.store(paths[2], &version, true, &movie, 0);
            assert!(cache.entries.is_empty());
            cache.configure(CacheSettings { frames_mb: 0, epoch: 1 });
            cache.store(paths[0], &version, true, &movie, 1);
            assert!(cache.entries.is_empty());
            let still = Frames::prepare(Output::Still(image::RgbaImage::new(2, 2)), &AtomicBool::new(false)).unwrap();
            cache.store(paths[0], &version, false, &still, 1);
            assert!(Arc::ptr_eq(&cache.get(paths[0], &version, false).unwrap().image, &still.image));
            assert!(cache.configure(CacheSettings { frames_mb: 0, epoch: 2 }));
            assert!(cache.entries.is_empty());
        }

        fn selection<'a>(path: &'a Path, seq: u64, cancelled: &'a AtomicBool) -> Request<'a> {
            Request { path, pane: 1, seq, epoch: epoch(), version: local(path).unwrap(), cancelled,
                end: Instant::now() + Duration::from_secs(8) }
        }

        fn still(session: &Session, request: &Request) -> Option<image::RgbaImage> {
            let mut result = None;
            session.preview(request, false, &mut |output| {
                if let Output::Still(image) = output { result = Some(image); }
                false
            })?;
            result
        }

        #[test]
        fn gridthumb_progressive_replies_require_negotiation_and_new_revisions() {
            let v: Value = serde_json::from_str(include_str!("../../../tests/gridthumb/v1.json")).unwrap();
            let first = &v["staticStage"]["result"];
            let last = &v["animationStage"]["result"];
            assert!(status(first, "t-43", 43, 0, false).is_none());
            assert!(status(last, "t-43", 43, 2, false).is_none());
            assert!(matches!(status(first, "t-43", 43, 0, true), Some(Status::Still(_, false))));
            assert!(matches!(status(first, "t-43", 43, 2, true), Some(Status::Pending)));
            assert!(matches!(status(last, "t-43", 43, 2, true), Some(Status::Animation(_))));
            assert!(status(last, "t-43", 43, 3, true).is_none());
            assert!(status(last, "old", 43, 2, true).is_none());
        }

        #[test]
        fn gridthumb_cleanup_needs_both_the_host_and_service_to_let_go() {
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            let (session, lease) = new_cache(&root.0, &random_hex(16).unwrap()).unwrap();
            let picture = session.0.join("assets/grid.jpg");
            fs::create_dir(session.0.join("assets")).unwrap();
            fs::write(&picture, b"ok").unwrap();
            sweep(&root.0);
            assert!(picture.exists());

            // A shared service must still be able to check the live lease.
            let client = File::open(session.0.join(".client")).unwrap();
            assert!(matches!(client.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
            drop(client);
            let service = File::create(session.0.join(".gridthumb.lock")).unwrap();
            service.try_lock().unwrap();
            drop(lease);
            sweep(&root.0);
            assert!(picture.exists());
            drop(service);
            sweep(&root.0);
            assert!(!session.0.exists());
        }

        #[test]
        fn gridthumb_cleanup_preserves_unrecognized_and_recent_legacy_folders() {
            use std::os::windows::fs::OpenOptionsExt;
            use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            let legacy = root.0.join(random_hex(16).unwrap());
            let unknown = root.0.join(random_hex(16).unwrap());
            let other = root.0.join("other");
            for dir in [&legacy, &unknown, &other] { fs::create_dir_all(dir.join("assets")).unwrap(); }
            fs::write(legacy.join(".gridthumb.lock"), b"").unwrap();
            fs::write(other.join(".client"), b"").unwrap();
            sweep(&root.0);
            assert!(legacy.exists());
            for dir in [&legacy, &unknown] {
                File::options().write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(dir).unwrap()
                    .set_modified(SystemTime::now() - Duration::from_secs(120)).unwrap();
            }
            sweep(&root.0);
            assert!(!legacy.exists());
            assert!(unknown.exists() && other.exists());
        }

        #[test]
        fn gridthumb_cache_is_private_even_under_a_shared_directory() {
            use windows::Win32::Foundation::{HLOCAL, LocalFree};
            use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT, ConvertSidToStringSidW};
            use windows::Win32::Security::{ACCESS_ALLOWED_ACE, DACL_SECURITY_INFORMATION, GetAce, GetSecurityDescriptorControl, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED};
            use windows::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
            use windows::core::{PCWSTR, PWSTR};

            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            let (session, _lease) = new_cache(&root.0, &random_hex(16).unwrap()).unwrap();
            let assets = session.0.join("assets");
            fs::create_dir(&assets).unwrap();
            let file = assets.join("grid.jpg");
            fs::write(&file, b"private").unwrap();
            let user = rf_win::dock::startuser::current_sid().unwrap();
            for path in [&session.0, &assets, &file] {
                let mut sd = PSECURITY_DESCRIPTOR::default();
                let mut acl = std::ptr::null_mut();
                let name = rf_win::wide::wide(path);
                unsafe {
                    GetNamedSecurityInfoW(PCWSTR(name.as_ptr()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION,
                        None, None, Some(&mut acl), None, &mut sd).ok().unwrap();
                    let (mut control, mut revision) = (0, 0);
                    GetSecurityDescriptorControl(sd, &mut control, &mut revision).unwrap();
                    if path == &session.0 { assert_ne!(control & SE_DACL_PROTECTED.0, 0); }
                    assert!(!acl.is_null());
                    assert_eq!((*acl).AceCount, 1);
                    let mut entry = std::ptr::null_mut();
                    GetAce(acl, 0, &mut entry).unwrap();
                    let ace = entry.cast::<ACCESS_ALLOWED_ACE>();
                    assert_eq!((*ace).Header.AceType as u32, ACCESS_ALLOWED_ACE_TYPE);
                    let mut text = PWSTR::null();
                    ConvertSidToStringSidW(PSID(std::ptr::addr_of_mut!((*ace).SidStart).cast()), &mut text).unwrap();
                    let sid = text.to_string().unwrap();
                    let _ = LocalFree(Some(HLOCAL(text.0.cast())));
                    let _ = LocalFree(Some(HLOCAL(sd.0)));
                    assert!(sid == user);
                }
            }
        }

        #[test]
        fn gridthumb_rejects_an_offline_video_before_submitting_it() {
            use std::os::windows::fs::OpenOptionsExt;
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            fs::create_dir(&root.0).unwrap();
            let path = root.0.join("offline.mp4");
            File::options().write(true).create_new(true).attributes(rf_core::attrs::OFFLINE).open(&path).unwrap();
            assert_ne!(fs::symlink_metadata(&path).unwrap().file_attributes() & rf_core::attrs::OFFLINE, 0);
            assert!(local(&path).is_none());
            fs::remove_file(&path).unwrap();
            fs::write(&path, b"local").unwrap();
            assert!(local(&path).is_some());
        }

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
            assert!(matches!(status(ready, "t-42", 42, 1, false), Some(Status::Still(_, true))));
            assert!(status(ready, "t-42", 42, 2, false).is_none());
            for patch in v["invalidReady"].as_array().unwrap() {
                let mut bad = ready.clone();
                if let Some(artifact) = patch.get("artifact") {
                    bad["artifact"].as_object_mut().unwrap().extend(artifact.as_object().unwrap().clone());
                } else {
                    bad.as_object_mut().unwrap().extend(patch.as_object().unwrap().clone());
                }
                assert!(status(&bad, "t-42", 42, 1, false).is_none(), "{patch}");
            }
        }

        #[test]
        #[ignore = "requires Node and GRID_MOCK_IMAGE pointing to a JPEG"]
        fn gridthumb_mock_transport() {
            let image = PathBuf::from(std::env::var_os("GRID_MOCK_IMAGE").unwrap());
            let (w, h) = image::image_dimensions(&image).unwrap();
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            let mock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/gridthumb/mock.mjs");
            fs::create_dir(&root.0).unwrap();
            let video = root.0.join("test.mp4");
            fs::write(&video, b"fixture").unwrap();
            for case in ["normal", "diagnostics", "bad-version", "exit", "error", "oversize", "redirect", "traversal", "slow"] {
                let mut cmd = Command::new("node");
                cmd.arg(&mock).env("GRID_MOCK_CASE", case);
                let session = Session::start(&mut cmd, &root.0, epoch());
                let result = session.and_then(|s| still(&s, &selection(&video, 1, &AtomicBool::new(false))));
                assert_eq!(result.map(|i| i.dimensions()), matches!(case, "normal" | "diagnostics").then_some((w,h)), "{case}");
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
            let load = |seq| still(&s, &selection(&video, seq, &AtomicBool::new(false))).unwrap();
            let image = load(1);
            assert_eq!(image.height(), 480);
            assert_eq!(image, load(2));
            s.stop();
            assert!(!s.running());
            assert!(!s.cache.0.exists(), "cleanup must finish before the last session reference is dropped");
        }

        #[test]
        #[ignore = "requires Node, a packaged FFmpeg pair, GRID_MOCK_IMAGE and GRID_MOCK_AVIF"]
        fn gridthumb_motion_failures_keep_or_retry_the_still_once() {
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            fs::create_dir(&root.0).unwrap();
            let video = root.0.join("test.mp4");
            fs::write(&video, b"fixture").unwrap();
            let program = std::env::var_os("RF_GRID_TEST_PROGRAM").unwrap();
            let mock = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/gridthumb/mock.mjs");
            for (case, expected) in [
                ("normal", "jpeg"), ("progressive", "jpeg+animation"), ("direct-hit", "animation"),
                ("broken-upgrade", "jpeg"), ("failed-upgrade", "jpeg"), ("broken-hit", "jpeg"),
                ("source-changed", "jpeg+invalidated"),
            ] {
                let mut cmd = Command::new("node");
                cmd.arg(&mock).env("GRID_MOCK_CASE", case);
                let mut session = Session::start(&mut cmd, &root.0, epoch()).unwrap();
                if case != "normal" {
                    session.decoder = Some(Mutex::new(sequence::Decoder::bundled(Path::new(&program)).unwrap()));
                }
                let mut events = Vec::new();
                let _ = session.preview(&selection(&video, 1, &AtomicBool::new(false)), true, &mut |image| {
                    events.push(match image {
                        Output::Paused(_) => panic!("private mock cannot pause the queue"),
                        Output::Still(_) => "jpeg", Output::Animation { .. } => "animation",
                        Output::SourceChanged => "invalidated",
                    });
                    true
                });
                assert_eq!(events.join("+"), expected, "{case}");
            }
        }

        #[test]
        #[ignore = "requires a packaged animated service and RF_GRID_TEST_VIDEO"]
        fn gridthumb_real_upgrade_and_direct_cache_hit() {
            let root = Cache(std::env::temp_dir().join(random_hex(16).unwrap()));
            let program = std::env::var_os("RF_GRID_TEST_PROGRAM").unwrap();
            let video = PathBuf::from(std::env::var_os("RF_GRID_TEST_VIDEO").unwrap());
            let session = Session::start(&mut Command::new(program), &root.0, epoch()).unwrap();
            assert!(session.decoder.is_some());
            for seq in 1..=3 {
                if seq == 3 { session.posters.lock().clear(); }
                let mut events = Vec::new();
                session.preview(&selection(&video, seq, &AtomicBool::new(false)), true, &mut |output| {
                    match output {
                        Output::Paused(_) => panic!("private service cannot pause the queue"),
                        Output::Still(_) => events.push("jpeg"),
                        Output::SourceChanged => panic!("unchanged sample was invalidated"),
                        Output::Animation { frames, .. } => {
                            assert_eq!(frames.len(), 30);
                            assert!(frames[0] != frames[1]);
                            events.push("animation");
                        }
                    }
                    true
                }).unwrap();
                if seq < 3 { assert_eq!(events, ["jpeg", "animation"]); }
                else { assert_eq!(events, ["animation"]); }
            }
            session.stop();
            assert!(!session.cache.0.exists());
        }
    }
}
