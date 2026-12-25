//! Пассивный снимок вывода Станции Миди. Не открывает PCM и не слушает микрофон.
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const HISTORY: usize = 6;
pub(crate) const INTERVAL: Duration = Duration::from_secs(1);
const STALL_AGE: Duration = Duration::from_secs(3);
const MAX_STARTUP_BYTES: u64 = (crate::player::OUT_BYTES_PER_SEC as u64 * 3) / 2; // 1.5 секунды 48 кГц, stereo s16.
const MIDI_STATUS: &str = "/proc/asound/card0/pcm0p/sub0/status";

/// Есть ли на этой колонке файл статуса PCM (Станция Миди).
/// На других моделях не запускаем фоновый поток опроса procfs раз в секунду.
pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| Path::new(MIDI_STATUS).exists())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pcm {
    state: &'static str,
    owner: Option<u32>,
    hw: Option<u64>,
    app: Option<u64>,
}

impl Pcm {
    fn parse(raw: &str) -> Self {
        let mut p = Self { state: "unknown", ..Self::default() };
        if raw.trim() == "closed" {
            p.state = "closed";
        }
        for (k, v) in raw.lines().filter_map(|line| line.split_once(':')) {
            let v = v.trim();
            match k.trim() {
                "state" => p.state = match v {
                    "OPEN" => "OPEN",
                    "SETUP" => "SETUP",
                    "PREPARED" => "PREPARED",
                    "RUNNING" => "RUNNING",
                    "XRUN" => "XRUN",
                    "DRAINING" => "DRAINING",
                    "PAUSED" => "PAUSED",
                    "SUSPENDED" => "SUSPENDED",
                    "DISCONNECTED" => "DISCONNECTED",
                    _ => "unknown",
                },
                "owner_pid" => p.owner = v.parse().ok(),
                "hw_ptr" => p.hw = v.parse().ok(),
                "appl_ptr" => p.app = v.parse().ok(),
                _ => {}
            }
        }
        p
    }

    fn read() -> Self {
        std::fs::read_to_string(MIDI_STATUS)
            .map(|s| Self::parse(&s))
            .unwrap_or(Self { state: "unavailable", ..Self::default() })
    }

    fn prepared_empty(self, pid: u32) -> bool {
        pid != 0 && self.owner == Some(pid) && self.state == "PREPARED"
            && self.hw == Some(0) && self.app == Some(0)
    }

    fn display(self, pid: u32) -> String {
        match self.owner {
            Some(owner) if pid == owner && pid != 0 => format!(
                "{}:hw={},app={}", self.state, field(self.hw), field(self.app)
            ),
            Some(_) => format!("{}:other-owner", self.state),
            None => self.state.to_owned(),
        }
    }
}

fn field(n: Option<u64>) -> String {
    n.map(|v| v.to_string()).unwrap_or_else(|| "?".into())
}

#[derive(Clone, Copy)]
struct Progress {
    phase: &'static str,
    at: Instant,
    segment: Option<usize>,
    started: u64,
    completed: u64,
    bytes: u64,
    buffered_until: Instant,
}

struct Sample {
    time: Instant,
    pid: u32,
    pcm: Pcm,
    p: Progress,
}

pub(crate) struct Trace {
    started: Instant,
    pub(crate) offset: f64,
    pub(crate) retried: bool,
    advanced: AtomicBool,
    progress: Mutex<Progress>,
    samples: Mutex<VecDeque<Sample>>,
}

impl Trace {
    pub(crate) fn new(offset: f64, retried: bool) -> Self {
        let now = Instant::now();
        Self {
            started: now,
            offset,
            retried,
            advanced: AtomicBool::new(false),
            progress: Mutex::new(Progress {
                phase: "start", at: now, segment: None, started: 0, completed: 0, bytes: 0, buffered_until: now,
            }),
            samples: Mutex::new(VecDeque::with_capacity(HISTORY)),
        }
    }

    pub(crate) fn phase(&self, phase: &'static str, segment: Option<usize>) {
        let mut p = self.progress.lock().unwrap();
        p.phase = phase;
        p.at = Instant::now();
        p.segment = segment;
    }

    pub(crate) fn write_start(&self) {
        let mut p = self.progress.lock().unwrap();
        p.phase = "pipe-write";
        p.at = Instant::now();
        p.started += 1;
    }

    pub(crate) fn write_end(&self, bytes: Option<usize>) {
        let mut p = self.progress.lock().unwrap();
        p.phase = if bytes.is_some() { "pipe-ok" } else { "pipe-error" };
        p.at = Instant::now();
        if let Some(n) = bytes {
            p.completed += 1;
            p.bytes += n as u64;
            // После исчерпания буфера время загрузки следующего сегмента
            // не должно прибавляться к позиции трека.
            p.buffered_until = p.buffered_until.max(p.at) + Self::audio_time(n as u64);
        }
    }

    fn audio_time(bytes: u64) -> Duration {
        Duration::from_secs_f64(bytes as f64 / crate::player::OUT_BYTES_PER_SEC as f64)
    }

    pub(crate) fn position(&self) -> (f64, bool) {
        let p = self.progress.lock().unwrap();
        let buffered = p.buffered_until.saturating_duration_since(Instant::now());
        let elapsed = Self::audio_time(p.bytes).saturating_sub(buffered);
        (self.offset + elapsed.as_secs_f64(), p.bytes == 0 ||
            (buffered.is_zero() && p.phase.starts_with("hls-")))
    }

    pub(crate) fn sample(&self, pid: u32) {
        // Чтение procfs вне любых замков, используемых плеером.
        let pcm = Pcm::read();
        self.record(pid, pcm);
    }

    fn record(&self, pid: u32, pcm: Pcm) {
        if pid != 0 && pcm.owner == Some(pid) && (
            pcm.state == "RUNNING" || pcm.hw.is_some_and(|x| x != 0)
                || pcm.app.is_some_and(|x| x != 0)
        ) {
            self.advanced.store(true, Ordering::SeqCst);
        }
        let p = *self.progress.lock().unwrap();
        let mut samples = self.samples.lock().unwrap();
        if samples.len() == HISTORY {
            samples.pop_front();
        }
        samples.push_back(Sample { time: Instant::now(), pid, pcm, p });
    }

    pub(crate) fn startup_stalled(&self, pid: u32) -> bool {
        let p = *self.progress.lock().unwrap();
        let samples = self.samples.lock().unwrap();
        self.stall_evidence(pid, p, &samples, Instant::now())
    }

    fn stall_evidence(&self, pid: u32, p: Progress, samples: &VecDeque<Sample>, now: Instant) -> bool {
        if self.advanced.load(Ordering::SeqCst)
            || p.phase != "pipe-write" || p.started != p.completed + 1
            || p.bytes > MAX_STARTUP_BYTES || now.saturating_duration_since(p.at) < STALL_AGE
            || samples.len() < 3
        {
            return false;
        }
        let mut tail = samples.iter().rev().take(3);
        let last = tail.next().unwrap();
        let same_write = |s: &Sample| {
            s.pid == pid && s.pcm.prepared_empty(pid) && s.p.phase == "pipe-write"
                && s.p.started == p.started && s.p.completed == p.completed && s.p.at == p.at
        };
        let first = &samples[samples.len() - 3];
        same_write(last) && tail.all(same_write)
            && last.time.saturating_duration_since(first.time) >= Duration::from_millis(1700)
            && now.saturating_duration_since(last.time) <= Duration::from_millis(1500)
    }

    pub(crate) fn summary(&self, generation: u32, pid: u32) -> String {
        use std::fmt::Write as _;
        let p = *self.progress.lock().unwrap();
        let mut out = format!(
            "vkpymusic: pcm-diag gen={generation} pid={pid} start={:.2} phase={} age_ms={} seg={} writes={}/{} bytes={} tail=[",
            self.offset, p.phase, p.at.elapsed().as_millis(),
            p.segment.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
            p.completed, p.started, p.bytes
        );
        let samples = self.samples.lock().unwrap();
        for (i, s) in samples.iter().enumerate() {
            if i != 0 { out.push(';'); }
            let _ = write!(out, "+{}ms pid={} {} {} {}/{}",
                s.time.duration_since(self.started).as_millis(), s.pid,
                s.pcm.display(s.pid), s.p.phase, s.p.completed, s.p.started);
        }
        out.push(']');
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_counts_only_written_pcm_and_freezes_during_rebuffering() {
        let trace = Trace::new(12.5, false);
        trace.phase("hls-download", Some(1));
        assert_eq!(trace.position(), (12.5, true));
        trace.write_start();
        trace.write_end(None);
        assert_eq!(trace.position().0, 12.5);
        trace.write_end(Some(crate::player::OUT_BYTES_PER_SEC));
        assert!((12.5..=13.5).contains(&trace.position().0));
        trace.progress.lock().unwrap().buffered_until = Instant::now() - Duration::from_secs(4);
        trace.phase("hls-download", Some(2));
        assert_eq!(trace.position(), (13.5, true));
        trace.write_end(Some(crate::player::OUT_BYTES_PER_SEC / 2));
        assert!((13.5..=14.0).contains(&trace.position().0));
        trace.progress.lock().unwrap().buffered_until = Instant::now();
        assert_eq!(trace.position().0, 14.0);
    }

    #[test]
    fn distinguishes_prepared_owned_pcm_from_foreign_or_missing() {
        let p = Pcm::parse("state: PREPARED\nowner_pid : 31750\nhw_ptr : 0\nappl_ptr : 0\n");
        assert_eq!(p.display(31750), "PREPARED:hw=0,app=0");
        assert_eq!(p.display(99), "PREPARED:other-owner");
        assert_eq!(Pcm::parse("closed\n").display(31750), "closed");
        assert_eq!(Pcm::parse("state: RUNNING\nowner_pid: 31750\n").display(31750),
                   "RUNNING:hw=?,app=?");
    }

    #[test]
    fn summarizes_pending_write_and_only_latest_samples() {
        let t = Trace::new(12.5, false);
        t.phase("hls-download", Some(3));
        t.write_start();
        t.write_end(Some(8192));
        t.write_start();
        for n in 1..=8 {
            t.record(31750, Pcm { state: "RUNNING", owner: Some(31750), hw: Some(n), app: Some(9) });
        }
        let line = t.summary(18, 31750);
        assert!(line.contains("start=12.50 phase=pipe-write"));
        assert!(line.contains("seg=3 writes=1/2 bytes=8192"));
        assert!(!line.contains("hw=2,"));
        assert!(line.contains("hw=3,") && line.contains("hw=8,"));
    }

    #[test]
    fn only_a_fresh_owned_prepared_empty_blocked_start_is_recoverable() {
        let t = Trace::new(17.25, false);
        let now = Instant::now();
        let p = Progress {
            phase: "pipe-write", at: now - Duration::from_secs(4), segment: Some(5),
            started: 11, completed: 10, bytes: 81920, buffered_until: now,
        };
        let pcm = Pcm::parse("state: PREPARED\nowner_pid: 2541\nhw_ptr: 0\nappl_ptr: 0");
        let mut samples = (0..3).rev().map(|age| Sample {
            time: now - Duration::from_secs(age), pid: 2541, pcm, p,
        }).collect::<VecDeque<_>>();
        assert!(t.stall_evidence(2541, p, &samples, now));
        assert_eq!(t.offset, 17.25);
        assert!(!t.stall_evidence(2540, p, &samples, now));
        assert!(!t.stall_evidence(2541, Progress { phase: "hls-download", ..p }, &samples, now));
        assert!(!t.stall_evidence(2541, Progress { bytes: 1_000_000, ..p }, &samples, now));
        assert!(!t.stall_evidence(2541, p, &samples, now + Duration::from_secs(2)));
        samples.back_mut().unwrap().pcm.app = None;
        assert!(!t.stall_evidence(2541, p, &samples, now));
        samples.back_mut().unwrap().pcm = pcm;
        t.record(2541, Pcm { state: "RUNNING", owner: Some(2541), hw: Some(42), app: Some(90) });
        assert!(!t.stall_evidence(2541, p, &samples, now));
    }

}
