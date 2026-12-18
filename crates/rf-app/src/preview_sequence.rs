use super::Output;
use image::RgbaImage;
use serde::Deserialize;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, Stdio};
use std::thread;
use std::time::Duration;

const FRAMES: usize = 30;
const INTERVAL: Duration = Duration::from_millis(50);
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_SIDE: u32 = 1024;

#[derive(Deserialize)]
struct Probe {
    streams: Vec<Stream>,
    packets: Vec<Packet>,
}

#[derive(Deserialize)]
struct Stream {
    index: u32,
    codec_name: String,
    width: u32,
    height: u32,
    nb_frames: Option<String>,
}

#[derive(Deserialize)]
struct Packet {
    stream_index: u32,
    pts_time: String,
    duration_time: String,
}

impl Probe {
    fn sequence(&self, width: u32, height: u32) -> Option<u32> {
        // Some AVIF demuxers expose a one-frame cover before the timed track.
        let index = self.streams.iter().find(|s| s.codec_name == "av1" && (s.width, s.height) == (width, height)
            && s.nb_frames.as_deref() == Some("30"))?.index;
        let mut packets = self.packets.iter().filter(|p| p.stream_index == index);
        for n in 0..FRAMES {
            let p = packets.next()?;
            let pts = Duration::try_from_secs_f64(p.pts_time.parse().ok()?).ok()?;
            let duration = Duration::try_from_secs_f64(p.duration_time.parse().ok()?).ok()?;
            if duration != INTERVAL || pts != INTERVAL * n as u32 { return None; }
        }
        packets.next().is_none().then_some(index)
    }
}

pub(super) struct Decoder(PathBuf);

impl Decoder {
    pub(super) fn bundled(program: &Path) -> Option<Self> {
        let tools = program.parent()?.join("fallback");
        (tools.is_absolute() && tools.join("ffmpeg.exe").is_file() && tools.join("ffprobe.exe").is_file())
            .then_some(Self(tools))
    }

    pub(super) fn decode(&self, bytes: &[u8], width: u32, height: u32, active: impl Fn() -> bool) -> Option<Output> {
        if bytes.get(4..12)? != b"ftypavis" || height != 480 || width == 0 || width > 8192 { return None; }
        let metadata = Command::new(self.0.join("ffprobe.exe"));
        let probe = run(metadata, bytes, &[
            "-show_entries", "packet=stream_index,pts_time,duration_time:stream=index,codec_name,width,height,nb_frames",
            "-of", "json", "pipe:0",
        ], &active, |stdout| {
            let mut json = Vec::new();
            stdout.take(65537).read_to_end(&mut json).ok()?;
            if json.len() > 65536 { return None; }
            serde_json::from_slice::<Probe>(&json).ok()
        })?;
        let stream = probe.sequence(width, height)?;
        let w = width.min(MAX_SIDE);
        let h = (height * w + width / 2) / width;
        let size = (w * h * 4) as usize;
        if size * FRAMES > MAX_BYTES { return None; }
        let ffmpeg = Command::new(self.0.join("ffmpeg.exe"));
        let frames = run(ffmpeg, bytes, &[
            "-nostdin", "-threads", "2", "-max_pixels", &(width * height).to_string(), "-i", "pipe:0",
            "-map", &format!("0:{stream}"), "-vf", &format!("scale={w}:{h}"), "-pix_fmt", "rgba",
            "-frames:v", "31", "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1",
        ], &active, |mut stdout| {
            let mut frames = Vec::with_capacity(FRAMES);
            for _ in 0..FRAMES {
                let mut frame = vec![0; size];
                stdout.read_exact(&mut frame).ok()?;
                frames.push(RgbaImage::from_raw(w, h, frame)?);
            }
            (stdout.read(&mut [0]).ok()? == 0).then_some(frames)
        })?;
        Some(Output::Animation { frames, frame_time: INTERVAL })
    }
}

// A blocked pipe must not keep a decoder alive after the pane has gone away.
fn run<T: Send>(mut cmd: Command, bytes: &[u8], args: &[&str], active: &impl Fn() -> bool,
    read: impl FnOnce(ChildStdout) -> Option<T> + Send) -> Option<T>
{
    if !active() { return None; }
    let mut child = cmd.creation_flags(0x08000000).env_remove("FFREPORT")
        .args(["-v", "error", "-max_alloc", "67108864", "-protocol_whitelist", "pipe", "-f", "mov"])
        .args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut input = child.stdin.take()?;
    let output = child.stdout.take()?;
    thread::scope(|scope| {
        let writer = scope.spawn(move || input.write_all(bytes));
        let reader = scope.spawn(move || read(output));
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return None,
                Ok(None) if active() => thread::sleep(Duration::from_millis(10)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        writer.join().ok()?.ok()?;
        reader.join().ok()?
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "requires RF_GRID_TEST_PROGRAM with fallback tools and GRID_MOCK_AVIF"]
    fn gridthumb_sequence_uses_timed_track_and_stops_when_cancelled() {
        let program = std::env::var_os("RF_GRID_TEST_PROGRAM").unwrap();
        let decoder = Decoder::bundled(Path::new(&program)).unwrap();
        let bytes = std::fs::read(std::env::var_os("GRID_MOCK_AVIF").unwrap()).unwrap();
        let start = Instant::now();
        let valid = || start.elapsed() < Duration::from_secs(8);
        let Some(Output::Animation { frames, frame_time }) = decoder.decode(&bytes, 852, 480, valid) else { panic!("no timed track") };
        assert_eq!(frames.len(), 30);
        assert_eq!(frame_time, Duration::from_millis(50));
        assert!(frames.windows(2).all(|f| f[0] != f[1]));
        assert!(decoder.decode(&bytes, 800, 480, valid).is_none());
        assert!(decoder.decode(&bytes[..bytes.len()/2], 852, 480, valid).is_none());
        assert!(decoder.decode(&bytes, 852, 480, || false).is_none());
    }
}
