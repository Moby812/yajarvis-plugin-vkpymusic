//! Выравнивание громкости между треками по стандарту EBU R128 / ITU-R BS.1770-4.
//!
//! Без внешних зависимостей:
//! - двухступенчатый K-weighted фильтр (точные билинейные коэффициенты для любой частоты);
//! - блочное интегрирование 400 мс (шаг 100 мс) с абсолютным (−70 LUFS) и относительным (−10 LU)
//!   порогами через фиксированную гистограмму 0,1 дБ (O(1) памяти на трек любой длины);
//! - дисковый LRU-кеш `vk_loudness.json` (до 1000 треков) для мгновенного точного ReplayGain;
//! - стерео-связанный мягкий пиковый лимитер, прозрачный при `gain <= 1.0` и защищающий от
//!   клиппинга при подъёме тихих записей.

use std::collections::VecDeque;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Целевые уровни громкости (LUFS).
pub(crate) const TARGET_STANDARD_LUFS: f32 = -14.0;
pub(crate) const TARGET_LOUD_LUFS: f32 = -11.0;

/// Границы усиления/ослабления (дБ).
const MIN_GAIN_DB: f32 = -18.0;
const MAX_GAIN_DB: f32 = 12.0;
/// Максимальный подъём на холодном старте до набора уверенной статистики (<= 2 с).
const COLD_START_MAX_BOOST_DB: f32 = 3.0;
/// Время (сек активного звука), к которому снимается ограничение холодного старта.
const CONFIDENCE_FULL_SECS: f32 = 15.0;
/// Допустимый кратковременный запас по пику в мягкий лимитер (~+4,5 дБ).
const PEAK_LIMITER_HEADROOM: f32 = 1.68;

/// Потолок стерео-связанного lookahead-лимитера (−0,18 dBFS; всё ниже не трогается).
const LIMITER_CEILING: f32 = 0.98;
/// Полуокно двойного сглаживания (2×121 − 2 = 240 кадров = ровно 5,0 мс при 48 кГц).
/// Даёт гладкую S-образную атаку без скачка на 1 сэмпл и гарантированный 0% перегруз.
const LIMITER_STAGE_LEN: usize = 121;
const LIMITER_WINDOW: usize = 2 * LIMITER_STAGE_LEN - 1; // 241
const LIMITER_DELAY: usize = 2 * LIMITER_STAGE_LEN - 2; // 240 (5.0 мс при 48 кГц)
/// Плавное восстановление лимитера (~60 мс при 48 кГц).
const LIMITER_RELEASE_48K: f64 = 1.0 / (0.060 * 48000.0);

/// Скорость плавного изменения усиления нормализации на сэмпл при 48 кГц.
/// Вниз — ~6 дБ/с (быстро приглушаем внезапный припев), вверх — ~2 дБ/с (незаметно на слух),
/// при смене режима пользователем — ~18 дБ/с (мгновенный отклик настройки).
const SLEW_DOWN_PER_SAMPLE: f32 = 0.9999856; // 10^(-6 / (20 * 48000))
const SLEW_UP_PER_SAMPLE: f32 = 1.0000048; // 10^(+2 / (20 * 48000))
const SLEW_FAST_DOWN_PER_SAMPLE: f32 = 0.9999568; // 10^(-18 / (20 * 48000))
const SLEW_FAST_UP_PER_SAMPLE: f32 = 1.0000432; // 10^(+18 / (20 * 48000))

/// Параметры гистограммы EBU R128: [−70.0 .. +10.0] LUFS с шагом 0,1 дБ.
const HIST_MIN_LUFS: f64 = -70.0;
const HIST_BINS: usize = 800;
/// Абсолютный порог −70 LUFS в единицах средней квадратичной энергии: 10^((-70 + 0.691) / 10).
const ABS_GATE_ENERGY: f64 = 1.172465304825158e-7;

/// Максимум записей в кеше громкости и лимит размера файла на диске.
const MAX_CACHE_ENTRIES: usize = 1000;
const MAX_CACHE_FILE_BYTES: u64 = 128 * 1024;
/// Минимум активного звука для сохранения частичной оценки в память / на диск.
const MIN_MEMORY_SECS: f32 = 2.0;
const MIN_DISK_PARTIAL_SECS: f32 = 20.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum NormMode {
    #[default]
    Off = 0,
    /// Стандарт YouTube Music / Spotify / Яндекс Музыки (−14 LUFS).
    Standard = 1,
    /// Погромче (−11 LUFS) — ближе к необработанному VK, но без резких перепадов.
    Loud = 2,
}

impl NormMode {
    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Standard,
            2 => Self::Loud,
            _ => Self::Off,
        }
    }

    pub(crate) fn from_setting(raw: Option<&str>) -> Self {
        let Some(s) = raw else { return Self::Off };
        let lower = s.trim().to_lowercase().replace('−', "-");
        if lower.contains("-14") || lower.contains("стандарт") || lower == "standard" {
            Self::Standard
        } else if lower.contains("-11") || lower.contains("погромче") || lower == "loud" {
            Self::Loud
        } else {
            Self::Off
        }
    }

    pub(crate) fn target_lufs(self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Standard => Some(TARGET_STANDARD_LUFS),
            Self::Loud => Some(TARGET_LOUD_LUFS),
        }
    }
}

/// Измеренные параметры громкости трека.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LoudnessRecord {
    /// Интегральная громкость по EBU R128 (LUFS).
    pub(crate) lufs: f32,
    /// Пиковая амплитуда выборки в [0.0 ..= 1.0].
    pub(crate) peak: f32,
    /// Измерен весь трек целиком (ReplayGain без подстройки по ходу).
    pub(crate) complete: bool,
    /// Сколько секунд активного звука вошло в оценку (в памяти, не сериализуется).
    pub(crate) active_secs: f32,
}

impl LoudnessRecord {
    fn valid(&self) -> bool {
        self.lufs.is_finite()
            && (-65.0..=5.0).contains(&self.lufs)
            && self.peak.is_finite()
            && (0.0001..=1.0).contains(&self.peak)
    }

    fn quantized_eq(&self, other: &Self) -> bool {
        (self.lufs * 10.0).round() as i32 == (other.lufs * 10.0).round() as i32
            && (self.peak * 1000.0).round() as i32 == (other.peak * 1000.0).round() as i32
            && self.complete == other.complete
    }
}

/// Коэффициенты цифрового biquad-фильтра Direct Form II Transposed.
#[derive(Clone, Copy, Debug)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

#[derive(Clone, Copy, Debug, Default)]
struct BiquadState {
    z1: f64,
    z2: f64,
}

impl BiquadState {
    #[inline]
    fn process(&mut self, x: f64, c: &BiquadCoeffs) -> f64 {
        let y = c.b0 * x + self.z1;
        self.z1 = c.b1 * x - c.a1 * y + self.z2;
        self.z2 = c.b2 * x - c.a2 * y;
        y
    }
}

/// Коэффициенты K-weighting ITU-R BS.1770-4 для произвольной частоты дискретизации.
/// При `sample_rate == 48000` совпадают с табличными значениями стандарта до 10+ знаков.
fn k_weighting_coeffs(sample_rate: usize) -> (BiquadCoeffs, BiquadCoeffs) {
    let fs = (sample_rate.max(8000)) as f64;

    // Ступень 1: акустический pre-filter (высокочастотная полка ~+4 дБ выше 1682 Гц).
    let f0 = 1681.974450955533_f64;
    let g = 3.999843853973347_f64;
    let q = 0.7071752369554196_f64;
    let k = (PI * f0 / fs).tan();
    let vh = 10.0_f64.powf(g / 20.0);
    let vb = vh.powf(0.4996667741545416);
    let a0 = 1.0 + k / q + k * k;
    let stage1 = BiquadCoeffs {
        b0: (vh + vb * k / q + k * k) / a0,
        b1: 2.0 * (k * k - vh) / a0,
        b2: (vh - vb * k / q + k * k) / a0,
        a1: 2.0 * (k * k - 1.0) / a0,
        a2: (1.0 - k / q + k * k) / a0,
    };

    // Ступень 2: RLB high-pass (~38 Гц). В BS.1770-4 числитель [1, -2, 1] не делится на a0.
    let f0 = 38.13547087602444_f64;
    let q = 0.5003270373238773_f64;
    let k = (PI * f0 / fs).tan();
    let a0 = 1.0 + k / q + k * k;
    let stage2 = BiquadCoeffs {
        b0: 1.0,
        b1: -2.0,
        b2: 1.0,
        a1: 2.0 * (k * k - 1.0) / a0,
        a2: (1.0 - k / q + k * k) / a0,
    };

    (stage1, stage2)
}

/// Измеритель интегральной громкости EBU R128 (стерео) и пиковой амплитуды.
pub(crate) struct LoudnessMeter {
    sample_rate: usize,
    hop_frames: usize,
    c1: BiquadCoeffs,
    c2: BiquadCoeffs,
    s1_l: BiquadState,
    s1_r: BiquadState,
    s2_l: BiquadState,
    s2_r: BiquadState,
    cur_energy: f64,
    cur_frames: usize,
    sub_energy: [f64; 4],
    sub_frames: [usize; 4],
    ring_idx: usize,
    hops_filled: usize,
    bins: Vec<(u32, f64)>,
    total_blocks: u64,
    total_energy: f64,
    peak: f32,
}

impl LoudnessMeter {
    pub(crate) fn new(sample_rate: usize) -> Self {
        let rate = sample_rate.max(8000);
        let (c1, c2) = k_weighting_coeffs(rate);
        Self {
            sample_rate: rate,
            hop_frames: (rate / 10).max(1),
            c1,
            c2,
            s1_l: BiquadState::default(),
            s1_r: BiquadState::default(),
            s2_l: BiquadState::default(),
            s2_r: BiquadState::default(),
            cur_energy: 0.0,
            cur_frames: 0,
            sub_energy: [0.0; 4],
            sub_frames: [0; 4],
            ring_idx: 0,
            hops_filled: 0,
            bins: vec![(0, 0.0); HIST_BINS],
            total_blocks: 0,
            total_energy: 0.0,
            peak: 0.0,
        }
    }

    /// Подать один стерео-кадр PCM16. Возвращает `true`, если завершился очередной 100 мс блок.
    #[inline]
    pub(crate) fn push_frame(&mut self, l: i16, r: i16) -> bool {
        const INV_SCALE: f64 = 1.0 / 32768.0;
        let xl = l as f64 * INV_SCALE;
        let xr = r as f64 * INV_SCALE;
        let p = (xl.abs().max(xr.abs()) as f32).min(1.0);
        if p > self.peak {
            self.peak = p;
        }
        let yl = self.s2_l.process(self.s1_l.process(xl, &self.c1), &self.c2);
        let yr = self.s2_r.process(self.s1_r.process(xr, &self.c1), &self.c2);
        self.cur_energy += yl * yl + yr * yr;
        self.cur_frames += 1;
        if self.cur_frames >= self.hop_frames {
            self.commit_hop();
            return true;
        }
        false
    }

    /// Подать чередующийся буфер стерео PCM16 `[L0, R0, L1, R1, ...]`.
    pub(crate) fn push_interleaved(&mut self, stereo_pcm: &[i16]) {
        for pair in stereo_pcm.chunks_exact(2) {
            self.push_frame(pair[0], pair[1]);
        }
    }

    /// Подать кадр `minimp3` (моно или стерео).
    pub(crate) fn push_mp3_samples(&mut self, data: &[i16], channels: usize) {
        if channels == 1 {
            for &s in data {
                self.push_frame(s, s);
            }
        } else if channels >= 2 {
            for frame in data.chunks_exact(channels) {
                self.push_frame(frame[0], frame[1]);
            }
        }
    }

    fn commit_hop(&mut self) {
        self.sub_energy[self.ring_idx] = self.cur_energy;
        self.sub_frames[self.ring_idx] = self.cur_frames;
        self.cur_energy = 0.0;
        self.cur_frames = 0;
        self.ring_idx = (self.ring_idx + 1) & 3;
        if self.hops_filled < 4 {
            self.hops_filled += 1;
        }
        if self.hops_filled == 4 {
            let frames: usize = self.sub_frames.iter().sum();
            if frames > 0 {
                let energy: f64 = self.sub_energy.iter().sum();
                let mean_sq = energy / frames as f64;
                self.record_block(mean_sq);
            }
        }
    }

    fn record_block(&mut self, mean_sq: f64) {
        if mean_sq <= ABS_GATE_ENERGY || !mean_sq.is_finite() {
            return;
        }
        let lufs = -0.691 + 10.0 * mean_sq.log10();
        let idx = (((lufs - HIST_MIN_LUFS) * 10.0).floor() as isize)
            .clamp(0, (HIST_BINS - 1) as isize) as usize;
        self.bins[idx].0 = self.bins[idx].0.saturating_add(1);
        self.bins[idx].1 += mean_sq;
        self.total_blocks += 1;
        self.total_energy += mean_sq;
    }

    pub(crate) fn active_secs(&self) -> f32 {
        if self.total_blocks == 0 {
            0.0
        } else {
            0.3 + self.total_blocks as f32 * 0.1
        }
    }

    /// Текущая интегральная громкость EBU R128 (с двумя порогами) и пик.
    pub(crate) fn measure(&self, complete: bool) -> Option<LoudnessRecord> {
        let lufs = if self.total_blocks > 0 {
            let mean_abs = self.total_energy / self.total_blocks as f64;
            let rel_gate_energy = mean_abs * 0.1; // −10 LU в линейной мощности
            let mut rel_count = 0u64;
            let mut rel_energy = 0.0f64;
            for &(count, sum) in &self.bins {
                if count > 0 && (sum / count as f64) > rel_gate_energy {
                    rel_count += count as u64;
                    rel_energy += sum;
                }
            }
            let mean = if rel_count > 0 {
                rel_energy / rel_count as f64
            } else {
                mean_abs
            };
            (-0.691 + 10.0 * mean.log10()) as f32
        } else {
            // Короткий фрагмент (< 400 мс, но >= 50 мс): разовая оценка без полного 400 мс окна.
            let frames = self.cur_frames + self.sub_frames[..self.hops_filled].iter().sum::<usize>();
            if frames < self.sample_rate / 20 {
                return None;
            }
            let energy = self.cur_energy + self.sub_energy[..self.hops_filled].iter().sum::<f64>();
            let mean_sq = energy / frames as f64;
            if mean_sq <= ABS_GATE_ENERGY {
                return None;
            }
            (-0.691 + 10.0 * mean_sq.log10()) as f32
        };

        let rec = LoudnessRecord {
            lufs,
            peak: self.peak,
            complete,
            active_secs: if self.total_blocks > 0 {
                self.active_secs()
            } else {
                let frames =
                    self.cur_frames + self.sub_frames[..self.hops_filled].iter().sum::<usize>();
                frames as f32 / self.sample_rate as f32
            },
        };
        rec.valid().then_some(rec)
    }
}

/// Быстрый разовый замер готового буфера стерео PCM16.
pub(crate) fn measure_pcm(stereo_pcm: &[i16], sample_rate: usize, complete: bool) -> Option<LoudnessRecord> {
    if stereo_pcm.len() < 2 || sample_rate == 0 {
        return None;
    }
    let mut meter = LoudnessMeter::new(sample_rate);
    meter.push_interleaved(stereo_pcm);
    meter.measure(complete)
}

/// Вычислить линейный коэффициент усиления для записи громкости и режима.
pub(crate) fn compute_gain(rec: LoudnessRecord, mode: NormMode) -> f32 {
    let Some(target) = mode.target_lufs() else {
        return 1.0;
    };
    if !rec.valid() {
        return 1.0;
    }
    let max_boost = if rec.complete || rec.active_secs >= CONFIDENCE_FULL_SECS {
        MAX_GAIN_DB
    } else if rec.active_secs <= 2.0 {
        COLD_START_MAX_BOOST_DB
    } else {
        let t = (rec.active_secs - 2.0) / (CONFIDENCE_FULL_SECS - 2.0);
        COLD_START_MAX_BOOST_DB + t * (MAX_GAIN_DB - COLD_START_MAX_BOOST_DB)
    };
    let gain_db = (target - rec.lufs).clamp(MIN_GAIN_DB, max_boost);
    let mut gain = 10.0_f32.powf(gain_db / 20.0);
    if rec.peak > 0.001 {
        let peak_cap = (PEAK_LIMITER_HEADROOM / rec.peak).max(0.05);
        gain = gain.min(peak_cap);
    }
    gain
}

/// Потокобезопасный LRU-кеш громкости треков с опциональным сохранением в `vk_loudness.json`.
pub(crate) struct LoudnessStore {
    inner: Mutex<StoreInner>,
}

#[derive(Default)]
struct StoreInner {
    path: Option<PathBuf>,
    entries: VecDeque<(String, LoudnessRecord)>,
}

impl LoudnessStore {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(StoreInner::default()),
        }
    }

    /// Привязать каталог данных и загрузить `vk_loudness.json`, если он уже есть.
    pub(crate) fn bind_dir(&self, dir: &Path) {
        if dir.as_os_str().is_empty() {
            return;
        }
        let path = dir.join("vk_loudness.json");
        let loaded = load_cache_file(&path);
        let mut inner = self.inner.lock().unwrap();
        inner.path = Some(path);
        if let Some(items) = loaded {
            for (id, rec) in items {
                if inner.entries.len() >= MAX_CACHE_ENTRIES {
                    break;
                }
                if !inner.entries.iter().any(|(k, _)| k == &id) {
                    inner.entries.push_back((id, rec));
                }
            }
        }
    }

    pub(crate) fn get(&self, id: &str) -> Option<LoudnessRecord> {
        if id.is_empty() {
            return None;
        }
        let inner = self.inner.lock().unwrap();
        inner.entries.iter().find(|(k, _)| k == id).map(|(_, r)| *r)
    }

    pub(crate) fn has_any(&self, id: &str) -> bool {
        self.get(id).is_some()
    }

    pub(crate) fn has_complete(&self, id: &str) -> bool {
        self.get(id).is_some_and(|r| r.complete)
    }

    /// Сохранить запись громкости. Полная запись (`complete == true`) никогда не
    /// перезаписывается частичной. На диск пишем только при реальном изменении.
    pub(crate) fn put(&self, id: &str, rec: LoudnessRecord, persist: bool) {
        if id.is_empty() || !rec.valid() {
            return;
        }
        let snapshot = {
            let mut inner = self.inner.lock().unwrap();
            if let Some(pos) = inner.entries.iter().position(|(k, _)| k == id) {
                let existing = inner.entries[pos].1;
                if existing.complete && !rec.complete {
                    return;
                }
                if !existing.complete && !rec.complete && existing.active_secs > rec.active_secs {
                    return;
                }
                let unchanged = existing.quantized_eq(&rec);
                inner.entries.remove(pos);
                inner.entries.push_front((id.to_owned(), rec));
                if unchanged || !persist {
                    return;
                }
            } else {
                inner.entries.truncate(MAX_CACHE_ENTRIES - 1);
                inner.entries.push_front((id.to_owned(), rec));
                if !persist {
                    return;
                }
            }
            let Some(path) = inner.path.clone() else {
                return;
            };
            let rows: Vec<(String, i32, u32, bool)> = inner
                .entries
                .iter()
                .filter(|(_, r)| r.complete || r.active_secs >= MIN_DISK_PARTIAL_SECS)
                .map(|(k, r)| {
                    (
                        k.clone(),
                        (r.lufs * 10.0).round() as i32,
                        (r.peak * 1000.0).round().clamp(1.0, 1000.0) as u32,
                        r.complete,
                    )
                })
                .collect();
            (path, rows)
        };
        save_cache_file(&snapshot.0, &snapshot.1);
    }
}

fn load_cache_file(path: &Path) -> Option<Vec<(String, LoudnessRecord)>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_CACHE_FILE_BYTES {
        return None;
    }
    let data = std::fs::read(path).ok()?;
    let rows: Vec<(String, i32, u32, bool)> = serde_json::from_slice(&data).ok()?;
    let mut out = Vec::with_capacity(rows.len().min(MAX_CACHE_ENTRIES));
    for (id, lufs10, peak1000, complete) in rows {
        if id.is_empty() {
            continue;
        }
        let rec = LoudnessRecord {
            lufs: lufs10 as f32 / 10.0,
            peak: peak1000 as f32 / 1000.0,
            complete,
            active_secs: if complete {
                CONFIDENCE_FULL_SECS
            } else {
                MIN_DISK_PARTIAL_SECS
            },
        };
        if rec.valid() {
            out.push((id, rec));
        }
    }
    Some(out)
}

fn save_cache_file(path: &Path, rows: &[(String, i32, u32, bool)]) {
    let tmp = path.with_extension("tmp");
    let Ok(data) = serde_json::to_vec(rows) else {
        return;
    };
    if std::fs::write(&tmp, data)
        .and_then(|_| std::fs::rename(&tmp, path))
        .is_err()
    {
        eprintln!("vkpymusic: не удалось сохранить кеш громкости");
    }
}

/// Скользящее среднее фиксированной длины без накопления дрейфа f64.
struct Boxcar {
    buf: Vec<f64>,
    pos: usize,
    sum: f64,
    inv_len: f64,
}

impl Boxcar {
    fn new(len: usize, init: f64) -> Self {
        Self {
            buf: vec![init; len],
            pos: 0,
            sum: init * len as f64,
            inv_len: 1.0 / len as f64,
        }
    }

    #[inline]
    fn push(&mut self, x: f64) -> f64 {
        let old = self.buf[self.pos];
        self.buf[self.pos] = x;
        self.pos += 1;
        if self.pos >= self.buf.len() {
            self.pos = 0;
            // Периодический пересчёт суммы (раз в 2,5 мс) исключает накопление ошибки f64.
            self.sum = self.buf.iter().sum();
        } else {
            self.sum += x - old;
        }
        (self.sum * self.inv_len).clamp(0.0, 1.0)
    }
}

/// Стерео-связанный пиковый lookahead-лимитер (5,0 мс при 48 кГц).
///
/// Видит пик за 240 кадров до его выхода и опускает усиление плавной C¹ S-кривой
/// (каскад двух скользящих средних по 121 кадру поверх скользящего минимума за 241 кадр).
/// Математически гарантирует `out_gain <= req_gain` точно в момент выхода пика —
/// 0% жёсткого клиппинга и минимум гармонических искажений; всё ниже −0,18 dBFS не трогает.
pub(crate) struct LookaheadLimiter {
    delay: VecDeque<(f32, f32)>,
    min_deque: VecDeque<(u64, f64)>,
    box1: Boxcar,
    box2: Boxcar,
    env_gain: f64,
    step: u64,
}

impl LookaheadLimiter {
    pub(crate) fn new() -> Self {
        Self {
            delay: VecDeque::with_capacity(LIMITER_DELAY + 1),
            min_deque: VecDeque::with_capacity(LIMITER_WINDOW),
            box1: Boxcar::new(LIMITER_STAGE_LEN, 1.0),
            box2: Boxcar::new(LIMITER_STAGE_LEN, 1.0),
            env_gain: 1.0,
            step: 0,
        }
    }

    #[inline]
    fn advance_gain(&mut self, fl: f32, fr: f32) -> f32 {
        let peak = fl.abs().max(fr.abs());
        let req = if peak > LIMITER_CEILING {
            (LIMITER_CEILING / peak) as f64
        } else {
            1.0
        };
        let idx = self.step;
        self.step += 1;

        while let Some(&(front_idx, _)) = self.min_deque.front() {
            if front_idx + LIMITER_WINDOW as u64 <= idx {
                self.min_deque.pop_front();
            } else {
                break;
            }
        }
        while let Some(&(_, back_gain)) = self.min_deque.back() {
            if back_gain >= req {
                self.min_deque.pop_back();
            } else {
                break;
            }
        }
        self.min_deque.push_back((idx, req));

        let min_g = self.min_deque.front().map_or(1.0, |&(_, g)| g);
        if min_g < self.env_gain {
            self.env_gain = min_g;
        } else {
            self.env_gain += (min_g - self.env_gain) * LIMITER_RELEASE_48K;
        }

        let avg1 = self.box1.push(self.env_gain);
        self.box2.push(avg1) as f32
    }

    /// Подать стерео-кадр (в масштабе `[-1..1]`, может превышать `1.0`).
    /// Первые 240 кадров (5 мс) заполняют буфер lookahead и возвращают `None`.
    #[inline]
    pub(crate) fn push(&mut self, fl: f32, fr: f32) -> Option<(i16, i16)> {
        let g = self.advance_gain(fl, fr);
        if self.delay.len() < LIMITER_DELAY {
            self.delay.push_back((fl, fr));
            return None;
        }
        let (dl, dr) = self.delay.pop_front().unwrap();
        self.delay.push_back((fl, fr));
        Some(to_i16_stereo(dl * g, dr * g))
    }

    /// Слить накопленные в буфере lookahead кадры в конце трека (до 240 кадров = 5 мс).
    pub(crate) fn flush(&mut self, mut emit: impl FnMut(i16, i16)) {
        let buffered = self.delay.len();
        if buffered == 0 {
            return;
        }
        // Если клип короче 5 мс, дотягиваем окно lookahead нулями до точного возраста DELAY.
        for _ in buffered..LIMITER_DELAY {
            let _ = self.advance_gain(0.0, 0.0);
            self.delay.push_back((0.0, 0.0));
        }
        for _ in 0..buffered {
            let g = self.advance_gain(0.0, 0.0);
            if let Some((dl, dr)) = self.delay.pop_front() {
                let (ol, or) = to_i16_stereo(dl * g, dr * g);
                emit(ol, or);
            }
        }
        self.delay.clear();
    }
}

#[inline]
fn to_i16_stereo(l: f32, r: f32) -> (i16, i16) {
    (
        (l * 32768.0).round().clamp(-32768.0, 32767.0) as i16,
        (r * 32768.0).round().clamp(-32768.0, 32767.0) as i16,
    )
}

/// Потоковый нормализатор одного воспроизводимого трека (работает на 48 кГц стерео).
pub(crate) struct TrackNormalizer {
    track_id: String,
    store: std::sync::Arc<LoudnessStore>,
    /// Исходная оценка (из кеша, предзагрузки или первого сегмента).
    initial: Option<LoudnessRecord>,
    /// Потоковый измеритель реальной громкости на 48 кГц (создаётся лениво).
    live_meter: Option<LoudnessMeter>,
    /// Стерео-связанный 5-мс lookahead-лимитер (создаётся лениво при включении нормализации).
    limiter: Option<LookaheadLimiter>,
    /// Считали ли весь трек непрерывно от начала с включённой нормализацией.
    metered_continuously: bool,
    /// Текущее плавное усиление нормализации (линейное).
    norm_gain: f32,
    /// Целевое усиление нормализации (пересчитывается по мере поступления блоков).
    target_norm_gain: f32,
    last_mode: NormMode,
    /// Быстрый переход усиления после смены режима пользователем (в кадрах).
    mode_ramp_frames: usize,
    finalized: bool,
}

impl TrackNormalizer {
    pub(crate) fn new(
        track_id: String,
        store: std::sync::Arc<LoudnessStore>,
        offset_secs: f64,
        mode: NormMode,
    ) -> Self {
        let initial = store.get(&track_id);
        let start_gain = match (initial, mode) {
            (Some(rec), m) if m != NormMode::Off => compute_gain(rec, m),
            _ => 1.0,
        };
        let needs_live = mode != NormMode::Off && !initial.is_some_and(|r| r.complete);
        Self {
            track_id,
            store,
            initial,
            live_meter: needs_live.then(|| LoudnessMeter::new(crate::player::OUT_RATE)),
            limiter: (mode != NormMode::Off).then(LookaheadLimiter::new),
            metered_continuously: offset_secs < 1.0 && mode != NormMode::Off,
            norm_gain: start_gain,
            target_norm_gain: start_gain,
            last_mode: mode,
            mode_ramp_frames: 0,
            finalized: false,
        }
    }

    /// Быстрая пред-оценка по первому уже декодированному сегменту/буферу (до вывода первого кадра).
    /// Не трогает `live_meter`, чтобы не считать первые секунды дважды.
    pub(crate) fn seed_pcm(&mut self, stereo_pcm: &[i16], sample_rate: usize, mode: NormMode) {
        if mode == NormMode::Off || self.initial.is_some() {
            return;
        }
        if let Some(rec) = measure_pcm(stereo_pcm, sample_rate, false) {
            self.initial = Some(rec);
            let g = compute_gain(rec, mode);
            self.norm_gain = g;
            self.target_norm_gain = g;
        }
    }

    /// Можно ли обойти обработку полностью (режим Выкл и lookahead-буфер не активирован).
    #[inline]
    pub(crate) fn is_bypass(&self, mode: NormMode) -> bool {
        mode == NormMode::Off
            && self.limiter.is_none()
            && (self.norm_gain - 1.0).abs() < 1e-4
    }

    /// Обновить целевой режим (вызывается раз на буфер ~43 мс).
    pub(crate) fn sync_mode(&mut self, mode: NormMode) {
        if mode == self.last_mode {
            return;
        }
        self.last_mode = mode;
        self.mode_ramp_frames = crate::player::OUT_RATE / 2;
        if mode == NormMode::Off {
            self.metered_continuously = false;
            self.target_norm_gain = 1.0;
        } else {
            if self.limiter.is_none() {
                self.limiter = Some(LookaheadLimiter::new());
            }
            if self.live_meter.is_none() && !self.initial.is_some_and(|r| r.complete) {
                self.live_meter = Some(LoudnessMeter::new(crate::player::OUT_RATE));
                self.metered_continuously = false;
            }
            self.recompute_target(mode);
        }
    }

    fn effective_record(&self) -> Option<LoudnessRecord> {
        if let Some(init) = self.initial
            && init.complete
        {
            return Some(init);
        }
        let live = self.live_meter.as_ref().and_then(|m| m.measure(false));
        match (self.initial, live) {
            (Some(init), Some(live)) => {
                if live.active_secs >= init.active_secs {
                    Some(LoudnessRecord {
                        lufs: live.lufs,
                        peak: live.peak.max(init.peak),
                        complete: false,
                        active_secs: live.active_secs,
                    })
                } else {
                    // Пока не доиграли до конца превью, доверяем превью, но не пропускаем
                    // более громкую часть (тихое интро + резкий припев).
                    Some(LoudnessRecord {
                        lufs: init.lufs.max(live.lufs),
                        peak: init.peak.max(live.peak),
                        complete: false,
                        active_secs: init.active_secs.max(live.active_secs),
                    })
                }
            }
            (Some(init), None) => Some(init),
            (None, Some(live)) => Some(live),
            (None, None) => None,
        }
    }

    fn recompute_target(&mut self, mode: NormMode) {
        if mode == NormMode::Off {
            self.target_norm_gain = 1.0;
            return;
        }
        self.target_norm_gain = self
            .effective_record()
            .map_or(1.0, |rec| compute_gain(rec, mode));
    }

    /// Обработать один стерео-кадр 48 кГц: измерить сырой сигнал, применить усиление
    /// нормализации и приглушения (`duck_gain`), затем пропустить через 5-мс lookahead-лимитер.
    /// Возвращает `None` только на первых 240 кадрах (5 мс) при заполнении буфера lookahead.
    #[inline]
    pub(crate) fn process(
        &mut self,
        l: i16,
        r: i16,
        mode: NormMode,
        duck_gain: f32,
    ) -> Option<(i16, i16)> {
        if mode != NormMode::Off {
            if let Some(meter) = self.live_meter.as_mut()
                && meter.push_frame(l, r)
            {
                self.recompute_target(mode);
            }
        } else {
            self.metered_continuously = false;
        }

        // Плавная доводка коэффициента нормализации (мультипликативно по дБ).
        let target = self.target_norm_gain;
        if self.mode_ramp_frames > 0 {
            self.mode_ramp_frames -= 1;
            if self.norm_gain > target {
                self.norm_gain = (self.norm_gain * SLEW_FAST_DOWN_PER_SAMPLE).max(target);
            } else if self.norm_gain < target {
                self.norm_gain = (self.norm_gain * SLEW_FAST_UP_PER_SAMPLE).min(target);
            }
        } else if self.norm_gain > target {
            self.norm_gain = (self.norm_gain * SLEW_DOWN_PER_SAMPLE).max(target);
        } else if self.norm_gain < target {
            self.norm_gain = (self.norm_gain * SLEW_UP_PER_SAMPLE).min(target);
        }

        let total_gain = self.norm_gain * duck_gain;
        const INV_32768: f32 = 1.0 / 32768.0;
        let fl = l as f32 * INV_32768 * total_gain;
        let fr = r as f32 * INV_32768 * total_gain;

        if let Some(lim) = self.limiter.as_mut() {
            lim.push(fl, fr)
        } else {
            Some(to_i16_stereo(fl, fr))
        }
    }

    /// Слить хвост 5-мс буфера lookahead в конце трека.
    pub(crate) fn flush(&mut self, emit: impl FnMut(i16, i16)) {
        if let Some(lim) = self.limiter.as_mut() {
            lim.flush(emit);
        }
    }

    /// Сохранить накопленную громкость трека в кеш.
    /// `reached_eof == true` — трек естественно доиграл до конца.
    pub(crate) fn finalize(&mut self, reached_eof: bool) {
        if self.finalized {
            return;
        }
        self.finalized = true;
        if self.initial.is_some_and(|r| r.complete) {
            return;
        }
        let Some(meter) = self.live_meter.as_ref() else {
            return;
        };
        let complete = reached_eof && self.metered_continuously && meter.active_secs() >= 3.0;
        let Some(rec) = meter.measure(complete) else {
            return;
        };
        if complete {
            self.store.put(&self.track_id, rec, true);
        } else if rec.active_secs >= MIN_MEMORY_SECS {
            let persist = rec.active_secs >= MIN_DISK_PARTIAL_SECS;
            self.store.put(&self.track_id, rec, persist);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn norm_mode_parses_russian_and_ascii_settings() {
        assert_eq!(NormMode::from_setting(None), NormMode::Off);
        assert_eq!(NormMode::from_setting(Some("Выкл")), NormMode::Off);
        assert_eq!(NormMode::from_setting(Some("Стандарт (−14 LUFS)")), NormMode::Standard);
        assert_eq!(NormMode::from_setting(Some("Стандарт (-14 LUFS)")), NormMode::Standard);
        assert_eq!(NormMode::from_setting(Some("Погромче (−11 LUFS)")), NormMode::Loud);
        assert_eq!(NormMode::from_setting(Some("Погромче (-11 LUFS)")), NormMode::Loud);
        assert_eq!(NormMode::from_setting(Some("неизвестно")), NormMode::Off);
        assert_eq!(NormMode::Off.target_lufs(), None);
        assert_eq!(NormMode::Standard.target_lufs(), Some(-14.0));
        assert_eq!(NormMode::Loud.target_lufs(), Some(-11.0));
    }

    #[test]
    fn k_weighting_48k_matches_itu_bs1770_table() {
        let (s1, s2) = k_weighting_coeffs(48000);
        // Официальные коэффициенты ITU-R BS.1770-4 для 48 кГц.
        assert!((s1.b0 - 1.53512485958697).abs() < 1e-10, "s1.b0={}", s1.b0);
        assert!((s1.b1 - (-2.69169618940638)).abs() < 1e-10, "s1.b1={}", s1.b1);
        assert!((s1.b2 - 1.19839281085285).abs() < 1e-10, "s1.b2={}", s1.b2);
        assert!((s1.a1 - (-1.69065929318241)).abs() < 1e-10, "s1.a1={}", s1.a1);
        assert!((s1.a2 - 0.73248077421585).abs() < 1e-10, "s1.a2={}", s1.a2);

        assert!((s2.b0 - 1.0).abs() < 1e-12);
        assert!((s2.b1 - (-2.0)).abs() < 1e-12);
        assert!((s2.b2 - 1.0).abs() < 1e-12);
        assert!((s2.a1 - (-1.99004745483398)).abs() < 1e-10, "s2.a1={}", s2.a1);
        assert!((s2.a2 - 0.99007225036621).abs() < 1e-10, "s2.a2={}", s2.a2);
    }

    fn stereo_sine(freq: f64, sample_rate: usize, secs: f64, amp: f64) -> Vec<i16> {
        let frames = (sample_rate as f64 * secs) as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let v = (2.0 * PI * freq * i as f64 / sample_rate as f64).sin() * amp;
            let s = (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            out.push(s);
            out.push(s);
        }
        out
    }

    #[test]
    fn meter_matches_ebu_r128_reference_1khz_sine_at_48k_and_44k1() {
        // Синус 997 Гц с пиком 0 dBFS в обоих каналах: по EBU Tech 3341 ≈ 0.0 LUFS.
        // С пиком −20 dBFS (amp = 0.1) в обоих каналах ≈ −20.0 LUFS.
        for rate in [48000, 44100] {
            let pcm = stereo_sine(997.0, rate, 2.0, 0.1);
            let rec = measure_pcm(&pcm, rate, true).unwrap();
            assert!(
                (rec.lufs - (-20.0)).abs() < 0.2,
                "rate={rate} expected ~-20.0 LUFS, got {}",
                rec.lufs
            );
            assert!((rec.peak - 0.1).abs() < 0.01);
        }
    }

    #[test]
    fn meter_relative_gate_ignores_quiet_intro_and_silence() {
        let mut meter = LoudnessMeter::new(48000);
        // 3 секунды тишины + 3 секунды очень тихого вступления (−35 LUFS) + 3 секунды громкого припева (−8 LUFS).
        let silence = vec![0i16; 48000 * 3 * 2];
        let quiet = stereo_sine(997.0, 48000, 3.0, 10.0_f64.powf(-35.0 / 20.0));
        let loud = stereo_sine(997.0, 48000, 3.0, 10.0_f64.powf(-8.0 / 20.0));
        meter.push_interleaved(&silence);
        meter.push_interleaved(&quiet);
        meter.push_interleaved(&loud);
        let rec = meter.measure(true).unwrap();
        // Относительный порог (−10 LU) должен отбросить тихое вступление и дать ≈ −8 LUFS.
        assert!(
            (rec.lufs - (-8.0)).abs() < 0.5,
            "relative gate failed: got {} LUFS",
            rec.lufs
        );
    }

    #[test]
    fn meter_returns_none_for_pure_silence() {
        let silence = vec![0i16; 48000 * 2 * 2];
        assert!(measure_pcm(&silence, 48000, true).is_none());
    }

    #[test]
    fn compute_gain_balances_loud_and_quiet_tracks_and_respects_cold_start_cap() {
        let loud = LoudnessRecord { lufs: -8.0, peak: 0.99, complete: true, active_secs: 180.0 };
        let g_loud = compute_gain(loud, NormMode::Standard);
        // −14 − (−8) = −6 дБ ≈ 0.501
        assert!((g_loud - 0.5012).abs() < 0.02, "g_loud={g_loud}");

        let quiet_complete = LoudnessRecord { lufs: -22.0, peak: 0.4, complete: true, active_secs: 180.0 };
        let g_quiet = compute_gain(quiet_complete, NormMode::Standard);
        // −14 − (−22) = +8 дБ ≈ 2.512
        assert!((g_quiet - 2.512).abs() < 0.05, "g_quiet={g_quiet}");

        // Холодный старт (1 с): подъём ограничен +3 дБ, чтобы тихое интро не «выстрелило».
        let quiet_cold = LoudnessRecord { lufs: -22.0, peak: 0.4, complete: false, active_secs: 1.0 };
        let g_cold = compute_gain(quiet_cold, NormMode::Standard);
        assert!((g_cold - 10.0_f32.powf(3.0 / 20.0)).abs() < 0.02, "g_cold={g_cold}");

        // А громкий трек ослабляется полностью сразу на холодном старте!
        let loud_cold = LoudnessRecord { lufs: -8.0, peak: 0.99, complete: false, active_secs: 1.0 };
        let g_loud_cold = compute_gain(loud_cold, NormMode::Standard);
        assert!((g_loud_cold - 0.5012).abs() < 0.02, "g_loud_cold={g_loud_cold}");
    }

    #[test]
    fn lookahead_limiter_has_zero_overshoot_smooth_attack_and_exact_frame_count() {
        // 1. Обычный сигнал ниже порога (−0.5 dBFS = 0.94): полностью прозрачен, 1 в 1.
        let mut lim = LookaheadLimiter::new();
        let mut out = Vec::new();
        let n = 600;
        for i in 0..n {
            let s = (2.0 * PI * 440.0 * i as f64 / 48000.0).sin() as f32 * 0.94;
            if let Some(frame) = lim.push(s, -s) {
                out.push(frame);
            }
        }
        lim.flush(|l, r| out.push((l, r)));
        assert_eq!(out.len(), n);
        for (i, &(ol, or)) in out.iter().enumerate() {
            let expected = ((2.0 * PI * 440.0 * i as f64 / 48000.0).sin() as f32 * 0.94 * 32768.0)
                .round() as i16;
            assert!((ol - expected).abs() <= 1, "frame {i}: {ol} vs {expected}");
            assert_eq!(or, -ol);
        }

        // 2. Внезапный +6 dB импульсный пик (2.0 в L, 1.0 в R): ни одного сэмпла выше потолка,
        //    соотношение стерео L/R 2:1 сохраняется, и атака заранее плавная (без резкого скачка).
        let mut lim2 = LookaheadLimiter::new();
        let mut out2 = Vec::new();
        let spike_at = 400;
        for i in 0..1000 {
            let (fl, fr) = if i == spike_at { (2.0, 1.0) } else { (0.2, 0.1) };
            if let Some(frame) = lim2.push(fl, fr) {
                out2.push(frame);
            }
        }
        lim2.flush(|l, r| out2.push((l, r)));
        assert_eq!(out2.len(), 1000);
        let ceiling_i16 = (LIMITER_CEILING * 32768.0).ceil() as i16 + 1;
        for &(ol, or) in &out2 {
            assert!(ol.abs() <= ceiling_i16, "overshoot L: {ol} > {ceiling_i16}");
            assert!(or.abs() <= ceiling_i16, "overshoot R: {or} > {ceiling_i16}");
        }
        let (sl, sr) = out2[spike_at];
        assert!(sl > 31000 && sl <= ceiling_i16, "spike attenuated cleanly: {sl}");
        assert!(((sl as f32 / sr as f32) - 2.0).abs() < 0.02, "L/R skewed: {sl}/{sr}");
        // За 120 кадров (2,5 мс) до пика лимитер уже плавно приглушает сигнал (середина S-кривой).
        let pre_l = out2[spike_at - 120].0;
        let flat_l = (0.2 * 32768.0) as i16;
        assert!(pre_l < flat_l - 500, "lookahead ramp did not start early: {pre_l} vs {flat_l}");

        // 3. Короткий клип меньше 5 мс (< 240 кадров): flush отдаёт точное число кадров и не клиппит.
        let mut lim3 = LookaheadLimiter::new();
        let mut out3 = Vec::new();
        for _ in 0..10 {
            if let Some(f) = lim3.push(1.8, -0.9) {
                out3.push(f);
            }
        }
        lim3.flush(|l, r| out3.push((l, r)));
        assert_eq!(out3.len(), 10);
        for &(ol, or) in &out3 {
            assert!(ol.abs() <= ceiling_i16);
            assert!(or.abs() <= ceiling_i16);
        }
    }

    #[test]
    fn normalizer_limiter_prevents_hard_clipping_and_is_transparent_below_unity() {
        let store = Arc::new(LoudnessStore::new());
        // Громкий трек (gain < 1.0): чистое ослабление без срабатывания лимитера.
        store.put(
            "loud",
            LoudnessRecord { lufs: -8.0, peak: 0.95, complete: true, active_secs: 60.0 },
            false,
        );
        let mut norm = TrackNormalizer::new("loud".into(), Arc::clone(&store), 0.0, NormMode::Standard);
        let mut out_loud = Vec::new();
        for _ in 0..300 {
            if let Some(f) = norm.process(30000, -30000, NormMode::Standard, 1.0) {
                out_loud.push(f);
            }
        }
        norm.flush(|l, r| out_loud.push((l, r)));
        assert_eq!(out_loud.len(), 300);
        let (ol, or) = out_loud[299];
        assert!((ol as f32 - 30000.0 * 0.5012).abs() < 30.0, "ol={ol}");
        assert_eq!(or, -ol);

        // Тихий трек с резким пиком (gain > 2.0): lookahead-лимитер держит пик у потолка без клипа.
        store.put(
            "quiet",
            LoudnessRecord { lufs: -22.0, peak: 0.5, complete: true, active_secs: 60.0 },
            false,
        );
        let mut norm_q = TrackNormalizer::new("quiet".into(), Arc::clone(&store), 0.0, NormMode::Standard);
        let mut out_q = Vec::new();
        for i in 0..500 {
            let (l, r) = if i == 300 { (30000, 15000) } else { (4000, 2000) };
            if let Some(f) = norm_q.process(l, r, NormMode::Standard, 1.0) {
                out_q.push(f);
            }
        }
        norm_q.flush(|l, r| out_q.push((l, r)));
        assert_eq!(out_q.len(), 500);
        let (ql, qr) = out_q[300];
        let ceiling_i16 = (LIMITER_CEILING * 32768.0).ceil() as i16 + 1;
        assert!(ql > 30000 && ql <= ceiling_i16, "lookahead ceiling expected, got {ql}");
        assert!(((ql as f32 / qr as f32) - 2.0).abs() < 0.03, "L/R ratio skewed: {ql}/{qr}");
    }

    #[test]
    fn loudness_store_persists_and_never_downgrades_complete_record() {
        let dir = std::env::temp_dir().join(format!(
            "vk-loudness-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();

        let store = LoudnessStore::new();
        store.bind_dir(&dir);
        let full = LoudnessRecord { lufs: -10.4, peak: 0.96, complete: true, active_secs: 180.0 };
        store.put("vktrack:1:100", full, true);
        // Частичная оценка не должна перетереть полную.
        let partial = LoudnessRecord { lufs: -18.0, peak: 0.5, complete: false, active_secs: 30.0 };
        store.put("vktrack:1:100", partial, true);
        let got = store.get("vktrack:1:100").unwrap();
        assert!(got.complete);
        assert!((got.lufs - (-10.4)).abs() < 0.05);

        // Перезагрузка с диска восстанавливает запись.
        let reloaded = LoudnessStore::new();
        reloaded.bind_dir(&dir);
        let got2 = reloaded.get("vktrack:1:100").unwrap();
        assert!(got2.complete);
        assert!((got2.lufs - (-10.4)).abs() < 0.15);
        assert!((got2.peak - 0.96).abs() < 0.005);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizer_finalize_saves_complete_only_when_metered_from_start() {
        let store = Arc::new(LoudnessStore::new());
        let mut norm = TrackNormalizer::new("t1".into(), Arc::clone(&store), 0.0, NormMode::Standard);
        let pcm = stereo_sine(997.0, 48000, 4.0, 0.25);
        for pair in pcm.chunks_exact(2) {
            norm.process(pair[0], pair[1], NormMode::Standard, 1.0);
        }
        norm.finalize(true);
        let rec = store.get("t1").unwrap();
        assert!(rec.complete);
        assert!((rec.lufs - (-12.04)).abs() < 0.3, "got {}", rec.lufs);

        // Если стартовали с середины (offset > 1 с), complete == false.
        let mut norm2 = TrackNormalizer::new("t2".into(), Arc::clone(&store), 15.0, NormMode::Standard);
        for pair in pcm.chunks_exact(2) {
            norm2.process(pair[0], pair[1], NormMode::Standard, 1.0);
        }
        norm2.finalize(true);
        let rec2 = store.get("t2").unwrap();
        assert!(!rec2.complete);
    }
}
