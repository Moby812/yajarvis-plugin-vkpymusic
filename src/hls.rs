//! Загрузка HLS-потока VK и его разбор в сырой аудиопоток.
//!
//! VK отдаёт музыку как HLS (m3u8) с сегментами в MPEG-TS (`.ts`, ~5 сек),
//! иногда зашифрованными AES-128-CBC. ffmpeg на колонке нет, поэтому разбор
//! делаем сами:
//!   1. Парсим m3u8 (в т.ч. master → media).
//!   2. Скачиваем и расшифровываем сегменты (AES-128-CBC, ключ из EXT-X-KEY,
//!      IV из тега или = номер сегмента, 16 байт big-endian).
//!   3. Демуксуем MPEG-TS: PAT → PMT → PID аудио + stream_type.
//!   4. Собираем PES этого PID, срезаем PES-заголовки → голый аудиопоток.
//!
//! Возвращаем stream_type (0x03/0x04 = mp3, 0x0F = AAC/ADTS) и байты аудио.

use aes::cipher::{BlockDecrypt, KeyInit, generic_array::GenericArray};

const TS_PACKET: usize = 188;
const SYNC: u8 = 0x47;
const PID_PAT: u16 = 0x0000;

/// stream_type аудио.
pub const STREAM_MP3: u8 = 0x03; // MPEG-1/2 Audio (mp3)
pub const STREAM_MP3_2: u8 = 0x04; // MPEG-2 Audio
pub const STREAM_AAC: u8 = 0x0F; // AAC ADTS

/// Разобранный плейлист.
struct Playlist {
    /// Ключ AES-128 (если есть) и фиксированный IV из тега (иначе вычисляем).
    key: Option<(Vec<u8>, Option<[u8; 16]>)>,
    segments: Vec<String>,
    /// Начальные позиции сегментов, рассчитанные по EXTINF.
    starts: Vec<f64>,
}

/// Публичный плейлист для потокового воспроизведения по сегментам.
pub struct HlsPlaylist {
    inner: Playlist,
}

/// Разобрать плейлист и вернуть потоковый доступ к сегментам.
pub fn parse_hls(playlist_url: &str, playlist: &[u8]) -> Result<HlsPlaylist, String> {
    Ok(HlsPlaylist {
        inner: parse_playlist(playlist_url, playlist, 0)?,
    })
}

impl HlsPlaylist {
    pub fn segment_count(&self) -> usize {
        self.inner.segments.len()
    }

    /// Длительность одного сегмента в секундах (fallback 5 сек, если EXTINF нет).
    pub fn segment_start(&self, index: usize) -> f64 {
        self.inner.starts[index]
    }

    pub fn segment_at(&self, offset: f64) -> usize {
        self.inner.starts.partition_point(|&start| start <= offset).saturating_sub(1)
    }

    /// Скачать и расшифровать i-й сегмент, вернуть MPEG-TS байты.
    pub fn load_segment(&self, i: usize, cancelled: &impl Fn() -> bool)
        -> Result<Option<Vec<u8>>, SegmentError>
    {
        let seg = self.inner.segments.get(i)
            .ok_or_else(|| SegmentError::Format("HLS: сегмент вне плейлиста".into()))?;
        let Some(data) = retry_segment(
            || crate::curl::get_hls_segment(seg),
            cancelled,
            std::thread::sleep,
        ).map_err(SegmentError::Download)? else { return Ok(None); };
        match &self.inner.key {
            Some((key, fixed_iv)) => {
                let iv = match fixed_iv {
                    Some(iv) => *iv,
                    None => seg_number_iv(i as u64),
                };
                decrypt_segment(&data, key, &iv).map(Some).map_err(SegmentError::Format)
            }
            None => Ok(Some(data)),
        }
    }
}

pub enum SegmentError {
    Download(String),
    Format(String),
}

/// Первая попытка и максимум два повтора того же сегмента. Не начинаем
/// следующий запрос, если пользователь уже остановил, сменил или перемотал трек.
fn retry_segment(
    mut get: impl FnMut() -> Result<Vec<u8>, String>,
    cancelled: &impl Fn() -> bool,
    mut wait: impl FnMut(std::time::Duration),
) -> Result<Option<Vec<u8>>, String> {
    use std::time::Duration;
    for delay in [0, 250, 750] {
        if cancelled() { return Ok(None); }
        if delay != 0 { wait(Duration::from_millis(delay)); }
        if cancelled() { return Ok(None); }
        let result = get();
        if cancelled() { return Ok(None); }
        match result {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(e) if delay == 750 => return Err(e),
            Err(_) => {}
        }
    }
    unreachable!()
}

/// Полностью загрузить HLS: вернуть (stream_type, сырые байты аудио).
pub fn fetch_hls(playlist_url: &str, playlist: &[u8]) -> Result<(u8, Vec<u8>), String> {
    let pl = parse_playlist(playlist_url, playlist, 0)?;
    let mut ts = Vec::new();
    for (i, seg) in pl.segments.iter().enumerate() {
        let data = crate::curl::get_hls_segment(seg)?;
        let data = match &pl.key {
            Some((key, fixed_iv)) => {
                let iv = match fixed_iv {
                    Some(iv) => *iv,
                    None => seg_number_iv(i as u64),
                };
                decrypt_segment(&data, key, &iv)?
            }
            None => data,
        };
        ts.extend_from_slice(&data);
    }
    demux_ts(&ts)
}

/// Разобрать плейлист. Поддерживает master (EXT-X-STREAM-INF) и media (EXTINF).
fn parse_playlist(url: &str, data: &[u8], depth: u32) -> Result<Playlist, String> {
    if depth > 4 {
        return Err("слишком глубокий HLS-плейлист".into());
    }
    let text = String::from_utf8_lossy(data);
    let lines = text.lines();

    // Master playlist → берём первый URI и скачиваем media-плейлист.
    if text.contains("#EXT-X-STREAM-INF") {
        for line in lines {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let media_url = join_url(url, l);
            let media = crate::curl::get_bytes(&media_url)?;
            return parse_playlist(&media_url, &media, depth + 1);
        }
        return Err("в master-плейлисте нет вариантов".into());
    }

    let base = url.to_string();
    // Активный ключ (из последнего EXT-X-KEY), применяется ко всем следующим сегментам.
    let mut key: Option<(Vec<u8>, Option<[u8; 16]>)> = None;
    let mut segments: Vec<String> = Vec::new();
    let mut starts = Vec::new();
    let mut elapsed = 0.0f64;
    let mut pending_dur = None;
    let mut default_dur = 5.0;

    for line in lines {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("#EXTINF:") {
            // #EXTINF:<dur>[,<title>]
            pending_dur = rest
                .split(',')
                .next()
                .and_then(|d| d.trim().parse::<f64>().ok())
                .filter(|&d| d.is_finite() && d > 0.0);
        } else if l.starts_with("#EXT-X-KEY:") {
            key = parse_key(&base, l);
        } else if l.starts_with('#') {
            continue;
        } else if !l.is_empty() {
            let seg_url = join_url(&base, l);
            if segments.is_empty() {
                default_dur = pending_dur.unwrap_or(default_dur);
            }
            starts.push(elapsed);
            elapsed += pending_dur.take().unwrap_or(default_dur);
            segments.push(seg_url);
        }
    }

    if segments.is_empty() {
        return Err("в HLS-плейлисте нет сегментов".into());
    }
    Ok(Playlist { key, segments, starts })
}

/// IV по умолчанию = номер сегмента (media sequence), 16 байт big-endian.
fn seg_number_iv(seq: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&seq.to_be_bytes());
    iv
}

/// Разобрать тег EXT-X-KEY.
fn parse_key(base: &str, tag: &str) -> Option<(Vec<u8>, Option<[u8; 16]>)> {
    let body = tag.trim_start_matches("#EXT-X-KEY:").trim();
    let method = attr(body, "METHOD").unwrap_or_else(|| "NONE".to_string());
    if !method.eq_ignore_ascii_case("AES-128") {
        return None;
    }
    let uri = attr(body, "URI")?;
    let key_url = join_url(base, &uri);
    let key = crate::curl::get_bytes(&key_url).ok()?;
    if key.len() != 16 {
        return None;
    }
    let iv = attr(body, "IV").as_deref().and_then(parse_iv);
    Some((key, iv))
}

/// Разобрать IV="0x..." из 32 hex-символов.
fn parse_iv(s: &str) -> Option<[u8; 16]> {
    let s = s.trim().strip_prefix("0x")?;
    let bytes: Vec<u8> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect::<Option<_>>()?;
    if bytes.len() != 16 {
        return None;
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes);
    Some(out)
}

/// Значение атрибута "NAME=..." из тега (с учётом кавычек).
fn attr<'a>(body: &'a str, name: &str) -> Option<String> {
    for part in body.split(',') {
        let mut it = part.splitn(2, '=');
        let k = it.next()?.trim();
        if k.eq_ignore_ascii_case(name) {
            let v = it.next()?.trim();
            return Some(v.trim_matches('"').to_string());
        }
    }
    None
}

/// Склеить относительный URL с базой.
fn join_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let rel = rel.trim_start_matches('/');
    let slash = base.rfind('/');
    match slash {
        Some(idx) => format!("{}/{}", &base[..idx + 1], rel),
        None => rel.to_string(),
    }
}

/// Расшифровать сегмент AES-128-CBC и снять PKCS7.
fn decrypt_segment(data: &[u8], key: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>, String> {
    if data.len() % 16 != 0 || data.is_empty() {
        // Не кратно блоку или пусто — оставляем как есть (возможно, сегмент не зашифрован).
        return Ok(data.to_vec());
    }
    let key_bytes: [u8; 16] = key
        .try_into()
        .map_err(|_| "ключ AES должен быть 16 байт".to_string())?;
    let cipher = aes::Aes128::new(&key_bytes.into());

    // CBC: XOR предыдущего блока (или IV) с расшифрованным текущим.
    let mut out = vec![0u8; data.len()];
    let mut prev: [u8; 16] = *iv;
    for (chunk, out_chunk) in data.chunks_exact(16).zip(out.chunks_exact_mut(16)) {
        let block = GenericArray::from_slice(chunk);
        let mut dec_buf = *block;
        cipher.decrypt_block(&mut dec_buf);
        for i in 0..16 {
            out_chunk[i] = dec_buf[i] ^ prev[i];
        }
        prev.copy_from_slice(chunk);
    }

    // Снять PKCS7-паддинг с последнего блока.
    let pad = out[out.len() - 1] as usize;
    if pad >= 1 && pad <= 16 {
        let start = out.len() - pad;
        if out[start..].iter().all(|&b| b as usize == pad) {
            out.truncate(start);
        }
    }
    Ok(out)
}

/// Демукс MPEG-TS: вернуть (stream_type, байты аудио одного PID).
pub fn demux_ts(ts: &[u8]) -> Result<(u8, Vec<u8>), String> {
    // 1. Ищем PMT PID из PAT (PID 0).
    let mut pmt_pid: Option<u16> = None;
    let mut chunk = ts.chunks_exact(TS_PACKET);
    while let Some(p) = chunk.next() {
        if p[0] != SYNC {
            continue;
        }
        let pid = pid_of(p);
        if pid != PID_PAT {
            continue;
        }
        if let Some(payload) = payload_of(p) {
            if let Some(pid) = parse_pat(payload) {
                pmt_pid = Some(pid);
                break;
            }
        }
    }
    let pmt_pid = pmt_pid.ok_or("в MPEG-TS нет PAT/PMT".to_string())?;

    // 2. Из PMT берём PID аудио и его stream_type.
    let mut audio: Option<(u16, u8)> = None;
    let mut chunk = ts.chunks_exact(TS_PACKET);
    while let Some(p) = chunk.next() {
        if p[0] != SYNC {
            continue;
        }
        let pid = pid_of(p);
        if pid != pmt_pid {
            continue;
        }
        if let Some(payload) = payload_of(p) {
            if let Some((apid, stype)) = parse_pmt(payload) {
                if is_audio(stype) {
                    audio = Some((apid, stype));
                    break;
                }
            }
        }
    }
    let (audio_pid, stream_type) = audio.ok_or("в MPEG-TS нет аудиопотока".to_string())?;

    // 3. Собираем PES аудио-PID.
    let mut out: Vec<u8> = Vec::new();
    let mut pusi = true;
    let mut chunk = ts.chunks_exact(TS_PACKET);
    while let Some(p) = chunk.next() {
        if p[0] != SYNC {
            continue;
        }
        let pid = pid_of(p);
        if pid != audio_pid {
            continue;
        }
        let is_start = (p[1] & 0x40) != 0;
        let Some(payload) = payload_of(p) else {
            continue;
        };
        if is_start {
            pusi = true;
        }
        let data = if pusi {
            pusi = false;
            strip_pes_header(payload)?
        } else {
            payload.to_vec()
        };
        out.extend_from_slice(&data);
    }

    if out.is_empty() {
        return Err("не удалось извлечь аудио из MPEG-TS".to_string());
    }
    Ok((stream_type, out))
}

/// PID из 2-го и 3-го байта пакета.
fn pid_of(p: &[u8]) -> u16 {
    ((p[1] as u16 & 0x1F) << 8) | p[2] as u16
}

/// Тело пакета после 4-байтового заголовка и adaptation field.
fn payload_of(p: &[u8]) -> Option<&[u8]> {
    let afc = (p[3] >> 4) & 0x3;
    if afc == 0 {
        return None;
    }
    let mut off = 4usize;
    if afc == 2 || afc == 3 {
        let len = p[off] as usize; // adaptation_field_length
        off += 1 + len;
    }
    if afc == 1 || afc == 3 {
        Some(&p[off.min(TS_PACKET)..])
    } else {
        None
    }
}

/// Извлечь PMT PID из секции PAT (payload после pointer_field).
///
/// PAT-секция (индексы относительно начала секции):
///   0            table_id (0x00)
///   1..3         section_length (12 бит, считает байты ПОСЛЕ этого поля, включая CRC)
///   3..5         transport_stream_id
///   5            version
///   6            section_number
///   7            last_section_number
///   8..          записи программ (по 4 байта), затем CRC (4 байта)
fn parse_pat(payload: &[u8]) -> Option<u16> {
    let start = payload[0] as usize + 1;
    let sec = payload.get(start..)?;
    if sec.len() < 12 || sec[0] != 0x00 {
        return None;
    }
    let section_len = ((sec[1] as usize & 0x0F) << 8) | sec[2] as usize;
    // Полная длина секции = 3 + section_len. CRC занимает последние 4 байта,
    // поэтому записи идут до (3 + section_len - 4) = section_len - 1.
    let ents_end = section_len.saturating_sub(1).min(sec.len());
    let mut i = 8usize;
    while i + 4 <= ents_end {
        let pmt = ((sec[i + 2] as u16 & 0x1F) << 8) | sec[i + 3] as u16;
        if pmt != 0 {
            return Some(pmt);
        }
        i += 4;
    }
    None
}

/// Извлечь (PID аудио, stream_type) из секции PMT.
///
/// PMT-секция:
///   0            table_id (0x02)
///   1..3         section_length
///   3..5         program_number
///   5            version
///   6..8         section_number / last_section_number
///   8..10        PCR_PID
///   10..12       program_info_length
///   12..         program descriptors (program_info_length байт)
///   затем        потоковые записи: stream_type(1) + reserved/PID(2) + ES_info_len(2) + ES_info
///   последние 4  CRC
fn parse_pmt(payload: &[u8]) -> Option<(u16, u8)> {
    let start = payload[0] as usize + 1;
    let sec = payload.get(start..)?;
    if sec.len() < 16 || sec[0] != 0x02 {
        return None;
    }
    let section_len = ((sec[1] as usize & 0x0F) << 8) | sec[2] as usize;
    let prog_info_len = ((sec[10] as usize & 0x0F) << 8) | sec[11] as usize;
    let mut i = 12 + prog_info_len;
    // Полная длина секции = 3 + section_len, минус CRC(4) => записи до section_len - 1.
    let ents_end = section_len.saturating_sub(1).min(sec.len());
    while i + 5 <= ents_end {
        let stream_type = sec[i];
        let pid = ((sec[i + 1] as u16 & 0x1F) << 8) | sec[i + 2] as u16;
        let es_len = ((sec[i + 3] as usize & 0x0F) << 8) | sec[i + 4] as usize;
        if is_audio(stream_type) {
            return Some((pid, stream_type));
        }
        i += 5 + es_len;
    }
    None
}

fn is_audio(st: u8) -> bool {
    st == STREAM_MP3 || st == STREAM_MP3_2 || st == STREAM_AAC
}

/// Срезать PES-заголовок, вернуть полезные данные.
fn strip_pes_header(payload: &[u8]) -> Result<Vec<u8>, String> {
    if payload.len() < 9 {
        return Ok(payload.to_vec());
    }
    // start code 0x00 0x00 0x01
    if payload[0] != 0x00 || payload[1] != 0x00 || payload[2] != 0x01 {
        return Ok(payload.to_vec());
    }
    let header_data_len = payload[8] as usize;
    let off = 9 + header_data_len;
    Ok(payload[off.min(payload.len())..].to_vec())
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use std::{cell::Cell, time::Duration};

    #[test]
    fn recovered_segment_is_returned_after_one_retry() {
        let mut calls = 0;
        let mut waits = vec![];
        let bytes = retry_segment(|| {
            calls += 1;
            if calls == 1 { Err("curl exit 7".into()) } else { Ok(vec![0x47]) }
        }, &|| false, |delay| waits.push(delay)).unwrap();
        assert_eq!(bytes, Some(vec![0x47]));
        assert_eq!(calls, 2);
        assert_eq!(waits, [Duration::from_millis(250)]);
    }

    #[test]
    fn permanent_outage_stops_after_three_attempts() {
        let mut calls = 0;
        let mut waits = vec![];
        let err = retry_segment(|| {
            calls += 1;
            Err("curl exit 7".into())
        }, &|| false, |delay| waits.push(delay)).unwrap_err();
        assert_eq!(calls, 3);
        assert_eq!(waits, [Duration::from_millis(250), Duration::from_millis(750)]);
        assert_eq!(err, "curl exit 7");
    }

    #[test]
    fn cancellation_during_backoff_does_not_make_another_request() {
        let cancelled = Cell::new(false);
        let mut calls = 0;
        let result = retry_segment(|| {
            calls += 1;
            Err("curl exit 7".into())
        }, &|| cancelled.get(), |_| cancelled.set(true)).unwrap();
        assert!(result.is_none());
        assert_eq!(calls, 1);
    }

    #[test]
    fn resume_at_saved_position_picks_failed_segment_with_variable_durations() {
        let pl = parse_hls("https://cdn.invalid/music.m3u8", b"#EXTM3U\n#EXTINF:4.7,\ns0.ts\n#EXTINF:6.14,\ns1.ts\n#EXTINF:5,\ns2.ts\n").unwrap();
        let position = pl.segment_start(2);
        assert!((position - 10.84).abs() < 0.0001);
        assert_eq!(pl.segment_at(position), 2);
        assert_eq!(pl.segment_at(position - 0.001), 1);
        assert_eq!(pl.segment_at(1.0), 0);
    }
}
