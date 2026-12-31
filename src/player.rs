//! Локальный плеер VK-треков: скачивание mp3/HLS, декодирование (minimp3 / symphonia),
//! ресемплинг в 48 кГц стерео, маршрутизация через `music.pcm` (мультирум, стереопара,
//! Room EQ, Bluetooth A2DP) и вывод через AAudio, OpenSL ES или ALSA.
//!
//! Трек играет в фоновом потоке, чтобы вызов инструмента вернулся быстро.
//! Пауза закрывает проигрыватель, возобновление запускает его с сохранённой позиции.

use minimp3::{Decoder, Frame as Mp3Frame};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bridge::{HostBridge, RoomOutput};
use crate::loudness::{LoudnessStore, NormMode, TrackNormalizer};
use crate::pcm_diag::{self, Trace};
use crate::vk::Track;
use crate::preload::{Cache, Key, Ticket};

/// Частота вывода (48 кГц, как у ядра OUT_RATE).
pub(crate) const OUT_RATE: usize = 48000;
/// Вывод в 2 канала (стерео S16_LE — контракт `music.pcm` YaJarvis 0.11.3+).
pub(crate) const OUT_CHANNELS: usize = 2;
/// Байт в секунду на выходе (48 кГц × 2 канала × 2 байта = 192 000 Б/с).
pub(crate) const OUT_BYTES_PER_SEC: usize = OUT_RATE * OUT_CHANNELS * 2;
/// Сколько готовых HLS-сегментов держать в очереди перед `vk-play` (плюс ещё один
/// сегмент в процессе загрузки/отправки — суммарно ~15 секунд запаса впереди).
const HLS_PREFETCH_QUEUE: usize = 2;
/// Стартовое окно сегментов, которое `vk-hls` забирает сразу (играющий + очередь + в работе).
pub(crate) const HLS_LOOKAHEAD_SEGMENTS: usize = HLS_PREFETCH_QUEUE + 2;
/// Сколько 64-КиБ блоков прямого MP3 буферизовать наперёд (~10 МиБ сжатого MP3 ≈ 4,5 мин).
const MP3_PREFETCH_BLOCKS: usize = 160;
/// Размер pipe к `aplay` в режиме `TalkMode::Duck` (64 КиБ ≈ 341 мс при 48 кГц стерео):
/// хватает для плавного приглушения и защищает от кратковременных заминок на границе сегментов.
#[cfg(target_os = "linux")]
const DUCK_PIPE_SZ: libc::c_int = 64 * 1024;
/// Размер порции записи в `aplay` / `music.pcm` (8192 Б = 2048 стерео-кадров ≈ 42,7 мс):
/// кратно 4 байтам, Base64 занимает 10 924 знака (при лимите ядра 30 720).
const WRITE_CHUNK_BYTES: usize = 8192;
/// Небольшое повышение приоритета `aplay` (best-effort) для снижения джиттера ресемплинга.
#[cfg(unix)]
const APLAY_NICE: libc::c_int = -5;

/// Порог непрерывного вывода в `music.pcm` с пустым локальным `pcm` (0,5 с),
/// выше которого понятно, что звук играет микшер ядра (Bluetooth `0.11.9+`),
/// а не идёт начальная буферизация мультирума (~260 мс).
const CORE_MIXED_THRESHOLD_BYTES: usize = OUT_BYTES_PER_SEC / 2;
/// Верхняя граница пустых итераций `finish()` при ожидании доигрывания Bluetooth-микшера (~10 с).
const MAX_EMPTY_FINISH_STEPS: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TalkMode {
    #[default]
    Pause,
    Duck,
    Unchanged,
}

/// Состояние плеера, видимое из обработчика запросов.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Now {
    pub id: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub duration: u64,
    pub cover: String,
    pub ring_cover: String,
    pub playing: bool,
    pub paused: bool,
    /// Поставлен ли лайк текущему треку.
    pub liked: bool,
}

/// Источник бесконечной очереди: когда очередь подходит к концу, плеер сам
/// запрашивает следующую порцию треков.
///
/// Нужен для «Моего микса» VK: это не фиксированный плейлист, а поток, который
/// VK формирует порциями (`append` = 0, 1, 2, ...). Без подкачки музыка
/// закончилась бы через 25 треков.
pub struct Refill {
    /// Номер следующей порции (VK `append`).
    pub append: u32,
    /// Догрузить следующую порцию. `Ok(пусто)` — поток исчерпан.
    ///
    /// Возвращает треки и, опционально, номер следующей порции. Второе значение
    /// нужно, когда загрузчик сам делает несколько запросов (добор): без него
    /// плеер продолжил бы с `append + 1` и пропустил уже забранные порции.
    pub load: Box<dyn FnMut(u32) -> Result<(Vec<Track>, Option<u32>), String> + Send>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TalkPause {
    pub(crate) generation: u32,
    pub(crate) pid: u32,
    serial: u64,
}

#[cfg(test)]
impl TalkPause {
    pub(crate) fn fixture() -> Self {
        Self { generation: 1, pid: 0, serial: 1 }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) enum Repeat {
    #[default]
    Off,
    One,
    All,
}

impl Repeat {
    pub(crate) fn mode(self) -> &'static str {
        match self { Self::Off => "off", Self::One => "one", Self::All => "all" }
    }
}

type AutoRadio = Box<dyn Fn(&Track) -> Option<Refill> + Send>;

#[derive(Default)]
struct AplayControl {
    // Пока доигрывает конечный список, можно заменить предложенные треки
    // ручным выбором или повтором. После перехода это уже обычное радио.
    auto_radio: Option<AutoRadio>,
    repeat: Repeat,
    // Уже сыгранная часть конечной очереди. Новые записи идут до следующего круга.
    cycle: VecDeque<Track>,
    previous: VecDeque<Track>,
    pending_next: Option<u32>,
    pending_release: Vec<u32>,
    serial: u64,
    talk_pause: Option<TalkPause>,
    /// Флаг принадлежит конкретному дочернему процессу, а не переиспользуемому PID.
    stderr_stop: Option<(u32, Arc<AtomicBool>)>,
}

impl AplayControl {
    fn mark_expected_stop(&mut self, pid: u32) {
        if self.stderr_stop.as_ref().is_some_and(|(owner, _)| *owner == pid) {
            if let Some((_, flag)) = self.stderr_stop.take() {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }
}

pub struct Player {
    now: Mutex<Now>,
    /// Текущий трек (для перемотки). None — ничего не играет/не выбрано.
    current: Mutex<Option<Track>>,
    /// PID дочернего aplay текущего сеанса.
    aplay_pid: AtomicU32,
    /// Сериализует отмену, запуск и смену владельца aplay.
    aplay_gate: Mutex<AplayControl>,
    pcm_trace: Mutex<Option<(u32, Arc<Trace>)>>,
    dialog_active: AtomicBool,
    talk_mode: Mutex<TalkMode>,
    gain: AtomicU32,
    paused: AtomicBool,
    /// Позиция (сек) на момент паузы. Пока пауза активна, `pos()` возвращает
    /// это значение вместо 0 — иначе полоска прогресса сбрасывается в начало.
    paused_pos: Mutex<f64>,
    /// Поколение воспроизведения: растёт на каждом play(). Фоновый поток
    /// сбрасывает состояние только если поколение актуально — иначе старый поток
    /// обнулил бы состояние нового трека.
    generation: AtomicU32,
    cache: Arc<Cache>,
    /// Очередь следующих треков (для «включи артиста» — популярные треки).
    /// Пустая — одиночное воспроизведение.
    queue: Mutex<VecDeque<Track>>,
    /// Недавно проигранные треки («недавно играло»), свежие — в начале.
    /// Ограничено `RECENT_MAX`, чтобы кеш не рос бесконечно.
    recent: Mutex<VecDeque<(Track, u64)>>,
    /// Трек, удалённый из очереди через `unqueue`. UI при клике по треку в
    /// «Очереди» сначала шлёт `unqueue`, потом `play_id` — сохранённый здесь
    /// трек позволяет `play_id` найти и проиграть его после удаления.
    removed: Mutex<Option<Track>>,
    /// Бесконечный источник треков (микс). `None` — обычная конечная очередь.
    refill: Mutex<Option<Arc<Mutex<Refill>>>>,
    /// Мост обратных вызовов ядра (`music.pcm`, `music.state`, `music.play`).
    bridge: Option<HostBridge>,
    /// Активен микшер ядра (Bluetooth `0.11.9+`), локальный `aplay` не держится.
    core_mixed: AtomicBool,
    /// Режим выравнивания громкости (EBU R128), разделяется с потоком предзагрузки.
    norm_mode: Arc<AtomicU8>,
    /// Кеш измеренной громкости треков (в памяти + `data/vk_loudness.json`).
    loudness: Arc<LoudnessStore>,
}

pub(crate) const RECENT_MAX: usize = 50;

pub(crate) fn format_status(n: &Now) -> String {
    if !n.playing {
        "Сейчас ничего не играет.".to_string()
    } else if n.paused {
        format!("На паузе: {} - {}.", n.artist, n.title)
    } else {
        format!("Играет: {} - {}.", n.artist, n.title)
    }
}

pub(crate) fn remote_state_for(n: &Now, pos: f64) -> Value {
    let cover = if n.ring_cover.is_empty() { &n.cover } else { &n.ring_cover };
    let mut cur = json!({
        "art": (!cover.is_empty()).then_some(cover.as_str()),
        "ID": n.id,
        "Title": n.title,
        "Author": n.artist,
    });
    if !n.album.is_empty() {
        cur["Album"] = json!(n.album);
    }
    json!({
        // Кнопка YaJarvis проверяет playing раньше paused.
        "playing": n.playing && !n.paused,
        "active": n.playing,
        "paused": n.paused,
        "cur": cur,
        "dur": n.duration as f64,
        "pos": pos,
        // Основной статус нужен YaJarvis для палитры; отдельный snapshot не обязателен.
        "cover": (!cover.trim().is_empty()).then_some(cover.as_str()),
        "status": format_status(n),
    })
}

impl Player {
    pub fn new() -> Arc<Player> {
        Self::with_bridge(None)
    }

    pub fn with_bridge(bridge: Option<HostBridge>) -> Arc<Player> {
        let norm_mode = Arc::new(AtomicU8::new(NormMode::Off as u8));
        let loudness = Arc::new(LoudnessStore::new());
        let cache = Cache::with_loudness(Arc::clone(&loudness), Arc::clone(&norm_mode));
        Arc::new(Player {
            now: Mutex::new(Now::default()),
            current: Mutex::new(None),
            aplay_pid: AtomicU32::new(0),
            aplay_gate: Mutex::new(AplayControl::default()),
            pcm_trace: Mutex::new(None),
            dialog_active: AtomicBool::new(false),
            talk_mode: Mutex::new(TalkMode::default()),
            gain: AtomicU32::new(1.0f32.to_bits()),
            paused: AtomicBool::new(false),
            paused_pos: Mutex::new(0.0),
            generation: AtomicU32::new(0),
            cache,
            queue: Mutex::new(VecDeque::new()),
            recent: Mutex::new(VecDeque::new()),
            removed: Mutex::new(None),
            refill: Mutex::new(None),
            bridge,
            core_mixed: AtomicBool::new(false),
            norm_mode,
            loudness,
        })
    }

    pub(crate) fn set_loudness_dir(&self, dir: &Path) {
        self.loudness.bind_dir(dir);
    }

    pub(crate) fn set_norm_mode(&self, mode: NormMode) {
        self.norm_mode.store(mode as u8, Ordering::Relaxed);
    }

    pub(crate) fn norm_mode(&self) -> NormMode {
        NormMode::from_u8(self.norm_mode.load(Ordering::Relaxed))
    }

    pub(crate) fn remote_state(&self) -> Value {
        let mut gate = self.aplay_gate.lock().unwrap();
        self.remote_state_locked(&mut gate)
    }

    fn remote_state_locked(&self, gate: &mut AplayControl) -> Value {
        let n = self.status();
        let pos = self.pos();
        let mut state = remote_state_for(&n, pos);
        let repeat = gate.repeat;
        state["repeat"] = json!(repeat == Repeat::One);
        state["repeat_mode"] = json!(repeat.mode());
        state["pcm_released"] = json!(self.pcm_released_locked(gate));
        // В YaJarvis 0.11.9+ Bluetooth-микшер играет музыку вместе с голосом:
        // при `"mixed": true` ядро приглушает VK по `volume`, а не ставит на паузу.
        if n.playing
            && !n.paused
            && self.core_mixed.load(Ordering::Acquire)
            && self.talk_mode() != TalkMode::Pause
        {
            state["mixed"] = json!(true);
        }
        state
    }

    fn set_core_mixed(&self, generation: u32, mixed: bool) {
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        if self.core_mixed.swap(mixed, Ordering::SeqCst) != mixed {
            let mut gate = self.aplay_gate.lock().unwrap();
            if self.generation.load(Ordering::SeqCst) == generation {
                self.emit_state_locked(&mut gate);
            } else {
                self.core_mixed.store(false, Ordering::SeqCst);
            }
        }
    }

    fn emit_state_locked(&self, gate: &mut AplayControl) {
        if let Some(bridge) = &self.bridge {
            bridge.emit_state(self.remote_state_locked(gate));
        }
    }

    pub fn status(&self) -> Now {
        self.now.lock().unwrap().clone()
    }

    /// Текущий трек (клонируется) или None, если ничего не играет/не выбрано.
    pub fn current_track(&self) -> Option<Track> {
        self.current.lock().unwrap().clone()
    }

    /// Ответ VK может прийти уже после автоматической смены трека.
    pub fn set_liked(&self, id: &str, liked: bool) {
        let mut now = self.now.lock().unwrap();
        if now.id == id { now.liked = liked; }
    }

    pub fn set_preload(&self, n: usize) {
        self.cache.set_count(n);
        self.cache.queue(&self.queue.lock().unwrap());
    }

    /// Сыграть трек в фоне. Останавливает предыдущий. Возвращается сразу.
    pub fn play(self: &Arc<Self>, track: Track) {
        self.play_queue(track, Vec::new());
    }

    /// Старые панели: после unqueue выбранная запись уже находится в removed.
    pub(crate) fn play_known(self: &Arc<Self>, id: &str) -> Option<Track> {
        let mut gate = self.aplay_gate.lock().unwrap();
        let track = self.take_removed(id).or_else(|| self.take_by_id(id))?;
        self.discard_suggestions(&gate);
        self.play_at_locked(track.clone(), 0.0, &mut gate);
        Some(track)
    }

    fn play_at_locked(self: &Arc<Self>, track: Track, offset: f64, gate: &mut AplayControl) {
        if let Some(old) = self.current_track().filter(|old| old.id != track.id) {
            gate.previous.push_front(old);
            gate.previous.truncate(12);
        }
        self.start_track_locked(track, offset, gate, true);
    }

    fn start_track_locked(self: &Arc<Self>, track: Track, offset: f64, gate: &mut AplayControl, record: bool) {
        self.stop_locked(gate);
        *self.current.lock().unwrap() = Some(track.clone());
        let generation = self.generation.load(Ordering::SeqCst);
        *self.now.lock().unwrap() = Now {
            id: track.id.clone(),
            artist: track.artist.clone(),
            title: track.title.clone(),
            album: track.album.clone(),
            duration: track.duration,
            cover: track.cover.clone(),
            ring_cover: track.ring_cover.clone(),
            playing: true,
            paused: false,
            liked: track.liked,
        };
        *self.paused_pos.lock().unwrap() = offset;

        if record {
            let mut rec = self.recent.lock().unwrap();
            rec.retain(|(t, _)| t.id != track.id);
            let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
            rec.push_front((track.clone(), ms as u64));
            rec.truncate(RECENT_MAX);
        }

        if let Err(e) = self.spawn_track(track, generation, offset, false, false) {
            self.set_failed_locked(offset, false);
            eprintln!("vkpymusic: не удалось запустить воспроизведение: {e}");
        } else {
            self.prepare_radio(gate);
        }
        self.emit_state_locked(gate);
    }

    fn spawn_track(
        self: &Arc<Self>, track: Track, generation: u32, offset: f64, resuming: bool, retried: bool,
    ) -> io::Result<()> {
        self.cache.activate(&track, generation);
        self.cache.queue(&self.queue.lock().unwrap());
        let me = Arc::clone(self);
        let trace = Arc::new(Trace::new(offset, retried));
        let worker_trace = Arc::clone(&trace);
        std::thread::Builder::new()
            .name("vk-play".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                let mut retry_at = None;
                if let Err(e) = Arc::clone(&me).stream(track, generation, offset, &mut retry_at, &worker_trace) {
                    let mut gate = me.aplay_gate.lock().unwrap();
                    if me.generation.load(Ordering::SeqCst) == generation {
                        eprintln!("{}", worker_trace.summary(generation, me.aplay_pid.load(Ordering::SeqCst)));
                        me.cache.discard_current(generation);
                        me.set_failed_locked(retry_at.unwrap_or(offset), resuming || retry_at.is_some());
                        me.emit_state_locked(&mut gate);
                        eprintln!("vkpymusic: воспроизведение: {e}");
                    }
                }
            })
            ?;
        *self.pcm_trace.lock().unwrap() = Some((generation, Arc::clone(&trace)));
        if pcm_diag::available() {
            let player = Arc::downgrade(self);
            let trace = Arc::downgrade(&trace);
            let _ = std::thread::Builder::new().name("vk-pcm-diag".into()).stack_size(128 * 1024).spawn(move || {
                loop {
                    {
                        let (Some(player), Some(trace)) = (player.upgrade(), trace.upgrade()) else { break };
                        let active = player.pcm_trace.lock().unwrap().as_ref()
                            .is_some_and(|(g, t)| *g == generation && Arc::ptr_eq(t, &trace));
                        if !active || player.generation.load(Ordering::SeqCst) != generation { break; }
                        let pid = player.aplay_pid.load(Ordering::SeqCst);
                        trace.sample(pid);
                        if trace.startup_stalled(pid) {
                            player.recover_pcm_start(generation, pid, &trace);
                        }
                    }
                    std::thread::sleep(pcm_diag::INTERVAL);
                }
            });
        }
        Ok(())
    }

    pub(crate) fn set_dialog_active(&self, active: bool) {
        self.dialog_active.store(active, Ordering::SeqCst);
    }

    pub(crate) fn set_talk_mode(&self, mode: TalkMode) {
        let changed = {
            let mut cur = self.talk_mode.lock().unwrap();
            let diff = *cur != mode;
            *cur = mode;
            diff
        };
        if changed && self.core_mixed.load(Ordering::Acquire) {
            let mut gate = self.aplay_gate.lock().unwrap();
            self.emit_state_locked(&mut gate);
        }
    }

    pub(crate) fn talk_mode(&self) -> TalkMode {
        *self.talk_mode.lock().unwrap()
    }

    pub(crate) fn set_gain(&self, gain: f64) {
        self.gain.store((gain.clamp(0.0, 1.0) as f32).to_bits(), Ordering::Relaxed);
    }

    fn target_gain(&self) -> f32 {
        if self.talk_mode() != TalkMode::Duck { return 1.0; }
        let gain = f32::from_bits(self.gain.load(Ordering::Relaxed));
        // На старом ядре события диалога могут приходить без volume.
        if self.dialog_active.load(Ordering::Relaxed) { gain.min(0.18) } else { gain }
    }

    fn recover_pcm_start(self: &Arc<Self>, generation: u32, pid: u32, trace: &Trace) {
        // Ручные pause/seek/next могут опередить наблюдателя; они всегда выигрывают.
        let mut gate = self.aplay_gate.lock().unwrap();
        if self.generation.load(Ordering::SeqCst) != generation
            || self.aplay_pid.load(Ordering::SeqCst) != pid
            || self.paused.load(Ordering::SeqCst)
            || self.dialog_active.load(Ordering::SeqCst)
            || !trace.startup_stalled(pid)
        {
            return;
        }

        eprintln!("{}", trace.summary(generation, pid));
        let (_, closed_pid) = self.cancel_audio_locked(&mut gate);
        let pos = trace.offset; // ALSA не приняла ни одного кадра.
        self.set_failed_locked(pos, true);
        if pid_alive(closed_pid) {
            self.emit_state_locked(&mut gate);
            eprintln!("vkpymusic: pcm-recovery: прежний aplay pid={pid} не завершился; оставил паузу pos={pos:.2}");
            return;
        }
        if trace.retried {
            self.emit_state_locked(&mut gate);
            eprintln!("vkpymusic: pcm-recovery: повторное зависание; оставил паузу pos={pos:.2}");
            return;
        }
        eprintln!("vkpymusic: pcm-recovery: aplay pid={pid} завис до старта PCM; одна попытка с pos={pos:.2}");
        match self.resume_locked(|track, g, pos| self.spawn_track(track, g, pos, true, true)) {
            Ok(true) => self.emit_state_locked(&mut gate),
            Ok(false) => self.emit_state_locked(&mut gate),
            Err(e) => {
                self.emit_state_locked(&mut gate);
                eprintln!("vkpymusic: pcm-recovery: не удалось продолжить: {e}");
            }
        }
    }

    fn set_failed_locked(&self, offset: f64, can_retry: bool) {
        self.cache.cancel(false);
        self.pcm_trace.lock().unwrap().take();
        *self.paused_pos.lock().unwrap() = offset;
        self.paused.store(can_retry, Ordering::SeqCst);
        let mut n = self.now.lock().unwrap();
        n.playing = can_retry;
        n.paused = can_retry;
    }

    fn clamp_position(secs: f64, duration: u64) -> f64 {
        let secs = if secs.is_finite() { secs.max(0.0) } else { 0.0 };
        // Не ставим курсор за последний кадр; неизвестная длительность не ограничивает обычный seek.
        if duration == 0 { secs.min(u32::MAX as f64) } else { secs.min((duration as f64 - 0.1).max(0.0)) }
    }

    /// На паузе перемотка меняет сохранённую позицию, не открывая ALSA.
    pub fn seek(self: &Arc<Self>, secs: f64) -> bool {
        let mut gate = self.aplay_gate.lock().unwrap();
        let track = self.current.lock().unwrap().clone();
        let Some(track) = track else { return false };
        let target = Self::clamp_position(secs, track.duration);
        if self.paused.load(Ordering::SeqCst) {
            *self.paused_pos.lock().unwrap() = target;
            self.emit_state_locked(&mut gate);
        } else {
            // Перемотка не меняет время начала прослушивания.
            self.start_track_locked(track, target, &mut gate, false);
        }
        true
    }

    /// Играть очередь треков: первый сразу, остальные — в очередь.
    /// `first` — первый трек, `rest` — последующие (например, популярное артиста).
    pub fn play_queue(self: &Arc<Self>, first: Track, rest: Vec<Track>) {
        self.play_selection(first, rest, None);
    }

    pub(crate) fn play_selection(self: &Arc<Self>, first: Track, rest: Vec<Track>, radio: Option<AutoRadio>) {
        let mut gate = self.aplay_gate.lock().unwrap();
        self.clear_refill();
        gate.auto_radio = radio;
        gate.cycle.clear();
        *self.removed.lock().unwrap() = None;
        *self.queue.lock().unwrap() = rest.into();
        self.play_at_locked(first, 0.0, &mut gate);
    }

    // На последнем треке загружаем первую страницу заранее, чтобы «Дальше»
    // заполнилось до конца песни. Вызов VK выполняется за пределами gate.
    fn prepare_radio(self: &Arc<Self>, gate: &AplayControl) {
        let Some(make) = &gate.auto_radio else { return };
        if gate.repeat != Repeat::Off || self.queue_len() != 0 || self.has_refill() { return; }
        let Some(source) = self.current_track().and_then(|t| make(&t)) else { return };
        *self.refill.lock().unwrap() = Some(Arc::new(Mutex::new(source)));
        let generation = self.generation.load(Ordering::SeqCst);
        let player = Arc::clone(self);
        let _ = std::thread::Builder::new().name("vk-auto-radio".into()).spawn(move || {
            player.refill_for(Some(generation));
        });
    }

    fn discard_suggestions(&self, gate: &AplayControl) {
        if gate.auto_radio.is_some() && self.has_refill() {
            self.clear_refill();
            self.clear_queue();
        }
    }

    /// Играть бесконечный поток: первый трек сразу, остальные — в очередь, а
    /// когда очередь кончится, `load` подгрузит следующую порцию.
    ///
    /// `load` получает номер порции (VK `append`) и возвращает треки. Пустой
    /// результат означает конец потока — подкачка отключается.
    pub fn play_stream<F>(self: &Arc<Self>, first: Track, rest: Vec<Track>, load: F)
    where
        F: Fn(u32) -> Result<Vec<Track>, String> + Send + 'static,
    {
        self.play_stream_from(first, rest, 1, move |append| {
            load(append).map(|tracks| (tracks, None))
        });
    }

    /// Как `play_stream`, но с явным номером следующей порции.
    ///
    /// Нужен, когда первая порция была добрана несколькими запросами: тогда
    /// подкачка должна стартовать не с 1, а с фактически следующего `append`.
    pub fn play_stream_from<F>(
        self: &Arc<Self>,
        first: Track,
        rest: Vec<Track>,
        next_append: u32,
        load: F,
    ) where
        F: Fn(u32) -> Result<(Vec<Track>, Option<u32>), String> + Send + 'static,
    {
        let mut gate = self.aplay_gate.lock().unwrap();
        gate.cycle.clear();
        gate.auto_radio = None;
        *self.refill.lock().unwrap() = Some(Arc::new(Mutex::new(Refill {
            append: next_append,
            load: Box::new(load),
        })));
        *self.removed.lock().unwrap() = None;
        *self.queue.lock().unwrap() = rest.into();
        self.play_at_locked(first, 0.0, &mut gate);
    }

    /// Пока VK подбирал треки, плеер мог перейти к другой записи или остановиться.
    pub(crate) fn start_radio(
        self: &Arc<Self>, seed: &str, first: Track, rest: Vec<Track>, source: Refill,
    ) -> bool {
        let mut gate = self.aplay_gate.lock().unwrap();
        let now = self.status();
        if !now.playing || now.id != seed { return false; }
        gate.cycle.clear();
        gate.auto_radio = None;
        *self.refill.lock().unwrap() = Some(Arc::new(Mutex::new(source)));
        *self.removed.lock().unwrap() = None;
        *self.queue.lock().unwrap() = rest.into();
        self.play_at_locked(first, 0.0, &mut gate);
        true
    }

    pub(crate) fn can_next(&self) -> bool {
        self.queue_len() > 0 || self.has_refill() || !self.aplay_gate.lock().unwrap().cycle.is_empty()
    }

    pub(crate) fn repeat(&self) -> Repeat {
        self.aplay_gate.lock().unwrap().repeat
    }

    pub(crate) fn set_repeat(self: &Arc<Self>, repeat: Repeat) {
        let mut gate = self.aplay_gate.lock().unwrap();
        if repeat != Repeat::Off { self.discard_suggestions(&gate); }
        gate.repeat = repeat;
        if repeat != Repeat::All { gate.cycle.clear(); }
        self.prepare_radio(&gate);
        self.emit_state_locked(&mut gate);
    }

    fn next_locked(&self, gate: &mut AplayControl, at_end: bool) -> Option<Track> {
        if at_end && gate.repeat == Repeat::One {
            return self.current_track();
        }
        let stream = self.has_refill();
        let cycle = gate.repeat == Repeat::All && !stream;
        let mut queue = self.queue.lock().unwrap();
        if cycle && (at_end || !queue.is_empty() || !gate.cycle.is_empty()) {
            if let Some(current) = self.current_track() {
                gate.cycle.push_back(current);
            }
            if queue.is_empty() {
                std::mem::swap(&mut *queue, &mut gate.cycle);
            }
        }
        let next = queue.pop_front();
        if stream && next.is_some() { gate.auto_radio = None; }
        next
    }

    pub fn clear_refill(&self) {
        *self.refill.lock().unwrap() = None;
    }

    pub fn has_refill(&self) -> bool {
        self.refill.lock().unwrap().is_some()
    }

    pub fn refill(&self) -> bool {
        self.refill_for(None)
    }

    fn refill_for(&self, generation: Option<u32>) -> bool {
        let source = self.refill.lock().unwrap().clone();
        let Some(source) = source else { return false };
        // Сеть занимает только загрузчик конкретной подборки. Stop и смена
        // источника не ждут VK. Второй запрос после EOF проверяет очередь заново.
        let mut loader = source.lock().unwrap();
        if !self.refill.lock().unwrap().as_ref().is_some_and(|s| Arc::ptr_eq(s, &source)) {
            return false;
        }
        if let Some(g) = generation {
            if self.generation.load(Ordering::SeqCst) != g { return false; }
            if self.queue_len() > 0 { return true; }
        }
        let append = loader.append;
        let result = (loader.load)(append);
        let mut slot = self.refill.lock().unwrap();
        if !slot.as_ref().is_some_and(|s| Arc::ptr_eq(s, &source)) { return false; }
        let (tracks, next) = match result {
            Ok(page) => page,
            Err(e) => {
                eprintln!("vkpymusic: догрузка очереди: {e}");
                return false;
            }
        };
        if tracks.is_empty() {
            *slot = None;
            return false;
        }
        loader.append = next.unwrap_or_else(|| append.saturating_add(1));
        let now_id = self.now.lock().unwrap().id.clone();
        let mut queue = self.queue.lock().unwrap();
        for t in tracks {
            if t.id != now_id && !queue.iter().any(|x| x.id == t.id) {
                queue.push_back(t);
            }
        }
        self.cache.queue(&queue);
        !queue.is_empty()
    }

    pub fn next(self: &Arc<Self>) -> bool {
        self.advance(self.generation.load(Ordering::SeqCst), false)
    }

    /// RPC выполняются последовательно. Пустую очередь пополняем в фоне,
    /// чтобы ядро могло прислать stop, не дожидаясь ответа VK.
    pub(crate) fn next_command(self: &Arc<Self>, expected: &str) -> Result<Option<Track>, String> {
        let mut gate = self.aplay_gate.lock().unwrap();
        if !expected.is_empty() && !self.current_track().is_some_and(|t| t.matches_id(expected)) {
            return Err("Трек уже сменился.".into());
        }
        let next = self.next_locked(&mut gate, false);
        if let Some(track) = next {
            self.play_at_locked(track.clone(), 0.0, &mut gate);
            return Ok(Some(track));
        }
        if !self.has_refill() { return Err("Очередь пуста.".into()); }
        let generation = self.generation.load(Ordering::SeqCst);
        if gate.pending_next == Some(generation) { return Ok(None); }
        let player = Arc::clone(self);
        std::thread::Builder::new().name("vk-next".into()).spawn(move || {
            player.advance(generation, false);
            let mut gate = player.aplay_gate.lock().unwrap();
            if gate.pending_next == Some(generation) { gate.pending_next = None; }
        }).map_err(|e| e.to_string())?;
        gate.pending_next = Some(generation);
        Ok(None)
    }

    pub fn can_previous(&self) -> bool {
        !self.aplay_gate.lock().unwrap().previous.is_empty()
    }

    pub fn previous(self: &Arc<Self>) -> bool {
        let mut gate = self.aplay_gate.lock().unwrap();
        let Some(track) = gate.previous.pop_front() else { return false };
        self.discard_suggestions(&gate);
        if gate.cycle.back().is_some_and(|t| t.id == track.id) {
            gate.cycle.pop_back();
        } else if gate.repeat == Repeat::All && !self.has_refill() {
            let mut queue = self.queue.lock().unwrap();
            if queue.back().is_some_and(|t| t.id == track.id) { queue.pop_back(); }
        }
        if let Some(current) = self.current_track() {
            self.queue.lock().unwrap().push_front(current);
        }
        // Не записываем обратный переход в историю, иначе «назад» зациклится.
        self.start_track_locked(track, 0.0, &mut gate, true);
        true
    }

    /// Число треков в очереди после текущего.
    pub fn queue_len(&self) -> usize {
        self.queue.lock().unwrap().len()
    }

    /// Следующие треки очереди (для snapshot).
    pub fn queue_preview(&self, limit: usize) -> Vec<Track> {
        self.queue.lock().unwrap().iter().take(limit).cloned().collect()
    }

    /// Недавно проигранные треки («недавно играло»), свежие — в начале.
    pub fn recent_tracks(&self, limit: usize) -> Vec<Track> {
        self.recent.lock().unwrap().iter().take(limit).map(|(t, _)| t.clone()).collect()
    }

    pub(crate) fn history(&self) -> Vec<(Track, u64)> {
        self.recent.lock().unwrap().iter().cloned().collect()
    }

    pub(crate) fn legacy_ids(&self, audio: i64) -> Vec<String> {
        let mut ids = Vec::new();
        let mut collect = |t: &Track| {
            if t.audio_id == audio { ids.push(t.id.clone()); }
        };
        self.current.lock().unwrap().iter().for_each(&mut collect);
        self.removed.lock().unwrap().iter().for_each(&mut collect);
        self.queue.lock().unwrap().iter().for_each(&mut collect);
        self.recent.lock().unwrap().iter().for_each(|(t, _)| collect(t));
        ids
    }

    /// Найти трек по id (в «сейчас», очереди и недавно играло). Используется
    /// для op `play_id` — клика по треку в списке очереди/истории. Если трек
    /// нашёлся в очереди, вынимаем его оттуда.
    pub fn take_by_id(&self, id: &str) -> Option<Track> {
        // Текущий трек (переключаем на него заново).
        if let Some(t) = self.current.lock().unwrap().as_ref() {
            if t.matches_id(id) {
                return Some(t.clone());
            }
        }
        // Очередь: вынимаем найденный трек.
        {
            let mut q = self.queue.lock().unwrap();
            if let Some(pos) = q.iter().position(|t| t.matches_id(id)) {
                return q.remove(pos);
            }
        }
        // Недавно играло.
        self.recent.lock().unwrap().iter().find(|(t, _)| t.matches_id(id)).map(|(t, _)| t.clone())
    }

    /// Очистить очередь (при остановке/смене воспроизведения).
    pub fn clear_queue(&self) {
        let mut q = self.queue.lock().unwrap();
        q.clear();
        self.cache.queue(&q);
    }

    /// Удалить трек из очереди по индексу. Возвращает true, если удалён.
    /// Удалённый трек сохраняется в `removed`, чтобы op `play_id` (клик по
    /// треку в «Очереди») смог его найти и проиграть после удаления.
    pub fn unqueue(self: &Arc<Self>, index: usize) -> bool {
        self.unqueue_checked(index, None)
    }

    pub fn unqueue_checked(self: &Arc<Self>, index: usize, expected: Option<&str>) -> bool {
        let gate = self.aplay_gate.lock().unwrap();
        let mut q = self.queue.lock().unwrap();
        if q.get(index).is_some_and(|t| expected.is_none_or(|id| t.matches_id(id))) {
            let removed = q.remove(index);
            *self.removed.lock().unwrap() = removed;
            self.cache.queue(&q);
            drop(q);
            self.prepare_radio(&gate);
            true
        } else {
            false
        }
    }

    pub fn move_queued(&self, index: usize, to: usize, expected: &str, target: &str) -> bool {
        let mut q = self.queue.lock().unwrap();
        if !q.get(index).is_some_and(|t| t.matches_id(expected))
            || !q.get(to).is_some_and(|t| t.matches_id(target))
        {
            return false;
        }
        let track = q.remove(index).unwrap();
        q.insert(to, track);
        self.cache.queue(&q);
        true
    }

    pub fn play_queued(self: &Arc<Self>, index: usize, expected: Option<&str>) -> bool {
        let mut gate = self.aplay_gate.lock().unwrap();
        let cycle = gate.repeat == Repeat::All && !self.has_refill();
        let mut q = self.queue.lock().unwrap();
        if !q.get(index).is_some_and(|t| expected.is_none_or(|id| t.matches_id(id))) {
            return false;
        }
        let track = q.remove(index).unwrap();
        drop(q);
        if self.has_refill() { gate.auto_radio = None; }
        if cycle && let Some(old) = self.current_track() {
            gate.cycle.push_back(old);
        }
        // Переход внутри микса сохраняет источник подкачки.
        self.play_at_locked(track, 0.0, &mut gate);
        true
    }

    pub fn pcm_released(&self) -> bool {
        let mut gate = self.aplay_gate.lock().unwrap();
        self.pcm_released_locked(&mut gate)
    }

    fn pcm_released_locked(&self, gate: &mut AplayControl) -> bool {
        gate.pending_release.retain(|&pid| pid_alive(pid));
        gate.pending_release.is_empty() && self.aplay_pid.load(Ordering::SeqCst) == 0
    }

    /// Взять трек, удалённый последним через `unqueue` (для `play_id`).
    pub fn take_removed(&self, id: &str) -> Option<Track> {
        let mut removed = self.removed.lock().unwrap();
        if removed.as_ref().is_some_and(|track| track.matches_id(id)) { removed.take() } else { None }
    }

    /// Добавление из медиатеки не сбрасывает текущий трек или очередь.
    pub fn enqueue_tracks(&self, tracks: impl IntoIterator<Item = Track>) {
        let mut tracks = tracks.into_iter().peekable();
        if tracks.peek().is_none() { return; }
        let gate = self.aplay_gate.lock().unwrap();
        self.discard_suggestions(&gate);
        let mut q = self.queue.lock().unwrap();
        q.extend(tracks);
        self.cache.queue(&q);
    }

    /// Текущая позиция в секундах. После паузы возвращаем зафиксированную
    /// позицию (`paused_pos`), чтобы ядро не сбрасывало полоску в начало.
    pub fn pos(&self) -> f64 {
        self.progress().0
    }

    /// Отдельный Trace на поколение: запоздалые записи не двигают новый трек.
    pub(crate) fn progress(&self) -> (f64, bool) {
        let n = self.now.lock().unwrap();
        if !n.playing { return (0.0, false); }
        if !n.paused && let Some((_, trace)) = self.pcm_trace.lock().unwrap().as_ref() {
            return trace.position();
        }
        (*self.paused_pos.lock().unwrap(), false)
    }

    /// Остановить воспроизведение.
    pub fn stop(&self) {
        let mut gate = self.aplay_gate.lock().unwrap();
        self.stop_locked(&mut gate);
        self.emit_state_locked(&mut gate);
    }

    fn stop_locked(&self, gate: &mut AplayControl) {
        gate.talk_pause = None;
        self.cancel_audio_locked(gate);
        self.set_failed_locked(0.0, false);
    }

    /// Отменяем только задачу и закрываем её ALSA-выход. Очередь, текущий трек
    /// и подкачка микса не трогаются.
    fn cancel_audio_locked(&self, gate: &mut AplayControl) -> (u32, u32) {
        self.cache.cancel(false);
        self.pcm_trace.lock().unwrap().take();
        self.core_mixed.store(false, Ordering::SeqCst);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        let pid = self.aplay_pid.swap(0, Ordering::SeqCst);
        gate.mark_expected_stop(pid);
        gate.pending_release.retain(|&old| pid_alive(old));
        if pid != 0 && !kill_pid(pid) {
            gate.pending_release.push(pid);
            eprintln!("vkpymusic: aplay pid={pid} не освободил выход после остановки");
        }
        (generation, pid)
    }

    /// Полная остановка: гасим звук и отключаем бесконечную подкачку.
    pub fn stop_and_clear(&self) {
        let mut gate = self.aplay_gate.lock().unwrap();
        self.stop_locked(&mut gate);
        gate.auto_radio = None;
        self.clear_refill();
        self.clear_queue();
        *self.removed.lock().unwrap() = None;
        gate.previous.clear();
        gate.cycle.clear();
        gate.repeat = Repeat::Off;
        self.cache.cancel(true);
        *self.current.lock().unwrap() = None;
        *self.now.lock().unwrap() = Now::default();
        self.emit_state_locked(&mut gate);
    }

    pub(crate) fn reset_account(&self) {
        self.stop_and_clear();
        self.recent.lock().unwrap().clear();
    }

    /// Ручная пауза отменяет право наблюдателя возобновлять этот трек.
    pub fn pause(&self) -> bool {
        let mut gate = self.aplay_gate.lock().unwrap();
        gate.talk_pause = None;
        let now = self.status();
        if !now.playing { return false; }
        if !now.paused {
            self.pause_locked(now.duration, &mut gate);
            self.emit_state_locked(&mut gate);
        }
        true
    }

    fn pause_locked(&self, duration: u64, gate: &mut AplayControl) -> (u32, u32) {
        let mut pos = Self::clamp_position(self.pos(), duration);
        if let Some((generation, trace)) = self.pcm_trace.lock().unwrap().take() {
            let pid = self.aplay_pid.load(Ordering::SeqCst);
            if trace.startup_stalled(pid) {
                pos = Self::clamp_position(trace.offset, duration);
            }
            eprintln!("{}", trace.summary(generation, pid));
        }
        let (generation, pid) = self.cancel_audio_locked(gate);
        *self.paused_pos.lock().unwrap() = pos;
        self.paused.store(true, Ordering::SeqCst);
        self.now.lock().unwrap().paused = true;
        eprintln!("vkpymusic: пауза pos={pos:.2}; выход освобождается (бывший pid={pid})");
        (generation, pid)
    }

    /// После ручного Play конец разговора уже не владеет этой паузой.
    pub fn resume(self: &Arc<Self>) -> bool {
        let mut gate = self.aplay_gate.lock().unwrap();
        gate.talk_pause = None;
        match self.resume_locked(|track, generation, pos| self.spawn_track(track, generation, pos, true, false)) {
            Ok(resumed) => {
                if resumed { self.emit_state_locked(&mut gate); }
                resumed
            }
            Err(e) => {
                eprintln!("vkpymusic: не удалось продолжить: {e}");
                false
            }
        }
    }

    fn resume_locked(
        &self, launch: impl FnOnce(Track, u32, f64) -> io::Result<()>,
    ) -> io::Result<bool> {
        if !self.paused.load(Ordering::SeqCst) { return Ok(false); }
        let track = self.current.lock().unwrap().clone();
        let Some(track) = track else { return Ok(false) };
        let pos = *self.paused_pos.lock().unwrap();
        let generation = self.generation.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
        launch(track, generation, pos)?;
        self.paused.store(false, Ordering::SeqCst);
        self.now.lock().unwrap().paused = false;
        eprintln!("vkpymusic: продолжение pos={pos:.2}; поколение={generation}");
        Ok(true)
    }

    pub(crate) fn pause_for_talk(&self) -> Option<TalkPause> {
        let mut gate = self.aplay_gate.lock().unwrap();
        let now = self.status();
        if let Some(ticket) = gate.talk_pause {
            if ticket.generation == self.generation.load(Ordering::SeqCst) && now.playing && now.paused {
                return Some(ticket);
            }
            gate.talk_pause = None;
        }
        if !now.playing || now.paused { return None; }
        let (generation, pid) = self.pause_locked(now.duration, &mut gate);
        gate.serial = gate.serial.wrapping_add(1);
        let ticket = TalkPause { generation, pid, serial: gate.serial };
        gate.talk_pause = Some(ticket);
        self.emit_state_locked(&mut gate);
        Some(ticket)
    }

    /// Конец разговора может возобновить только принадлежащую ему паузу.
    pub(crate) fn resume_after_talk(self: &Arc<Self>, ticket: TalkPause) -> io::Result<bool> {
        let mut gate = self.aplay_gate.lock().unwrap();
        if gate.talk_pause != Some(ticket) { return Ok(false); }
        gate.talk_pause = None;
        if self.generation.load(Ordering::SeqCst) != ticket.generation {
            return Ok(false);
        }
        let resumed = self.resume_locked(|track, generation, pos| self.spawn_track(track, generation, pos, true, false))?;
        if resumed { self.emit_state_locked(&mut gate); }
        Ok(resumed)
    }

    /// Скачать, декодировать и вывести mp3 в aplay (фоновый поток).
    /// `offset_secs` — с какой позиции начать (перемотка).
    /// Отмена — по поколению: если self.generation != gen_id, поток устарел и
    /// должен остановиться (используется при повторных play/seek/stop, чтобы
    /// старые потоки не накладывали звук на новый).
    fn stream(
        self: Arc<Self>, track: Track, gen_id: u32, offset_secs: f64, retry_at: &mut Option<f64>, trace: &Trace,
    ) -> Result<(), String> {
        let current = || self.generation.load(Ordering::Acquire) != gen_id;

        let key = Key::from(&track);
        if key.hls() || self.cache.list(&key).is_some() {
            return self.stream_hls(&track, gen_id, offset_secs, retry_at, trace, None);
        }

        // Для MP3 используем один декодер на кешированный префикс и продолжение.
        // Первый блок читаем сразу для быстрого старта (и проверки #EXTM3U),
        // а остаток файла докачиваем в фоне в сжатом виде, пока трек играет.
        trace.phase("mp3-load-decode", None);
        let mp3_stopped = AtomicBool::new(false);
        let mp3_cancelled = || current() || mp3_stopped.load(Ordering::Acquire);
        let mut reader = self.cache.reader(&key, Ticket::Playing(gen_id), &mp3_cancelled);
        if reader.fill_buf().map_err(|e| e.to_string())?.starts_with(b"#EXTM3U") {
            let mut list = Vec::new();
            reader.take(512 * 1024).read_to_end(&mut list).map_err(|e| e.to_string())?;
            return Arc::clone(&self).stream_hls(&track, gen_id, offset_secs, retry_at, trace, Some(list));
        }
        pipe_mp3(reader, &mp3_stopped, |stream| {
            let mut decoder = Decoder::new(stream);
            let mut output = None;
            let mut pcm = Vec::new();
            let mut skip = offset_secs;
            let mut played = 0.0;
            let mut rate = OUT_RATE;
            loop {
                if current() { return Ok(false); }
                let end = match decoder.next_frame() {
                    Ok(frame) => {
                        rate = frame.sample_rate as usize;
                        append_stereo(&frame, &mut pcm);
                        false
                    }
                    Err(minimp3::Error::Eof) => true,
                    Err(e) => {
                        *retry_at = Some(offset_secs + played);
                        return Err(format!("декодирование MP3: {e}"));
                    }
                };
                let frames = pcm.len() / OUT_CHANNELS;
                if !end && frames < rate / 2 { continue; }
                let duration = frames as f64 / rate as f64;
                if skip < duration {
                    if output.is_none() {
                        trace.phase("aplay-open", None);
                        output = AplaySink::open(&self, gen_id, &track.id, offset_secs, spawn_aplay);
                        if let Some(sink) = output.as_mut() {
                            sink.normalizer.seed_pcm(&pcm, rate, self.norm_mode());
                        }
                    }
                    let Some(sink) = output.as_mut() else { return Ok(false) };
                    write_pcm(sink, &pcm, rate, skip, &current, trace)
                        .map_err(|e| format!("запись звука: {e}"))?;
                    played += duration - skip;
                }
                skip = (skip - duration).max(0.0);
                pcm.clear();
                if end { break; }
            }
            if output.is_none() { return Err("нет данных MP3 для воспроизведения".into()); }
            if let Some(sink) = output.as_mut() {
                sink.finish(trace, &current)
                    .map_err(|e| format!("запись звука: {e}"))?;
                if !current() {
                    sink.normalizer.finalize(true);
                }
            }
            trace.phase("eof", None);
            drop(output);
            Ok(true)
        }).and_then(|finished| {
            if finished {
                self.finish_track(gen_id);
            }
            Ok(())
        })
    }

    /// Потоковое воспроизведение HLS по сегментам (~5 сек). Скачиваем плейлист,
    /// декодируем первый (или перемотанный) сегмент и сразу пишем звук в aplay,
    /// остальные сегменты докачиваем на ходу. Перемотка = пропуск сегментов.
    fn stream_hls(
        self: Arc<Self>,
        track: &Track,
        gen_id: u32,
        offset_secs: f64,
        retry_at: &mut Option<f64>,
        trace: &Trace,
        manifest: Option<Vec<u8>>,
    ) -> Result<(), String> {
        let current = || self.generation.load(Ordering::Acquire) != gen_id;
        let key = Key::from(track);
        let ticket = Ticket::Playing(gen_id);
        trace.phase("hls-playlist", None);
        *retry_at = Some(offset_secs);
        let pl = if let Some(pl) = self.cache.list(&key) { pl } else {
            let _priority = self.cache.demand();
            let text = match manifest {
                Some(bytes) => bytes,
                None => crate::curl::media_bytes(&track.url, 512 * 1024, &current)?,
            };
            if current() { return Ok(()); }
            let pl = Arc::new(crate::hls::HlsPlaylist::prepare(&track.url, &text, &current)?);
            self.cache.save_list(&key, ticket, Arc::clone(&pl));
            pl
        };
        let total = pl.segment_count();
        if total == 0 {
            return Err("в HLS-плейлисте нет сегментов".into());
        }
        let offset = offset_secs.max(0.0);
        let start_seg = pl.segment_at(offset);
        self.cache.set_hls_start(gen_id, start_seg);
        // Сколько секунд пропустить внутри первого сегмента.
        let skip_in_first = offset - pl.segment_start(start_seg);

        let mut output = None;
        let load = |seg, stopped: &AtomicBool| {
            let cancelled = || current() || stopped.load(Ordering::Acquire);
            if cancelled() { return Ok(None); }
            if let Some((kind, data)) = self.cache.audio(&key, seg)
                && let Ok(pcm) = decode_audio(kind, &data)
            {
                return Ok(Some(pcm));
            }
            let _priority = self.cache.demand();
            pl.load_audio(seg, &cancelled, |kind, audio| {
                let pcm = decode_audio(kind, &audio)?;
                self.cache.save_audio(&key, ticket, seg, kind, audio);
                Ok(pcm)
            })
        };
        // Только поток вывода меняет позицию повтора и фазу диагностики.
        // Ошибка загрузки следующего сегмента не обрывает текущий.
        trace.phase("hls-prepare", Some(start_seg + 1));
        pipe_segments(start_seg..total, load, |seg, decoded| {
            let pos = if seg == start_seg { offset } else { pl.segment_start(seg) };
            *retry_at = Some(pos);
            let (pcm, sample_rate) = decoded.map_err(|e| {
                if let Some(sink) = &output {
                    AplaySink::mark_expected_stop(sink);
                }
                format!("HLS: сегмент {} из {} после трёх попыток: {e}. Пауза на {pos:.2} с", seg + 1, total)
            })?;
            if output.is_none() {
                trace.phase("aplay-open", None);
                output = AplaySink::open(&self, gen_id, &track.id, offset, spawn_aplay);
                if let Some(sink) = output.as_mut() {
                    sink.normalizer.seed_pcm(&pcm, sample_rate, self.norm_mode());
                }
            }
            let Some(sink) = output.as_mut() else { return Ok(()) };
            let start_secs = if seg == start_seg { skip_in_first } else { 0.0 };
            write_pcm(sink, &pcm, sample_rate, start_secs, &current, trace)
                .map_err(|e| format!("запись звука: {e}"))?;
            if seg + 1 < total {
                *retry_at = Some(pl.segment_start(seg + 1));
                trace.phase("hls-prepare", Some(seg + 2));
            }
            Ok(())
        })?;
        if current() { return Ok(()); }
        if let Some(sink) = output.as_mut() {
            sink.finish(trace, &current)
                .map_err(|e| format!("запись звука: {e}"))?;
            if !current() {
                sink.normalizer.finalize(true);
            }
        }
        trace.phase("eof", None);
        drop(output);

        self.finish_track(gen_id);
        Ok(())
    }

    fn finish_track(self: &Arc<Self>, gen_id: u32) {
        self.advance(gen_id, true);
    }

    fn advance(self: &Arc<Self>, gen_id: u32, at_end: bool) -> bool {
        for refill in [true, false] {
            let mut gate = self.aplay_gate.lock().unwrap();
            if self.generation.load(Ordering::SeqCst) != gen_id { return false; }
            let next = self.next_locked(&mut gate, at_end && refill);
            if let Some(track) = next {
                self.play_at_locked(track, 0.0, &mut gate);
                return true;
            }
            if refill {
                drop(gate);
                self.refill_for(Some(gen_id));
            } else if at_end {
                self.set_failed_locked(0.0, false);
                self.emit_state_locked(&mut gate);
            }
        }
        false
    }
}

/// Фоновая докачка прямого MP3 в сжатом виде, пока декодер играет начало файла.
/// Передаём уже аллоцированные `Arc<[u8]>` блоки без лишнего копирования.
struct Mp3ChannelReader {
    rx: std::sync::mpsc::Receiver<io::Result<Arc<[u8]>>>,
    cur: Arc<[u8]>,
    pos: usize,
    eof: bool,
}

impl Read for Mp3ChannelReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        while self.pos >= self.cur.len() {
            if self.eof {
                return Ok(0);
            }
            match self.rx.recv() {
                Ok(Ok(chunk)) if chunk.is_empty() => {
                    self.eof = true;
                    return Ok(0);
                }
                Ok(Ok(chunk)) => {
                    self.cur = chunk;
                    self.pos = 0;
                }
                Ok(Err(e)) => {
                    self.eof = true;
                    return Err(e);
                }
                Err(_) => {
                    self.eof = true;
                    return Ok(0);
                }
            }
        }
        let n = (&self.cur[self.pos..]).read(dst)?;
        self.pos += n;
        Ok(n)
    }
}

fn pipe_mp3_chunks<T>(
    mut next_chunk: impl FnMut() -> io::Result<Arc<[u8]>> + Send,
    stopped: &AtomicBool,
    play: impl FnOnce(Mp3ChannelReader) -> Result<T, String>,
) -> Result<T, String> {
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(MP3_PREFETCH_BLOCKS);
        std::thread::Builder::new()
            .name("vk-mp3".into())
            .stack_size(256 * 1024)
            .spawn_scoped(scope, move || {
                while !stopped.load(Ordering::Acquire) {
                    match next_chunk() {
                        Ok(chunk) => {
                            let done = chunk.is_empty();
                            if tx.send(Ok(chunk)).is_err() || done {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("Не удалось запустить загрузчик MP3: {e}"))?;
        let reader = Mp3ChannelReader {
            rx,
            cur: Arc::from([]),
            pos: 0,
            eof: false,
        };
        let result = play(reader);
        stopped.store(true, Ordering::Release);
        result
    })
}

fn pipe_mp3<T>(
    mut reader: crate::preload::Mp3<'_>,
    stopped: &AtomicBool,
    play: impl FnOnce(Mp3ChannelReader) -> Result<T, String>,
) -> Result<T, String> {
    pipe_mp3_chunks(move || reader.next_chunk(), stopped, play)
}

/// Ограниченная очередь HLS-сегментов: загрузчик держит впереди до
/// `HLS_PREFETCH_QUEUE + 1` сегментов (~15 с аудио), пока текущий передаётся
/// в aplay. При выходе потребителя отменяем запрос и разблокируем send.
fn pipe_segments<T: Send>(
    segments: std::ops::Range<usize>,
    load: impl Fn(usize, &AtomicBool) -> Result<Option<T>, String> + Send,
    mut play: impl FnMut(usize, Result<T, String>) -> Result<(), String>,
) -> Result<(), String> {
    let stopped = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::sync_channel(HLS_PREFETCH_QUEUE);
        let stop = &stopped;
        std::thread::Builder::new().name("vk-hls".into()).stack_size(512 * 1024)
            .spawn_scoped(scope, move || {
                for seg in segments {
                    let result = match load(seg, stop) {
                        Ok(Some(data)) => Ok(data),
                        Ok(None) => break,
                        Err(e) => Err(e),
                    };
                    let failed = result.is_err();
                    if tx.send((seg, result)).is_err() || failed { break; }
                }
            }).map_err(|e| format!("Не удалось запустить загрузчик HLS: {e}"))?;
        let result = rx.iter().try_for_each(|(seg, data)| play(seg, data));
        stopped.store(true, Ordering::Release);
        drop(rx);
        result
    })
}

/// Потоковый вывод в aplay (с маршрутизацией `music.pcm` для мультирума,
/// стереопары, Room EQ и Bluetooth A2DP). Право запустить дочерний процесс
/// принадлежит только текущему поколению; отмена и публикация PID идут под одним замком.
type AplayStart = fn(Option<&str>) -> Result<(Child, ChildStdin), String>;

struct AplaySink<'a> {
    child: Option<(Child, ChildStdin)>,
    device: Option<String>,
    room: RoomOutput<'a>,
    player: &'a Player,
    generation: u32,
    start: AplayStart,
    ready: bool,
    gain: f32,
    normalizer: TrackNormalizer,
    /// Сколько байт уже учтено в `Trace` при пустых ответах `music.pcm`
    /// (буферизация мультирума или Bluetooth-микшер 0.11.9+), чтобы не считать дважды в `finish()`.
    core_credited: usize,
    /// Сколько байт подряд `music.pcm` принял с `active=true, paced=true, pcm="", device=None`.
    core_empty_streak: usize,
}

impl<'a> AplaySink<'a> {
    fn open(
        player: &'a Player,
        generation: u32,
        track_id: &str,
        offset_secs: f64,
        start: AplayStart,
    ) -> Option<Self> {
        let _gate = player.aplay_gate.lock().unwrap();
        if player.generation.load(Ordering::SeqCst) != generation {
            return None;
        }
        Some(Self {
            child: None,
            device: None,
            room: RoomOutput::new(player.bridge.as_ref()),
            player,
            generation,
            start,
            ready: false,
            gain: player.target_gain(),
            normalizer: TrackNormalizer::new(
                track_id.to_owned(),
                Arc::clone(&player.loudness),
                offset_secs,
                player.norm_mode(),
            ),
            core_credited: 0,
            core_empty_streak: 0,
        })
    }

    #[cfg(test)]
    fn spawn(player: &'a Player, generation: u32, start: AplayStart) -> Result<Option<Self>, String> {
        let mut gate = player.aplay_gate.lock().unwrap();
        if player.generation.load(Ordering::SeqCst) != generation {
            return Ok(None);
        }
        let (child, stdin) = Self::start_child(player, &mut gate, start, None)?;
        Ok(Some(Self {
            child: Some((child, stdin)),
            device: None,
            room: RoomOutput::new(player.bridge.as_ref()),
            player,
            generation,
            start,
            ready: false,
            gain: player.target_gain(),
            normalizer: TrackNormalizer::new(
                String::new(),
                Arc::clone(&player.loudness),
                0.0,
                player.norm_mode(),
            ),
            core_credited: 0,
            core_empty_streak: 0,
        }))
    }

    fn start_child(
        player: &Player, gate: &mut AplayControl, start: AplayStart, device: Option<&str>,
    ) -> Result<(Child, ChildStdin), String> {
        let (mut child, stdin) = start(device)?;
        // 64 КиБ (~341 мс при 48 кГц стерео) сохраняют быстрый отклик приглушения
        // и защищают от провалов при коротком аппаратном буфере dmix.
        #[cfg(target_os = "linux")]
        if player.talk_mode() == TalkMode::Duck {
            use std::os::fd::AsRawFd;
            // SAFETY: stdin владеет дескриптором до завершения вызова.
            unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETPIPE_SZ, DUCK_PIPE_SZ); }
        }
        let pid = child.id();
        let stopping = Arc::new(AtomicBool::new(false));
        if let Some(stderr) = child.stderr.take() {
            let stopping = Arc::clone(&stopping);
            if let Err(e) = std::thread::Builder::new()
                .name("vk-aplay-stderr".into())
                .stack_size(128 * 1024)
                .spawn(move || log_aplay_stderr(pid, stderr, &stopping))
            {
                kill_child(&mut child);
                return Err(format!("не удалось запустить чтение stderr aplay: {e}"));
            }
        }
        gate.stderr_stop = Some((pid, stopping));
        player.aplay_pid.store(pid, Ordering::SeqCst);
        Ok((child, stdin))
    }

    fn ensure_child(&mut self, device: Option<&str>) -> io::Result<bool> {
        if self.is_cancelled() {
            return Ok(false);
        }
        if self.child.is_some() && self.device.as_deref() == device {
            return Ok(true);
        }
        let mut gate = self.player.aplay_gate.lock().unwrap();
        if self.is_cancelled() {
            return Ok(false);
        }
        if let Some((mut old_child, old_stdin)) = self.child.take() {
            drop(old_stdin);
            let pid = old_child.id();
            gate.mark_expected_stop(pid);
            self.clear_owned_pid_for(pid, &mut gate);
            kill_child(&mut old_child);
        }
        let (child, stdin) = Self::start_child(self.player, &mut gate, self.start, device)
            .map_err(io::Error::other)?;
        self.child = Some((child, stdin));
        self.device = device.map(str::to_owned);
        Ok(true)
    }

    fn close_child(&mut self) {
        let Some((mut old_child, old_stdin)) = self.child.take() else {
            return;
        };
        drop(old_stdin);
        self.device = None;
        let pid = old_child.id();
        {
            let mut gate = self.player.aplay_gate.lock().unwrap();
            gate.mark_expected_stop(pid);
            self.clear_owned_pid_for(pid, &mut gate);
        }
        kill_child(&mut old_child);
    }

    fn write_pcm_chunk(
        &mut self,
        stereo_pcm: &[u8],
        trace: &Trace,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        if stereo_pcm.is_empty() || cancel() {
            return Ok(());
        }
        let routed = self.room.route(stereo_pcm);
        if cancel() {
            return Ok(());
        }
        let bytes = routed.as_deref().unwrap_or(stereo_pcm);
        if bytes.is_empty() {
            if !self.room.paced() {
                // Защита от холостого прокручивания трека, если ядро приняло
                // поток без локального вывода и без собственного темпирования.
                let total = Duration::from_secs_f64(stereo_pcm.len() as f64 / OUT_BYTES_PER_SEC as f64);
                let deadline = Instant::now() + total;
                while !cancel() {
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        break;
                    }
                    std::thread::sleep(rem.min(Duration::from_millis(20)));
                }
            }
            if !cancel() {
                // Учитываем прогресс и готовность предзагрузки сразу: на Bluetooth-микшере
                // YaJarvis 0.11.9+ ядро играет звук само и всегда возвращает `pcm: ""`
                // с `paced: true`. Для мультирума эти байты вычтутся при доигрывании хвоста.
                trace.write_start();
                trace.write_end(Some(stereo_pcm.len()));
                self.core_credited = self.core_credited.saturating_add(stereo_pcm.len());
                self.mark_ready();
                if self.room.active() && self.room.paced() && self.room.device().is_none() {
                    self.core_empty_streak = self.core_empty_streak.saturating_add(stereo_pcm.len());
                    if self.core_empty_streak >= CORE_MIXED_THRESHOLD_BYTES {
                        self.close_child();
                        self.player.set_core_mixed(self.generation, true);
                    }
                }
            }
            return Ok(());
        }
        self.core_empty_streak = 0;
        self.player.set_core_mixed(self.generation, false);
        let device = self.room.device().map(str::to_owned);
        if !self.ensure_child(device.as_deref())? {
            return Ok(());
        }
        trace.write_start();
        let result = self.write_all(bytes);
        let credit = if result.is_ok() && !cancel() {
            let excess = bytes.len().saturating_sub(stereo_pcm.len()).min(self.core_credited);
            self.core_credited -= excess;
            Some(bytes.len() - excess)
        } else {
            None
        };
        trace.write_end(credit);
        result
    }

    fn finish(&mut self, trace: &Trace, cancel: &dyn Fn() -> bool) -> io::Result<()> {
        if !cancel() {
            let mut norm_tail = Vec::new();
            self.normalizer.flush(|l, r| {
                norm_tail.extend_from_slice(&l.to_le_bytes());
                norm_tail.extend_from_slice(&r.to_le_bytes());
            });
            if !norm_tail.is_empty() {
                self.write_pcm_chunk(&norm_tail, trace, cancel)?;
            }
        }
        let mut empty_steps = 0usize;
        while self.room.active() && !cancel() {
            let Some(tail) = self.room.route(&[]) else {
                break;
            };
            if cancel() {
                break;
            }
            if !tail.is_empty() {
                empty_steps = 0;
                let device = self.room.device().map(str::to_owned);
                if !self.ensure_child(device.as_deref())? {
                    break;
                }
                trace.write_start();
                let result = self.write_all(&tail);
                let credit = if result.is_ok() && !cancel() {
                    let excess = tail.len().min(self.core_credited);
                    self.core_credited -= excess;
                    Some(tail.len() - excess)
                } else {
                    None
                };
                trace.write_end(credit);
                result?;
            } else {
                empty_steps += 1;
                if empty_steps >= MAX_EMPTY_FINISH_STEPS {
                    break;
                }
            }
        }
        Ok(())
    }

    fn mark_ready(&mut self) {
        if !self.ready && !self.is_cancelled() {
            self.ready = true;
            self.player.cache.ready(self.generation);
        }
    }

    /// Повторить запись для активного потока; при отказе внешнего устройства
    /// (например, Bluetooth A2DP) вернуться к выводу по умолчанию.
    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.is_cancelled() {
            return Ok(());
        }
        let Some((_, w)) = self.child.as_mut() else {
            return Ok(());
        };
        let local = local_pcm(local_output(), bytes)?;
        let bytes = local.as_ref();
        let mut result = w.write_all(bytes);
        if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe) {
            match self.restart() {
                Ok(false) => return Ok(()),
                Ok(true) if self.is_cancelled() => return Ok(()),
                Ok(true) => {
                    if let Some((_, w)) = self.child.as_mut() {
                        result = w.write_all(bytes);
                    }
                }
                Err(err) if self.device.is_some() => {
                    result = Err(err);
                }
                Err(err) => return Err(err),
            }
            if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
                && let Some(prev_device) = self.device.take()
            {
                eprintln!("vkpymusic: устройство «{prev_device}» недоступно, возвращаюсь к default");
                self.room.clear_device();
                if !self.restart()? || self.is_cancelled() {
                    return Ok(());
                }
                if let Some((_, w)) = self.child.as_mut() {
                    result = w.write_all(bytes);
                }
            }
            if result.as_ref().is_err_and(|e| e.kind() == io::ErrorKind::BrokenPipe) {
                let player = self.player;
                let mut gate = player.aplay_gate.lock().unwrap();
                if self.is_cancelled() {
                    return Ok(());
                }
                if let Some(pid) = self.log_closed("повторная запись не удалась") {
                    // try_wait уже забрал ребёнка: больше не посылаем сигналы по его PID.
                    self.clear_owned_pid_for(pid, &mut gate);
                }
            }
        }
        if result.is_ok() {
            self.mark_ready();
        }
        result
    }

    fn is_cancelled(&self) -> bool {
        self.player.generation.load(Ordering::SeqCst) != self.generation
    }

    fn log_closed(&mut self, action: &str) -> Option<u32> {
        let (child, _) = self.child.as_mut()?;
        let pid = child.id();
        match child.try_wait() {
            Ok(Some(status)) => {
                eprintln!("vkpymusic: aplay pid={pid} закрыл stdin: {status}; {action}");
                Some(pid)
            }
            Ok(None) => {
                eprintln!("vkpymusic: aplay pid={pid} закрыл stdin до выхода; {action}");
                None
            }
            Err(e) => {
                eprintln!("vkpymusic: aplay pid={pid} закрыл stdin; статус недоступен: {e}; {action}");
                None
            }
        }
    }

    fn clear_owned_pid_for(&self, pid: u32, gate: &mut AplayControl) {
        if self.is_cancelled() {
            return;
        }
        if self.player.aplay_pid.compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst).is_ok()
            && gate.stderr_stop.as_ref().is_some_and(|(owner, _)| *owner == pid)
        {
            gate.stderr_stop = None;
        }
    }

    fn restart(&mut self) -> io::Result<bool> {
        let player = self.player;
        let mut gate = player.aplay_gate.lock().unwrap();
        if self.is_cancelled() {
            return Ok(false);
        }
        self.log_closed("перезапускаю после broken pipe");
        if let Some((mut old_child, old_stdin)) = self.child.take() {
            drop(old_stdin);
            self.clear_owned_pid_for(old_child.id(), &mut gate);
            kill_child(&mut old_child);
        }
        let (child, stdin) =
            Self::start_child(player, &mut gate, self.start, self.device.as_deref()).map_err(|e| {
                io::Error::new(io::ErrorKind::BrokenPipe, format!("не удалось перезапустить проигрыватель: {e}"))
            })?;
        self.child = Some((child, stdin));
        Ok(true)
    }
}

impl AplaySink<'_> {
    fn mark_expected_stop(&self) {
        let Some((child, _)) = &self.child else { return };
        let mut gate = self.player.aplay_gate.lock().unwrap();
        if !self.is_cancelled() {
            gate.mark_expected_stop(child.id());
        }
    }
}

impl Drop for AplaySink<'_> {
    fn drop(&mut self) {
        self.normalizer.finalize(false);
        if !self.is_cancelled() {
            self.player.core_mixed.store(false, Ordering::SeqCst);
        }
        let Some((mut child, stdin)) = self.child.take() else { return };
        drop(stdin);
        let pid = child.id();
        let mut gate = self.player.aplay_gate.lock().unwrap();
        gate.mark_expected_stop(pid);
        self.clear_owned_pid_for(pid, &mut gate);
        if self.is_cancelled() {
            // Отменённый поток уже не владелец, его очистка не нужна новой сессии.
            drop(gate);
            kill_child(&mut child);
        } else {
            kill_child(&mut child);
        }
    }
}

/// Надёжно завершить процесс aplay: SIGTERM → пауза → SIGKILL → wait().
///
/// `SIGTERM` одного недостаточно: aplay, застрявший в блокирующем вызове ALSA
/// (типичная ситуация при конфликте за звуковое устройство), сигнал не
/// обрабатывает и продолжает висеть. Поэтому через короткую паузу добиваем
/// `SIGKILL`, а `wait()` переподхватывает процесс, чтобы не оставался зомби.
fn kill_child(child: &mut Child) {
    // Уже завершился — только переподхватываем.
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    let pid = child.id();
    signal(pid as i32, libc::SIGTERM);

    // Даём шанс завершиться штатно (до ~150 мс), проверяя каждые 15 мс.
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
    }

    // Не отреагировал — добиваем.
    let _ = child.kill();
    let _ = child.wait();
}

// Ограничиваем скорость изменения усиления, включая границы сегментов HLS.
#[inline]
fn step_gain(gain: &mut f32, target: f32) -> f32 {
    const STEP: f32 = 1.0 / (OUT_RATE / 5) as f32;
    *gain += (target - *gain).clamp(-STEP, STEP);
    *gain
}

#[cfg(test)]
fn scale_sample(sample: i16, gain: &mut f32, target: f32) -> i16 {
    let g = step_gain(gain, target);
    (sample as f32 * g).round() as i16
}

#[inline]
fn scale_stereo_frame(l: i16, r: i16, gain: &mut f32, target: f32) -> (i16, i16) {
    let g = step_gain(gain, target);
    ((l as f32 * g).round() as i16, (r as f32 * g).round() as i16)
}

#[inline]
fn lerp_i16(s0: i16, s1: i16, rem: i64, out_rate: i64) -> i16 {
    let s0 = s0 as i64;
    let diff = (s1 as i64 - s0) * rem;
    let half = out_rate / 2;
    let rounded = if diff >= 0 {
        (diff + half) / out_rate
    } else {
        (diff - half) / out_rate
    };
    (s0 + rounded).clamp(i16::MIN as i64, i16::MAX as i64) as i16
}

/// Линейная интерполяция одного выходного стерео-кадра для `sample_rate` → `OUT_RATE`.
/// `acc` хранит чередующиеся сэмплы `[L0, R0, L1, R1, ...]`.
#[inline]
fn resample_stereo_linear(acc: &[i16], i: u64, sample_rate: usize) -> (i16, i16) {
    let last = (acc.len() / OUT_CHANNELS) - 1;
    if sample_rate == OUT_RATE {
        let base = (i as usize).min(last) * OUT_CHANNELS;
        return (acc[base], acc[base + 1]);
    }
    let out_rate = OUT_RATE as u64;
    let num = i * sample_rate as u64;
    let idx = (num / out_rate) as usize;
    let rem = (num % out_rate) as i64;
    let base = idx.min(last) * OUT_CHANNELS;
    let l0 = acc[base];
    let r0 = acc[base + 1];
    if rem == 0 || idx >= last {
        return (l0, r0);
    }
    let next = (idx + 1) * OUT_CHANNELS;
    (
        lerp_i16(l0, acc[next], rem, out_rate as i64),
        lerp_i16(r0, acc[next + 1], rem, out_rate as i64),
    )
}

/// Ресемплировать стерео PCM s16 до OUT_RATE (линейная интерполяция) и записать
/// в `sink` (с маршрутизацией через `music.pcm` и выводом в `aplay`).
/// `start_secs` — с какой позиции начать (перемотка). `cancel` — проверка
/// отмены (поколение), вызывается раз на буфер (~43 мс), а не на каждый кадр.
fn write_pcm(
    sink: &mut AplaySink,
    acc: &[i16],
    sample_rate: usize,
    start_secs: f64,
    cancel: &dyn Fn() -> bool,
    trace: &Trace,
) -> std::io::Result<()> {
    let in_frames = acc.len() / OUT_CHANNELS;
    if in_frames == 0 || sample_rate == 0 || cancel() {
        return Ok(());
    }
    // Число выходных кадров зависит от соотношения частот: при апсемплинге
    // (44.1 кГц → 48 кГц) их больше, чем входных. Считаем по формуле, иначе
    // хвост трека обрезался.
    let out_total = in_frames as u64 * OUT_RATE as u64 / sample_rate as u64;
    let start_out = (start_secs.max(0.0) * OUT_RATE as f64) as u64;
    let mut i = start_out;
    let mut out_buf = Vec::with_capacity(WRITE_CHUNK_BYTES);
    let mut target = sink.player.target_gain();
    let mut mode = sink.player.norm_mode();
    sink.normalizer.sync_mode(mode);
    while i < out_total {
        let (l, r) = resample_stereo_linear(acc, i, sample_rate);
        let frame = if sink.normalizer.is_bypass(mode) {
            Some(if target == 1.0 && sink.gain == 1.0 {
                (l, r)
            } else {
                scale_stereo_frame(l, r, &mut sink.gain, target)
            })
        } else {
            let duck = step_gain(&mut sink.gain, target);
            sink.normalizer.process(l, r, mode, duck)
        };
        if let Some((ol, or)) = frame {
            out_buf.extend_from_slice(&ol.to_le_bytes());
            out_buf.extend_from_slice(&or.to_le_bytes());
        }
        i += 1;
        if out_buf.len() >= WRITE_CHUNK_BYTES {
            if cancel() {
                return Ok(());
            }
            sink.write_pcm_chunk(&out_buf, trace, cancel)?;
            out_buf.clear();
            target = sink.player.target_gain();
            mode = sink.player.norm_mode();
            sink.normalizer.sync_mode(mode);
        }
    }
    if !out_buf.is_empty() && !cancel() {
        sink.write_pcm_chunk(&out_buf, trace, cancel)?;
    }
    Ok(())
}

#[cfg(unix)]
fn send_signal(pid: i32, sig: libc::c_int) -> io::Result<()> {
    if unsafe { libc::kill(pid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn send_signal(_pid: i32, _sig: libc::c_int) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "нет POSIX-сигналов"))
}

fn signal(pid: i32, sig: libc::c_int) {
    let _ = send_signal(pid, sig);
}

/// Погасить aplay по PID с эскалацией: SIGTERM → пауза → SIGKILL.
///
/// Используется в `stop()`, где есть только PID (без `Child`), поэтому
/// переподхват зомби здесь не сделать — этим занимается `kill_child`.
/// Процесс, которого уже нет, игнорируется (`kill` вернёт ошибку).
fn kill_pid(pid: u32) -> bool {
    if pid == 0 { return true; }
    for sig in [libc::SIGTERM, libc::SIGKILL] {
        if !pid_alive(pid) { return true; }
        signal(pid as i32, sig);
        for _ in 0..10 {
            if !pid_alive(pid) { return true; }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
    }
    !pid_alive(pid)
}

/// Жив ли процесс (сигнал 0 не доставляет сигнал, только проверяет).
///
/// Зомби (завершившийся, но не переподхваченный родителем) считается мёртвым:
/// он не потребляет память и не держит ALSA, а `kill` на нём ничего не сделает.
#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    if unsafe { libc::kill(pid as i32, 0) } != 0 {
        return false;
    }
    // Состояние `Z` в /proc/<pid>/stat — зомби.
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else {
        // /proc может быть недоступен — доверяем kill(0).
        return true;
    };
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.trim().chars().next());
    state != Some('Z')
}
#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    false
}

#[derive(Debug, PartialEq)]
enum LocalOutput {
    Alsa,
    AAudio(std::path::PathBuf),
    OpenSl(std::path::PathBuf),
    Missing,
}

fn select_output(android: bool, data: &Path) -> LocalOutput {
    if !android { return LocalOutput::Alsa; }
    // Установщик кладёт программы вывода в каталог данных ядра.
    // Ядро запускает плагин в <данные ядра>/plugins/vkpymusic/data.
    if !data.is_absolute() || !data.ends_with("plugins/vkpymusic/data") {
        return LocalOutput::Missing;
    }
    let Some(core) = data.ancestors().nth(3) else { return LocalOutput::Missing };
    for name in ["aaudio-sink", "mini1-pcm"] {
        let path = core.join(name);
        let Ok(meta) = path.symlink_metadata() else { continue };
        if !meta.is_file() { continue; }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 { continue; }
        }
        if name == "aaudio-sink" { return LocalOutput::AAudio(path); }
        return LocalOutput::OpenSl(path);
    }
    LocalOutput::Missing
}

fn local_output() -> &'static LocalOutput {
    static OUTPUT: std::sync::OnceLock<LocalOutput> = std::sync::OnceLock::new();
    OUTPUT.get_or_init(|| select_output(
        Path::new("/system/bin/linker64").is_file() && Path::new("/system/bin/getprop").is_file(),
        &std::env::current_dir().unwrap_or_default(),
    ))
}

// После music.pcm учитываем позицию и буферы в стерео. Только конечный
// вывод на Станции 1 принимает 16-битный моносигнал на той же частоте.
fn local_pcm<'a>(output: &LocalOutput, bytes: &'a [u8]) -> io::Result<std::borrow::Cow<'a, [u8]>> {
    if !matches!(output, LocalOutput::OpenSl(_)) {
        return Ok(std::borrow::Cow::Borrowed(bytes));
    }
    if bytes.len() % 4 != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "неполный стереокадр"));
    }
    let mut mono = Vec::with_capacity(bytes.len() / 2);
    for f in bytes.chunks_exact(4) {
        let l = i16::from_le_bytes([f[0], f[1]]) as i32;
        let r = i16::from_le_bytes([f[2], f[3]]) as i32;
        mono.extend_from_slice(&(((l + r) / 2) as i16).to_le_bytes());
    }
    Ok(std::borrow::Cow::Owned(mono))
}

fn aplay_path() -> &'static str {
    for candidate in ["/usr/bin/aplay", "/bin/aplay", "/usr/local/bin/aplay"] {
        if Path::new(candidate).exists() {
            return candidate;
        }
    }
    "aplay"
}

fn aplay_args(device: Option<&str>) -> [String; 10] {
    let dev = device.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("default");
    // Без `-q`: в alsa-utils `quiet_mode` подавляет `underrun!!!` в stderr,
    // делая диагностику провалов слепой. Штатный баннер фильтруем в `log_aplay_stderr`.
    [
        "-D".into(),
        dev.into(),
        "-t".into(),
        "raw".into(),
        "-f".into(),
        "S16_LE".into(),
        "-r".into(),
        OUT_RATE.to_string(),
        "-c".into(),
        OUT_CHANNELS.to_string(),
    ]
}

fn output_command(output: &LocalOutput, device: Option<&str>) -> Result<Command, String> {
    let mut cmd = match output {
        LocalOutput::AAudio(path) => {
            let mut cmd = Command::new(path);
            cmd.args(["--rate", &OUT_RATE.to_string(), "--channels", "2", "--chunk", "512", "--buffer-bursts", "2"]);
            if let Some(id) = device.and_then(|s| s.parse::<i32>().ok()).filter(|id| *id > 0) {
                cmd.args(["--device", &id.to_string()]);
            }
            cmd
        }
        LocalOutput::OpenSl(path) => {
            let mut cmd = Command::new(path);
            cmd.arg(OUT_RATE.to_string());
            cmd
        }
        LocalOutput::Missing => return Err("нет проигрывателя Android. Обновите пакет станции через JarvisSetup".into()),
        LocalOutput::Alsa => {
            let exe = aplay_path();
            let mut cmd = Command::new(exe);
            if exe == "aplay" && std::env::var_os("PATH").is_none() {
                cmd.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
            }
            cmd.args(aplay_args(device));
            return Ok(cmd);
        }
    };
    cmd.env("ANDROID_ROOT", "/system").env("ANDROID_DATA", "/data").env("PATH", "/system/bin:/vendor/bin");
    Ok(cmd)
}

fn spawn_aplay(device: Option<&str>) -> Result<(Child, ChildStdin), String> {
    let mut cmd = output_command(local_output(), device)?;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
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
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, APLAY_NICE);
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("не удалось запустить {}: {e}", cmd.get_program().to_string_lossy()))?;
    let stdin = child.stdin.take().ok_or("нет потока ввода проигрывателя")?;
    Ok((child, stdin))
}

#[derive(Default)]
struct UnderrunLog {
    last: Option<Instant>,
    skipped: u64,
}

impl UnderrunLog {
    // У каждого процесса свой счётчик. Другие ошибки выводим без ограничений.
    fn report(&mut self, msg: &str, now: Instant) -> bool {
        if !msg.starts_with("underrun!!!") { return true; }
        if self.last.is_some_and(|last| now.duration_since(last) < Duration::from_secs(60)) {
            self.skipped += 1;
            return false;
        }
        self.last = Some(now);
        true
    }

    fn summary(&mut self, pid: u32) {
        let count = std::mem::take(&mut self.skipped);
        if count > 0 {
            eprintln!("vkpymusic: aplay pid={pid} underrun: ещё {count} повторов");
        }
    }
}

/// Читаем stderr параллельно, чтобы заполненный канал не остановил aplay.
/// Неразумно длинная строка обрезается; общий объём вывода не растёт в памяти.
fn log_aplay_stderr(pid: u32, mut stderr: ChildStderr, stopping: &AtomicBool) {
    let mut buf = [0; 512];
    let mut line = Vec::with_capacity(1024);
    let mut truncated = false;
    let mut underruns = UnderrunLog::default();
    let mut emit = |line: &[u8], truncated| {
        let msg = String::from_utf8_lossy(line);
        let msg = msg.trim();
        if !underruns.report(msg, Instant::now()) { return; }
        if msg.starts_with("underrun!!!") { underruns.summary(pid); }
        if !msg.is_empty() && (truncated || !ignore_aplay_stderr(msg, stopping)) {
            let suffix = if truncated { "…" } else { "" };
            eprintln!("vkpymusic: aplay pid={pid} stderr: {msg}{suffix}");
        }
    };
    loop {
        match stderr.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                for &byte in &buf[..n] {
                    if byte == b'\n' {
                        emit(&line, truncated);
                        line.clear();
                        truncated = false;
                    } else if line.len() < 1024 {
                        line.push(byte);
                    } else {
                        truncated = true;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("vkpymusic: aplay pid={pid} не удалось прочитать stderr: {e}");
                break;
            }
        }
    }
    emit(&line, truncated);
    underruns.summary(pid);
}

fn ignore_aplay_stderr(line: &str, stopping: &AtomicBool) -> bool {
    if line.starts_with("Playing raw data 'stdin'") {
        return true;
    }
    if stopping.load(Ordering::SeqCst) && line.starts_with("Aborted by signal ") {
        return true;
    }
    expected_stop_eintr(line, stopping)
}

fn expected_stop_eintr(line: &str, stopping: &AtomicBool) -> bool {
    if !stopping.load(Ordering::SeqCst) { return false; }
    let Some((number, detail)) = line.strip_prefix("aplay: pcm_write:")
        .and_then(|line| line.split_once(": "))
    else { return false };
    !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
        && detail == "write error: Interrupted system call"
}

fn append_stereo(frame: &Mp3Frame, acc: &mut Vec<i16>) {
    match frame.channels {
        1 => {
            acc.reserve(frame.data.len() * 2);
            for &s in &frame.data {
                acc.push(s);
                acc.push(s);
            }
        }
        2 => acc.extend_from_slice(&frame.data),
        n if n > 2 => {
            acc.reserve((frame.data.len() / n) * 2);
            for ch in frame.data.chunks_exact(n) {
                acc.push(ch[0]);
                acc.push(ch[1]);
            }
        }
        _ => {}
    }
}

/// Декодировать HLS-сегмент (AAC или MP3) в стерео PCM s16.
pub(crate) fn decode_audio(kind: u8, bytes: &[u8]) -> Result<(Vec<i16>, usize), String> {
    if kind == crate::hls::STREAM_AAC {
        decode_aac(bytes)
    } else {
        decode_mp3(bytes)
    }
}

/// Декодировать прямой mp3 в чередующийся стерео PCM s16. Возвращает (pcm, sample_rate).
fn decode_mp3(body: &[u8]) -> Result<(Vec<i16>, usize), String> {
    let mut dec = Decoder::new(body);
    let mut acc: Vec<i16> = Vec::new();
    let mut sample_rate = OUT_RATE;
    let mut saw = false;
    loop {
        match dec.next_frame() {
            Ok(f) => {
                saw = true;
                sample_rate = f.sample_rate as usize;
                append_stereo(&f, &mut acc);
            }
            Err(minimp3::Error::Eof) => break,
            Err(e) => return Err(format!("декодирование mp3: {e}")),
        }
    }
    if !saw || acc.is_empty() {
        return Err("не удалось декодировать mp3".into());
    }
    Ok((acc, sample_rate))
}

/// Декодировать ADTS-AAC в чередующийся стерео PCM s16 через symphonia.
fn decode_aac(audio: &[u8]) -> Result<(Vec<i16>, usize), String> {
    let hint = symphonia::core::probe::Hint::new();
    let mss = symphonia::default::get_probe()
        .format(
            &hint,
            symphonia::core::io::MediaSourceStream::new(
                Box::new(std::io::Cursor::new(audio.to_vec())),
                Default::default(),
            ),
            &Default::default(),
            &Default::default(),
        )
        .map_err(|e| format!("AAC: не удалось открыть поток: {e}"))?;

    let mut format = mss.format;
    let track = format
        .default_track()
        .ok_or("AAC: нет дорожек".to_string())?;
    let sample_rate = track
        .codec_params
        .sample_rate
        .unwrap_or(44100) as usize;

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &Default::default())
        .map_err(|e| format!("AAC: не удалось создать декодер: {e}"))?;

    let mut pcm: Vec<i16> = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(symphonia::core::errors::Error::IoError(e))
                if e.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(symphonia::core::errors::Error::ResetRequired) => break,
            Err(e) => return Err(format!("AAC: чтение пакета: {e}")),
        };
        let decoded = decoder
            .decode(&packet)
            .map_err(|e| format!("AAC: декодирование: {e}"))?;
        decoded_to_stereo(&decoded, &mut pcm);
    }

    if pcm.is_empty() {
        return Err("AAC: пустой аудиопоток".into());
    }
    Ok((pcm, sample_rate))
}

/// Извлечь нормализованный сэмпл `[-1.0, 1.0]` из канала `ch` кадра `f`.
fn sample_at(buf: &symphonia::core::audio::AudioBufferRef, ch: usize, f: usize) -> f64 {
    use symphonia::core::audio::{AudioBufferRef as R, Signal};
    match buf {
        R::F32(b) => b.chan(ch).get(f).copied().unwrap_or(0.0) as f64,
        R::F64(b) => b.chan(ch).get(f).copied().unwrap_or(0.0) as f64,
        R::S16(b) => i16_to_f64(b.chan(ch).get(f).copied().unwrap_or(0)),
        R::S32(b) => i32_to_f64(b.chan(ch).get(f).copied().unwrap_or(0)),
        R::S24(b) => {
            let v = b.chan(ch).get(f).copied().unwrap_or_else(|| {
                symphonia::core::sample::i24(0)
            });
            (v.0 as f64) / 8388608.0
        }
        R::S8(b) => i8_to_f64(b.chan(ch).get(f).copied().unwrap_or(0)),
        R::U8(b) => u8_to_f64(b.chan(ch).get(f).copied().unwrap_or(0)),
        R::U16(b) => u16_to_f64(b.chan(ch).get(f).copied().unwrap_or(0)),
        R::U24(b) => {
            let v = b.chan(ch).get(f).copied().unwrap_or_else(|| {
                symphonia::core::sample::u24(0)
            });
            ((v.0 as f64) - 8388608.0) / 8388608.0
        }
        R::U32(b) => u32_to_f64(b.chan(ch).get(f).copied().unwrap_or(0)),
    }
}

/// Записать декодированный кадр AAC как чередующийся стерео PCM s16 (`[L, R, ...]`).
fn decoded_to_stereo(buf: &symphonia::core::audio::AudioBufferRef, out: &mut Vec<i16>) {
    let frames = buf.frames();
    let n_ch = buf.spec().channels.count();
    if n_ch == 0 || frames == 0 {
        return;
    }
    out.reserve(frames * OUT_CHANNELS);
    for f in 0..frames {
        let l = (sample_at(buf, 0, f).clamp(-1.0, 1.0) * 32767.0) as i16;
        let r = if n_ch >= 2 {
            (sample_at(buf, 1, f).clamp(-1.0, 1.0) * 32767.0) as i16
        } else {
            l
        };
        out.push(l);
        out.push(r);
    }
}

fn i16_to_f64(v: i16) -> f64 {
    (v as f64) / 32768.0
}
fn i32_to_f64(v: i32) -> f64 {
    (v as f64) / 2147483648.0
}
fn i8_to_f64(v: i8) -> f64 {
    (v as f64) / 128.0
}
fn u8_to_f64(v: u8) -> f64 {
    ((v as f64) - 128.0) / 128.0
}
fn u16_to_f64(v: u16) -> f64 {
    ((v as f64) - 32768.0) / 32768.0
}
fn u32_to_f64(v: u32) -> f64 {
    ((v as f64) - 2147483648.0) / 2147483648.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.to_string(),
            title: format!("T{id}"),
            artist: "A".into(),
            album: String::new(),
            url: format!("https://cdn/{id}.m3u8"),
            duration: 10,
            cover: String::new(),
            ring_cover: String::new(),
            owner_id: 1,
            audio_id: 1,
            genre: 0,
            liked: false,
        }
    }

    #[test]
    fn hls_prefetches_bounded_queue_while_playing_and_preserves_order() {
        let (sent, prepared) = std::sync::mpsc::channel();
        let mut played = Vec::new();
        pipe_segments(3..9, |seg, _| {
            sent.send(seg).unwrap();
            Ok(Some(seg))
        }, |seg, pcm| {
            assert_eq!(seg, pcm?);
            played.push(seg);
            if seg == 3 {
                // Текущий сегмент + HLS_PREFETCH_QUEUE в канале + 1 в процессе отправки.
                for expected in 3..=(3 + HLS_PREFETCH_QUEUE + 1) {
                    assert_eq!(prepared.recv_timeout(Duration::from_secs(2)).unwrap(), expected);
                }
                assert!(prepared.try_recv().is_err());
            }
            Ok(())
        }).unwrap();
        assert_eq!(played, [3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn mp3_background_pump_downloads_ahead_and_stops_on_drop() {
        let chunks = vec![
            Arc::from(&b"hello "[..]),
            Arc::from(&b"world"[..]),
            Arc::from(&b"!"[..]),
        ];
        let mut idx = 0;
        let stopped = AtomicBool::new(false);
        let (tx, rx) = std::sync::mpsc::channel();
        let data = pipe_mp3_chunks(
            move || {
                if idx < chunks.len() {
                    let c = Arc::clone(&chunks[idx]);
                    idx += 1;
                    let _ = tx.send(idx);
                    Ok(c)
                } else {
                    Ok(Arc::from([]))
                }
            },
            &stopped,
            |mut stream| {
                // Дожидаемся, пока фоновый поток скачает все 3 блока, до чтения первого байта.
                for expected in 1..=3 {
                    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), expected);
                }
                let mut out = Vec::new();
                stream.read_to_end(&mut out).unwrap();
                Ok(out)
            },
        )
        .unwrap();
        assert_eq!(data, b"hello world!");

        // Ранний выход потребителя выставляет флаг остановки фонового потока.
        let stop_flag = AtomicBool::new(false);
        let res = pipe_mp3_chunks(
            || {
                std::thread::sleep(Duration::from_millis(5));
                Ok(Arc::from(&b"xxxx"[..]))
            },
            &stop_flag,
            |mut stream| {
                let mut b = [0u8; 2];
                stream.read_exact(&mut b).unwrap();
                assert_eq!(&b, b"xx");
                Ok(())
            },
        );
        assert!(res.is_ok());
        assert!(stop_flag.load(Ordering::Acquire));
    }

    #[test]
    fn android_uses_the_installed_helper_and_never_alsa() {
        let root = std::env::temp_dir().join(format!("vk-sound-{}", std::process::id()));
        let data = root.join("plugins/vkpymusic/data");
        std::fs::create_dir_all(&data).unwrap();
        assert_eq!(select_output(false, &data), LocalOutput::Alsa);
        assert!(output_command(&select_output(true, &data), None).is_err());
        assert_eq!(select_output(true, Path::new("plugins/vkpymusic/data")), LocalOutput::Missing);
        let helper = |name| {
            let path = root.join(name);
            std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            path
        };
        let open_sl = helper("mini1-pcm");
        let mono = select_output(true, &data);
        assert_eq!(mono, LocalOutput::OpenSl(open_sl));
        let input = [32767_i16, 32767, -32768, -32768, 100, -100].map(i16::to_le_bytes).concat();
        assert_eq!(local_pcm(&mono, &input).unwrap().as_ref(), [32767_i16, -32768, 0].map(i16::to_le_bytes).concat());
        assert!(local_pcm(&mono, &input[..3]).is_err());
        #[cfg(unix)]
        {
            let link = root.join("aaudio-sink");
            std::os::unix::fs::symlink("/bin/sh", &link).unwrap();
            assert_eq!(select_output(true, &data), mono);
            std::fs::remove_file(link).unwrap();
        }
        let out = helper("aaudio-sink");
        let stereo = select_output(true, &data);
        assert_eq!(stereo, LocalOutput::AAudio(out));
        assert_eq!(local_pcm(&stereo, &input).unwrap().as_ref(), input);
        let cmd = output_command(&stereo, None).unwrap();
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(args, ["--rate", "48000", "--channels", "2", "--chunk", "512", "--buffer-bursts", "2"]);
        let aux = output_command(&stereo, Some("31")).unwrap();
        assert_eq!(aux.get_args().last().unwrap(), "31");
        let bt = output_command(&stereo, Some("bluealsa:DEV=11:22")).unwrap();
        assert_eq!(bt.get_args().count(), args.len());
        let voice = output_command(&mono, None).unwrap();
        assert_eq!(voice.get_args().next().unwrap(), "48000");
        assert_eq!(select_output(true, &root), LocalOutput::Missing);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn linux_preserves_alsa_device_and_stereo() {
        let cmd = output_command(&LocalOutput::Alsa, Some("hw:1,0")).unwrap();
        assert_eq!(cmd.get_program(), aplay_path());
        assert_eq!(cmd.get_args().map(|arg| arg.to_str().unwrap()).collect::<Vec<_>>(), aplay_args(Some("hw:1,0")));
        let bytes = [1, 2, 3, 4];
        assert!(matches!(local_pcm(&LocalOutput::Alsa, &bytes).unwrap(), std::borrow::Cow::Borrowed(_)));
    }

    // На колонке проверяем только два коротких потока тишины.
    #[cfg(target_arch = "aarch64")]
    #[test]
    #[ignore = "requires an Android staging directory with an installed sink"]
    fn android_silence() {
        assert!(matches!(local_output(), LocalOutput::AAudio(_) | LocalOutput::OpenSl(_)));
        for _ in 0..2 {
            let (mut child, mut input) = spawn_aplay(None).unwrap();
            let stereo = vec![0u8; 4800 * 4];
            input.write_all(&local_pcm(local_output(), &stereo).unwrap()).unwrap();
            drop(input);
            assert!(child.wait().unwrap().success());
        }
    }

    #[test]
    fn aplay_starts_without_quiet_and_filters_only_benign_stderr() {
        let args = aplay_args(None);
        assert!(!args.iter().any(|a| a == "-q" || a == "--quiet"));
        assert_eq!(args[0], "-D");
        assert_eq!(args[1], "default");
        assert_eq!(args[8], "-c");
        assert_eq!(args[9], "2");
        let bt_args = aplay_args(Some("bluealsa:DEV=11:22"));
        assert_eq!(bt_args[1], "bluealsa:DEV=11:22");
        let blank_args = aplay_args(Some("   "));
        assert_eq!(blank_args[1], "default");

        let stopping = AtomicBool::new(false);
        assert!(ignore_aplay_stderr(
            "Playing raw data 'stdin' : Signed 16 bit Little Endian, Rate 48000 Hz, Stereo",
            &stopping
        ));
        assert!(!ignore_aplay_stderr("underrun!!! (at least 210.500 ms long)", &stopping));
        assert!(!ignore_aplay_stderr("Aborted by signal Terminated...", &stopping));
        assert!(!ignore_aplay_stderr("aplay: pcm_write:2065: write error: Input/output error", &stopping));

        stopping.store(true, Ordering::SeqCst);
        assert!(ignore_aplay_stderr("Aborted by signal Terminated...", &stopping));
        assert!(ignore_aplay_stderr(
            "aplay: pcm_write:2065: write error: Interrupted system call",
            &stopping
        ));
        assert!(!ignore_aplay_stderr("underrun!!! (at least 210.500 ms long)", &stopping));
    }

    #[test]
    fn hls_error_is_delivered_after_the_last_good_segment() {
        let mut played = Vec::new();
        let err = pipe_segments(0..4, |seg, _| match seg {
            0 => Ok(Some(0)),
            1 => Err("CDN".into()),
            _ => panic!("read past failed segment"),
        }, |_, pcm| {
            played.push(pcm?);
            Ok(())
        }).unwrap_err();
        assert_eq!(played, [0]);
        assert_eq!(err, "CDN");
    }

    #[test]
    fn hls_writer_failure_cancels_the_download_in_progress() {
        let (tx, rx) = std::sync::mpsc::channel();
        let result = pipe_segments(0..3, |seg, stop| {
            if seg == 0 { return Ok(Some(())); }
            tx.send(()).unwrap();
            let start = Instant::now();
            while !stop.load(Ordering::Acquire) {
                assert!(start.elapsed() < Duration::from_secs(2));
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None)
        }, |_, _| {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            Err("aplay".into())
        });
        assert_eq!(result, Err("aplay".into()));
    }

    #[test]
    fn linear_resampler_passes_48k_and_interpolates_stereo_upsampling() {
        // Левый канал: 0, 1000, 2000, -1000; правый канал: 100, -100, 300, 500.
        let stereo = [0i16, 100, 1000, -100, 2000, 300, -1000, 500];
        assert_eq!(resample_stereo_linear(&stereo, 0, OUT_RATE), (0, 100));
        assert_eq!(resample_stereo_linear(&stereo, 1, OUT_RATE), (1000, -100));
        assert_eq!(resample_stereo_linear(&stereo, 3, OUT_RATE), (-1000, 500));
        assert_eq!(resample_stereo_linear(&stereo, 99, OUT_RATE), (-1000, 500));

        // 24 кГц → 48 кГц: нечётные кадры ровно посередине для каждого канала отдельно.
        assert_eq!(resample_stereo_linear(&stereo, 0, 24_000), (0, 100));
        assert_eq!(resample_stereo_linear(&stereo, 1, 24_000), (500, 0));
        assert_eq!(resample_stereo_linear(&stereo, 2, 24_000), (1000, -100));
        assert_eq!(resample_stereo_linear(&stereo, 3, 24_000), (1500, 100));
        assert_eq!(resample_stereo_linear(&stereo, 5, 24_000), (500, 400));
    }

    #[test]
    fn append_stereo_duplicates_mono_and_preserves_stereo() {
        let mut pcm = Vec::new();
        let mono = Mp3Frame {
            data: vec![10, -20],
            sample_rate: 44100,
            channels: 1,
            layer: 3,
            bitrate: 128,
        };
        append_stereo(&mono, &mut pcm);
        assert_eq!(pcm, vec![10, 10, -20, -20]);

        pcm.clear();
        let stereo = Mp3Frame {
            data: vec![10, 20, -30, 40],
            sample_rate: 44100,
            channels: 2,
            layer: 3,
            bitrate: 320,
        };
        append_stereo(&stereo, &mut pcm);
        assert_eq!(pcm, vec![10, 20, -30, 40]);
    }

    #[test]
    fn player_pushes_music_state_on_lifecycle_transitions() {
        let events = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let seen = Arc::clone(&events);
        let bridge = HostBridge::from_handlers(
            |_, _| Ok(Value::Null),
            move |method, payload| {
                seen.lock().unwrap().push((method.to_owned(), payload));
            },
        );
        let player = Player::with_bridge(Some(bridge));
        set_test_track(&player);
        assert!(player.pause());
        assert!(player.seek(6.0));
        player.set_repeat(Repeat::One);
        player.stop_and_clear();

        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 4);
        assert!(recorded.iter().all(|(m, _)| m == "music.state"));
        assert_eq!(recorded[0].1["paused"], true);
        assert_eq!(recorded[0].1["playing"], false);
        assert_eq!(recorded[1].1["pos"], 6.0);
        assert_eq!(recorded[2].1["repeat_mode"], "one");
        assert_eq!(recorded[3].1["active"], false);
    }

    #[test]
    fn repeated_underruns_are_counted_without_hiding_other_errors() {
        let mut log = UnderrunLog::default();
        let start = Instant::now();
        assert!(log.report("underrun!!! (at least 5202.417 ms long)", start));
        for i in 1..28 {
            assert!(!log.report("underrun!!! (at least 5151.681 ms long)", start + Duration::from_secs(i)));
        }
        assert!(log.report("aplay: pcm_write: write error", start + Duration::from_secs(30)));
        assert_eq!(log.skipped, 27);
        assert!(log.report("underrun!!!", start + Duration::from_secs(60)));
        log.summary(1);
        assert_eq!(log.skipped, 0);
    }

    #[test]
    fn radio_is_ready_on_the_last_song_and_continues_at_eof() {
        let p = Player::new();
        let (send, received) = std::sync::mpsc::channel();
        p.play_selection(track("a"), vec![track("b")], Some(Box::new(move |last| {
            let seed = last.id.clone();
            let send = send.clone();
            Some(Refill { append: 0, load: Box::new(move |offset| {
                send.send((seed.clone(), offset)).unwrap();
                Ok((vec![track("b"), track("c"), track("c"), track("d")], Some(7)))
            }) })
        })));
        assert!(!p.has_refill());
        assert_eq!(p.queue_preview(1)[0].id, "b");
        p.finish_track(p.generation.load(Ordering::SeqCst));
        assert_eq!(received.recv_timeout(Duration::from_secs(2)).unwrap(), ("b".into(), 0));
        let source = p.refill.lock().unwrap().clone().unwrap();
        assert_eq!(source.lock().unwrap().append, 7);
        assert_eq!(p.status().id, "b");
        assert!(p.can_next());
        assert_eq!(p.queue_len(), 2);
        assert_eq!(p.queue_preview(1)[0].id, "c");
        p.finish_track(p.generation.load(Ordering::SeqCst));
        assert_eq!(p.status().id, "c");
        assert_eq!(p.queue_preview(1)[0].id, "d");
        assert!(received.try_recv().is_err());
        p.stop_and_clear();
    }

    #[test]
    fn repeat_and_manual_queue_take_priority_over_suggestions() {
        let p = Player::new();
        p.set_repeat(Repeat::All);
        p.play_selection(track("only"), vec![], Some(Box::new(|_| Some(Refill {
            append: 0, load: Box::new(|_| Ok((vec![track("suggested")], None))),
        }))));
        assert!(!p.has_refill());
        p.finish_track(p.generation.load(Ordering::SeqCst));
        assert_eq!(p.status().id, "only");
        p.set_repeat(Repeat::Off);
        assert!(p.can_next());
        p.enqueue_tracks([track("manual")]);
        assert!(!p.has_refill());
        assert_eq!(p.queue_len(), 1);
        assert!(p.next());
        assert_eq!(p.status().id, "manual");
        assert!(p.has_refill());
        p.set_repeat(Repeat::One);
        assert!(!p.has_refill());
        assert_eq!(p.queue_len(), 0);
        p.stop_and_clear();
    }

    #[test]
    fn late_suggestions_cannot_overwrite_a_new_playlist() {
        let p = Player::new();
        let (started, wait) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let blocked = Arc::new(Mutex::new(blocked));
        p.play_selection(track("only"), vec![], Some(Box::new(move |_| {
            let started = started.clone();
            let blocked = Arc::clone(&blocked);
            Some(Refill { append: 0, load: Box::new(move |_| {
                started.send(()).unwrap();
                blocked.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                Ok((vec![track("stale")], None))
            }) })
        })));
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        let old = p.refill.lock().unwrap().clone().unwrap();
        p.play_queue(track("new"), vec![track("keep")]);
        release.send(()).unwrap();
        drop(old.lock().unwrap());
        assert_eq!(p.status().id, "new");
        assert_eq!(p.queue_len(), 1);
        assert_eq!(p.queue_preview(1)[0].id, "keep");
        p.stop_and_clear();
    }

    #[test]
    fn repeat_one_only_restarts_on_natural_end() {
        let p = Player::new();
        p.play_queue(track("a"), vec![track("b")]);
        p.set_repeat(Repeat::One);
        let old = p.generation.load(Ordering::SeqCst);
        p.finish_track(old);
        assert_ne!(p.generation.load(Ordering::SeqCst), old);
        assert_eq!(p.status().id, "a");
        assert_eq!(p.queue_len(), 1);
        assert_eq!(p.history().len(), 1);
        p.next_command("a").unwrap();
        p.finish_track(old);
        assert_eq!(p.status().id, "b");
        p.stop_and_clear();
        assert_eq!(p.repeat(), Repeat::Off);
    }

    #[test]
    fn repeat_all_handles_previous_edits_and_new_sources() {
        let p = Player::new();
        p.play_queue(track("a"), vec![track("b"), track("c")]);
        p.set_repeat(Repeat::All);
        assert!(p.next());
        assert!(p.previous());
        assert!(p.unqueue(1));
        p.enqueue_tracks([track("d")]);
        for id in ["b", "d", "a", "b", "d"] {
            assert!(p.can_next());
            p.finish_track(p.generation.load(Ordering::SeqCst));
            assert_eq!(p.status().id, id);
        }
        p.play(track("solo"));
        p.finish_track(p.generation.load(Ordering::SeqCst));
        assert_eq!(p.status().id, "solo");
        p.play_stream(track("x"), vec![track("y")], |_| Ok(vec![track("z")]));
        assert!(p.next());
        assert!(p.next());
        assert_eq!(p.status().id, "z");
        p.stop_and_clear();
    }

    #[test]
    fn gain_ramps_in_both_directions_and_respects_opt_out() {
        let p = Player::new();
        p.set_gain(0.5);
        assert_eq!(p.target_gain(), 1.0);
        p.set_talk_mode(TalkMode::Duck);
        let mut gain = p.target_gain();
        assert_eq!(gain, 0.5);
        p.set_dialog_active(true);
        let quiet = p.target_gain();
        assert_eq!(quiet, 0.18);
        assert!(scale_sample(10000, &mut gain, quiet) > 4900);
        for _ in 0..OUT_RATE / 5 { scale_sample(10000, &mut gain, quiet); }
        assert_eq!(scale_sample(-10000, &mut gain, quiet), -1800);
        p.set_dialog_active(false);
        assert!(scale_sample(10000, &mut gain, p.target_gain()) < 1900);
        for _ in 0..OUT_RATE / 5 { scale_sample(10000, &mut gain, p.target_gain()); }
        assert_eq!(gain, 0.5);
        p.set_gain(0.0);
        assert_eq!(p.target_gain(), 0.0);
    }

    #[test]
    fn solo_discards_old_queue_but_legacy_click_keeps_it() {
        let p = Player::new();
        p.play_stream(track("seed"), vec![track("old"), track("keep")], |_| Ok(vec![]));
        assert!(p.unqueue(0));
        assert_eq!(p.play_known("old").unwrap().id, "old");
        assert_eq!(p.queue_preview(1)[0].id, "keep");
        assert!(p.has_refill());
        p.play(track("solo"));
        assert!(!p.has_refill());
        assert_eq!(p.queue_len(), 0);
        assert!(!p.next());
        p.stop_and_clear();
    }

    #[test]
    fn stop_during_network_fetch_does_not_wait_or_revive_the_old_stream() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let p = Player::new();
        let (entered, waiting) = channel();
        let (release, blocked) = channel();
        p.play_stream(track("seed"), vec![], move |_| {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(vec![track("late")])
        });
        let worker = Arc::clone(&p);
        let job = std::thread::spawn(move || worker.refill());
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let (done, stopped) = channel();
        let controller = Arc::clone(&p);
        let stop = std::thread::spawn(move || {
            controller.stop_and_clear();
            done.send(()).unwrap();
        });
        let result = stopped.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        stop.join().unwrap();
        assert!(result.is_ok());
        assert!(!job.join().unwrap());
        assert_eq!(p.queue_len(), 0);
        assert!(!p.has_refill());
        assert!(p.current_track().is_none());
    }

    #[test]
    fn next_command_does_not_block_on_refill_or_replace_a_new_queue() {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let p = Player::new();
        let (entered, waiting) = channel();
        let (release, blocked) = channel();
        p.play_stream(track("seed"), vec![], move |_| {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(vec![track("stale")])
        });
        assert!(p.next_command("seed").unwrap().is_none());
        waiting.recv_timeout(Duration::from_secs(2)).unwrap();
        let old = p.refill.lock().unwrap().clone().unwrap();
        p.play_queue(track("new"), vec![track("keep")]);
        release.send(()).unwrap();
        drop(old.lock().unwrap());
        assert_eq!(p.current_track().unwrap().id, "new");
        assert_eq!(p.queue_len(), 1);
        assert_eq!(p.queue_preview(1)[0].id, "keep");
        p.stop_and_clear();
    }

    #[test]
    fn radio_replaces_queue_only_for_matching_track_and_refills() {
        let p = Player::new();
        set_test_track(&p);
        p.enqueue_tracks([track("old")]);
        let source = || Refill {
            append: 7,
            load: Box::new(|offset| match offset {
                7 => Ok((vec![track("more")], Some(13))),
                13 => Ok((vec![], None)),
                _ => panic!("unexpected offset"),
            }),
        };
        assert!(!p.start_radio("stale", track("radio"), vec![], source()));
        assert_eq!(p.queue_preview(1)[0].id, "old");
        assert!(p.start_radio("current", track("radio"), vec![], source()));
        assert_eq!(p.current_track().unwrap().id, "radio");
        assert_eq!(p.queue_len(), 0);
        assert!(p.can_next());
        assert!(p.next());
        assert_eq!(p.current_track().unwrap().id, "more");
        assert!(!p.next());
        assert!(!p.can_next());
        p.stop_and_clear();
        assert!(!p.start_radio("more", track("radio"), vec![], source()));
    }

    #[test]
    fn previous_walks_history_and_restores_forward_queue() {
        let p = Player::new();
        p.play_stream(track("a"), vec![track("b"), track("c"), track("d")], |_| Ok(vec![]));
        assert!(p.next());
        assert!(p.next());
        assert!(p.previous());
        assert_eq!(p.current_track().unwrap().id, "b");
        assert!(p.previous());
        assert!(!p.previous());
        assert_eq!(p.current_track().unwrap().id, "a");
        let ids: Vec<_> = p.queue_preview(5).into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["b", "c", "d"]);
        assert!(p.next());
        assert_eq!(p.current_track().unwrap().id, "b");
        assert!(p.has_refill());
        p.stop_and_clear();
    }

    #[test]
    fn failed_hls_segment_keeps_next_track_and_mix() {
        let p = Player::new();
        p.play_stream(track("a"), vec![track("b")], |_| Ok(vec![]));
        {
            let mut gate = p.aplay_gate.lock().unwrap();
            p.cancel_audio_locked(&mut gate);
            p.set_failed_locked(7.5, true);
        }
        assert!(p.status().paused && p.status().playing);
        assert_eq!(p.pos(), 7.5);
        assert!(p.next());
        assert_eq!(p.current_track().unwrap().id, "b");
        assert!(p.has_refill());
        p.stop_and_clear();
    }

    #[test]
    fn refill_survives_track_change() {
        let p = Player::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        p.play_stream(track("a"), vec![], move |append| {
            seen.lock().unwrap().push(append);
            Ok(vec![track(&format!("n{append}"))])
        });
        assert!(p.has_refill());
        // Старый play_id внутри очереди сохраняет источник.
        p.enqueue_tracks([track("b")]);
        p.play_known("b").unwrap();
        assert!(p.has_refill(), "смена трека не должна отключать подкачку");

        // Первая подкачка берёт порцию 1 и ставит её в очередь.
        assert!(p.refill());
        assert_eq!(*calls.lock().unwrap(), vec![1]);
        assert_eq!(p.queue_len(), 1);
        assert_eq!(p.queue_preview(1)[0].id, "n1");

        // Следующая подкачка — порция 2.
        assert!(p.refill());
        assert_eq!(*calls.lock().unwrap(), vec![1, 2]);
    }

    /// Пустая порция означает конец потока — подкачка отключается.
    #[test]
    fn empty_page_ends_stream() {
        let p = Player::new();
        p.play_stream(track("a"), vec![], |_| Ok(Vec::new()));
        assert!(p.has_refill());
        assert!(!p.refill());
        assert!(!p.has_refill(), "пустая порция должна отключать подкачку");
    }

    /// Ошибка сети не считается концом потока: номер порции не сдвигается.
    #[test]
    fn error_keeps_stream_alive() {
        let p = Player::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        p.play_stream(track("a"), vec![], move |append| {
            seen.lock().unwrap().push(append);
            Err("сеть недоступна".to_string())
        });
        assert!(!p.refill());
        assert!(p.has_refill());
        assert!(!p.refill());
        // Обе попытки — одна и та же порция.
        assert_eq!(*calls.lock().unwrap(), vec![1, 1]);
    }

    /// Полная остановка отключает подкачку, чтобы микс не догружался после «стоп».
    #[test]
    fn stop_and_clear_drops_refill() {
        let p = Player::new();
        p.play_stream(track("a"), vec![track("b")], |_| Ok(vec![track("c")]));
        assert!(p.has_refill());
        p.stop_and_clear();
        assert!(!p.has_refill());
        assert_eq!(p.queue_len(), 0);
    }

    /// Обычное воспроизведение (одиночный трек / конечная очередь) отключает
    /// подкачку микса.
    #[test]
    fn plain_playback_clears_refill() {
        let p = Player::new();
        p.play_stream(track("a"), vec![], |_| Ok(vec![track("x")]));
        assert!(p.has_refill());
        p.play(track("solo"));
        assert!(!p.has_refill());

        p.play_stream(track("a"), vec![], |_| Ok(vec![track("x")]));
        assert!(p.has_refill());
        p.play_queue(track("q1"), vec![track("q2")]);
        assert!(!p.has_refill());
    }

    /// Подкачка не дублирует трек, который уже играет.
    #[test]
    fn refill_skips_current_track() {
        let p = Player::new();
        p.play_stream(track("a"), vec![], |_| Ok(vec![track("a"), track("b")]));
        assert!(p.refill());
        let ids: Vec<String> = p.queue_preview(10).into_iter().map(|t| t.id).collect();
        assert_eq!(ids, vec!["b"]);
    }

    /// `play_stream_from` стартует подкачку с указанной порции, а не с 1:
    /// так продолжается микс, у которого первая порция была добрана.
    #[test]
    fn play_stream_from_starts_at_given_append() {
        let p = Player::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        p.play_stream_from(track("a"), vec![], 5, move |append| {
            seen.lock().unwrap().push(append);
            Ok((vec![track(&format!("n{append}"))], None))
        });
        assert!(p.refill());
        assert_eq!(*calls.lock().unwrap(), vec![5]);
    }

    /// Загрузчик может вернуть следующий `append` сам (добор несколькими
    /// запросами) — плеер обязан использовать его, иначе порции пропустятся.
    #[test]
    fn refill_uses_next_append_from_loader() {
        let p = Player::new();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&calls);
        p.play_stream_from(track("a"), vec![], 1, move |append| {
            seen.lock().unwrap().push(append);
            // «Сходили за порциями append и append+1», следующая — append+2.
            Ok((vec![track(&format!("n{append}"))], Some(append + 2)))
        });
        assert!(p.refill());
        assert!(p.refill());
        assert_eq!(*calls.lock().unwrap(), vec![1, 3]);
    }

    #[test]
    fn cancelled_generation_cannot_spawn_aplay() {
        let player = Player::new();
        let stale = player.generation.load(Ordering::SeqCst);
        player.stop();
        let outcome = AplaySink::spawn(&player, stale, |_| panic!("stale player spawned aplay"));
        assert!(outcome.unwrap().is_none());
        assert_eq!(player.aplay_pid.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    fn spawn_exiting_aplay(_device: Option<&str>) -> Result<(Child, ChildStdin), String> {
        let mut child = Command::new("sh")
            .args(["-c", "exit 7"])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let stdin = child.stdin.take().unwrap();
        Ok((child, stdin))
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_sink_does_not_restart_or_clear_a_new_pid() {
        let player = Player::new();
        let stale = player.generation.load(Ordering::SeqCst);
        let mut sink = AplaySink::spawn(&player, stale, spawn_exiting_aplay)
            .unwrap()
            .unwrap();
        sink.start = |_| panic!("cancelled player restarted aplay");
        player.stop();
        sink.child.as_mut().unwrap().0.wait().unwrap();
        let active = player.generation.load(Ordering::SeqCst);
        let fresh = AplaySink::spawn(&player, active, spawn_exiting_aplay)
            .unwrap()
            .unwrap();
        assert!(!sink.restart().unwrap());
        drop(sink);
        assert_eq!(
            player.aplay_pid.load(Ordering::SeqCst),
            fresh.child.as_ref().unwrap().0.id()
        );
    }

    #[cfg(unix)]
    #[test]
    fn active_sink_restarts_on_broken_pipe() {
        let player = Player::new();
        let generation = player.generation.load(Ordering::SeqCst);
        let mut sink = AplaySink::spawn(&player, generation, spawn_exiting_aplay)
            .unwrap()
            .unwrap();
        static RESTARTS: AtomicU32 = AtomicU32::new(0);
        assert_eq!(sink.child.as_mut().unwrap().0.wait().unwrap().code(), Some(7));
        sink.start = |_| {
            RESTARTS.fetch_add(1, Ordering::SeqCst);
            let mut child = Command::new("sh")
                .args(["-c", "exec cat >/dev/null"])
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            let stdin = child.stdin.take().unwrap();
            Ok((child, stdin))
        };
        sink.write_all(&[0, 0, 0, 0]).unwrap();
        assert_eq!(RESTARTS.load(Ordering::SeqCst), 1);
        assert_eq!(
            player.aplay_pid.load(Ordering::SeqCst),
            sink.child.as_ref().unwrap().0.id()
        );
    }

    fn set_test_track(player: &Player) {
        let t = track("current");
        *player.now.lock().unwrap() = Now {
            id: t.id.clone(), duration: t.duration, playing: true, ..Now::default()
        };
        *player.current.lock().unwrap() = Some(t);
        *player.paused_pos.lock().unwrap() = 4.0;
    }

    fn resume_mock(player: &Arc<Player>) -> (Track, u32, f64) {
        let mut gate = player.aplay_gate.lock().unwrap();
        gate.talk_pause = None;
        let mut launched = None;
        assert!(player.resume_locked(|track, generation, pos| {
            launched = Some((track, generation, pos));
            Ok(())
        }).unwrap());
        launched.unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn pause_closes_aplay_and_preserves_position_track_and_queue() {
        let player = Player::new();
        set_test_track(&player);
        player.queue.lock().unwrap().push_back(track("queued"));
        let generation = player.generation.load(Ordering::SeqCst);
        let mut sink = AplaySink::spawn(&player, generation, |_| {
            let mut child = Command::new("sh")
                .args(["-c", "exec cat >/dev/null"])
                .stdin(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?;
            let stdin = child.stdin.take().unwrap();
            Ok((child, stdin))
        }).unwrap().unwrap();

        let flag = player.aplay_gate.lock().unwrap().stderr_stop.as_ref().unwrap().1.clone();
        assert!(!flag.load(Ordering::SeqCst));
        assert!(!player.pcm_released());
        assert!(player.pause());
        assert!(player.pcm_released());
        assert!(flag.load(Ordering::SeqCst));
        assert_eq!(player.aplay_pid.load(Ordering::SeqCst), 0);
        assert!(
            sink.child.as_mut().unwrap().0.try_wait().unwrap().is_some(),
            "pause left the child running"
        );
        assert!(player.status().paused);
        assert!(player.pos() >= 4.0);
        let pos = player.pos();
        player.finish_track(generation);
        assert_eq!(player.pos(), pos);
        assert_eq!(player.queue_len(), 1);
        assert_eq!(player.current_track().unwrap().id, "current");
        assert!(AplaySink::spawn(&player, generation, |_| panic!("stale spawn")).unwrap().is_none());

        assert!(player.seek(8.0));
        assert!(player.status().paused);
        assert_eq!(player.pos(), 8.0);
        assert_eq!(player.aplay_pid.load(Ordering::SeqCst), 0);
        let (track, resumed_generation, offset) = resume_mock(&player);
        assert_eq!(track.id, "current");
        assert_ne!(resumed_generation, generation);
        assert_eq!(offset, 8.0);
        assert_eq!(player.queue_len(), 1);
        assert!(!player.status().paused);
    }

    #[test]
    fn filters_only_pcm_eintr_for_the_marked_process() {
        let line = "aplay: pcm_write:2065: write error: Interrupted system call";
        let a = Arc::new(AtomicBool::new(false));
        let mut gate = AplayControl { stderr_stop: Some((12, Arc::clone(&a))), ..Default::default() };
        gate.mark_expected_stop(13); // не тот экземпляр
        assert!(!expected_stop_eintr(line, &a));
        gate.mark_expected_stop(12);
        assert!(expected_stop_eintr(line, &a));
        assert!(!expected_stop_eintr("aplay: pcm_write:2065: write error: Input/output error", &a));
        assert!(!expected_stop_eintr("aplay: main:999: Interrupted system call", &a));
        assert!(!expected_stop_eintr("underrun!!! (at least 100.0 ms long)", &a));
        let b = Arc::new(AtomicBool::new(false));
        gate.stderr_stop = Some((12, Arc::clone(&b))); // PID может быть переиспользован
        assert!(!expected_stop_eintr(line, &b));
        assert!(expected_stop_eintr(line, &a));
    }

    #[test]
    fn dialog_does_not_override_a_core_pause_in_duck_or_unchanged_mode() {
        for mode in [TalkMode::Duck, TalkMode::Unchanged] {
            let player = Player::new();
            set_test_track(&player);
            player.set_talk_mode(mode);
            let mut dialog = crate::talk::DialogPause::default();
            let mut event = |kind| dialog.on_event(
                &serde_json::json!({"type":kind}), player.talk_mode() == TalkMode::Pause, &player,
            );
            event("dialog.listening");
            assert!(!player.status().paused);
            assert_eq!(player.target_gain(), if mode == TalkMode::Duck { 0.18 } else { 1.0 });
            event("dialog.ended");
            assert_eq!(player.target_gain(), 1.0);
            // YaJarvis 0.11.2 sends music.pause before dialog.listening.
            assert!(player.pause());
            event("dialog.listening");
            event("dialog.ended");
            assert!(player.status().paused);
        }
    }

    #[test]
    fn talk_pause_is_bound_to_the_exact_pause() {
        let player = Player::new();
        set_test_track(&player);
        let old = player.pause_for_talk().unwrap();
        assert_eq!(player.pause_for_talk(), Some(old));
        resume_mock(&player);
        let next = player.pause_for_talk().unwrap();
        assert_ne!(old, next);
        assert!(!player.resume_after_talk(old).unwrap());
        assert!(player.status().paused);

        assert!(player.pause()); // ручная пауза оставляет право у пользователя
        assert!(!player.resume_after_talk(next).unwrap());
        assert!(player.status().paused);
        resume_mock(&player);

        let stopped = player.pause_for_talk().unwrap();
        player.stop();
        assert!(!player.resume_after_talk(stopped).unwrap());
        assert!(!player.status().paused);
    }

    #[test]
    fn failed_resume_launch_leaves_the_track_paused() {
        let player = Player::new();
        set_test_track(&player);
        assert!(player.pause());
        let pos = player.pos();
        let _gate = player.aplay_gate.lock().unwrap();
        assert!(player.resume_locked(|_, _, _| Err(io::Error::other("test"))).is_err());
        assert!(player.status().paused);
        assert_eq!(player.pos(), pos);
    }

    /// Запустить долгоживущий процесс, изображающий зависший aplay.
    #[cfg(unix)]
    fn spawn_stubborn() -> Child {
        let mut cmd = Command::new("sh");
        // Игнорируем SIGTERM — как aplay, застрявший в ALSA.
        cmd.arg("-c").arg("trap '' TERM; sleep 60");
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.spawn().expect("не удалось запустить тестовый процесс")
    }

    /// `kill_child` обязан добить процесс, который игнорирует SIGTERM.
    ///
    /// Регрессия: раньше `stop()`/`restart()` полагались только на SIGTERM,
    /// а aplay, зависший в ALSA, его не обрабатывает — процессы копились.
    #[cfg(unix)]
    #[test]
    fn kill_child_escalates_to_sigkill() {
        let mut child = spawn_stubborn();
        let pid = child.id();
        assert!(pid_alive(pid), "процесс должен быть жив до убийства");

        kill_child(&mut child);

        // После kill_child процесс переподхвачен: try_wait отдаёт статус.
        let status = child.try_wait().expect("try_wait");
        assert!(status.is_some(), "процесс должен быть завершён и переподхвачен");
        assert!(!pid_alive(pid), "процесс не должен оставаться живым");
    }

    /// `kill_child` не падает на уже завершённом процессе.
    #[cfg(unix)]
    #[test]
    fn kill_child_handles_finished_process() {
        let mut child = Command::new("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("не удалось запустить true");
        std::thread::sleep(std::time::Duration::from_millis(80));
        kill_child(&mut child); // не должно паниковать
    }

    /// `kill_pid` добивает процесс, игнорирующий SIGTERM (путь `stop()`).
    #[cfg(unix)]
    #[test]
    fn kill_pid_escalates() {
        let child = spawn_stubborn();
        let pid = child.id();
        // Не держим Child — имитируем stop(), где есть только PID.
        std::mem::forget(child);
        assert!(pid_alive(pid));

        kill_pid(pid);

        // Даём ядру время переподхватить процесс (у нас он теперь сирота).
        for _ in 0..20 {
            if !pid_alive(pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!pid_alive(pid), "процесс должен быть убит");
    }

    #[cfg(unix)]
    #[test]
    fn write_pcm_normalizes_loud_and_quiet_tracks_and_bypasses_when_off() {
        use crate::loudness::measure_pcm;
        let gen_sine = |amp: f64| -> Vec<i16> {
            let frames = OUT_RATE * 2;
            let mut out = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                let s = ((2.0 * std::f64::consts::PI * 997.0 * i as f64 / OUT_RATE as f64).sin()
                    * amp
                    * 32767.0)
                    .round()
                    .clamp(-32768.0, 32767.0) as i16;
                out.push(s);
                out.push(s);
            }
            out
        };

        let capture = |mode: NormMode, track_id: &str, input: &[i16]| -> Vec<i16> {
            let player = Player::new();
            player.set_norm_mode(mode);
            let generation = player.generation.load(Ordering::SeqCst);
            let out_path = std::env::temp_dir().join(format!(
                "vk-norm-pcm-{}-{track_id}-{}.raw",
                std::process::id(),
                mode as u8
            ));
            let path_for_sh = out_path.to_string_lossy().into_owned();
            // Записываем stdin дочернего cat во временный файл.
            static PATH: Mutex<String> = Mutex::new(String::new());
            *PATH.lock().unwrap() = path_for_sh;
            fn spawn_capture(_: Option<&str>) -> Result<(Child, ChildStdin), String> {
                let p = PATH.lock().unwrap().clone();
                let mut child = Command::new("sh")
                    .args(["-c", &format!("exec cat > '{p}'")])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| e.to_string())?;
                let stdin = child.stdin.take().unwrap();
                Ok((child, stdin))
            }
            let trace = Trace::new(0.0, false);
            {
                let mut sink = AplaySink::open(&player, generation, track_id, 0.0, spawn_capture).unwrap();
                sink.normalizer.seed_pcm(input, OUT_RATE, mode);
                write_pcm(&mut sink, input, OUT_RATE, 0.0, &|| false, &trace).unwrap();
                sink.finish(&trace, &|| false).unwrap();
                sink.normalizer.finalize(true);
                // Дожидаемся штатного завершения cat по EOF, чтобы Drop не оборвал буфер по SIGTERM.
                if let Some((mut child, stdin)) = sink.child.take() {
                    drop(stdin);
                    let _ = child.wait();
                }
            }
            let raw = std::fs::read(&out_path).unwrap_or_default();
            let _ = std::fs::remove_file(&out_path);
            raw.chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect()
        };

        // 1. В режиме Выкл звук проходит бит-в-бит без изменений.
        let loud = gen_sine(0.5); // ~−6 LUFS
        let off_out = capture(NormMode::Off, "t_off", &loud);
        assert_eq!(off_out, loud);

        // 2. В режиме Стандарт (−14 LUFS) громкий (−6 LUFS) ослабляется примерно до −14 LUFS.
        let std_loud = capture(NormMode::Standard, "t_loud", &loud);
        assert_eq!(std_loud.len(), loud.len());
        let rec_loud = measure_pcm(&std_loud, OUT_RATE, true).unwrap();
        assert!(
            (rec_loud.lufs - (-14.0)).abs() < 1.0,
            "loud track should be ~-14 LUFS, got {}",
            rec_loud.lufs
        );

        // 3. Тихий трек (~−20 LUFS) при включённой нормализации поднимается выше исходного уровня.
        let quiet = gen_sine(0.1); // ~−20 LUFS
        let std_quiet = capture(NormMode::Standard, "t_quiet", &quiet);
        let rec_quiet = measure_pcm(&std_quiet, OUT_RATE, true).unwrap();
        assert!(
            rec_quiet.lufs > -17.5 && rec_quiet.lufs < -13.0,
            "quiet track should be boosted toward -14 LUFS, got {}",
            rec_quiet.lufs
        );

        // 4. В режиме Погромче (−11 LUFS) громкий трек играет примерно на 3 дБ громче стандарта.
        let loud_mode = capture(NormMode::Loud, "t_loud_mode", &loud);
        let rec_loud_mode = measure_pcm(&loud_mode, OUT_RATE, true).unwrap();
        assert!(
            (rec_loud_mode.lufs - (-11.0)).abs() < 1.0,
            "loud mode should be ~-11 LUFS, got {}",
            rec_loud_mode.lufs
        );
    }

    #[cfg(unix)]
    #[test]
    fn broken_pipe_on_bluetooth_device_falls_back_to_default_and_clears_cached_device() {
        let bridge = HostBridge::from_handlers(
            |_, _| Ok(json!({"active": false, "device": "bluealsa:DEV=AA:BB"})),
            |_, _| {},
        );
        let player = Player::with_bridge(Some(bridge));
        let generation = player.generation.load(Ordering::SeqCst);
        static BT_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
        BT_ATTEMPTS.store(0, Ordering::SeqCst);
        let mut sink = AplaySink::open(&player, generation, "bt", 0.0, |dev| {
            if dev.is_some() {
                if BT_ATTEMPTS.fetch_add(1, Ordering::SeqCst) == 0 {
                    spawn_exiting_aplay(dev)
                } else {
                    Err("bluealsa device disconnected".into())
                }
            } else {
                let mut child = Command::new("sh")
                    .args(["-c", "exec cat >/dev/null"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|e| e.to_string())?;
                let stdin = child.stdin.take().unwrap();
                Ok((child, stdin))
            }
        })
        .unwrap();
        let trace = Trace::new(0.0, false);
        // Первый зонд получает bluealsa; открываем дочерний процесс и дожидаемся его выхода.
        assert!(sink.room.route(&[1, 2, 3, 4]).is_none());
        assert_eq!(sink.room.device(), Some("bluealsa:DEV=AA:BB"));
        assert!(sink.ensure_child(Some("bluealsa:DEV=AA:BB")).unwrap());
        assert_eq!(sink.child.as_mut().unwrap().0.wait().unwrap().code(), Some(7));

        // На BrokenPipe внешний bluealsa не поднимается -> плавный откат на default (None).
        sink.write_pcm_chunk(&[5, 6, 7, 8], &trace, &|| false).unwrap();
        assert_eq!(sink.device, None);
        assert_eq!(sink.room.device(), None);
        assert!(sink.ready);

        // Следующий чанк остаётся на default и не дёргает отвалившееся устройство.
        sink.write_pcm_chunk(&[9, 10, 11, 12], &trace, &|| false).unwrap();
        assert_eq!(sink.device, None);
        assert_eq!(BT_ATTEMPTS.load(Ordering::SeqCst), 2);
    }

    #[cfg(unix)]
    #[test]
    fn bluetooth_mixer_advances_progress_sets_mixed_and_multiroom_does_not_double_count() {
        use std::sync::atomic::AtomicUsize;

        // 1. Bluetooth-микшер YaJarvis 0.11.9+: `active: true, paced: true, pcm: ""` без `device`.
        let finish_drains = Arc::new(AtomicUsize::new(0));
        let drains_ref = Arc::clone(&finish_drains);
        let pushed_states = Arc::new(Mutex::new(Vec::<Value>::new()));
        let states_ref = Arc::clone(&pushed_states);
        let bt_bridge = HostBridge::from_handlers(
            move |_, req| {
                let pcm = req["pcm"].as_str().unwrap_or("");
                if pcm.is_empty() {
                    let step = drains_ref.fetch_add(1, Ordering::SeqCst);
                    Ok(json!({"active": step < 2, "paced": true, "pcm": ""}))
                } else {
                    Ok(json!({"active": true, "paced": true, "pcm": ""}))
                }
            },
            move |method, payload| {
                if method == "music.state" {
                    states_ref.lock().unwrap().push(payload);
                }
            },
        );
        let p_bt = Player::with_bridge(Some(bt_bridge));
        p_bt.set_talk_mode(TalkMode::Duck);
        p_bt.now.lock().unwrap().playing = true;
        let g_bt = p_bt.generation.load(Ordering::SeqCst);
        let mut s_bt = AplaySink::open(&p_bt, g_bt, "bt-mix", 10.0, |_| {
            let mut child = Command::new("sh")
                .args(["-c", "exec cat >/dev/null"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?;
            let stdin = child.stdin.take().unwrap();
            Ok((child, stdin))
        })
        .unwrap();
        // Имитируем открытый ранее локальный aplay до переключения на Bluetooth-микшер.
        assert!(s_bt.ensure_child(None).unwrap());
        assert!(s_bt.child.is_some());

        let t_bt = Trace::new(10.0, false);
        let chunk = vec![0u8; WRITE_CHUNK_BYTES];
        // Отправляем > 0.5 с (13 чанков ≈ 0.55 с), чтобы преодолеть порог CORE_MIXED_THRESHOLD_BYTES.
        for _ in 0..13 {
            s_bt.write_pcm_chunk(&chunk, &t_bt, &|| false).unwrap();
        }
        assert!(s_bt.ready);
        assert!(s_bt.child.is_none(), "local aplay must be closed on core BT mixer");
        assert!(t_bt.summary(g_bt, 0).contains(&format!("bytes={}", 13 * WRITE_CHUNK_BYTES)));
        assert_eq!(p_bt.remote_state()["mixed"], true);
        assert!(pushed_states.lock().unwrap().iter().any(|s| s["mixed"] == true));

        // В режиме Pause не просим ядро приглушать вместо паузы.
        p_bt.set_talk_mode(TalkMode::Pause);
        assert!(p_bt.remote_state().get("mixed").is_none());

        s_bt.finish(&t_bt, &|| false).unwrap();
        assert_eq!(finish_drains.load(Ordering::SeqCst), 3);

        // 2. Начальная буферизация мультирума (2 пустых чанка + 2 обычных + 2 хвоста в finish)
        // даёт ровно 4 * 1920 байт в Trace без двойного подсчёта и не включает mixed.
        let step = Arc::new(AtomicUsize::new(0));
        let step_ref = Arc::clone(&step);
        let mr_chunk = vec![1u8; 1920];
        let mr_b64 = crate::bridge::b64_encode(&mr_chunk);
        let mr_bridge = HostBridge::from_handlers(
            move |_, req| {
                let n = step_ref.fetch_add(1, Ordering::SeqCst);
                let empty_in = req["pcm"].as_str().unwrap_or("").is_empty();
                if empty_in {
                    // finish: выдаём 2 задержанных чанка, на втором active=false
                    Ok(json!({"active": n < 5, "paced": true, "pcm": mr_b64}))
                } else if n < 2 {
                    Ok(json!({"active": true, "paced": true, "pcm": ""}))
                } else {
                    Ok(json!({"active": true, "paced": true, "pcm": mr_b64}))
                }
            },
            |_, _| {},
        );
        let p_mr = Player::with_bridge(Some(mr_bridge));
        p_mr.set_talk_mode(TalkMode::Duck);
        p_mr.now.lock().unwrap().playing = true;
        let g_mr = p_mr.generation.load(Ordering::SeqCst);
        let mut s_mr = AplaySink::open(&p_mr, g_mr, "mr", 0.0, |_| {
            let mut child = Command::new("sh")
                .args(["-c", "exec cat >/dev/null"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?;
            let stdin = child.stdin.take().unwrap();
            Ok((child, stdin))
        })
        .unwrap();
        let t_mr = Trace::new(0.0, false);
        for _ in 0..4 {
            s_mr.write_pcm_chunk(&mr_chunk, &t_mr, &|| false).unwrap();
        }
        s_mr.finish(&t_mr, &|| false).unwrap();
        assert!(
            t_mr.summary(g_mr, 0).contains(&format!("bytes={}", 4 * 1920)),
            "expected exact 4 chunks without double counting, got: {}",
            t_mr.summary(g_mr, 0)
        );
        assert!(p_mr.remote_state().get("mixed").is_none());
    }
}
