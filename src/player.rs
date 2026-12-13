//! Локальный плеер VK-треков: скачивание mp3, декодирование (minimp3),
//! ресемплинг и вывод в ALSA через `aplay`, как это делает ядро (audio.rs).
//!
//! Трек играет в фоновом потоке, чтобы вызов инструмента вернулся быстро.
//! Пауза/возобновление — через SIGSTOP/SIGCONT к процессу aplay.

use minimp3::{Decoder, Frame as Mp3Frame};
use std::collections::{HashMap, VecDeque};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::vk::Track;

/// Частота вывода (48 кГц, как у ядра OUT_RATE).
const OUT_RATE: usize = 48000;
const MAX_BODY: u64 = 50 * 1024 * 1024;

/// Декодированное аудио трека: моно PCM s16 и его частота дискретизации.
struct Decoded {
    pcm: Vec<i16>,
    sample_rate: usize,
}

/// Состояние плеера, видимое из обработчика запросов.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Now {
    pub id: String,
    pub artist: String,
    pub title: String,
    pub duration: u64,
    pub cover: String,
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
    pub load: Box<dyn Fn(u32) -> Result<(Vec<Track>, Option<u32>), String> + Send>,
}

pub struct Player {
    now: Mutex<Now>,
    /// Текущий трек (для перемотки). None — ничего не играет/не выбрано.
    current: Mutex<Option<Track>>,
    /// PID процесса aplay (для SIGSTOP/SIGCONT).
    aplay_pid: AtomicU32,
    paused: AtomicBool,
    /// Момент старта текущего трека для подсчёта позиции (op "state").
    started_at: Mutex<Option<Instant>>,
    /// Позиция (сек) на момент паузы. Пока пауза активна, `pos()` возвращает
    /// это значение вместо 0 — иначе полоска прогресса сбрасывается в начало.
    paused_pos: Mutex<f64>,
    /// Поколение воспроизведения: растёт на каждом play(). Фоновый поток
    /// сбрасывает состояние только если поколение актуально — иначе старый поток
    /// обнулил бы состояние нового трека.
    generation: AtomicU32,
    /// Кеш декодированного аудио по id трека: повторные play/seek не качают и
    /// не декодируют трек заново — убирает паузу при перемотке.
    cache: Mutex<HashMap<String, Arc<Decoded>>>,
    /// Очередь следующих треков (для «включи артиста» — популярные треки).
    /// Пустая — одиночное воспроизведение.
    queue: Mutex<VecDeque<Track>>,
    /// Недавно проигранные треки («недавно играло»), свежие — в начале.
    /// Ограничено `RECENT_MAX`, чтобы кеш не рос бесконечно.
    recent: Mutex<VecDeque<Track>>,
    /// Трек, удалённый из очереди через `unqueue`. UI при клике по треку в
    /// «Очереди» сначала шлёт `unqueue`, потом `play_id` — сохранённый здесь
    /// трек позволяет `play_id` найти и проиграть его после удаления.
    removed: Mutex<Option<Track>>,
    /// Максимум декодированных треков в кеше (0 — кеш отключён). По умолчанию
    /// 1 — храним только текущий трек, чтобы не забивать память колонки
    /// (есть колонки с ~10 МБ свободной памяти). Настраивается в settings.
    cache_max: AtomicUsize,
    /// Бесконечный источник треков (микс). `None` — обычная конечная очередь.
    refill: Mutex<Option<Refill>>,
    /// Идёт догрузка порции — защита от параллельных запросов.
    refilling: AtomicBool,
}

/// Максимум треков в списке «недавно играло» (в веб-панели ~12).
const RECENT_MAX: usize = 12;

impl Player {
    pub fn new() -> Arc<Player> {
        Arc::new(Player {
            now: Mutex::new(Now::default()),
            current: Mutex::new(None),
            aplay_pid: AtomicU32::new(0),
            paused: AtomicBool::new(false),
            started_at: Mutex::new(None),
            paused_pos: Mutex::new(0.0),
            generation: AtomicU32::new(0),
            cache: Mutex::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
            recent: Mutex::new(VecDeque::new()),
            removed: Mutex::new(None),
            cache_max: AtomicUsize::new(1),
            refill: Mutex::new(None),
            refilling: AtomicBool::new(false),
        })
    }

    pub fn status(&self) -> Now {
        self.now.lock().unwrap().clone()
    }

    /// Текущий трек (клонируется) или None, если ничего не играет/не выбрано.
    pub fn current_track(&self) -> Option<Track> {
        self.current.lock().unwrap().clone()
    }

    /// Обновить состояние лайка текущего трека. Статус хранится только в `Now`;
    /// при повторном включении трека его подтягивает из VK `sync_liked`, поэтому
    /// отдельная in-memory карта не нужна.
    pub fn set_liked(&self, liked: bool) {
        self.now.lock().unwrap().liked = liked;
    }

    /// Задать максимальное число декодированных треков в кеше (0 — кеш отключён).
    pub fn set_cache_max(&self, n: usize) {
        let max = n.max(0);
        self.cache_max.store(max, Ordering::SeqCst);
        // Если лимит уменьшили — подчищаем кеш до нужного размера.
        if max == 0 {
            self.cache.lock().unwrap().clear();
        } else {
            let mut cache = self.cache.lock().unwrap();
            let mut extra: Vec<String> = cache.keys().cloned().collect();
            extra.sort();
            while cache.len() > max {
                if let Some(k) = extra.pop() {
                    cache.remove(&k);
                } else {
                    break;
                }
            }
        }
    }

    /// Сыграть трек в фоне. Останавливает предыдущий. Возвращается сразу.
    pub fn play(self: &Arc<Self>, track: Track) {
        // Одиночный трек — конечное воспроизведение, подкачка микса не нужна.
        self.clear_refill();
        self.play_at(track, 0.0);
    }

    /// Сыграть трек с заданной позиции (секунды). Используется и для play, и для seek.
    fn play_at(self: &Arc<Self>, track: Track, offset_secs: f64) {
        self.stop();
        *self.current.lock().unwrap() = Some(track.clone());
        let gen_id = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        // Статус лайка берём из самого трека (track.liked). Для обычного поиска
        // он false и подтягивается из VK отдельно (sync_liked); для «моих лайков»
        // он true и сохраняется при авто-переходе по очереди.
        *self.now.lock().unwrap() = Now {
            id: track.id.clone(),
            artist: track.artist.clone(),
            title: track.title.clone(),
            duration: track.duration,
            cover: track.cover.clone(),
            playing: true,
            paused: false,
            liked: track.liked,
        };
        // Позиция должна сразу показывать offset, поэтому стартуем «в прошлом».
        let offset = offset_secs.max(0.0);
        *self.started_at.lock().unwrap() =
            Some(Instant::now() - std::time::Duration::from_secs_f64(offset));
        self.paused.store(false, Ordering::SeqCst);

        // Записываем трек в «недавно играло» (свежие — в начале).
        {
            let mut rec = self.recent.lock().unwrap();
            // Убираем дубликат по id, чтобы один трек не повторялся подряд.
            rec.retain(|t| t.id != track.id);
            rec.push_front(track.clone());
            while rec.len() > RECENT_MAX {
                rec.pop_back();
            }
        }

        let me = Arc::clone(self);
        std::thread::Builder::new()
            .name("vk-play".into())
            .stack_size(512 * 1024)
            .spawn(move || {
                if let Err(e) = Arc::clone(&me).stream(track, gen_id, offset) {
                    eprintln!("vkpymusic: воспроизведение: {e}");
                }
            })
            .expect("поток воспроизведения");
    }

    /// Перемотать текущий трек на позицию (секунды). false — играть нечего.
    pub fn seek(self: &Arc<Self>, secs: f64) -> bool {
        let track = self.current.lock().unwrap().clone();
        match track {
            Some(t) => {
                let dur = t.duration as f64;
                let target = if dur > 0.0 { secs.max(0.0).min(dur) } else { secs.max(0.0) };
                self.play_at(t, target);
                true
            }
            None => false,
        }
    }

    /// Играть очередь треков: первый сразу, остальные — в очередь.
    /// `first` — первый трек, `rest` — последующие (например, популярное артиста).
    pub fn play_queue(self: &Arc<Self>, first: Track, rest: Vec<Track>) {
        // Конечная очередь — источник микса отключаем.
        self.clear_refill();
        *self.queue.lock().unwrap() = rest.into();
        self.play_at(first, 0.0);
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
        *self.refill.lock().unwrap() = Some(Refill {
            append: next_append,
            load: Box::new(load),
        });
        self.refilling.store(false, Ordering::SeqCst);
        *self.queue.lock().unwrap() = rest.into();
        self.play_at(first, 0.0);
    }

    /// Отключить бесконечную подкачку (обычная очередь, стоп).
    pub fn clear_refill(&self) {
        *self.refill.lock().unwrap() = None;
        self.refilling.store(false, Ordering::SeqCst);
    }

    /// Активен ли бесконечный источник.
    pub fn has_refill(&self) -> bool {
        self.refill.lock().unwrap().is_some()
    }

    /// Подгрузить следующую порцию бесконечного потока в конец очереди.
    ///
    /// Вызывается, когда очередь опустела. Возвращает `true`, если в очередь
    /// что-то добавилось. Ошибка сети не считается концом потока: номер порции
    /// не сдвигается, поэтому следующий вызов повторит попытку.
    pub fn refill(&self) -> bool {
        // Защита от параллельных вызовов: подкачка идёт в фоновом потоке
        // воспроизведения, но `next()` из UI может прийти одновременно.
        if self.refilling.swap(true, Ordering::SeqCst) {
            return false;
        }
        // Загрузчик — `Fn`, поэтому его можно вызвать прямо под замком: это
        // исключает гонку с `clear_refill()` (источник не исчезнет посреди
        // сетевого запроса). Замок держится только на время одной порции.
        let (append, loaded) = {
            let guard = self.refill.lock().unwrap();
            let Some(r) = guard.as_ref() else {
                self.refilling.store(false, Ordering::SeqCst);
                return false;
            };
            (r.append, (r.load)(r.append))
        };

        let (loaded, next_append) = match loaded {
            Ok(v) => v,
            Err(e) => {
                eprintln!("vkpymusic: догрузка очереди: {e}");
                self.refilling.store(false, Ordering::SeqCst);
                return false;
            }
        };

        if loaded.is_empty() {
            // Поток исчерпан — дальше не просим.
            self.clear_refill();
            return false;
        }

        {
            let mut q = self.queue.lock().unwrap();
            // Не добавляем треки, которые уже стоят в очереди или играют.
            let now_id = self.now.lock().unwrap().id.clone();
            for t in loaded {
                if t.id == now_id || q.iter().any(|x| x.id == t.id) {
                    continue;
                }
                q.push_back(t);
            }
        }
        // Загрузчик мог сходить за несколько порций (добор) — тогда он вернул
        // актуальный номер следующей. Иначе продолжаем со следующей.
        if let Some(r) = self.refill.lock().unwrap().as_mut() {
            r.append = next_append.unwrap_or(append + 1);
        }
        self.refilling.store(false, Ordering::SeqCst);
        self.queue_len() > 0
    }

    /// Включить следующий трек из очереди. false — очередь пуста/не играем.
    pub fn next(self: &Arc<Self>) -> bool {
        let next = self.take_next();
        match next {
            Some(t) => {
                self.play_at(t, 0.0);
                true
            }
            None => {
                // Очередь пуста — если играет что-то, доигрываем; ничего не переключаем.
                false
            }
        }
    }

    /// Взять следующий трек из очереди. Если очередь пуста, но подключён
    /// бесконечный источник (микс), подгружаем порцию и пробуем снова.
    fn take_next(&self) -> Option<Track> {
        if let Some(t) = self.queue.lock().unwrap().pop_front() {
            return Some(t);
        }
        if self.refill() {
            return self.queue.lock().unwrap().pop_front();
        }
        None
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
        self.recent.lock().unwrap().iter().take(limit).cloned().collect()
    }

    /// Найти трек по id (в «сейчас», очереди и недавно играло). Используется
    /// для op `play_id` — клика по треку в списке очереди/истории. Если трек
    /// нашёлся в очереди, вынимаем его оттуда.
    pub fn take_by_id(&self, id: &str) -> Option<Track> {
        // Текущий трек (переключаем на него заново).
        if let Some(t) = self.current.lock().unwrap().as_ref() {
            if t.id == id {
                return Some(t.clone());
            }
        }
        // Очередь: вынимаем найденный трек.
        {
            let mut q = self.queue.lock().unwrap();
            if let Some(pos) = q.iter().position(|t| t.id == id) {
                return q.remove(pos);
            }
        }
        // Недавно играло.
        self.recent.lock().unwrap().iter().find(|t| t.id == id).cloned()
    }

    /// Очистить очередь (при остановке/смене воспроизведения).
    pub fn clear_queue(&self) {
        self.queue.lock().unwrap().clear();
    }

    /// Удалить трек из очереди по индексу. Возвращает true, если удалён.
    /// Удалённый трек сохраняется в `removed`, чтобы op `play_id` (клик по
    /// треку в «Очереди») смог его найти и проиграть после удаления.
    pub fn unqueue(&self, index: usize) -> bool {
        let mut q = self.queue.lock().unwrap();
        if index < q.len() {
            let removed = q.remove(index);
            *self.removed.lock().unwrap() = removed;
            true
        } else {
            false
        }
    }

    /// Взять трек, удалённый последним через `unqueue` (для `play_id`).
    pub fn take_removed(&self) -> Option<Track> {
        self.removed.lock().unwrap().take()
    }

    /// Текущая позиция в секундах. После паузы возвращаем зафиксированную
    /// позицию (`paused_pos`), чтобы ядро не сбрасывало полоску в начало.
    pub fn pos(&self) -> f64 {
        let n = self.now.lock().unwrap();
        if !n.playing {
            return 0.0;
        }
        if n.paused {
            return *self.paused_pos.lock().unwrap();
        }
        let start = self.started_at.lock().unwrap();
        match *start {
            Some(t) => t.elapsed().as_secs_f64(),
            None => 0.0,
        }
    }

    /// Остановить воспроизведение.
    pub fn stop(&self) {
        // ВАЖНО: здесь не сбрасываем `refill` — `stop()` вызывает и `play_at()`
        // при каждой смене трека, в том числе при переходе к следующей порции
        // микса. Сброс подкачки живёт в публичных точках входа (`play`,
        // `play_queue`, op `stop`), см. `stop_and_clear`.
        // Увеличиваем поколение, чтобы любой идущий фоновый поток увидел
        // несоответствие поколения и завершился (прерывает наложение треков
        // при повторных перемотках). Плюс гасим текущий aplay.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        *self.started_at.lock().unwrap() = None;
        let pid = self.aplay_pid.swap(0, Ordering::SeqCst);
        if pid != 0 {
            // Одного SIGTERM мало: aplay, застрявший в ALSA, его не обрабатывает
            // и остаётся висеть — так накапливались десятки процессов. Поэтому
            // гасим с эскалацией до SIGKILL (см. `kill_pid`).
            kill_pid(pid);
        }
        let mut n = self.now.lock().unwrap();
        n.playing = false;
        n.paused = false;
    }

    /// Полная остановка: гасим звук и отключаем бесконечную подкачку.
    /// Используется командой «стоп музыка» и op `stop`.
    pub fn stop_and_clear(&self) {
        self.clear_refill();
        self.clear_queue();
        self.stop();
    }

    /// Пауза: SIGSTOP к aplay. false — играть нечего.
    pub fn pause(&self) -> bool {
        let pid = self.aplay_pid.load(Ordering::SeqCst);
        if pid == 0 {
            return false;
        }
        // Фиксируем позицию на момент паузы, чтобы полоска не уехала в начало.
        let pos = self.pos();
        signal(pid as i32, libc::SIGSTOP);
        self.paused.store(true, Ordering::SeqCst);
        self.now.lock().unwrap().paused = true;
        *self.paused_pos.lock().unwrap() = pos;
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
        // Ставим «момент старта» так, чтобы позиция продолжилась с места
        // остановки: started_at = now - paused_pos. Иначе полоска отсчитала бы
        // заново от нуля.
        let paused = self.paused_pos.lock().unwrap().clone();
        *self.started_at.lock().unwrap() =
            Some(Instant::now() - std::time::Duration::from_secs_f64(paused));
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
    /// `offset_secs` — с какой позиции начать (перемотка).
    /// Отмена — по поколению: если self.generation != gen_id, поток устарел и
    /// должен остановиться (используется при повторных play/seek/stop, чтобы
    /// старые потоки не накладывали звук на новый).
    fn stream(self: Arc<Self>, track: Track, gen_id: u32, offset_secs: f64) -> Result<(), String> {
        let current = || self.generation.load(Ordering::SeqCst) != gen_id;

        // HLS-треки играем потоково: звук начинается после первого сегмента,
        // остальные докачиваются на ходу (без 10-сек паузы на полную загрузку).
        if track.url.contains("m3u8") || track.url.contains("hls") {
            return self.stream_hls(&track.url, gen_id, offset_secs);
        }

        // Обычный mp3: декодируем целиком (с кешем по id) и пишем.
        let decoded = self.decode_cached(&track)?;
        if current() {
            return Ok(());
        }

        let mut sink = AplaySink::spawn(&self.aplay_pid)?;
        if current() {
            drop(sink);
            self.clear_pid(gen_id);
            return Ok(());
        }

        write_pcm(&mut sink, &decoded.pcm, decoded.sample_rate, offset_secs, &current)
            .map_err(|e| format!("запись в aplay: {e}"))?;
        drop(sink);

        self.clear_pid(gen_id);
        self.finish_track(gen_id);
        Ok(())
    }

    /// Потоковое воспроизведение HLS по сегментам (~5 сек). Скачиваем плейлист,
    /// декодируем первый (или перемотанный) сегмент и сразу пишем звук в aplay,
    /// остальные сегменты докачиваем на ходу. Перемотка = пропуск сегментов.
    fn stream_hls(
        self: Arc<Self>,
        url: &str,
        gen_id: u32,
        offset_secs: f64,
    ) -> Result<(), String> {
        let current = || self.generation.load(Ordering::SeqCst) != gen_id;

        let pl_text = crate::curl::get_text(url)?;
        if current() {
            return Ok(());
        }
        let pl = crate::hls::parse_hls(url, pl_text.as_bytes())?;
        let seg_dur = pl.segment_duration();
        let total = pl.segment_count();
        if total == 0 {
            return Err("в HLS-плейлисте нет сегментов".into());
        }
        let offset = offset_secs.max(0.0);
        let start_seg = ((offset / seg_dur) as usize).min(total - 1);
        // Сколько секунд пропустить внутри первого сегмента.
        let skip_in_first = offset - start_seg as f64 * seg_dur;

        let mut sink = AplaySink::spawn(&self.aplay_pid)?;
        if current() {
            drop(sink);
            self.clear_pid(gen_id);
            return Ok(());
        }

        let mut seg = start_seg;
        while seg < total {
            if current() {
                break;
            }
            let ts = pl.load_segment(seg)?;
            if current() {
                break;
            }
            let (stype, audio) = crate::hls::demux_ts(&ts)?;
            let (pcm, sample_rate) = if stype == crate::hls::STREAM_AAC {
                decode_aac(&audio)?
            } else {
                decode_mp3(&audio)?
            };
            let start_secs = if seg == start_seg { skip_in_first } else { 0.0 };
            if let Err(e) = write_pcm(&mut sink, &pcm, sample_rate, start_secs, &current) {
                eprintln!("vkpymusic: запись в aplay: {e}");
                break;
            }
            seg += 1;
        }
        drop(sink);

        self.clear_pid(gen_id);
        self.finish_track(gen_id);
        Ok(())
    }

    /// Обнулить PID aplay, но только если поколение актуально (именно этот
    /// поток владел aplay). Иначе PID мог уже принадлежать следующему потоку —
    /// затирать его нельзя.
    fn clear_pid(&self, gen_id: u32) {
        if self.generation.load(Ordering::SeqCst) == gen_id {
            self.aplay_pid.store(0, Ordering::SeqCst);
        }
    }

    /// По завершении трека: если в очереди есть следующий — играем его,
    /// иначе сбрасываем состояние плеера. Сбрасываем/переключаем только если
    /// поколение актуально (не остановка и не новый трек).
    fn finish_track(self: &Arc<Self>, gen_id: u32) {
        if self.generation.load(Ordering::SeqCst) != gen_id {
            return;
        }
        // Есть следующий в очереди (или его удалось догрузить из микса) —
        // включаем его и выходим: состояние обновится из нового play_at,
        // текущий трек уже доиграл.
        let next = self.take_next();
        if let Some(t) = next {
            self.play_at(t, 0.0);
            return;
        }
        self.paused.store(false, Ordering::SeqCst);
        *self.started_at.lock().unwrap() = None;
        let mut n = self.now.lock().unwrap();
        n.playing = false;
        n.paused = false;
    }

    /// Декодировать трек, используя кеш по id. Если трек уже декодирован —
    /// возвращаем из кеша без повторной загрузки и декодирования.
    fn decode_cached(self: &Arc<Self>, track: &Track) -> Result<Arc<Decoded>, String> {
        if let Some(d) = self.cache.lock().unwrap().get(&track.id) {
            return Ok(Arc::clone(d));
        }

        // 1. Скачиваем mp3 через curl-impersonate: VK-CDN отвергает обычный ureq
        // (не-MP3 ответ или отказ), из-за чего декодирование падало. Учитываем
        // возможный лимит на размер, как раньше (50 МБ).
        let full = crate::curl::get_bytes(&track.url)?;
        let mut body = full;
        if body.len() > MAX_BODY as usize {
            body.truncate(MAX_BODY as usize);
        }

        // 2. Декодируем в моно PCM s16. Если это HLS (m3u8) — скачиваем сегменты,
        // демуксуем MPEG-TS и декодируем mp3 или AAC. Иначе — прямой mp3.
        let (pcm, sample_rate) = if track.url.contains("m3u8") || body.starts_with(b"#EXTM3U") {
            decode_hls(&track.url, &body)?
        } else {
            decode_mp3(&body)?
        };

        // Кладём в кеш, соблюдая настраиваемый лимит `cache_max` (0 — кеш
        // отключён). При переполнении вытесняем лишние, оставляя последние.
        let max = self.cache_max.load(Ordering::SeqCst);
        let decoded = Arc::new(Decoded { pcm, sample_rate });
        if max > 0 {
            let mut cache = self.cache.lock().unwrap();
            if cache.len() >= max && !cache.contains_key(&track.id) {
                // Удаляем самый старый ключ (порядок вставки в HashMap не
                // гарантирован, но на практике достаточно освободить место).
                if let Some(oldest) = cache.keys().next().cloned() {
                    cache.remove(&oldest);
                }
            }
            cache.insert(track.id.clone(), Arc::clone(&decoded));
        }
        Ok(decoded)
    }
}

/// Потоковый вывод в aplay с автоматическим перезапуском при разрыве канала
/// (broken pipe). aplay — отдельный процесс: если ALSA отказывается принять звук
/// или карту перехватило другое устройство/процесс, запись в его stdin падает
/// с EPIPE. Тогда мы гасим старый aplay, запускаем новый и продолжаем писать
/// с места разрыва, чтобы плеер не «зависал» и не молчал до конца трека.
struct AplaySink<'a> {
    child: Child,
    w: BufWriter<ChildStdin>,
    pid: &'a AtomicU32,
}

impl<'a> AplaySink<'a> {
    fn spawn(pid: &'a AtomicU32) -> Result<Self, String> {
        let (child, stdin) = spawn_aplay()?;
        pid.store(child.id(), Ordering::SeqCst);
        Ok(AplaySink {
            child,
            w: BufWriter::new(stdin),
            pid,
        })
    }

    /// Записать все байты; при EPIPE перезапустить aplay и попробовать ещё раз.
    fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        match self.w.write_all(bytes) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                eprintln!("vkpymusic: aplay закрыт (broken pipe), перезапускаю");
                // Если перезапуск не удался — возвращаем ошибку, а не пишем в
                // мёртвый пайп: иначе вызов повторялся бы бесконечно, каждый раз
                // печатая «перезапускаю» и оставляя процесс-зомби.
                match self.restart() {
                    Ok(()) => self.w.write_all(bytes),
                    Err(e) => Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        format!("не удалось перезапустить aplay: {e}"),
                    )),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.w.flush()
    }

    /// Перезапустить aplay. При неудаче `self.pid` обнуляется, чтобы `stop()`
    /// и пауза не пытались управлять уже убитым процессом.
    fn restart(&mut self) -> Result<(), String> {
        kill_child(&mut self.child);
        let (child, stdin) = match spawn_aplay() {
            Ok(v) => v,
            Err(e) => {
                // Нового процесса нет — старый уже убит. Сбрасываем PID, иначе
                // он указывал бы на несуществующий/чужой процесс.
                self.pid.store(0, Ordering::SeqCst);
                return Err(e);
            }
        };
        self.child = child;
        self.w = BufWriter::new(stdin);
        self.pid.store(self.child.id(), Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for AplaySink<'_> {
    /// Гарантированно погасить aplay при выходе из области видимости.
    ///
    /// Без этого процесс оставался жить: `drop(sink)` закрывал только stdin, а
    /// зависший в ALSA aplay так и висел. Именно отсюда копились десятки
    /// процессов в системе.
    fn drop(&mut self) {
        kill_child(&mut self.child);
        // PID обнуляем только если он всё ещё наш: за время воспроизведения
        // его мог перезаписать новый поток.
        if self.pid.load(Ordering::SeqCst) == self.child.id() {
            self.pid.store(0, Ordering::SeqCst);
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

/// Ресемплировать моно PCM s16 до OUT_RATE и записать в aplay через `sink`.
/// `start_secs` — с какой позиции начать (перемотка). `cancel` — проверка
/// отмены (поколение). Разрыв канала (broken pipe) обрабатывает сам `sink`,
/// перезапуская aplay, поэтому ошибка здесь возникает только при повторном сбое.
fn write_pcm(
    sink: &mut AplaySink,
    acc: &[i16],
    sample_rate: usize,
    start_secs: f64,
    cancel: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    // Число выходных сэмплов зависит от соотношения частот: при апсемплинге
    // (44.1 кГц → 48 кГц) их больше, чем входных. Считаем по формуле, иначе
    // хвост трека обрезался.
    let out_total = acc.len() as u64 * OUT_RATE as u64 / sample_rate as u64;
    let start_out = (start_secs.max(0.0) * OUT_RATE as f64) as u64;
    let mut i = start_out;
    let mut out_buf = Vec::with_capacity(8192);
    while i < out_total {
        let src = i * sample_rate as u64 / OUT_RATE as u64;
        let s = acc[src.min(acc.len() as u64 - 1) as usize];
        out_buf.extend_from_slice(&s.to_le_bytes());
        if out_buf.len() >= 8192 {
            sink.write_all(&out_buf)?;
            out_buf.clear();
        }
        i += 1;
        if cancel() {
            break;
        }
    }
    if !out_buf.is_empty() {
        sink.write_all(&out_buf)?;
    }
    sink.flush()?;
    Ok(())
}

#[cfg(unix)]
fn signal(pid: i32, sig: libc::c_int) {
    unsafe {
        libc::kill(pid, sig);
    }
}
#[cfg(not(unix))]
fn signal(_pid: i32, _sig: libc::c_int) {}

/// Погасить aplay по PID с эскалацией: SIGTERM → пауза → SIGKILL.
///
/// Используется в `stop()`, где есть только PID (без `Child`), поэтому
/// переподхват зомби здесь не сделать — этим занимается `kill_child`.
/// Процесс, которого уже нет, игнорируется (`kill` вернёт ошибку).
fn kill_pid(pid: u32) {
    if pid == 0 {
        return;
    }
    signal(pid as i32, libc::SIGTERM);
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(15));
        if !pid_alive(pid) {
            return;
        }
    }
    signal(pid as i32, libc::SIGKILL);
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

/// Прибрать осиротевшие `aplay`, оставшиеся от предыдущего запуска плагина.
///
/// Когда плагин падал/перезапускался, его aplay-процессы могли пережить
/// родителя и накопиться. `PR_SET_PDEATHSIG` защищает только от штатного
/// завершения, поэтому при старте делаем разовую уборку: завершаем aplay,
/// которые читают тот же raw-поток (наши, по аргументам командной строки),
/// но не чужие процессы (например, aplay самого ядра).
#[cfg(unix)]
pub fn reap_orphan_aplay() {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let me = std::process::id();
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        // Командная строка процесса: /proc/<pid>/cmdline (разделители — NUL).
        let Ok(raw) = std::fs::read(format!("/proc/{}/cmdline", pid)) else {
            continue;
        };
        let cmd = String::from_utf8_lossy(&raw).replace('\0', " ");
        if !cmd.contains("aplay") || !cmd.contains("-t raw") {
            continue;
        }
        // Наш формат: -f S16_LE -r 48000 -c 1. Чужой aplay сюда не попадёт.
        if !(cmd.contains("S16_LE") && cmd.contains("48000")) {
            continue;
        }
        // Родитель не мы — значит процесс осиротел (предыдущий запуск плагина).
        let ppid = std::fs::read_to_string(format!("/proc/{}/stat", pid))
            .ok()
            .and_then(|s| {
                // Формат: pid (comm) state ppid ...; comm может содержать пробелы
                // и скобки, поэтому берём поле после последней ')'.
                let tail = s.rsplit_once(')')?.1.trim();
                tail.split_whitespace().nth(1)?.parse::<u32>().ok()
            });
        if ppid == Some(me) {
            continue;
        }
        eprintln!("vkpymusic: убираю осиротевший aplay (pid {pid})");
        signal(pid as i32, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
pub fn reap_orphan_aplay() {}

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

/// Декодировать прямой mp3 в моно PCM s16. Возвращает (pcm, sample_rate).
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
                mix_into(&f, &mut acc);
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

/// Скачать HLS, демуксуть MPEG-TS и декодировать (mp3 или AAC) в моно PCM.
fn decode_hls(url: &str, playlist: &[u8]) -> Result<(Vec<i16>, usize), String> {
    let (stream_type, audio) = crate::hls::fetch_hls(url, playlist)?;
    if stream_type == crate::hls::STREAM_AAC {
        decode_aac(&audio)
    } else {
        // stream_type 0x03/0x04 — mp3
        decode_mp3(&audio)
    }
}

/// Декодировать ADTS-AAC в моно PCM s16 через symphonia.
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
        pcm.extend(decoded_to_mono(&decoded));
    }

    if pcm.is_empty() {
        return Err("AAC: пустой аудиопоток".into());
    }
    Ok((pcm, sample_rate))
}

/// Свести декодированный кадр AAC в моно PCM s16.
fn decoded_to_mono(buf: &symphonia::core::audio::AudioBufferRef) -> Vec<i16> {
    use symphonia::core::audio::{AudioBufferRef as R, Signal};

    let frames = buf.frames();
    let n_ch = buf.spec().channels.count() as usize;
    let mut out = Vec::with_capacity(frames);
    for f in 0..frames {
        let mut sum = 0.0f64;
        for ch in 0..n_ch {
            let s = match buf {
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
            };
            sum += s;
        }
        let avg = if n_ch > 0 { sum / n_ch as f64 } else { 0.0 };
        out.push((avg.clamp(-1.0, 1.0) * 32767.0) as i16);
    }
    out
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
            url: format!("https://cdn/{id}.m3u8"),
            duration: 10,
            cover: String::new(),
            owner_id: 1,
            audio_id: 1,
            genre: 0,
            liked: false,
        }
    }

    /// Подкачка живёт, пока очередь не опустеет, и переживает смену трека:
    /// `play_at` вызывает `stop()`, который не должен сбрасывать источник.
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
        // Смена трека (внутри play_at вызывается stop) не должна сбрасывать источник.
        p.play_at(track("b"), 0.0);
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
}
