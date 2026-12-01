//! Пауза музыки на время разговора Джарвиса: чтение журнала ядра, классификация меток
//! и пауза/возобновление плеера. Модель — talk.rs плагина Spotify (строка лога без времени).

use crate::player::Player;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Если конца разговора не видно дольше этого — считать разговор оконченным.
const FAILSAFE: Duration = Duration::from_secs(180);
const POLL_EVERY: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Start,
    End,
    EndAfterAnswer,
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

/// Наблюдатель журнала: ставит паузу на время разговора и возобновляет после.
pub struct TalkWatcher {
    enabled: bool,
    player: Arc<Player>,
}

impl TalkWatcher {
    pub fn new(enabled: bool, player: Arc<Player>) -> TalkWatcher {
        TalkWatcher { enabled, player }
    }

    /// Запустить фоновый опрос журнала.
    pub fn spawn(self) {
        if !self.enabled {
            return;
        }
        let player = self.player;
        std::thread::Builder::new()
            .name("vk-talk".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                let Some(log) = find_log() else {
                    return; // журнала нет — пауза на разговор недоступна
                };
                let mut pos = file_len(&log);
                let mut paused_by_us = false;
                let mut last_start: Option<Instant> = None;
                loop {
                    std::thread::sleep(POLL_EVERY);
                    if let Ok(mut f) = std::fs::File::open(&log) {
                        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
                        if size < pos {
                            pos = 0; // файл пересоздан
                        }
                        if size > pos {
                            let _ = f.seek(SeekFrom::Start(pos));
                            let mut buf = String::new();
                            let _ = f.read_to_string(&mut buf);
                            pos = size;
                            for line in buf.lines() {
                                match classify(line) {
                                    Some(Mark::Start) => {
                                        last_start = Some(Instant::now());
                                        if !paused_by_us && player.pause_if_playing() {
                                            paused_by_us = true;
                                        }
                                    }
                                    Some(Mark::End | Mark::EndAfterAnswer) => {
                                        last_start = None;
                                        if paused_by_us {
                                            player.resume_if_paused();
                                            paused_by_us = false;
                                        }
                                    }
                                    None => {}
                                }
                            }
                        }
                        // Страховка: разговор завис дольше лимита.
                        if let Some(ts) = last_start {
                            if ts.elapsed() > FAILSAFE {
                                last_start = None;
                                if paused_by_us {
                                    player.resume_if_paused();
                                    paused_by_us = false;
                                }
                            }
                        }
                    }
                }
            })
            .expect("поток журнала");
    }
}

fn find_log() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from("/tmp/jarvisd/jarvisd.log"),
        PathBuf::from("/data/opt/jarvisd/jarvisd.log"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

fn file_len(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}
