// PTT 语音（M2 任务 2.2）：⌥+空格 按住录音（松开即发送，共识 #7）→
// WAV POST sidecar /transcribe → transcript 事件给 webview。
//
// 停止条件（任一满足）：快捷键松开（Released 事件）/ 能量 VAD 静音 0.8s
// （兜底：部分 macOS 版本或系统设置下 Released 不可靠）/ 上限 30s。
//
// cpal::Stream 非 Send（内含裸指针与回调）：录音全生命周期放在单个工作线程内
// （建流 → 播放 → 等停止条件 → drop 流 → 编码 → 异步 POST），Ptt 状态只保留
// 原子标志供并发访问。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tauri::{AppHandle, Emitter};

/// 静音超过该时长（秒）自动停止（PTT 兜底）
const SILENCE_STOP_S: f32 = 0.8;
/// 录音硬上限（秒），防误触长时间占用
const MAX_RECORD_S: f32 = 30.0;
/// 能量 VAD 阈值（RMS）：低于视为静音。麦克风底噪通常在 0.003-0.01
const SPEECH_THRESHOLD: f32 = 0.01;

pub struct Ptt {
    /// 是否正在录音（快捷键重复按下防抖）
    recording: Arc<AtomicBool>,
    /// 松开事件请求停止（录音中有效）
    release: Arc<AtomicBool>,
}

impl Ptt {
    pub fn new() -> Self {
        Self {
            recording: Arc::new(AtomicBool::new(false)),
            release: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 快捷键按下：开始录音（已在录则忽略）。返回 false 表示失败/已在录。
    pub fn start(&self, app: AppHandle, port: u16) -> bool {
        if self.recording.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.release.store(false, Ordering::SeqCst);
        let recording = self.recording.clone();
        let release = self.release.clone();
        std::thread::spawn(move || {
            let result = record(app.clone(), port, release);
            recording.store(false, Ordering::SeqCst);
            if let Err(e) = result {
                log::error!("PTT 录音失败: {e}");
                let _ = app.emit("ptt", serde_json::json!({ "active": false }));
                let _ = app.emit("ptt_error", serde_json::json!({ "message": e }));
            }
        });
        true
    }

    /// 快捷键松开：请求停止（未在录则忽略）。
    pub fn stop(&self) {
        if self.recording.load(Ordering::SeqCst) {
            self.release.store(true, Ordering::SeqCst);
        }
    }
}

/// 单线程录音全流程：失败返回 Err；成功（含松开发送/静音停）内部已发事件。
fn record(app: AppHandle, port: u16, release: Arc<AtomicBool>) -> Result<(), String> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or("未找到麦克风输入设备（检查系统隐私设置）")?;
    let config = device
        .default_input_config()
        .map_err(|e| format!("读取麦克风配置失败: {e}"))?;
    if config.sample_format() != cpal::SampleFormat::F32 {
        return Err("不支持的采样格式（需 f32）".into());
    }
    let sample_rate = config.sample_rate().0;
    let channels = config.channels() as usize;

    let samples: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let silence_stop = Arc::new(AtomicBool::new(false));
    let speech = Arc::new(AtomicBool::new(false));
    let last_speech: Arc<Mutex<Instant>> = Arc::new(Mutex::new(Instant::now()));

    let cb_samples = samples.clone();
    let cb_stop = silence_stop.clone();
    let cb_speech = speech.clone();
    let cb_last = last_speech.clone();

    let stream = device
        .build_input_stream(
            &config.into(),
            move |data: &[f32], _| {
                if cb_stop.load(Ordering::SeqCst) {
                    return;
                }
                let n = data.len().max(1) as f32;
                let rms = (data.iter().map(|s| s * s).sum::<f32>() / n).sqrt();
                cb_samples.lock().unwrap().extend_from_slice(data);
                if rms > SPEECH_THRESHOLD {
                    cb_speech.store(true, Ordering::SeqCst);
                    *cb_last.lock().unwrap() = Instant::now();
                } else if cb_speech.load(Ordering::SeqCst)
                    && cb_last.lock().unwrap().elapsed().as_secs_f32() > SILENCE_STOP_S
                {
                    cb_stop.store(true, Ordering::SeqCst);
                }
                let secs = cb_samples.lock().unwrap().len() as f32
                    / sample_rate as f32
                    / channels.max(1) as f32;
                if secs > MAX_RECORD_S {
                    cb_stop.store(true, Ordering::SeqCst);
                }
            },
            |e| log::error!("PTT 采集错误: {e}"),
            None,
        )
        .map_err(|e| format!("打开麦克风失败: {e}（检查系统隐私 → 麦克风权限）"))?;
    stream.play().map_err(|e| format!("启动采集失败: {e}"))?;
    let _ = app.emit("ptt", serde_json::json!({ "active": true }));

    // 等待停止条件：松开 / 静音兜底 / 上限
    while !release.load(Ordering::SeqCst) && !silence_stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(stream); // 停止采集
    let _ = app.emit("ptt", serde_json::json!({ "active": false }));

    let buf: Vec<f32> = { samples.lock().unwrap().clone() };
    let wav = encode_wav(&buf, sample_rate, channels as u16);
    if wav.len() < 44 {
        let _ = app.emit(
            "ptt_error",
            serde_json::json!({ "message": "录音过短,未捕捉到语音" }),
        );
        return Ok(());
    }
    let app2 = app.clone();
    tauri::async_runtime::spawn(async move {
        match transcribe(port, wav).await {
            Ok(text) if !text.is_empty() => {
                let _ = app2.emit("transcript", serde_json::json!({ "text": text }));
            }
            Ok(_) => {
                let _ = app2.emit(
                    "ptt_error",
                    serde_json::json!({ "message": "未识别到语音内容" }),
                );
            }
            Err(e) => {
                let _ = app2.emit("ptt_error", serde_json::json!({ "message": e }));
            }
        }
    });
    Ok(())
}

/// f32 采样 → 16-bit PCM WAV（faster_whisper decode_audio 会重采样到 16k）
fn encode_wav(samples: &[f32], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    let push_u32 = |o: &mut Vec<u8>, v: u32| o.extend_from_slice(&v.to_le_bytes());
    let push_u16 = |o: &mut Vec<u8>, v: u16| o.extend_from_slice(&v.to_le_bytes());

    out.extend_from_slice(b"RIFF");
    push_u32(&mut out, 36 + data_len);
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    push_u32(&mut out, 16);
    push_u16(&mut out, 1); // PCM
    push_u16(&mut out, channels);
    push_u32(&mut out, sample_rate);
    push_u32(&mut out, sample_rate * u32::from(channels) * 2);
    push_u16(&mut out, channels * 2);
    push_u16(&mut out, 16);
    out.extend_from_slice(b"data");
    push_u32(&mut out, data_len);
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

async fn transcribe(port: u16, wav: Vec<u8>) -> Result<String, String> {
    let part = reqwest::multipart::Part::bytes(wav)
        .file_name("utt.wav")
        .mime_str("audio/wav")
        .map_err(|e| e.to_string())?;
    let form = reqwest::multipart::Form::new().part("file", part);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;
    let url = format!("http://127.0.0.1:{port}/transcribe");
    let resp = client
        .post(&url)
        .multipart(form)
        .send()
        .await
        .map_err(|e| format!("转写请求失败: {e}"))?;
    let status = resp.status();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("转写响应解析失败: {e}"))?;
    if !status.is_success() {
        let detail = body
            .get("detail")
            .and_then(|d| d.as_str())
            .unwrap_or("未知错误");
        return Err(format!("转写失败({status}): {detail}"));
    }
    Ok(body
        .get("text")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_valid() {
        let wav = encode_wav(&[0.0, 0.5, -0.5, 1.0], 48000, 1);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        // 44 字节头 + 4 采样 × 2 字节
        assert_eq!(wav.len(), 44 + 8);
        // 采样率与声道字段
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 48000);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
    }
}
