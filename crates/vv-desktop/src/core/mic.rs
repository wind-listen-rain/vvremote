//! 麦克风在电脑上的那一半：用 cpal 采集本机麦克风（控制远程电脑时）、把对方的声音放进虚拟线缆（允许控制本机时）。
//! 编解码、抖动缓冲、收发都在 `vv_agent::mic` 里，这里只碰声卡。
//!
//! - 播放：只放进认出来的虚拟线缆（规则见 `vv_agent::mic::device`：VB-CABLE 的 “CABLE Input”、
//!   “Steam Streaming Microphone”、“BlackHole 2ch”，或设置里手动填的设备名）。**绝不放到默认扬声器**，
//!   认不出就是“没有设备”。不随软件捆绑、也不自动安装任何驱动。
//! - 采集：设置里选的输入设备（空表示跟随系统默认）。cpal 没有回声消除，所以界面上建议戴耳机。
//!
//! 声音内容不进日志；日志里只有开关、设备名和统计。

use std::sync::{Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use vv_agent::mic::device::{is_default_output, pick_cable};
use vv_agent::{MicAvailability, MicBackend, MicInput, MicOutput, Playout};

/// 本机的声音设备（设置页的下拉框、被控端的设备识别用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDevices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub default_input: Option<String>,
    pub default_output: Option<String>,
}

fn name_of(d: &cpal::Device) -> Option<String> {
    d.description()
        .ok()
        .map(|x| x.name().to_string())
        .filter(|n| !n.trim().is_empty())
}

/// 列出本机的输入、输出设备（要几十到几百毫秒，别在界面线程上频繁调用）。
pub fn list_devices() -> AudioDevices {
    let host = cpal::default_host();
    let mut d = AudioDevices {
        default_input: host.default_input_device().as_ref().and_then(name_of),
        default_output: host.default_output_device().as_ref().and_then(name_of),
        ..Default::default()
    };
    if let Ok(it) = host.input_devices() {
        d.inputs = it.filter_map(|x| name_of(&x)).collect();
    }
    if let Ok(it) = host.output_devices() {
        d.outputs = it.filter_map(|x| name_of(&x)).collect();
    }
    d.inputs.dedup();
    d.outputs.dedup();
    d
}

/// 被控端的虚拟麦克风设备找得怎样（界面上显示）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CableStatus {
    /// 认出来的设备名（没有时为 `None`）。
    pub device: Option<String>,
    /// 它同时是系统的默认播放设备（电脑的所有声音都会进到这个“麦克风”里）。
    pub is_default_output: bool,
}

/// 按设置里手动填的设备名（空表示自动识别）找虚拟线缆。
pub fn cable_status(manual: &str) -> CableStatus {
    let d = list_devices();
    match pick_cable(&d.outputs, Some(manual)) {
        Some(i) => CableStatus {
            is_default_output: is_default_output(&d.outputs[i], d.default_output.as_deref()),
            device: Some(d.outputs[i].clone()),
        },
        None => CableStatus::default(),
    }
}

/// 被控端：把对方的麦克风声音放进本机的虚拟线缆。开关和手动设备名跟着设置走（[`HostMicBackend::set`]）。
#[derive(Debug)]
pub struct HostMicBackend {
    cfg: Mutex<(bool, String)>,
}

impl HostMicBackend {
    pub fn new(allow: bool, manual: &str) -> Self {
        Self {
            cfg: Mutex::new((allow, manual.trim().to_string())),
        }
    }

    /// 改设置；返回设备名是否变了（变了的话正在播放的要重开）。
    pub fn set(&self, allow: bool, manual: &str) -> bool {
        let mut g = self.cfg.lock().expect("锁中毒");
        let changed = g.1 != manual.trim();
        *g = (allow, manual.trim().to_string());
        changed
    }

    fn get(&self) -> (bool, String) {
        self.cfg.lock().expect("锁中毒").clone()
    }
}

impl MicBackend for HostMicBackend {
    fn availability(&self) -> MicAvailability {
        let (allow, manual) = self.get();
        if !allow {
            return MicAvailability::Off;
        }
        match cable_status(&manual).device {
            Some(d) => MicAvailability::Ready(d),
            None => MicAvailability::NoDevice,
        }
    }

    fn open(&self, playout: Playout) -> Result<Box<dyn MicOutput>, String> {
        let (_, manual) = self.get();
        let host = cpal::default_host();
        let devices: Vec<cpal::Device> = host
            .output_devices()
            .map_err(|e| format!("列不出播放设备：{e}"))?
            .collect();
        let names: Vec<String> = devices
            .iter()
            .map(|d| name_of(d).unwrap_or_default())
            .collect();
        let i = pick_cable(&names, Some(&manual)).ok_or("没有虚拟麦克风设备")?;
        let dev = &devices[i];
        let name = names[i].clone();
        let (config, fmt) = pick_config(dev, false)?;
        tracing::info!(
            "[麦克风] 打开「{name}」：{} Hz、{} 声道、{fmt:?}",
            config.sample_rate,
            config.channels
        );
        let stream = match fmt {
            SampleFormat::F32 => build_output::<f32>(dev, &config, &playout),
            SampleFormat::I16 => build_output::<i16>(dev, &config, &playout),
            SampleFormat::I32 => build_output::<i32>(dev, &config, &playout),
            SampleFormat::U16 => build_output::<u16>(dev, &config, &playout),
            other => Err(format!("不支持的采样格式 {other:?}")),
        }?;
        stream.play().map_err(|e| format!("无法开始播放：{e}"))?;
        Ok(Box::new(CpalOutput {
            _stream: stream,
            name,
        }))
    }
}

/// 选格式：48 kHz 能用就用 48 kHz（免得换算采样率），否则用设备的默认格式；采样类型优先浮点。
fn pick_config(
    dev: &cpal::Device,
    input: bool,
) -> Result<(cpal::StreamConfig, SampleFormat), String> {
    let ranges: Vec<cpal::SupportedStreamConfigRange> = if input {
        dev.supported_input_configs().map(|i| i.collect())
    } else {
        dev.supported_output_configs().map(|i| i.collect())
    }
    .unwrap_or_default();
    let ok_fmt = |f: SampleFormat| {
        matches!(
            f,
            SampleFormat::F32 | SampleFormat::I16 | SampleFormat::I32 | SampleFormat::U16
        )
    };
    let mut best: Option<cpal::SupportedStreamConfig> = None;
    for r in ranges {
        if !ok_fmt(r.sample_format()) {
            continue;
        }
        if let Some(c) = r.try_with_sample_rate(vv_agent::mic::SAMPLE_RATE) {
            let better = match &best {
                None => true,
                // 优先浮点、声道少的。
                Some(b) => {
                    (c.sample_format() == SampleFormat::F32) as u8 * 10 + (c.channels() <= 2) as u8
                        > (b.sample_format() == SampleFormat::F32) as u8 * 10
                            + (b.channels() <= 2) as u8
                }
            };
            if better {
                best = Some(c);
            }
        }
    }
    let c = match best {
        Some(c) => c,
        None => {
            let d = if input {
                dev.default_input_config()
            } else {
                dev.default_output_config()
            }
            .map_err(|e| format!("读不到设备的格式：{e}"))?;
            if !ok_fmt(d.sample_format()) {
                return Err(format!("不支持的采样格式 {:?}", d.sample_format()));
            }
            d
        }
    };
    Ok((c.config(), c.sample_format()))
}

fn build_output<T>(
    dev: &cpal::Device,
    config: &cpal::StreamConfig,
    playout: &Playout,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let mut reader = playout.reader(config.sample_rate, config.channels);
    let mut tmp: Vec<f32> = Vec::new();
    dev.build_output_stream::<T, _, _>(
        *config,
        move |out: &mut [T], _| {
            tmp.resize(out.len(), 0.0);
            reader.fill_f32(&mut tmp);
            for (o, v) in out.iter_mut().zip(tmp.iter()) {
                *o = T::from_sample(*v);
            }
        },
        |e| tracing::warn!("[麦克风] 播放出错：{e}"),
        None,
    )
    .map_err(|e| format!("无法打开设备：{e}"))
}

struct CpalOutput {
    _stream: cpal::Stream,
    name: String,
}

impl MicOutput for CpalOutput {
    fn device(&self) -> String {
        self.name.clone()
    }
}

/// 正在采集的本机麦克风。drop 时停止采集、释放麦克风。
pub struct Capture {
    _stream: cpal::Stream,
    pub device: String,
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture")
            .field("device", &self.device)
            .finish()
    }
}

/// 开始采集：`name` 是设置里选的输入设备（空表示系统默认；选的设备不在了也用系统默认），声音交给 `input`。
pub fn start_capture(name: &str, input: MicInput) -> Result<Capture, String> {
    let host = cpal::default_host();
    let wanted = name.trim();
    let mut dev = None;
    if !wanted.is_empty()
        && let Ok(it) = host.input_devices()
    {
        dev = it
            .into_iter()
            .find(|d| name_of(d).as_deref() == Some(wanted));
        if dev.is_none() {
            tracing::info!("[麦克风] 设置里选的输入设备不在了，改用系统默认");
        }
    }
    let dev = match dev {
        Some(d) => d,
        None => host
            .default_input_device()
            .ok_or("这台电脑没有麦克风（找不到输入设备）")?,
    };
    let device = name_of(&dev).unwrap_or_else(|| "系统默认麦克风".into());
    let (config, fmt) = pick_config(&dev, true)?;
    tracing::info!(
        "[麦克风] 采集「{device}」：{} Hz、{} 声道、{fmt:?}",
        config.sample_rate,
        config.channels
    );
    let stream = match fmt {
        SampleFormat::F32 => build_input::<f32>(&dev, &config, input),
        SampleFormat::I16 => build_input::<i16>(&dev, &config, input),
        SampleFormat::I32 => build_input::<i32>(&dev, &config, input),
        SampleFormat::U16 => build_input::<u16>(&dev, &config, input),
        other => Err(format!("不支持的采样格式 {other:?}")),
    }?;
    stream.play().map_err(|e| format!("无法开始录音：{e}"))?;
    Ok(Capture {
        _stream: stream,
        device,
    })
}

fn build_input<T>(
    dev: &cpal::Device,
    config: &cpal::StreamConfig,
    input: MicInput,
) -> Result<cpal::Stream, String>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let (ch, rate) = (config.channels, config.sample_rate);
    let mut tmp: Vec<f32> = Vec::new();
    let err_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    dev.build_input_stream::<T, _, _>(
        *config,
        move |data: &[T], _| {
            tmp.clear();
            tmp.extend(data.iter().map(|s| s.to_sample::<f32>()));
            input.push_f32(&tmp, ch, rate);
        },
        move |e| {
            if !err_once.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!("[麦克风] 录音出错：{e}");
            }
        },
        None,
    )
    .map_err(|e| format!("无法打开麦克风：{e}"))
}
