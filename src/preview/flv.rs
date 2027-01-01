//! FLV 预览：把 FLV 直播流转封装为同源 HLS 分片。
//!
//! 只做转封装，不做转码。支持 H.264 视频与 AAC 音频。
//! 按关键帧切片，切片窗口放在内存里。没有上游转码，资源占用很低。

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use tracing::warn;

use crate::preview::{native::stream_client, target::ResolvedTarget};

/// 预览切片目标时长。预览要尽快出画面，所以比正式转封装短。
const TARGET_SECS: f64 = 2.0;
/// 清单保留的分片数量。6 × 2 秒约 12 秒窗口。
const WINDOW_SEGS: usize = 6;
/// 无访问后回收会话的时长。
const IDLE: Duration = Duration::from_secs(90);
/// 单个 FLV tag 大小上限。防止异常数据占用内存。
const MAX_TAG_BYTES: usize = 16 * 1024 * 1024;
/// FLV 头偏移上限。上游给的偏移异常时丢弃连接，避免缓冲区无限增长。
const MAX_HEADER_OFFSET: usize = 64 * 1024;
/// 上游重连退避。
const BACKOFF_MS: &[u64] = &[200, 1000, 2000];

const PMT_PID: u16 = 0x1000;
const VIDEO_PID: u16 = 0x0100;
const AUDIO_PID: u16 = 0x0101;

#[derive(Clone)]
struct Seg {
    name: String,
    duration: f64,
    data: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Inner {
    next_seq: u64,
    window: VecDeque<Seg>,
}

/// 一个 FLV 预览转封装会话。
pub struct Session {
    id: String,
    inner: Mutex<Inner>,
    last: Mutex<Instant>,
    stop: AtomicBool,
    notify: tokio::sync::Notify,
}

impl Session {
    fn touch(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    fn idle_for(&self) -> Duration {
        self.last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    fn is_ready(&self) -> bool {
        !self
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .window
            .is_empty()
    }

    /// 等第一个切片产出。超时返回 `false`。
    pub async fn wait_ready(&self, timeout: Duration) -> bool {
        let result = tokio::time::timeout(timeout, async {
            loop {
                let notified = self.notify.notified();
                if self.is_ready() {
                    break;
                }
                notified.await;
            }
        })
        .await;
        result.is_ok() && self.is_ready()
    }

    /// 生成当前 HLS 清单。没有分片时返回 `None`。
    pub fn playlist(&self, self_base: &str) -> Option<String> {
        self.touch();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.window.is_empty() {
            return None;
        }
        let first = inner.next_seq.saturating_sub(inner.window.len() as u64);
        let longest = inner
            .window
            .iter()
            .map(|seg| seg.duration)
            .fold(TARGET_SECS, f64::max);
        let target = longest.ceil().max(1.0) as u64;
        let base = self_base.trim_end_matches('/');
        let mut body = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-MEDIA-SEQUENCE:{first}\n#EXT-X-INDEPENDENT-SEGMENTS\n"
        );
        for seg in &inner.window {
            body.push_str(&format!(
                "#EXTINF:{:.3},\n{base}/api/preview/{}/item/{}\n",
                seg.duration, self.id, seg.name
            ));
        }
        Some(body)
    }

    /// 读取清单里出现过的切片。
    pub fn segment(&self, name: &str) -> Option<Vec<u8>> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seg = inner.window.iter().find(|seg| seg.name == name)?;
        let data = seg.data.clone();
        drop(inner);
        self.touch();
        Some((*data).clone())
    }
}

/// FLV 预览会话管理器。
#[derive(Default)]
pub struct Manager {
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    janitor: AtomicBool,
}

impl Manager {
    pub fn new() -> Self {
        Self::default()
    }

    /// 取得或创建会话。已有会话时只刷新访问时间。
    pub fn ensure(self: &Arc<Self>, sid: &str, target: ResolvedTarget) -> Arc<Session> {
        if let Some(session) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .cloned()
        {
            session.touch();
            return session;
        }
        let session = Arc::new(Session {
            id: sid.to_string(),
            inner: Mutex::new(Inner::default()),
            last: Mutex::new(Instant::now()),
            stop: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        });
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = sessions.get(sid).cloned() {
                existing.touch();
                return existing;
            }
            sessions.insert(sid.to_string(), session.clone());
        }
        spawn_reader(session.clone(), target);
        self.ensure_janitor();
        session
    }

    pub fn get(&self, sid: &str) -> Option<Arc<Session>> {
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .cloned()?;
        session.touch();
        Some(session)
    }

    /// 停止并移除会话。
    pub fn remove(&self, sid: &str) -> bool {
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(sid);
        if let Some(session) = &removed {
            session.stop.store(true, Ordering::SeqCst);
            session.notify.notify_waiters();
        }
        removed.is_some()
    }

    fn ensure_janitor(self: &Arc<Self>) {
        if self.janitor.swap(true, Ordering::SeqCst) {
            return;
        }
        let manager = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let stale: Vec<Arc<Session>> = {
                    let mut sessions = manager.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    let keys: Vec<String> = sessions
                        .iter()
                        .filter(|(_, session)| session.idle_for() > IDLE)
                        .map(|(key, _)| key.clone())
                        .collect();
                    keys.into_iter()
                        .filter_map(|key| sessions.remove(&key))
                        .collect()
                };
                for session in stale {
                    session.stop.store(true, Ordering::SeqCst);
                    session.notify.notify_waiters();
                }
            }
        });
    }
}

/// 写入一条切片，并裁剪窗口。
fn cut(session: &Session, data: Vec<u8>, duration: f64) {
    if data.is_empty() {
        return;
    }
    let data = Arc::new(data);
    let mut inner = session.inner.lock().unwrap_or_else(|e| e.into_inner());
    let seq = inner.next_seq;
    let name = format!("seg_{seq:012}.ts");
    inner.next_seq += 1;
    inner.window.push_back(Seg {
        name,
        duration: duration.max(0.1),
        data,
    });
    while inner.window.len() > WINDOW_SEGS {
        inner.window.pop_front();
    }
    drop(inner);
    session.notify.notify_waiters();
}

/// 起上游读取与转封装任务。
fn spawn_reader(session: Arc<Session>, target: ResolvedTarget) {
    tokio::spawn(async move {
        let client = stream_client(target.proxy.as_ref());
        let mut remuxer = Remuxer::new();
        let mut attempt = 0usize;
        loop {
            if session.stop.load(Ordering::SeqCst) || session.idle_for() > IDLE {
                break;
            }
            let mut request = client.get(&target.url);
            for (name, value) in &target.headers {
                request = request.header(name.as_str(), value.as_str());
            }
            let response = match request.send().await {
                Ok(response) if response.status().is_success() => response,
                Ok(response) => {
                    warn!(status = %response.status(), "FLV 预览上游状态异常");
                    let delay = backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    continue;
                }
                Err(error) => {
                    warn!(error = %error.without_url(), "FLV 预览上游连接失败");
                    let delay = backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    continue;
                }
            };
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            if crate::proxy::modes::is_html_content_type(&content_type)
                || content_type.contains("json")
                || content_type.contains("javascript")
                || content_type.contains("xml")
            {
                warn!(content_type = %content_type, "FLV 预览上游是文本页面");
                let delay = backoff(attempt);
                attempt = attempt.saturating_add(1);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                continue;
            }
            let mut parser = FlvParser::new();
            let mut stream = response.bytes_stream();
            let mut stopped = false;
            let mut sniff = Vec::new();
            let mut pending = Vec::new();
            let mut decided = false;
            let mut rejected = false;
            while let Some(chunk) = stream.next().await {
                if session.stop.load(Ordering::SeqCst) || session.idle_for() > IDLE {
                    stopped = true;
                    break;
                }
                match chunk {
                    Ok(bytes) => {
                        if bytes.is_empty() {
                            continue;
                        }
                        if !decided {
                            let room = crate::proxy::modes::SNIFF_BYTES.saturating_sub(sniff.len());
                            let take = bytes.len().min(room);
                            sniff.extend_from_slice(&bytes[..take]);
                            pending.push(bytes);
                            if sniff.len() >= crate::proxy::modes::SNIFF_BYTES {
                                decided = true;
                                if crate::proxy::modes::looks_like_text(&sniff) {
                                    warn!("FLV 预览上游返回文本错误页");
                                    rejected = true;
                                    break;
                                }
                                attempt = 0;
                                for part in pending.drain(..) {
                                    parser.push(part.as_ref(), &mut |event| {
                                        remuxer.handle(event, &session)
                                    });
                                }
                            }
                        } else {
                            parser.push(&bytes, &mut |event| remuxer.handle(event, &session));
                        }
                    }
                    Err(error) => {
                        if !decided {
                            decided = true;
                            if !sniff.is_empty() && crate::proxy::modes::looks_like_text(&sniff) {
                                warn!("FLV 预览上游返回文本错误页");
                                rejected = true;
                            } else {
                                attempt = 0;
                                for part in pending.drain(..) {
                                    parser.push(part.as_ref(), &mut |event| {
                                        remuxer.handle(event, &session)
                                    });
                                }
                            }
                        }
                        warn!(error = %error.without_url(), "FLV 预览读取中断");
                        break;
                    }
                }
            }
            if !stopped && !decided && !rejected {
                if !sniff.is_empty() && crate::proxy::modes::looks_like_text(&sniff) {
                    warn!("FLV 预览上游返回文本错误页");
                } else {
                    attempt = 0;
                    for part in pending.drain(..) {
                        parser.push(part.as_ref(), &mut |event| remuxer.handle(event, &session));
                    }
                }
            }
            remuxer.finish_stream(&session);
            if stopped {
                break;
            }
            let delay = backoff(attempt);
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    });
}

fn backoff(attempt: usize) -> u64 {
    BACKOFF_MS
        .get(attempt.min(BACKOFF_MS.len() - 1))
        .copied()
        .unwrap_or(1000)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AvcConfig {
    nal_len: usize,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AacConfig {
    profile: u8,
    sample_rate_index: u8,
    channels: u8,
}

enum FlvEvent {
    VideoConfig(AvcConfig),
    Video {
        ts_ms: u32,
        key: bool,
        cts_ms: i32,
        data: Vec<u8>,
    },
    AudioConfig(AacConfig),
    Audio {
        ts_ms: u32,
        data: Vec<u8>,
    },
}

/// FLV tag 解析器。连接重建时新建一个实例。
struct FlvParser {
    buffer: Vec<u8>,
    header_done: bool,
}

impl FlvParser {
    fn new() -> Self {
        Self {
            buffer: Vec::new(),
            header_done: false,
        }
    }

    fn push(&mut self, chunk: &[u8], handle: &mut impl FnMut(FlvEvent)) {
        self.buffer.extend_from_slice(chunk);
        if !self.header_done {
            if self.buffer.len() < 9 {
                return;
            }
            if &self.buffer[0..3] != b"FLV" {
                self.buffer.clear();
                return;
            }
            let data_offset = u32::from_be_bytes([
                self.buffer[5],
                self.buffer[6],
                self.buffer[7],
                self.buffer[8],
            ]) as usize;
            if data_offset > MAX_HEADER_OFFSET {
                self.buffer.clear();
                return;
            }
            let start = data_offset.max(9) + 4;
            if self.buffer.len() < start {
                return;
            }
            self.buffer.drain(..start);
            self.header_done = true;
        }
        loop {
            if self.buffer.len() < 11 {
                break;
            }
            let tag_type = self.buffer[0];
            let data_size = ((self.buffer[1] as usize) << 16)
                | ((self.buffer[2] as usize) << 8)
                | self.buffer[3] as usize;
            if data_size > MAX_TAG_BYTES {
                self.buffer.clear();
                self.header_done = false;
                break;
            }
            let total = 11 + data_size + 4;
            if self.buffer.len() < total {
                break;
            }
            let ts_ms = ((self.buffer[4] as u32) << 16)
                | ((self.buffer[5] as u32) << 8)
                | (self.buffer[6] as u32)
                | ((self.buffer[7] as u32) << 24);
            let payload = self.buffer[11..11 + data_size].to_vec();
            self.buffer.drain(..total);
            match tag_type {
                8 => parse_audio_tag(&payload, ts_ms, handle),
                9 => parse_video_tag(&payload, ts_ms, handle),
                _ => {}
            }
        }
    }
}

fn parse_video_tag(payload: &[u8], ts_ms: u32, handle: &mut impl FnMut(FlvEvent)) {
    if payload.len() < 5 {
        return;
    }
    let frame_type = payload[0] >> 4;
    let codec = payload[0] & 0x0f;
    if codec != 7 {
        return;
    }
    let packet_type = payload[1];
    let raw_cts = ((payload[2] as i32) << 16)
        | ((payload[3] as i32) << 8)
        | payload[4] as i32;
    let cts_ms = if raw_cts & 0x80_0000 != 0 {
        raw_cts - 0x100_0000
    } else {
        raw_cts
    };
    if packet_type == 0 {
        if let Some(config) = parse_avc_config(&payload[5..]) {
            handle(FlvEvent::VideoConfig(config));
        }
    } else if packet_type == 1 && payload.len() > 5 {
        handle(FlvEvent::Video {
            ts_ms,
            key: frame_type == 1,
            cts_ms,
            data: payload[5..].to_vec(),
        });
    }
}

fn parse_audio_tag(payload: &[u8], ts_ms: u32, handle: &mut impl FnMut(FlvEvent)) {
    if payload.len() < 2 {
        return;
    }
    let format = payload[0] >> 4;
    if format != 10 {
        return;
    }
    let packet_type = payload[1];
    if packet_type == 0 {
        if let Some(config) = parse_aac_config(&payload[2..]) {
            handle(FlvEvent::AudioConfig(config));
        }
    } else if packet_type == 1 && payload.len() > 2 {
        handle(FlvEvent::Audio {
            ts_ms,
            data: payload[2..].to_vec(),
        });
    }
}

fn parse_avc_config(data: &[u8]) -> Option<AvcConfig> {
    if data.len() < 7 {
        return None;
    }
    let nal_len = ((data[4] & 0x03) as usize) + 1;
    let sps_count = (data[5] & 0x1f) as usize;
    let mut index = 6;
    let mut sps = Vec::new();
    for _ in 0..sps_count {
        if index + 2 > data.len() {
            return None;
        }
        let len = u16::from_be_bytes([data[index], data[index + 1]]) as usize;
        index += 2;
        if index + len > data.len() {
            return None;
        }
        sps.push(data[index..index + len].to_vec());
        index += len;
    }
    if index >= data.len() {
        return None;
    }
    let pps_count = data[index] as usize;
    index += 1;
    let mut pps = Vec::new();
    for _ in 0..pps_count {
        if index + 2 > data.len() {
            return None;
        }
        let len = u16::from_be_bytes([data[index], data[index + 1]]) as usize;
        index += 2;
        if index + len > data.len() {
            return None;
        }
        pps.push(data[index..index + len].to_vec());
        index += len;
    }
    if sps.is_empty() || pps.is_empty() {
        return None;
    }
    Some(AvcConfig { nal_len, sps, pps })
}

fn parse_aac_config(data: &[u8]) -> Option<AacConfig> {
    if data.len() < 2 {
        return None;
    }
    let object_type = (data[0] >> 3) & 0x1f;
    if object_type == 0 || object_type == 31 {
        return None;
    }
    let sample_rate_index = ((data[0] & 0x07) << 1) | ((data[1] >> 7) & 0x01);
    let channels = (data[1] >> 3) & 0x0f;
    Some(AacConfig {
        profile: (object_type - 1) & 0x03,
        sample_rate_index: sample_rate_index & 0x0f,
        channels: channels & 0x07,
    })
}

/// 把 AVCC 长度前缀的 NAL 转为 Annex B。关键帧前补 SPS 与 PPS。
fn annexb_from_avcc(data: &[u8], config: &AvcConfig, prepend_params: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    if prepend_params {
        for nal in config.sps.iter().chain(config.pps.iter()) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
    }
    let nal_len = config.nal_len.clamp(1, 4);
    let mut index = 0;
    while index + nal_len <= data.len() {
        let mut len = 0usize;
        for _ in 0..nal_len {
            len = (len << 8) | data[index] as usize;
            index += 1;
        }
        if len == 0 {
            continue;
        }
        if index + len > data.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[index..index + len]);
        index += len;
    }
    out
}

fn adts_header(config: &AacConfig, payload_len: usize) -> Option<[u8; 7]> {
    let frame_len = payload_len + 7;
    if frame_len > 0x1fff {
        return None;
    }
    let profile = config.profile & 0x03;
    let rate = config.sample_rate_index & 0x0f;
    let channels = config.channels & 0x07;
    Some([
        0xff,
        0xf1,
        (profile << 6) | (rate << 2) | (channels >> 2),
        ((channels & 0x03) << 6) | ((frame_len >> 11) as u8 & 0x03),
        (frame_len >> 3) as u8,
        ((frame_len & 0x07) << 5) as u8 | 0x1f,
        0xfc,
    ])
}

/// MPEG-2 CRC32。用于 PAT 与 PMT 段。
fn crc32_mpeg2(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn push_crc(data: &mut Vec<u8>) {
    let crc = crc32_mpeg2(data);
    data.extend_from_slice(&crc.to_be_bytes());
}

fn build_pat() -> Vec<u8> {
    let mut section = vec![
        0x00,
        0xb0,
        0x0d,
        0x00,
        0x01,
        0xc1,
        0x00,
        0x00,
        0x00,
        0x01,
        0xe0 | ((PMT_PID >> 8) as u8 & 0x1f),
        PMT_PID as u8,
    ];
    push_crc(&mut section);
    section
}

fn build_pmt() -> Vec<u8> {
    let mut section = vec![
        0x02,
        0xb0,
        0x17,
        0x00,
        0x01,
        0xc1,
        0x00,
        0x00,
        0xe0 | ((VIDEO_PID >> 8) as u8 & 0x1f),
        VIDEO_PID as u8,
        0xf0,
        0x00,
    ];
    for (stream_type, pid) in [(0x1b, VIDEO_PID), (0x0f, AUDIO_PID)] {
        section.push(stream_type);
        section.push(0xe0 | ((pid >> 8) as u8 & 0x1f));
        section.push(pid as u8);
        section.push(0xf0);
        section.push(0x00);
    }
    push_crc(&mut section);
    section
}

fn write_psi(out: &mut Vec<u8>, pid: u16, cc: &mut u8, section: &[u8]) {
    let mut payload = Vec::with_capacity(1 + section.len());
    payload.push(0x00);
    payload.extend_from_slice(section);
    out.push(0x47);
    out.push(0x40 | ((pid >> 8) as u8 & 0x1f));
    out.push(pid as u8);
    let remaining = 184usize.saturating_sub(payload.len());
    if remaining > 0 {
        out.push(0x30 | (*cc & 0x0f));
        *cc = (*cc + 1) & 0x0f;
        out.push((remaining - 1) as u8);
        if remaining > 1 {
            out.push(0x00);
            for _ in 1..(remaining - 1) {
                out.push(0xff);
            }
        }
    } else {
        out.push(0x10 | (*cc & 0x0f));
        *cc = (*cc + 1) & 0x0f;
    }
    out.extend_from_slice(&payload);
}

fn write_timestamp(out: &mut Vec<u8>, value: u64, prefix: u8) {
    let value = value & 0x1_ffff_ffff;
    out.push((prefix << 4) | (((value >> 30) as u8 & 0x07) << 1) | 1);
    out.push((value >> 22) as u8);
    out.push((((value >> 15) as u8 & 0x7f) << 1) | 1);
    out.push((value >> 7) as u8);
    out.push(((value as u8 & 0x7f) << 1) | 1);
}

fn build_pes(stream_id: u8, pts: u64, dts: Option<u64>, payload: &[u8]) -> Vec<u8> {
    let has_dts = dts.is_some();
    let header_len = if has_dts { 10 } else { 5 };
    let mut out = Vec::with_capacity(14 + header_len + payload.len());
    out.extend_from_slice(&[0x00, 0x00, 0x01, stream_id]);
    let total = 3 + header_len + payload.len();
    let length = if total <= 0xffff { total as u16 } else { 0 };
    out.extend_from_slice(&length.to_be_bytes());
    out.push(0x80);
    out.push(if has_dts { 0xc0 } else { 0x80 });
    out.push(header_len as u8);
    write_timestamp(&mut out, pts, if has_dts { 0x03 } else { 0x02 });
    if let Some(dts) = dts {
        write_timestamp(&mut out, dts, 0x01);
    }
    out.extend_from_slice(payload);
    out
}

fn write_ts_payload(
    out: &mut Vec<u8>,
    pid: u16,
    cc: &mut u8,
    payload: &[u8],
    pcr: Option<u64>,
) {
    let mut offset = 0usize;
    let mut first = true;
    while offset < payload.len() {
        let remaining = payload.len() - offset;
        let need_pcr = first && pcr.is_some();
        let max_chunk = if need_pcr { 176 } else { 184 };
        let chunk = remaining.min(max_chunk);
        let adaptation_body = 183usize.saturating_sub(chunk);
        out.push(0x47);
        out.push(if first { 0x40 } else { 0x00 } | ((pid >> 8) as u8 & 0x1f));
        out.push(pid as u8);
        if chunk < 184 || need_pcr {
            out.push(0x30 | (*cc & 0x0f));
            *cc = (*cc + 1) & 0x0f;
            out.push(adaptation_body as u8);
            if adaptation_body > 0 {
                if let Some(pcr) = pcr.filter(|_| need_pcr) {
                    out.push(0x10);
                    let base = pcr & 0x1_ffff_ffff;
                    out.push((base >> 25) as u8);
                    out.push((base >> 17) as u8);
                    out.push((base >> 9) as u8);
                    out.push((base >> 1) as u8);
                    out.push(((base as u8 & 1) << 7) | 0x7e);
                    out.push(0x00);
                    for _ in 7..adaptation_body {
                        out.push(0xff);
                    }
                } else {
                    out.push(0x00);
                    for _ in 1..adaptation_body {
                        out.push(0xff);
                    }
                }
            }
        } else {
            out.push(0x10 | (*cc & 0x0f));
            *cc = (*cc + 1) & 0x0f;
        }
        out.extend_from_slice(&payload[offset..offset + chunk]);
        offset += chunk;
        first = false;
    }
}

#[derive(Default)]
struct TsMuxer {
    pat_cc: u8,
    pmt_cc: u8,
    video_cc: u8,
    audio_cc: u8,
}

impl TsMuxer {
    fn write_program(&mut self, out: &mut Vec<u8>) {
        write_psi(out, 0, &mut self.pat_cc, &build_pat());
        write_psi(out, PMT_PID, &mut self.pmt_cc, &build_pmt());
    }

    fn write_video(&mut self, out: &mut Vec<u8>, pts: u64, dts: u64, es: &[u8]) {
        let dts_arg = (pts != dts).then_some(dts);
        let pes = build_pes(0xe0, pts, dts_arg, es);
        write_ts_payload(out, VIDEO_PID, &mut self.video_cc, &pes, Some(dts));
    }

    fn write_audio(&mut self, out: &mut Vec<u8>, pts: u64, es: &[u8]) {
        let pes = build_pes(0xc0, pts, None, es);
        write_ts_payload(out, AUDIO_PID, &mut self.audio_cc, &pes, None);
    }
}

struct Remuxer {
    avc: Option<AvcConfig>,
    aac: Option<AacConfig>,
    mux: TsMuxer,
    current: Vec<u8>,
    seg_start_ms: Option<u64>,
    last_max_ms: Option<u64>,
    offset_ms: u64,
    target_secs: f64,
}

impl Remuxer {
    fn new() -> Self {
        Self {
            avc: None,
            aac: None,
            mux: TsMuxer::default(),
            current: Vec::new(),
            seg_start_ms: None,
            last_max_ms: None,
            offset_ms: 0,
            target_secs: TARGET_SECS,
        }
    }

    /// 规整 FLV 毫秒时间戳。上游重连后时间戳归零时，把新流接到旧流之后。
    fn normalize(&mut self, raw_ms: u32) -> u64 {
        let raw = raw_ms as u64;
        let mut effective = raw + self.offset_ms;
        if let Some(last) = self.last_max_ms {
            if effective + 1_000 < last {
                let delta = last + 40 - effective;
                self.offset_ms += delta;
                effective += delta;
            }
        }
        if self.last_max_ms.map(|last| effective > last).unwrap_or(true) {
            self.last_max_ms = Some(effective);
        }
        effective
    }

    fn start_segment(&mut self) {
        self.current.clear();
        self.mux.write_program(&mut self.current);
    }

    fn handle(&mut self, event: FlvEvent, session: &Session) {
        match event {
            FlvEvent::VideoConfig(config) => self.avc = Some(config),
            FlvEvent::AudioConfig(config) => self.aac = Some(config),
            FlvEvent::Video {
                ts_ms,
                key,
                cts_ms,
                data,
            } => {
                let Some(avc) = self.avc.clone() else {
                    return;
                };
                let effective = self.normalize(ts_ms);
                let dts = effective * 90;
                let pts_signed = dts as i128 + cts_ms as i128 * 90;
                let pts = if pts_signed < 0 {
                    0
                } else {
                    pts_signed as u64 & 0x1_ffff_ffff
                };
                let dts = dts & 0x1_ffff_ffff;
                let es = annexb_from_avcc(&data, &avc, key);
                if es.is_empty() {
                    return;
                }
                if key {
                    if let Some(start) = self.seg_start_ms {
                        let elapsed = (effective.saturating_sub(start)) as f64 / 1000.0;
                        if elapsed >= self.target_secs && !self.current.is_empty() {
                            let data = std::mem::take(&mut self.current);
                            cut(session, data, elapsed);
                            self.start_segment();
                            self.seg_start_ms = Some(effective);
                        }
                    } else {
                        self.start_segment();
                        self.seg_start_ms = Some(effective);
                    }
                }
                if self.seg_start_ms.is_none() {
                    return;
                }
                self.mux.write_video(&mut self.current, pts, dts, &es);
            }
            FlvEvent::Audio { ts_ms, data } => {
                if self.seg_start_ms.is_none() {
                    return;
                }
                let Some(aac) = self.aac else {
                    return;
                };
                let Some(header) = adts_header(&aac, data.len()) else {
                    return;
                };
                let effective = self.normalize(ts_ms);
                let pts = (effective * 90) & 0x1_ffff_ffff;
                let mut es = Vec::with_capacity(7 + data.len());
                es.extend_from_slice(&header);
                es.extend_from_slice(&data);
                self.mux.write_audio(&mut self.current, pts, &es);
            }
        }
    }

    /// 连接结束时把当前未满的切片也交出去，避免首片等太久。
    fn finish_stream(&mut self, session: &Session) {
        if let (Some(start), Some(last)) = (self.seg_start_ms, self.last_max_ms) {
            let elapsed = (last.saturating_sub(start)) as f64 / 1000.0;
            if elapsed > 0.1 && !self.current.is_empty() {
                let data = std::mem::take(&mut self.current);
                cut(session, data, elapsed);
            }
        }
        self.current.clear();
        self.seg_start_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(tag_type: u8, ts_ms: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(11 + payload.len() + 4);
        out.push(tag_type);
        out.push((payload.len() >> 16) as u8);
        out.push((payload.len() >> 8) as u8);
        out.push(payload.len() as u8);
        out.push((ts_ms >> 16) as u8);
        out.push((ts_ms >> 8) as u8);
        out.push(ts_ms as u8);
        out.push((ts_ms >> 24) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(payload);
        out.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        out
    }

    fn flv_header() -> Vec<u8> {
        let mut out = vec![b'F', b'L', b'V', 0x01, 0x05, 0, 0, 0, 9];
        out.extend_from_slice(&0u32.to_be_bytes());
        out
    }

    fn avc_config_tag(ts_ms: u32) -> Vec<u8> {
        let sps = [0x67, 0x42, 0x00, 0x1e];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let mut data = vec![0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1e, 0xff, 0xe1];
        data.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        data.extend_from_slice(&sps);
        data.push(1);
        data.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        data.extend_from_slice(&pps);
        tag(9, ts_ms, &data)
    }

    fn video_tag(ts_ms: u32, key: bool, nal: &[u8]) -> Vec<u8> {
        let mut data = vec![if key { 0x17 } else { 0x27 }, 0x01, 0x00, 0x00, 0x00];
        data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        data.extend_from_slice(nal);
        tag(9, ts_ms, &data)
    }

    fn audio_config_tag(ts_ms: u32) -> Vec<u8> {
        // AAC-LC, 44.1kHz（索引 4）, 双声道。
        let data = [0xaf, 0x00, 0x12, 0x10];
        tag(8, ts_ms, &data)
    }

    fn audio_tag(ts_ms: u32, payload: &[u8]) -> Vec<u8> {
        let mut data = vec![0xaf, 0x01];
        data.extend_from_slice(payload);
        tag(8, ts_ms, &data)
    }

    fn sample_flv() -> Vec<u8> {
        let mut out = flv_header();
        out.extend_from_slice(&avc_config_tag(0));
        out.extend_from_slice(&audio_config_tag(0));
        out.extend_from_slice(&video_tag(0, true, &[0x65, 1, 2, 3]));
        out.extend_from_slice(&audio_tag(10, &[1, 2, 3, 4]));
        out.extend_from_slice(&video_tag(1000, false, &[0x41, 4, 5]));
        out.extend_from_slice(&video_tag(2000, true, &[0x65, 6, 7, 8]));
        out.extend_from_slice(&video_tag(2500, false, &[0x41, 9]));
        out
    }

    #[test]
    fn parses_flv_tags_and_converts_avc() {
        let mut parser = FlvParser::new();
        let mut events = Vec::new();
        parser.push(&sample_flv(), &mut |event| events.push(event));
        assert!(events
            .iter()
            .any(|event| matches!(event, FlvEvent::VideoConfig(_))));
        assert!(events
            .iter()
            .any(|event| matches!(event, FlvEvent::AudioConfig(_))));
        let video: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                FlvEvent::Video {
                    ts_ms,
                    key,
                    cts_ms,
                    ..
                } => Some((*ts_ms, *key, *cts_ms)),
                _ => None,
            })
            .collect();
        assert_eq!(
            video,
            vec![
                (0, true, 0),
                (1000, false, 0),
                (2000, true, 0),
                (2500, false, 0)
            ]
        );
        let audio = events
            .iter()
            .filter(|event| matches!(event, FlvEvent::Audio { .. }))
            .count();
        assert_eq!(audio, 1);
    }

    #[test]
    fn rejects_oversized_header_offset() {
        let mut parser = FlvParser::new();
        let mut header = flv_header();
        header[5..9].copy_from_slice(&(MAX_HEADER_OFFSET as u32 + 1).to_be_bytes());
        parser.push(&header, &mut |_| panic!("不应产生事件"));
        assert!(parser.buffer.is_empty());
        assert!(!parser.header_done);
    }

    #[test]
    fn avcc_to_annexb_prepends_sps_pps_on_keyframe() {
        let config = AvcConfig {
            nal_len: 4,
            sps: vec![vec![0x67, 0xaa]],
            pps: vec![vec![0x68, 0xbb]],
        };
        let payload = [0, 0, 0, 2, 0x65, 0x01, 0, 0, 0, 1, 0x41];
        let key = annexb_from_avcc(&payload, &config, true);
        assert_eq!(
            key,
            vec![
                0, 0, 0, 1, 0x67, 0xaa, 0, 0, 0, 1, 0x68, 0xbb, 0, 0, 0, 1, 0x65, 0x01, 0, 0,
                0, 1, 0x41
            ]
        );
        let plain = annexb_from_avcc(&payload, &config, false);
        assert_eq!(plain, vec![0, 0, 0, 1, 0x65, 0x01, 0, 0, 0, 1, 0x41]);
    }

    #[test]
    fn builds_adts_header() {
        let config = AacConfig {
            profile: 1,
            sample_rate_index: 4,
            channels: 2,
        };
        let header = adts_header(&config, 10).expect("头部");
        assert_eq!(header[0], 0xff);
        assert_eq!(header[1], 0xf1);
        let frame_len = ((header[3] as usize & 0x03) << 11)
            | ((header[4] as usize) << 3)
            | ((header[5] as usize) >> 5);
        assert_eq!(frame_len, 17);
    }

    #[test]
    fn produces_valid_ts_packets_and_cuts_on_keyframe() {
        let session = Arc::new(Session {
            id: "sid".to_string(),
            inner: Mutex::new(Inner::default()),
            last: Mutex::new(Instant::now()),
            stop: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        });
        let mut parser = FlvParser::new();
        let mut remuxer = Remuxer::new();
        parser.push(&sample_flv(), &mut |event| {
            remuxer.handle(event, &session)
        });
        remuxer.finish_stream(&session);
        let playlist = session.playlist("http://self").expect("清单");
        assert!(playlist.contains("#EXTM3U"), "{playlist}");
        assert!(playlist.contains("/api/preview/sid/item/seg_000000000000.ts"));
        let seg = session.segment("seg_000000000000.ts").expect("切片");
        assert_eq!(seg.len() % 188, 0);
        assert!(seg.chunks(188).all(|packet| packet[0] == 0x47));
        let pids: Vec<u16> = seg
            .chunks(188)
            .take(4)
            .map(|packet| (((packet[1] & 0x1f) as u16) << 8) | packet[2] as u16)
            .collect();
        assert_eq!(pids[0], 0);
        assert_eq!(pids[1], PMT_PID);
        assert_eq!(pids[2], VIDEO_PID);
        let has_adts = seg.windows(2).any(|window| window == [0xff, 0xf1]);
        assert!(has_adts, "切片应包含 ADTS 音频");
    }

    #[test]
    fn trims_playlist_window_and_rejects_unknown_segment() {
        let session = Arc::new(Session {
            id: "sid".to_string(),
            inner: Mutex::new(Inner::default()),
            last: Mutex::new(Instant::now()),
            stop: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        });
        for _ in 0..8 {
            cut(&session, vec![0x47; 188], 2.0);
        }
        let playlist = session.playlist("http://self/").expect("清单");
        assert_eq!(playlist.matches("#EXTINF").count(), WINDOW_SEGS);
        assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:2"), "{playlist}");
        assert!(session.segment("seg_000000000000.ts").is_none());
        assert!(session.segment("seg_000000000007.ts").is_some());
        assert!(session.segment("../seg_000000000007.ts").is_none());
    }
}
