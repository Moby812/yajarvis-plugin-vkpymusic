//! Локальный плеер VK-треков: скачивание mp3, декодирование (minimp3),
//! ресемплинг и вывод в ALSA через `aplay`, как это делает ядро (audio.rs).
//!
//! Трек играет в фоновом потоке, чтобы вызов инструмента вернулся быстро.
//! Пауза/возобновление — через SIGSTOP/SIGCONT к процессу aplay.

use minimp3::{Decoder, Frame as Mp3Frame};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::vk::Track;

/// Частота вывода (48 кГц, как у ядра OUT_RATE).
const OUT_RATE: usize = 48000;
const MAX_BODY: u64 = 50 * 1024 * 1024;

/// Состояние плеера, видимое из обработчика запросов.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Now {
    pub id: String,
    pub artist: String,
    pub title: String,
    pub playing: bool,
    pub paused: bool,
}

pub struct Player {
    now: Mutex<Now>,
    /// Флаг остановки для фонового потока (true = остановить при первой возможности).
    stopped: Arc<AtomicBool>,
    /// PID процесса aplay (для SIGSTOP/SIGCONT).
    aplay_pid: AtomicU32,
    paused: AtomicBool,
    /// Момент старта текущего трека для подсчёта позиции (op "state").
    started_at: Mutex<Option<Instant>>,
}

impl Player {
    pub fn new() -> Arc<Player> {
        Arc::new(Player {
            now: Mutex::new(Now::default()),
            stopped: Arc::new(AtomicBool::new(true)),
            aplay_pid: AtomicU32::new(0),
            paused: AtomicBool::new(false),
            started_at: Mutex::new(None),
        })
    }

    pub fn status(&self) -> Now {
        self.now.lock().unwrap().clone()
    }

    /// Сыграть трек в фоне. Останавливает предыдущий. Возвращается сразу.
    pub fn play(self: &Arc<Self>, track: Track) {
        self.stop();
        *self.now.lock().unwrap() = Now {
            id: track.id.clone(),
            artist: track.artist.clone(),
            title: track.title.clone(),
            playing: true,
            paused: false,
        };
        *self.started_at.lock().unwrap() = Some(Instant::now());
        self.stopped.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);

        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("vk-play".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                if let Err(e) = Arc::clone(&me).stream(&track.url) {
                    eprintln!("vkpymusic: воспроизведение: {e}");
                    *me.now.lock().unwrap() = Now::default();
                }
            })
            .expect("поток воспроизведения");
    }

    /// Текущая позиция в секундах. После паузы придерживаем значение,
    /// чтобы ядро не показывало скачок позиции при опросе "state".
    pub fn pos(&self) -> f64 {
        let n = self.now.lock().unwrap();
        if !n.playing || n.paused {
            return 0.0;
        }
        let start = self.started_at.lock().unwrap();
        match *start {
            Some(t) => t.elapsed().as_secs_f64(),
            None => 0.0,
        }
    }

    /// Остановить воспроизведение.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        *self.started_at.lock().unwrap() = None;
        let pid = self.aplay_pid.swap(0, Ordering::SeqCst);
        if pid != 0 {
            signal(pid as i32, libc::SIGTERM);
        }
        let mut n = self.now.lock().unwrap();
        n.playing = false;
        n.paused = false;
    }

    /// Пауза: SIGSTOP к aplay. false — играть нечего.
    pub fn pause(&self) -> bool {
        let pid = self.aplay_pid.load(Ordering::SeqCst);
        if pid == 0 {
            return false;
        }
        signal(pid as i32, libc::SIGSTOP);
        self.paused.store(true, Ordering::SeqCst);
        self.now.lock().unwrap().paused = true;
        true
    }

    /// Возобновить после паузы.
    pub fn resume(&self) -> bool {
        let pid = self.aplay_pid.load(Ordering::SeqCst);
        if pid == 0 {
            return false;
        }
        signal(pid as i32, libc::SIGCONT);
        self.paused.store(false, Ordering::SeqCst);
        self.now.lock().unwrap().paused = false;
        true
    }

    /// Поставить на паузу, если играем (для паузы на разговор).
    pub fn pause_if_playing(&self) -> bool {
        let n = self.now.lock().unwrap();
        if n.playing && !n.paused {
            drop(n);
            self.pause()
        } else {
            false
        }
    }

    /// Возобновить, если наша пауза.
    pub fn resume_if_paused(&self) -> bool {
        let n = self.now.lock().unwrap();
        if n.paused {
            drop(n);
            self.resume()
        } else {
            false
        }
    }

    /// Скачать, декодировать и вывести mp3 в aplay (фоновый поток).
    fn stream(self: Arc<Self>, url: &str) -> Result<(), String> {
        let stopped = self.stopped.clone();

        // 1. Скачиваем mp3 через curl-impersonate: VK-CDN отвергает обычный ureq
        // (не-MP3 ответ или отказ), из-за чего декодирование падало. Учитываем
        // возможный лимит на размер, как раньше (50 МБ).
        let full = crate::curl::get_bytes(url)?;
        let mut body = full;
        if body.len() > MAX_BODY as usize {
            body.truncate(MAX_BODY as usize);
        }
        if stopped.load(Ordering::SeqCst) {
            return Ok(());
        }

        // Диагностика формата: помогаем понять, что возвращает CDN.
        let head: String = body.iter().take(24).map(|b| *b as char).collect();
        let playlist: String = if url.contains("m3u8") {
            String::from_utf8_lossy(&body[..body.len().min(1500)]).into_owned()
        } else {
            String::new()
        };
        eprintln!(
            "vkpymusic: скачано {} байт, m3u8={}, первые байты {:?}\n--playlist--\n{}\n--/playlist--",
            body.len(),
            url.contains("m3u8"),
            head,
            playlist
        );

        // 2. Декодируем mp3 в моно PCM.
        let mut dec = Decoder::new(body.as_slice());
        let mut acc: Vec<i16> = Vec::new();
        let mut sample_rate = OUT_RATE;
        let mut saw = false;
        loop {
            match dec.next_frame() {
                Ok(f) => {
                    saw = true;
                    sample_rate = f.sample_rate as usize;
                    mix_into(&f, &mut acc);
                }
                // next_frame() сам проглатывает InsufficientData и SkippedData,
                // наружу возвращает Eof при конце данных и Io при ошибке чтения.
                Err(minimp3::Error::Eof) => break,
                Err(e) => return Err(format!("декодирование mp3: {e}")),
            }
            if stopped.load(Ordering::SeqCst) {
                return Ok(());
            }
        }
        if !saw || acc.is_empty() {
            return Err(format!(
                "не удалось декодировать аудио ({} байт, первые байты {:?})",
                body.len(),
                head
            ));
        }

        // 3. Запускаем aplay, сохраняем PID.
        let (mut child, stdin) = spawn_aplay()?;
        self.aplay_pid.store(child.id(), Ordering::SeqCst);

        // 4. Ресемплим и пишем кусками.
        let mut w = BufWriter::new(stdin);
        let mut i = 0usize;
        let mut out_buf = Vec::with_capacity(8192);
        while i < acc.len() {
            let src = i as u64 * sample_rate as u64 / OUT_RATE as u64;
            let s = acc[src.min(acc.len() as u64 - 1) as usize];
            out_buf.extend_from_slice(&s.to_le_bytes());
            if out_buf.len() >= 8192 {
                if w.write_all(&out_buf).is_err() {
                    break;
                }
                out_buf.clear();
            }
            i += 1;
            if stopped.load(Ordering::SeqCst) {
                break;
            }
        }
        if !out_buf.is_empty() {
            let _ = w.write_all(&out_buf);
        }
        drop(w);
        self.aplay_pid.store(0, Ordering::SeqCst);
        let _ = child.kill();
        let _ = child.wait();
        Ok(())
    }
}

#[cfg(unix)]
fn signal(pid: i32, sig: libc::c_int) {
    unsafe {
        libc::kill(pid, sig);
    }
}
#[cfg(not(unix))]
fn signal(_pid: i32, _sig: libc::c_int) {}

fn spawn_aplay() -> Result<(Child, ChildStdin), String> {
    let mut cmd = Command::new(if Path::new("/usr/bin/aplay").exists() {
        "/usr/bin/aplay"
    } else {
        "aplay"
    });
    cmd.args([
        "-q",
        "-D",
        "default",
        "-t",
        "raw",
        "-f",
        "S16_LE",
        "-r",
        &OUT_RATE.to_string(),
        "-c",
        "1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        let parent_pid = std::process::id() as libc::pid_t;
        cmd.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                libc::_exit(1);
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("не удалось запустить aplay: {e}"))?;
    let stdin = child.stdin.take().ok_or("нет потока ввода aplay")?;
    Ok((child, stdin))
}

fn mix_into(frame: &Mp3Frame, acc: &mut Vec<i16>) {
    match frame.channels {
        1 => acc.extend_from_slice(&frame.data),
        2 => {
            for ch in frame.data.chunks_exact(2) {
                let l = ch[0] as i32;
                let r = ch[1] as i32;
                acc.push(((l + r) / 2) as i16);
            }
        }
        _ => acc.extend_from_slice(&frame.data),
    }
}
