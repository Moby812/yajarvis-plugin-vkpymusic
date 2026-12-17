//! Пауза музыки на время разговора Джарвиса: чтение журнала ядра, классификация меток
//! и пауза/возобновление плеера. Модель — talk.rs плагина Spotify (строка лога без времени).

use crate::player::{Player, TalkPause};
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

/// Если конца разговора не видно дольше этого — считать разговор оконченным.
const FAILSAFE: Duration = Duration::from_secs(180);
const POLL_EVERY: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Start,
    End,
    EndAfterAnswer,
    EndAfterTool,
}

/// Сообщение строки лога без префикса времени `ГГГГ/ММ/ДД ЧЧ:ММ:СС `.
fn message(line: &str) -> &str {
    let b = line.as_bytes();
    let digits = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18];
    let ok = b.len() >= 20
        && digits.iter().all(|&i| b[i].is_ascii_digit())
        && b[4] == b'/'
        && b[7] == b'/'
        && b[10] == b' '
        && b[13] == b':'
        && b[16] == b':'
        && b[19] == b' ';
    if ok { &line[20..] } else { line }
}

/// Классифицировать строку лога в метку разговора (если это она).
fn classify(line: &str) -> Option<Mark> {
    let m = message(line);
    if m.starts_with("Джарвис: активация") {
        return Some(Mark::Start);
    }
    if m.starts_with("разговор: завершён после подтверждения инструмента") {
        return Some(Mark::EndAfterTool);
    }
    if (m.starts_with("разговор: тишина") && m.contains("окончен"))
        || m.starts_with("Джарвис: разговор прерван")
        || m.starts_with("разговор не открылся")
        || m.starts_with("Джарвис: ложное срабатывание")
        || m.starts_with("Джарвис: остановлен до начала разговора")
    {
        return Some(Mark::End);
    }
    if let Some(rest) = m.strip_prefix("Джарвис: «") {
        let tail = rest.split_once('»')?.1;
        if tail.starts_with(" — разговор закрыт") || tail.starts_with(" — стоп")
        {
            return Some(Mark::End);
        }
        if tail.starts_with(" → плагин") || tail.starts_with(" → Алисе") {
            return Some(Mark::EndAfterAnswer);
        }
        return None;
    }
    None
}

/// Многобайтный текст и даже одна строка могут приходить в нескольких чтениях.
#[derive(Default)]
struct LogLines {
    bytes: Vec<u8>,
    oversized: bool,
}

impl LogLines {
    fn push(&mut self, data: &[u8], mut on_mark: impl FnMut(Mark)) {
        for &b in data {
            if b == b'\n' {
                if !self.oversized {
                    if let Ok(line) = std::str::from_utf8(&self.bytes) {
                        if let Some(mark) = classify(line.trim_end_matches('\r')) {
                            on_mark(mark);
                        }
                    }
                }
                self.bytes.clear();
                self.oversized = false;
            } else if self.bytes.len() < 16 * 1024 {
                self.bytes.push(b);
            } else {
                self.oversized = true;
            }
        }
    }
}

#[cfg(unix)]
fn file_id(meta: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &Metadata) -> Option<(u64, u64)> {
    None
}

struct LogCursor {
    path: PathBuf,
    id: Option<(u64, u64)>,
    offset: u64,
    lines: LogLines,
}

impl LogCursor {
    fn poll(&mut self, mut on_mark: impl FnMut(Mark)) -> io::Result<()> {
        let mut f = File::open(&self.path)?;
        let meta = f.metadata()?;
        let id = file_id(&meta);
        if id != self.id || meta.len() < self.offset {
            self.id = id;
            self.offset = 0;
            self.lines = LogLines::default();
        }
        let count = meta.len().saturating_sub(self.offset).min(64 * 1024);
        if count == 0 {
            return Ok(());
        }
        f.seek(SeekFrom::Start(self.offset))?;
        let mut chunk = [0; 4096];
        let mut input = f.take(count);
        loop {
            let n = input.read(&mut chunk)?;
            if n == 0 { break; }
            self.offset += n as u64;
            self.lines.push(&chunk[..n], &mut on_mark);
        }
        Ok(())
    }
}

/// Наблюдатель журнала: пауза во время разговора и возобновление после него.
pub struct TalkWatcher {
    enabled: Arc<AtomicBool>,
    player: Arc<Player>,
}

impl TalkWatcher {
    pub fn new(enabled: Arc<AtomicBool>, player: Arc<Player>) -> TalkWatcher {
        TalkWatcher { enabled, player }
    }

    pub fn spawn(self) {
        std::thread::Builder::new()
            .name("vk-talk".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let mut cursor = find_log(true);
                let mut ticket = None;
                let mut last_start = None;
                let mut log_failed = false;
                loop {
                    std::thread::sleep(POLL_EVERY);
                    let enabled = self.enabled.load(Ordering::SeqCst);
                    if !enabled && ticket.is_some() {
                        finish_pause(&self.player, &mut ticket, "отключена настройка");
                        last_start = None;
                    }
                    if cursor.is_none() {
                        cursor = find_log(false);
                    }
                    if let Some(log) = cursor.as_mut() {
                        let outcome = log.poll(|mark| {
                            if !enabled { return; }
                            match mark {
                                Mark::Start => {
                                    last_start = Some(Instant::now());
                                    let next = self.player.pause_for_talk();
                                    if let Some(next) = next.filter(|next| ticket != Some(*next)) {
                                        eprintln!("vkpymusic: автопауза: закрыт прежний вывод pid={}; поколение={}", next.pid, next.generation);
                                    }
                                    ticket = next;
                                }
                                Mark::End | Mark::EndAfterAnswer | Mark::EndAfterTool => {
                                    last_start = None;
                                    let reason = match mark {
                                        Mark::End => "конец разговора",
                                        Mark::EndAfterAnswer => "ответ передан",
                                        Mark::EndAfterTool => "инструмент подтверждён",
                                        _ => unreachable!(),
                                    };
                                    finish_pause(&self.player, &mut ticket, reason);
                                }
                            }
                        });
                        match outcome {
                            Ok(()) => log_failed = false,
                            Err(e) => {
                                if !log_failed {
                                    eprintln!("vkpymusic: автопауза: не читается журнал YaJarvis: {e}");
                                    log_failed = true;
                                }
                                if e.kind() == io::ErrorKind::NotFound { cursor = None; }
                            }
                        }
                    }
                    if last_start.is_some_and(|ts| ts.elapsed() >= FAILSAFE) {
                        last_start = None;
                        finish_pause(&self.player, &mut ticket, "тайм-аут");
                    }
                }
            })
            .expect("поток журнала");
    }
}

fn finish_pause(player: &Arc<Player>, ticket: &mut Option<TalkPause>, reason: &str) {
    let Some(t) = ticket.take() else {
        eprintln!("vkpymusic: автостарт: {reason}, собственной паузы нет");
        return;
    };
    let pid = t.pid;
    let generation = t.generation;
    let result = match player.resume_after_talk(t) {
        Ok(true) => "запущено продолжение с сохранённой позиции".to_string(),
        Ok(false) => "пауза уже не принадлежит этому сеансу".to_string(),
        Err(e) => format!("не удалось запустить продолжение: {e}"),
    };
    eprintln!("vkpymusic: автостарт: {reason}; pid={pid} поколение={generation}; {result}");
}

fn find_log(at_end: bool) -> Option<LogCursor> {
    ["/tmp/jarvisd/jarvisd.log", "/data/opt/jarvisd/jarvisd.log"]
        .into_iter()
        .find_map(|path| {
            let meta = std::fs::metadata(Path::new(path)).ok()?;
            Some(LogCursor {
                path: PathBuf::from(path),
                id: file_id(&meta),
                offset: if at_end { meta.len() } else { 0 },
                lines: LogLines::default(),
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_both_observed_end_markers() {
        assert_eq!(
            classify("2026/12/17 13:46:25 разговор: тишина 3 с — окончен"),
            Some(Mark::End)
        );
        assert_eq!(
            classify("2026/12/17 13:46:09 разговор: завершён после подтверждения инструмента"),
            Some(Mark::EndAfterTool)
        );
        assert_eq!(classify("разговор: готов"), None);
    }

    #[test]
    fn reads_complete_utf8_lines_across_poll_boundaries() {
        let source = "Джарвис: активация (двойное касание)\r\nразговор: тишина 3 с — окончен\n";
        let mut lines = LogLines::default();
        let mut received = Vec::new();
        for b in source.as_bytes().chunks(1) {
            lines.push(b, |m| received.push(m));
        }
        assert_eq!(received, [Mark::Start, Mark::End]);
    }

    #[test]
    fn skips_long_noise_without_losing_next_marker() {
        let mut lines = LogLines::default();
        let mut received = Vec::new();
        lines.push(&vec![b'x'; 20000], |m| received.push(m));
        lines.push("\nразговор: завершён после подтверждения инструмента\n".as_bytes(), |m| received.push(m));
        assert_eq!(received, [Mark::EndAfterTool]);
    }
}
