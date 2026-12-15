//! 测试出口：被控端把收到的声音写成 WAV 文件（48 kHz 单声道 16 位），代替虚拟线缆。只用于验证，界面上不出现。
//!
//! 打开时起一个线程，按真实时间每 20 毫秒从 [`Playout`] 取一帧写进文件（像声卡那样由它定节奏）；
//! 句柄 drop 时停下线程、把文件头里的长度补上。同一个后端第二次打开写到 `名字-2.wav`，依次类推。

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::{FRAME, FRAME_SAMPLES, MicAvailability, MicBackend, MicOutput, Playout, SAMPLE_RATE};

/// 写 WAV 文件（16 位单声道）。
pub struct WavWriter {
    w: BufWriter<File>,
    samples: u64,
}

impl WavWriter {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let mut w = BufWriter::new(File::create(path)?);
        w.write_all(&header(0))?;
        Ok(Self { w, samples: 0 })
    }

    pub fn write(&mut self, pcm: &[i16]) -> std::io::Result<()> {
        for s in pcm {
            self.w.write_all(&s.to_le_bytes())?;
        }
        self.samples += pcm.len() as u64;
        Ok(())
    }

    /// 补上文件头里的长度，关闭文件。
    pub fn finish(mut self) -> std::io::Result<u64> {
        self.w.flush()?;
        let mut f = self.w.into_inner().map_err(|e| e.into_error())?;
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&header(self.samples))?;
        f.sync_all()?;
        Ok(self.samples)
    }
}

fn header(samples: u64) -> [u8; 44] {
    let data = (samples * 2).min(u32::MAX as u64 - 36) as u32;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data).to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    h[22..24].copy_from_slice(&1u16.to_le_bytes()); // 单声道
    h[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    h[28..32].copy_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data.to_le_bytes());
    h
}

/// 读 WAV 文件（只认本模块写的格式：48 kHz 单声道 16 位），测试和验收用。
pub fn read_wav(path: &Path) -> std::io::Result<Vec<i16>> {
    let b = std::fs::read(path)?;
    if b.len() < 44 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err(std::io::Error::other("不是 WAV 文件"));
    }
    let n = u32::from_le_bytes([b[40], b[41], b[42], b[43]]) as usize;
    let data = &b[44..(44 + n).min(b.len())];
    Ok(data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect())
}

/// 把声音写进 WAV 文件的“虚拟麦克风”。
#[derive(Debug)]
pub struct WavBackend {
    path: PathBuf,
    opened: AtomicU32,
}

impl WavBackend {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            opened: AtomicU32::new(0),
        }
    }

    /// 第 `n` 次（从 1 开始）打开时写哪个文件。
    pub fn path_for(&self, n: u32) -> PathBuf {
        if n <= 1 {
            return self.path.clone();
        }
        let stem = self
            .path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "mic".into());
        let ext = self
            .path
            .extension()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "wav".into());
        self.path.with_file_name(format!("{stem}-{n}.{ext}"))
    }
}

impl MicBackend for WavBackend {
    fn availability(&self) -> MicAvailability {
        MicAvailability::Ready(format!(
            "测试文件出口（{}）",
            self.path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        ))
    }

    fn open(&self, playout: Playout) -> Result<Box<dyn MicOutput>, String> {
        let n = self.opened.fetch_add(1, Ordering::SeqCst) + 1;
        let path = self.path_for(n);
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let mut w =
            WavWriter::create(&path).map_err(|e| format!("无法创建 {}：{e}", path.display()))?;
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let p2 = path.clone();
        let th = std::thread::Builder::new()
            .name("vv-mic-wav".into())
            .spawn(move || {
                let t0 = Instant::now();
                let mut k: u32 = 0;
                let mut f = [0i16; FRAME_SAMPLES];
                while !s2.load(Ordering::SeqCst) {
                    playout.pull_frame(&mut f);
                    if let Err(e) = w.write(&f) {
                        tracing::warn!("[麦克风] 写 {} 失败：{e}", p2.display());
                        break;
                    }
                    k += 1;
                    // 按绝对时刻走，不累积误差。
                    let due = t0 + FRAME * k;
                    let now = Instant::now();
                    if due > now {
                        std::thread::sleep((due - now).min(Duration::from_millis(100)));
                    }
                }
                match w.finish() {
                    Ok(n) => tracing::info!(
                        "[麦克风] 测试文件出口已收尾：{}（{:.2} 秒）",
                        p2.display(),
                        n as f64 / SAMPLE_RATE as f64
                    ),
                    Err(e) => tracing::warn!("[麦克风] 收尾 {} 失败：{e}", p2.display()),
                }
            })
            .map_err(|e| format!("无法创建线程：{e}"))?;
        tracing::info!(
            "[麦克风] 测试文件出口：写到 {}（开始于 Unix 时间 {} 毫秒）",
            path.display(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );
        Ok(Box::new(WavOutput {
            stop,
            thread: Some(th),
            name: format!("测试文件出口（{}）", path.display()),
        }))
    }
}

struct WavOutput {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    name: String,
}

impl MicOutput for WavOutput {
    fn device(&self) -> String {
        self.name.clone()
    }
}

impl Drop for WavOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_roundtrip_and_backend() {
        let dir = std::env::temp_dir().join(format!("vv-wav-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.wav");
        let mut w = WavWriter::create(&p).unwrap();
        w.write(&[1, -2, 3]).unwrap();
        assert_eq!(w.finish().unwrap(), 3);
        assert_eq!(read_wav(&p).unwrap(), vec![1, -2, 3]);
        assert_eq!(std::fs::metadata(&p).unwrap().len(), 44 + 6);
        // 后端：开 0.2 秒、关掉，文件里约 0.2 秒的（静音）声音；第二次写到 out-2.wav。
        let be = WavBackend::new(dir.join("out.wav"));
        assert!(matches!(be.availability(), MicAvailability::Ready(_)));
        let o = be.open(Playout::new(3)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        drop(o);
        let s = read_wav(&dir.join("out.wav")).unwrap();
        assert!((7_000..14_000).contains(&s.len()), "{}", s.len());
        assert!(s.iter().all(|&x| x == 0));
        drop(be.open(Playout::new(3)).unwrap());
        assert!(dir.join("out-2.wav").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
