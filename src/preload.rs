//! Кеш сжатого аудио. В одном рабочем потоке последовательно готовим очередь.
//! Никаких запросов к CDN под блокировкой состояния плеера или кеша.
use crate::{
    curl,
    hls::HlsPlaylist,
    loudness::{LoudnessMeter, LoudnessStore, NormMode},
    vk::Track,
};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, BufReader, Read};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
};
use std::time::Duration;

pub(crate) const MAX_AHEAD: usize = 20;
const PREVIEW: f64 = 30.0;
const MIB: usize = 1024 * 1024;
const LIMIT: usize = 20 * MIB;
const RESERVE: usize = 6 * MIB;
const BLOCK: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Key {
    id: String,
    url: String,
}

impl From<&Track> for Key {
    fn from(t: &Track) -> Self {
        Self {
            id: t.id.clone(),
            url: t.url.clone(),
        }
    }
}

impl Key {
    pub fn hls(&self) -> bool {
        self.url.contains("m3u8") || self.url.contains("hls")
    }
}

type Audio = (u8, Arc<[u8]>);

#[derive(Default)]
struct Entry {
    bytes: usize,
    list: Option<Arc<HlsPlaylist>>,
    segments: BTreeMap<usize, Audio>,
    blocks: Vec<Arc<[u8]>>,
    complete: bool,
    preview: bool,
    analyzed: bool,
    analyzed_full: bool,
}

#[derive(Default)]
struct State {
    current: Option<Key>,
    previous: Option<Key>,
    ahead: Vec<(Key, bool)>,
    lru: VecDeque<(Key, Entry)>,
    generation: u32,
    current_hls_start: usize,
    current_hls_done: Option<u32>,
    epoch: u64,
    ready: bool,
    running: bool,
}

fn plan(queue: impl Iterator<Item = Key>, count: usize) -> Vec<(Key, bool)> {
    queue
        .take(count)
        .enumerate()
        .map(|(i, k)| (k, i + 1 < count))
        .collect()
}

fn available() -> usize {
    let Ok(info) = std::fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    let kb = |name| {
        info.lines().find_map(|line| {
            line.strip_prefix(name)?
                .split_whitespace()
                .next()?
                .parse::<usize>()
                .ok()
        })
    };
    kb("MemAvailable:")
        .or_else(|| kb("MemFree:"))
        .unwrap_or(0)
        .saturating_mul(1024)
}

fn segment_count(list: &HlsPlaylist, full: bool) -> usize {
    if full {
        return list.segment_count();
    }
    (0..list.segment_count())
        .take_while(|&i| list.segment_start(i) < PREVIEW)
        .count()
}

impl State {
    fn current_hls_job(&self) -> Option<(Key, u32, usize)> {
        if !self.ready || self.current_hls_done == Some(self.generation) {
            return None;
        }
        let key = self.current.as_ref()?;
        let (_, entry) = self.lru.iter().find(|(k, _)| k == key)?;
        let list = entry.list.as_ref()?;
        let total = list.segment_count();
        let start = self.current_hls_start.min(total);
        (start..total)
            .any(|i| !entry.segments.contains_key(&i))
            .then(|| (key.clone(), self.generation, start))
    }

    fn retain_plan(&mut self) {
        self.lru.retain(|(k, _)| {
            Some(k) == self.current.as_ref()
                || Some(k) == self.previous.as_ref()
                || self.ahead.iter().any(|(t, _)| t == k)
        });
    }

    fn touch(&mut self, key: &Key) -> Option<&mut Entry> {
        let i = self.lru.iter().position(|(k, _)| k == key)?;
        let item = self.lru.remove(i)?;
        self.lru.push_back(item);
        Some(&mut self.lru.back_mut()?.1)
    }

    fn priority(&self, k: &Key) -> usize {
        if self.current.as_ref() == Some(k) {
            return 0;
        }
        self.ahead
            .iter()
            .position(|(t, _)| t == k)
            .map_or(usize::MAX, |i| i + 1)
    }

    fn reserve(&mut self, key: &Key, bytes: usize, free: usize) -> bool {
        if bytes > LIMIT || free < RESERVE + bytes {
            return false;
        }
        let priority = self.priority(key);
        while self.lru.iter().map(|(_, e)| e.bytes).sum::<usize>() + bytes > LIMIT {
            // Порядок LRU среди записей, которые не нужны раньше этой.
            let Some(i) = self
                .lru
                .iter()
                .position(|(k, _)| k != key && self.priority(k) >= priority)
            else {
                return false;
            };
            self.lru.remove(i);
        }
        true
    }
}

pub(crate) struct Cache {
    state: Mutex<State>,
    foreground: AtomicUsize,
    count: AtomicUsize,
    loudness: Arc<LoudnessStore>,
    norm_mode: Arc<AtomicU8>,
}

pub(crate) struct Demand<'a>(&'a Cache);
impl Drop for Demand<'_> {
    fn drop(&mut self) {
        self.0.foreground.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Cache {
    #[cfg(test)]
    pub fn new() -> Arc<Self> {
        Self::with_loudness(
            Arc::new(LoudnessStore::new()),
            Arc::new(AtomicU8::new(NormMode::Off as u8)),
        )
    }

    pub fn with_loudness(loudness: Arc<LoudnessStore>, norm_mode: Arc<AtomicU8>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            foreground: AtomicUsize::new(0),
            count: AtomicUsize::new(1),
            loudness,
            norm_mode,
        })
    }

    fn norm_enabled(&self) -> bool {
        NormMode::from_u8(self.norm_mode.load(Ordering::Relaxed)) != NormMode::Off
    }

    pub fn demand(&self) -> Demand<'_> {
        self.foreground.fetch_add(1, Ordering::SeqCst);
        Demand(self)
    }

    pub fn set_count(&self, count: usize) {
        self.count.store(count.min(MAX_AHEAD), Ordering::SeqCst);
    }

    pub fn activate(&self, track: &Track, generation: u32) {
        let mut s = self.state.lock().unwrap();
        let key = Key::from(track);
        if s.current.as_ref() != Some(&key) {
            s.previous = s.current.replace(key);
        }
        s.generation = generation;
        s.current_hls_start = 0;
        s.current_hls_done = None;
        s.ready = false;
        s.epoch += 1;
    }

    pub fn set_hls_start(&self, generation: u32, start_seg: usize) {
        let mut s = self.state.lock().unwrap();
        if s.generation == generation {
            s.current_hls_start = start_seg;
            s.current_hls_done = None;
        }
    }

    pub fn discard_current(&self, generation: u32) {
        let mut s = self.state.lock().unwrap();
        if s.generation == generation
            && let Some(key) = s.current.clone()
        {
            s.lru.retain(|(k, _)| *k != key);
        }
    }

    pub fn cancel(&self, clear: bool) {
        let mut s = self.state.lock().unwrap();
        s.epoch += 1;
        s.ready = false;
        s.current_hls_start = 0;
        s.current_hls_done = None;
        s.generation = s.generation.wrapping_add(1);
        if clear {
            s.lru.clear();
            s.ahead.clear();
            s.current = None;
            s.previous = None;
        }
    }

    pub fn queue(self: &Arc<Self>, tracks: &VecDeque<Track>) {
        let next = plan(
            tracks.iter().map(Key::from),
            self.count.load(Ordering::SeqCst),
        );
        let mut s = self.state.lock().unwrap();
        if s.ahead != next {
            s.ahead = next;
            s.epoch += 1;
        }
        s.retain_plan();
        self.schedule(&mut s);
    }

    pub fn ready(self: &Arc<Self>, generation: u32) {
        let mut s = self.state.lock().unwrap();
        if generation != s.generation || s.ready {
            return;
        }
        s.ready = true;
        self.schedule(&mut s);
    }

    fn schedule(self: &Arc<Self>, s: &mut State) {
        if s.running || !s.ready || (s.ahead.is_empty() && s.current_hls_job().is_none()) {
            return;
        }
        let cache = Arc::clone(self);
        s.running = std::thread::Builder::new()
            .name("vk-preload".into())
            .stack_size(512 * 1024)
            .spawn(move || cache.work())
            .is_ok();
    }

    fn work(&self) {
        loop {
            let (epoch, current_job, jobs) = {
                let mut s = self.state.lock().unwrap();
                let current_job = s.current_hls_job();
                if !s.ready || (current_job.is_none() && s.ahead.is_empty()) {
                    s.running = false;
                    return;
                }
                (s.epoch, current_job, s.ahead.clone())
            };
            // Сначала докачиваем хвост текущего HLS-трека в сжатый кеш, пока он играет,
            // чтобы оставшаяся часть трека шла целиком из ОЗУ; затем переходим к очереди.
            if let Some((key, generation, start_seg)) = current_job {
                self.fill_current_hls(&key, generation, start_seg);
                continue;
            }
            let stale = || self.state.lock().unwrap().epoch != epoch;
            'jobs: for (key, full) in jobs {
                loop {
                    while !stale() && self.foreground.load(Ordering::SeqCst) != 0 {
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    if stale() || available() < RESERVE + MIB {
                        break 'jobs;
                    }
                    // Запоминаем уступку сети даже при отмене между сегментами.
                    // Повторяем только прерванную задачу, сохраняя готовые блоки.
                    let interrupted = AtomicBool::new(false);
                    let cancel = || {
                        if self.foreground.load(Ordering::SeqCst) != 0 {
                            interrupted.store(true, Ordering::Relaxed);
                        }
                        interrupted.load(Ordering::Relaxed) || stale()
                    };
                    // Ошибка фонового запроса не влияет на воспроизведение.
                    let _ = self.prepare(&key, full, epoch, &cancel);
                    if !interrupted.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
            let mut s = self.state.lock().unwrap();
            if s.epoch == epoch && s.current_hls_job().is_none() {
                s.running = false;
                return;
            }
        }
    }

    fn current_gen_active(&self, generation: u32) -> bool {
        let s = self.state.lock().unwrap();
        s.ready && s.generation == generation
    }

    fn mark_current_hls_done(&self, generation: u32) {
        let mut s = self.state.lock().unwrap();
        if s.generation == generation {
            s.current_hls_done = Some(generation);
        }
    }

    fn fill_current_hls(&self, key: &Key, generation: u32, start_seg: usize) {
        let Some(list) = self.list(key) else {
            self.mark_current_hls_done(generation);
            return;
        };
        let order = current_hls_order(
            start_seg,
            list.segment_count(),
            crate::player::HLS_LOOKAHEAD_SEGMENTS,
        );
        self.fill_current_hls_with(key, generation, &order, |i, cancel| {
            list.prepare_segment(i, cancel)
        });
    }

    fn fill_current_hls_with(
        &self,
        key: &Key,
        generation: u32,
        order: &[usize],
        mut fetch: impl FnMut(usize, &(dyn Fn() -> bool + Sync)) -> Result<(u8, Vec<u8>), String>,
    ) {
        let ticket = Ticket::Playing(generation);
        let mut consecutive_errors = 0u32;
        for &i in order {
            loop {
                while self.current_gen_active(generation)
                    && self.foreground.load(Ordering::SeqCst) != 0
                {
                    std::thread::sleep(Duration::from_millis(80));
                }
                if !self.current_gen_active(generation) {
                    return;
                }
                if self.audio(key, i).is_some() {
                    consecutive_errors = 0;
                    break;
                }
                if available() < RESERVE + MIB {
                    self.mark_current_hls_done(generation);
                    return;
                }
                let interrupted = AtomicBool::new(false);
                let cancel = || {
                    if self.foreground.load(Ordering::SeqCst) != 0 {
                        interrupted.store(true, Ordering::Relaxed);
                    }
                    interrupted.load(Ordering::Relaxed) || !self.current_gen_active(generation)
                };
                match fetch(i, &cancel) {
                    Ok((kind, data)) => {
                        consecutive_errors = 0;
                        if !self.save_audio(key, ticket, i, kind, data) {
                            if self.current_gen_active(generation) {
                                // Упёрлись в лимит кеша (20 МиБ) или резерв ОЗУ.
                                self.mark_current_hls_done(generation);
                            }
                            return;
                        }
                        break;
                    }
                    Err(_) if interrupted.load(Ordering::Relaxed) => continue,
                    Err(_) => {
                        if !self.current_gen_active(generation) {
                            return;
                        }
                        consecutive_errors += 1;
                        if consecutive_errors >= 3 {
                            self.mark_current_hls_done(generation);
                            return;
                        }
                        break;
                    }
                }
            }
        }
        self.mark_current_hls_done(generation);
    }

    fn prepare(
        &self,
        key: &Key,
        full: bool,
        epoch: u64,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), String> {
        if key.hls() || self.list(key).is_some() {
            return self.prepare_hls(key, full, epoch, cancel, None);
        }
        let already_downloaded = self
            .state
            .lock()
            .unwrap()
            .touch(key)
            .is_some_and(|e| e.complete || (!full && e.preview));
        if already_downloaded {
            if self.norm_enabled() {
                self.analyze_mp3_cached(key, full, epoch, cancel);
            }
            return Ok(());
        }
        let mut reader = self.reader(key, Ticket::Ahead(epoch), cancel);
        if reader
            .fill_buf()
            .map_err(|e| e.to_string())?
            .starts_with(b"#EXTM3U")
        {
            let mut text = Vec::new();
            reader
                .take(512 * 1024)
                .read_to_end(&mut text)
                .map_err(|e| e.to_string())?;
            return self.prepare_hls(key, full, epoch, cancel, Some(text));
        }
        if full {
            io::copy(&mut reader, &mut io::sink()).map_err(|e| e.to_string())?;
            if !cancel() && self.norm_enabled() {
                self.analyze_mp3_cached(key, true, epoch, cancel);
            }
        } else {
            // Считаем декодированные кадры, чтобы не угадывать битрейт VBR.
            // Заодно при включённой нормализации замеряем громкость превью без повторного декода.
            let measure = self.norm_enabled() && !self.loudness.has_any(&key.id);
            let mut meter: Option<LoudnessMeter> = None;
            let mut decoder = minimp3::Decoder::new(reader);
            let mut seconds = 0.0;
            let mut reached_eof = false;
            while seconds < PREVIEW && !cancel() {
                match decoder.next_frame() {
                    Ok(frame) => {
                        let rate = frame.sample_rate as usize;
                        seconds += frame.data.len() as f64
                            / frame.channels as f64
                            / rate as f64;
                        if measure && rate > 0 {
                            let m = meter.get_or_insert_with(|| LoudnessMeter::new(rate));
                            m.push_mp3_samples(&frame.data, frame.channels);
                        }
                    }
                    Err(minimp3::Error::Eof) => {
                        reached_eof = true;
                        break;
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
            if !cancel() {
                if let Some(m) = meter {
                    if let Some(rec) = m.measure(reached_eof) {
                        self.loudness.put(&key.id, rec, reached_eof);
                    }
                }
                let mut s = self.state.lock().unwrap();
                if s.epoch == epoch
                    && let Some(e) = s.touch(key)
                {
                    if seconds >= PREVIEW {
                        e.preview = true;
                    }
                    if measure {
                        e.analyzed = true;
                        if reached_eof {
                            e.analyzed_full = true;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn analyze_mp3_cached(
        &self,
        key: &Key,
        full: bool,
        epoch: u64,
        cancel: &(dyn Fn() -> bool + Sync),
    ) {
        if cancel() {
            return;
        }
        let (blocks, is_complete) = {
            let mut s = self.state.lock().unwrap();
            let Some(e) = s.touch(key) else { return };
            let want_full = full && e.complete;
            if (want_full && (e.analyzed_full || self.loudness.has_complete(&key.id)))
                || (!want_full && (e.analyzed || self.loudness.has_any(&key.id)))
            {
                return;
            }
            (e.blocks.clone(), want_full)
        };
        if blocks.is_empty() {
            return;
        }
        let mut decoder = minimp3::Decoder::new(BlocksReader { blocks, idx: 0, pos: 0 });
        let mut meter: Option<LoudnessMeter> = None;
        let mut finished = false;
        while !cancel() {
            match decoder.next_frame() {
                Ok(frame) => {
                    let rate = frame.sample_rate as usize;
                    if rate > 0 {
                        let m = meter.get_or_insert_with(|| LoudnessMeter::new(rate));
                        m.push_mp3_samples(&frame.data, frame.channels);
                    }
                }
                Err(minimp3::Error::Eof) => {
                    finished = true;
                    break;
                }
                Err(_) => break,
            }
        }
        if !finished || cancel() {
            return;
        }
        if let Some(m) = meter
            && let Some(rec) = m.measure(is_complete)
        {
            self.loudness.put(&key.id, rec, is_complete);
        }
        let mut s = self.state.lock().unwrap();
        if s.epoch == epoch
            && let Some(e) = s.touch(key)
        {
            e.analyzed = true;
            if is_complete {
                e.analyzed_full = true;
            }
        }
    }

    fn prepare_hls(
        &self,
        key: &Key,
        full: bool,
        epoch: u64,
        cancel: &(dyn Fn() -> bool + Sync),
        manifest: Option<Vec<u8>>,
    ) -> Result<(), String> {
        let ticket = Ticket::Ahead(epoch);
        let list = if let Some(list) = self.list(key) {
            list
        } else {
            let text = match manifest {
                Some(bytes) => bytes,
                None => curl::media_bytes(&key.url, 512 * 1024, cancel)?,
            };
            let list = Arc::new(HlsPlaylist::prepare(&key.url, &text, cancel)?);
            if !self.save_list(key, ticket, list.clone()) {
                return Ok(());
            }
            list
        };
        let count = segment_count(&list, full);
        for i in 0..count {
            if cancel() {
                break;
            }
            if self.audio(key, i).is_some() {
                continue;
            }
            if available() < RESERVE + MIB {
                break;
            }
            let (kind, data) = list.prepare_segment(i, cancel)?;
            if !self.save_audio(key, ticket, i, kind, data) {
                break;
            }
        }
        if !cancel() && self.norm_enabled() {
            let want_full = full && count == list.segment_count() && count > 0;
            self.analyze_hls_cached(key, count, want_full, epoch, cancel);
        }
        Ok(())
    }

    fn analyze_hls_cached(
        &self,
        key: &Key,
        count: usize,
        want_full: bool,
        epoch: u64,
        cancel: &(dyn Fn() -> bool + Sync),
    ) {
        if count == 0 || cancel() {
            return;
        }
        let skip = {
            let mut s = self.state.lock().unwrap();
            let Some(e) = s.touch(key) else { return };
            (want_full && (e.analyzed_full || self.loudness.has_complete(&key.id)))
                || (!want_full && (e.analyzed || self.loudness.has_any(&key.id)))
        };
        if skip {
            return;
        }
        let mut meter: Option<(usize, LoudnessMeter)> = None;
        let mut measured_all = true;
        for i in 0..count {
            if cancel() {
                return;
            }
            let Some((kind, data)) = self.audio(key, i) else {
                measured_all = false;
                break;
            };
            let Ok((pcm, rate)) = crate::player::decode_audio(kind, &data) else {
                measured_all = false;
                continue;
            };
            if rate == 0 || pcm.is_empty() {
                continue;
            }
            match &mut meter {
                Some((r, m)) if *r == rate => m.push_interleaved(&pcm),
                None => {
                    let mut m = LoudnessMeter::new(rate);
                    m.push_interleaved(&pcm);
                    meter = Some((rate, m));
                }
                _ => {}
            }
        }
        if cancel() {
            return;
        }
        let is_complete = want_full && measured_all;
        if let Some((_, m)) = meter
            && let Some(rec) = m.measure(is_complete)
        {
            self.loudness.put(&key.id, rec, is_complete);
        }
        let mut s = self.state.lock().unwrap();
        if s.epoch == epoch
            && let Some(e) = s.touch(key)
        {
            e.analyzed = true;
            if is_complete {
                e.analyzed_full = true;
            }
        }
    }

    pub fn list(&self, key: &Key) -> Option<Arc<HlsPlaylist>> {
        self.state.lock().unwrap().touch(key)?.list.clone()
    }

    pub fn audio(&self, key: &Key, index: usize) -> Option<Audio> {
        self.state
            .lock()
            .unwrap()
            .touch(key)?
            .segments
            .get(&index)
            .cloned()
    }

    fn save(
        &self,
        key: &Key,
        ticket: Ticket,
        bytes: usize,
        add: impl FnOnce(&mut Entry) -> bool,
    ) -> bool {
        let free = available();
        let mut s = self.state.lock().unwrap();
        if !ticket.valid(&s) || !s.reserve(key, bytes, free) {
            return false;
        }
        if s.touch(key).is_none() {
            s.lru.push_back((key.clone(), Entry::default()));
        }
        let e = &mut s.lru.back_mut().unwrap().1;
        if add(e) {
            e.bytes += bytes;
        }
        true
    }

    pub fn save_list(&self, key: &Key, ticket: Ticket, list: Arc<HlsPlaylist>) -> bool {
        self.save(key, ticket, list.size(), |e| {
            if e.list.is_some() {
                return false;
            }
            e.blocks.clear();
            e.bytes = 0;
            e.complete = false;
            e.analyzed = false;
            e.analyzed_full = false;
            e.list = Some(list);
            true
        })
    }

    pub fn save_audio(
        &self,
        key: &Key,
        ticket: Ticket,
        index: usize,
        kind: u8,
        data: Vec<u8>,
    ) -> bool {
        self.save(key, ticket, data.len(), |e| {
            if let Some((_, old)) = e.segments.insert(index, (kind, data.into())) {
                e.bytes -= old.len();
            }
            true
        })
    }
    pub fn reader<'a>(
        &'a self,
        key: &'a Key,
        ticket: Ticket,
        cancel: &'a (dyn Fn() -> bool + Sync),
    ) -> Mp3<'a> {
        Mp3 {
            cache: self,
            key,
            ticket,
            cancel,
            stream: None,
            index: 0,
            skip: 0,
            block: Arc::from([]),
            pos: 0,
            eof: false,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Ticket {
    Ahead(u64),
    Playing(u32),
}

impl Ticket {
    fn valid(self, s: &State) -> bool {
        match self {
            Self::Ahead(epoch) => s.epoch == epoch,
            Self::Playing(generation) => s.generation == generation,
        }
    }
}

/// Чтение уже скачанных MP3-блоков из ОЗУ без удержания блокировки кеша.
struct BlocksReader {
    blocks: Vec<Arc<[u8]>>,
    idx: usize,
    pos: usize,
}

impl Read for BlocksReader {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        while self.idx < self.blocks.len() {
            let cur = &self.blocks[self.idx];
            if self.pos < cur.len() {
                let n = (&cur[self.pos..]).read(dst)?;
                self.pos += n;
                return Ok(n);
            }
            self.idx += 1;
            self.pos = 0;
        }
        Ok(0)
    }
}

/// MP3 всегда читается одним декодером. Если в кеше лежит начало файла,
/// продолжаем с точного смещения в байтах, включая прочитанные наперёд кадры.
pub(crate) struct Mp3<'a> {
    cache: &'a Cache,
    key: &'a Key,
    ticket: Ticket,
    cancel: &'a (dyn Fn() -> bool + Sync),
    stream: Option<BufReader<curl::Media<'a>>>,
    index: usize,
    skip: usize,
    block: Arc<[u8]>,
    pos: usize,
    eof: bool,
}

impl<'a> Mp3<'a> {
    /// Вернуть очередной блок сжатых данных MP3 без копирования (пустой срез — EOF).
    pub(crate) fn next_chunk(&mut self) -> io::Result<Arc<[u8]>> {
        if self.pos < self.block.len() {
            let chunk = if self.pos == 0 {
                Arc::clone(&self.block)
            } else {
                Arc::from(&self.block[self.pos..])
            };
            self.pos = self.block.len();
            return Ok(chunk);
        }
        if self.eof {
            return Ok(Arc::from([]));
        }
        self.next()?;
        let chunk = Arc::clone(&self.block);
        self.pos = self.block.len();
        Ok(chunk)
    }

    fn next(&mut self) -> io::Result<()> {
        if (self.cancel)() {
            return Err(io::Error::other("отменено"));
        }
        self.pos = 0;
        self.block = Arc::from([]);
        if self.stream.is_none() {
            let mut s = self.cache.state.lock().unwrap();
            if let Some(e) = s.touch(self.key) {
                if let Some(block) = e.blocks.get(self.index) {
                    self.block = Arc::clone(block);
                    self.index += 1;
                    self.skip += self.block.len();
                    if self.index == e.blocks.len() {
                        if e.complete {
                            self.eof = true;
                        } else if matches!(self.ticket, Ticket::Playing(_)) {
                            // Открываем продолжение, пока звучит последний готовый блок.
                            drop(s);
                            self.stream = Some(BufReader::new(curl::Media::open(
                                &self.key.url,
                                self.skip,
                                self.cancel,
                            )?));
                        }
                    }
                    return Ok(());
                }
            }
        }
        let _demand = matches!(self.ticket, Ticket::Playing(_)).then(|| self.cache.demand());
        if self.stream.is_none() {
            self.stream = Some(BufReader::new(curl::Media::open(
                &self.key.url,
                self.skip,
                self.cancel,
            )?));
        }
        if self.skip != 0 {
            if skip_headers(self.stream.as_mut().unwrap(), self.skip).is_err() {
                // Некоторые CDN отвергают Range. Повторяем обычный GET и
                // пропускаем уже воспроизведённую часть без второго декодера.
                self.stream.take();
                let mut stream = BufReader::new(curl::Media::open(&self.key.url, 0, self.cancel)?);
                skip_prefix(&mut stream, self.skip)?;
                self.stream = Some(stream);
            }
            self.skip = 0;
        }
        let stream = self.stream.as_mut().unwrap();
        let mut block = Vec::with_capacity(BLOCK);
        stream.take(BLOCK as u64).read_to_end(&mut block)?;
        self.eof = block.len() < BLOCK;
        self.block = block.into();
        let saved = self
            .cache
            .save(self.key, self.ticket, self.block.len(), |e| {
                if e.blocks.len() != self.index || e.list.is_some() {
                    return false;
                }
                if !self.block.is_empty() {
                    e.blocks.push(Arc::clone(&self.block));
                }
                e.complete = self.eof;
                true
            });
        if !saved && matches!(self.ticket, Ticket::Ahead(_)) {
            return Err(io::Error::other("лимит кеша"));
        }
        self.index += 1;
        Ok(())
    }
}

impl BufRead for Mp3<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.block.len() && !self.eof {
            self.next()?;
        }
        Ok(&self.block[self.pos..])
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
    }
}

impl Read for Mp3<'_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(dst)?;
        self.consume(n);
        Ok(n)
    }
}

/// Порядок фоновой докачки сегментов текущего HLS-трека: сначала сегменты после
/// стартового окна `vk-hls` (чтобы не конкурировать с ним на старте), затем
/// проверяем само стартовое окно на случай пропусков.
fn current_hls_order(start: usize, total: usize, skip_ahead: usize) -> Vec<usize> {
    let start = start.min(total);
    let after = start.saturating_add(skip_ahead).min(total);
    (after..total).chain(start..after).collect()
}

fn skip_prefix(input: &mut impl Read, offset: usize) -> io::Result<()> {
    if io::copy(&mut input.take(offset as u64), &mut io::sink())? != offset as u64 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// curl --include возвращает заголовки всех перенаправлений. Сервер без Range
/// отдаёт 200 и весь файл: пропускаем уже воспроизведённые байты ровно один раз.
fn skip_headers(input: &mut impl BufRead, offset: usize) -> io::Result<()> {
    let bad = || io::Error::other("некорректный ответ CDN на Range");
    for _ in 0..12 {
        let mut lines = input.take(65536);
        let mut line = Vec::new();
        lines.read_until(b'\n', &mut line)?;
        let status = String::from_utf8_lossy(&line)
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u16>().ok())
            .ok_or_else(bad)?;
        let mut start = None;
        loop {
            line.clear();
            if lines.read_until(b'\n', &mut line)? == 0 {
                return Err(bad());
            }
            let raw = String::from_utf8_lossy(&line);
            if raw.trim().is_empty() {
                break;
            }
            if let Some((name, value)) = raw.split_once(':')
                && name.eq_ignore_ascii_case("content-range")
            {
                start = value
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.split_once('-'))
                    .and_then(|(a, _)| a.parse::<usize>().ok());
            }
        }
        match status {
            100..=199 | 300..=399 => continue,
            206 if start == Some(offset) => return Ok(()),
            200 => return skip_prefix(input, offset),
            _ => return Err(bad()),
        }
    }
    Err(bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            url: format!("https://cdn.invalid/{id}.mp3"),
            title: id.into(),
            artist: String::new(),
            album: String::new(),
            cover: String::new(),
            ring_cover: String::new(),
            owner_id: 0,
            audio_id: 0,
            genre: 0,
            duration: 60,
            liked: false,
        }
    }

    #[test]
    fn only_last_requested_slot_is_a_preview() {
        let queue = ["a", "b", "c"].map(track);
        let jobs = |n| {
            plan(queue.iter().map(Key::from), n)
                .into_iter()
                .map(|(k, f)| (k.id, f))
                .collect::<Vec<_>>()
        };
        assert_eq!(jobs(0), vec![]);
        assert_eq!(jobs(1), vec![("a".into(), false)]);
        assert_eq!(jobs(2), vec![("a".into(), true), ("b".into(), false)]);
        assert_eq!(
            jobs(3),
            vec![("a".into(), true), ("b".into(), true), ("c".into(), false)]
        );
        assert!(jobs(4).iter().all(|(_, full)| *full));
    }

    #[test]
    fn preview_includes_whole_segment_crossing_30_seconds() {
        for (duration, count) in [(15, 2), (14, 3), (7, 4)] {
            let text = format!(
                "#EXTM3U\n{}",
                format!("#EXTINF:{duration},\na.ts\n").repeat(4)
            );
            let list =
                crate::hls::parse_hls("https://cdn.invalid/test.m3u8", text.as_bytes()).unwrap();
            assert_eq!(segment_count(&list, false), count);
            assert_eq!(segment_count(&list, true), 4);
        }
    }

    #[test]
    fn resume_checks_range_and_handles_redirect_and_full_body() {
        let mut partial = &b"HTTP/1.1 302 Found\r\nLocation: /x\r\n\r\nHTTP/2 206\r\ncontent-range: bytes 3-5/6\r\n\r\ndef"[..];
        skip_headers(&mut partial, 3).unwrap();
        assert_eq!(partial, b"def");
        let mut full = &b"HTTP/2 200\r\n\r\nabcdef"[..];
        skip_headers(&mut full, 3).unwrap();
        assert_eq!(full, b"def");
        assert!(
            skip_headers(
                &mut &b"HTTP/2 206\r\nContent-Range: bytes 2-5/6\r\n\r\ncdef"[..],
                3
            )
            .is_err()
        );
        assert!(skip_headers(&mut &b"HTTP/2 200\r\n\r\nab"[..], 3).is_err());
    }

    #[test]
    fn current_and_one_previous_survive_but_stale_writes_do_not() {
        let cache = Cache::new();
        let [a, b, c] = ["a", "b", "c"].map(track);
        cache.activate(&a, 1);
        cache.queue(&VecDeque::from([b.clone(), c.clone()]));
        let epoch = cache.state.lock().unwrap().epoch;
        assert!(cache.save_audio(&Key::from(&a), Ticket::Playing(1), 0, 3, vec![1]));
        assert!(cache.save_audio(&Key::from(&b), Ticket::Ahead(epoch), 0, 3, vec![2]));
        cache.activate(&b, 2);
        cache.queue(&VecDeque::from([c.clone()]));
        assert!(!cache.save_audio(&Key::from(&a), Ticket::Playing(1), 0, 3, vec![3]));
        assert_eq!(&*cache.audio(&Key::from(&a), 0).unwrap().1, &[1]);
        cache.activate(&c, 3);
        cache.queue(&VecDeque::new());
        assert!(cache.audio(&Key::from(&a), 0).is_none());
        assert!(cache.audio(&Key::from(&b), 0).is_some());
        cache.cancel(true);
        assert!(cache.audio(&Key::from(&b), 0).is_none());
    }

    #[test]
    fn reordering_and_disabling_cancel_stale_work() {
        let cache = Cache::new();
        let [a, b, c] = ["a", "b", "c"].map(track);
        cache.activate(&a, 1);
        cache.queue(&VecDeque::from([b.clone(), c.clone()]));
        let epoch = cache.state.lock().unwrap().epoch;
        let queue = VecDeque::from([c.clone(), b.clone()]);
        cache.queue(&queue);
        assert!(!cache.save_audio(&Key::from(&b), Ticket::Ahead(epoch), 0, 3, vec![1]));
        let epoch = cache.state.lock().unwrap().epoch;
        assert!(cache.save_audio(&Key::from(&c), Ticket::Ahead(epoch), 0, 3, vec![1]));
        cache.set_count(0);
        cache.queue(&queue);
        assert!(cache.audio(&Key::from(&c), 0).is_none());
        assert!(!cache.save_audio(&Key::from(&c), Ticket::Ahead(epoch), 0, 3, vec![1]));
        cache.ready(1);
        assert!(!cache.state.lock().unwrap().running);
    }

    #[test]
    fn memory_pressure_protects_playing_and_nearer_tracks() {
        let [a, b, c] = ["a", "b", "c"].map(|id| Key::from(&track(id)));
        let mut s = State {
            current: Some(a.clone()),
            ahead: vec![(b.clone(), true), (c.clone(), false)],
            ..Default::default()
        };
        for key in [&a, &b, &c] {
            s.lru.push_back((
                key.clone(),
                Entry {
                    bytes: 6 * MIB,
                    ..Default::default()
                },
            ));
        }
        assert!(!s.reserve(&c, 3 * MIB, 100 * MIB));
        assert!(!s.reserve(&b, 3 * MIB, RESERVE));
        assert!(s.reserve(&b, 3 * MIB, 100 * MIB));
        assert!(s.touch(&c).is_none());
        assert!(s.touch(&a).is_some());
        assert!(s.touch(&b).is_some());
    }

    #[test]
    fn complete_mp3_plays_from_cache_without_curl() {
        let cache = Cache::new();
        let key = Key::from(&track("a"));
        let entry = Entry {
            blocks: vec![Arc::from(&b"abc"[..]), Arc::from(&b"def"[..])],
            complete: true,
            ..Entry::default()
        };
        cache
            .state
            .lock()
            .unwrap()
            .lru
            .push_back((key.clone(), entry));
        let mut out = vec![];
        cache
            .reader(&key, Ticket::Playing(0), &|| false)
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, b"abcdef");
    }

    #[test]
    fn current_hls_order_starts_after_lookahead_and_sweeps_start_window() {
        assert_eq!(current_hls_order(0, 7, 4), vec![4, 5, 6, 0, 1, 2, 3]);
        assert_eq!(current_hls_order(3, 8, 4), vec![7, 3, 4, 5, 6]);
        assert_eq!(current_hls_order(0, 2, 4), vec![0, 1]);
        assert_eq!(current_hls_order(5, 5, 4), Vec::<usize>::new());
    }

    #[test]
    fn current_hls_downloads_remaining_segments_in_background_even_with_empty_queue() {
        let cache = Cache::new();
        let t = Track {
            url: "https://cdn.invalid/song.m3u8".into(),
            ..track("song")
        };
        let key = Key::from(&t);
        let pl = Arc::new(
            crate::hls::parse_hls(
                &t.url,
                b"#EXTM3U\n#EXTINF:5,\ns0.ts\n#EXTINF:5,\ns1.ts\n#EXTINF:5,\ns2.ts\n#EXTINF:5,\ns3.ts\n#EXTINF:5,\ns4.ts\n#EXTINF:5,\ns5.ts\n",
            )
            .unwrap(),
        );
        cache.activate(&t, 7);
        cache.set_count(0);
        assert!(cache.save_list(&key, Ticket::Playing(7), pl));
        cache.set_hls_start(7, 1);
        // Сегмент 1 уже скачал vk-hls для старта.
        assert!(cache.save_audio(&key, Ticket::Playing(7), 1, 3, vec![10]));
        // До ready() фоновая работа не планируется.
        assert!(cache.state.lock().unwrap().current_hls_job().is_none());
        cache.state.lock().unwrap().ready = true;
        assert_eq!(
            cache.state.lock().unwrap().current_hls_job(),
            Some((key.clone(), 7, 1))
        );

        let order = current_hls_order(1, 6, 4);
        let mut fetched = Vec::new();
        cache.fill_current_hls_with(&key, 7, &order, |seg, _| {
            fetched.push(seg);
            Ok((3, vec![seg as u8]))
        });
        // Сегмент 1 уже был в кеше, сегмент 0 до start_seg не трогали;
        // сначала скачался сегмент 5 (после окна 1..5), затем 2, 3, 4.
        assert_eq!(fetched, vec![5, 2, 3, 4]);
        assert!(cache.audio(&key, 0).is_none());
        for seg in 1..6 {
            assert!(cache.audio(&key, seg).is_some());
        }
        assert!(cache.state.lock().unwrap().current_hls_job().is_none());
    }

    #[test]
    fn current_hls_background_fill_stops_on_generation_change_and_cache_limit() {
        let cache = Cache::new();
        let t = Track {
            url: "https://cdn.invalid/long.m3u8".into(),
            ..track("long")
        };
        let key = Key::from(&t);
        let pl = Arc::new(
            crate::hls::parse_hls(
                &t.url,
                b"#EXTM3U\n#EXTINF:5,\ns0.ts\n#EXTINF:5,\ns1.ts\n#EXTINF:5,\ns2.ts\n",
            )
            .unwrap(),
        );
        cache.activate(&t, 1);
        assert!(cache.save_list(&key, Ticket::Playing(1), pl));
        cache.state.lock().unwrap().ready = true;

        // Прерывание при смене поколения (пауза/стоп/переключение трека).
        let mut fetched = Vec::new();
        cache.fill_current_hls_with(&key, 1, &[0, 1, 2], |seg, _| {
            fetched.push(seg);
            if seg == 0 {
                cache.cancel(false);
            }
            Ok((3, vec![seg as u8]))
        });
        assert_eq!(fetched, vec![0]);
        assert!(cache.audio(&key, 1).is_none());

        // Остановка без повторов, когда кеш упирается в лимит LIMIT.
        let generation = cache.state.lock().unwrap().generation;
        cache.state.lock().unwrap().ready = true;
        let mut attempts = 0;
        cache.fill_current_hls_with(&key, generation, &[0, 1, 2], |_, _| {
            attempts += 1;
            Ok((3, vec![0u8; LIMIT + 1]))
        });
        assert_eq!(attempts, 1);
        assert!(cache.state.lock().unwrap().current_hls_job().is_none());
    }
}
