//! VK Audio API: поиск треков, музыка пользователя, проверка токена.
//! Повторяет вызовы Python-библиотеки vkpymusic (VkMobileClient-параметры).

use serde_json::{Map, Value};
use std::collections::HashSet;

const BASE: &str = "https://api.vk.com/method/";
const V: &str = "5.131";

#[derive(Clone, Debug)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub url: String,
    pub duration: u64,
    /// URL обложки трека (пустая строка, если недоступна).
    pub cover: String,
}

/// Ошибка VK API, чтобы вернуть понятный ответ модели.
#[derive(Debug)]
pub struct VkError(pub String);

impl std::fmt::Display for VkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

fn query(params: &[(&str, String)]) -> String {
    let mut parts = vec![
        "https=1".to_string(),
        "lang=ru".to_string(),
        "extended=1".to_string(),
    ];
    parts.extend(
        params
            .iter()
            .map(|(k, v)| format!("{}={}", k, urlencode(v))),
    );
    parts.push(format!("v={}", V));
    parts.join("&")
}

pub(crate) fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Выполнить GET-запрос к методу VK через curl_chrome110 и вернуть тело `response`.
/// Используем бандл-бинарь с отпечатком Chrome 110, как в TokenReceiver
/// (curl_cffi impersonate="chrome110"): иначе VK отвечает «неподдерживаемое
/// приложение».
fn api_get(token: &str, method: &str, params: &[(&str, String)]) -> Result<Value, VkError> {
    let mut q = query(params);
    q.push_str(&format!("&access_token={}", urlencode(token)));
    let url = format!("{}{}?{}", BASE, method, q);

    let body = crate::curl::get_text(&url).map_err(VkError)?;
    let data: Value = serde_json::from_str(&body).map_err(|e| VkError(format!("JSON: {e}")))?;

    if let Some(err) = data.get("error") {
        let code = err
            .get("error_code")
            .and_then(Value::as_i64)
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into());
        let msg = err
            .get("error_msg")
            .and_then(Value::as_str)
            .unwrap_or("неизвестно");
        return Err(VkError(format!("VK ошибка {}: {}", code, msg)));
    }
    Ok(data.get("response").cloned().unwrap_or(Value::Null))
}

/// Поиск треков по тексту запроса.
pub fn search(token: &str, query: &str, count: u32) -> Result<Vec<Track>, VkError> {
    let resp = api_get(
        token,
        "audio.search",
        &[
            ("q", query.to_string()),
            ("count", count.to_string()),
            ("offset", "0".into()),
            ("sort", "0".into()),
            ("autocomplete", "1".into()),
        ],
    )?;
    let items = resp
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(items.iter().filter_map(track_from).collect())
}

/// Треки пользователя по его числовому id.
pub fn user_music(token: &str, user_id: &str, count: u32) -> Result<Vec<Track>, VkError> {
    let resp = api_get(
        token,
        "audio.get",
        &[
            ("owner_id", user_id.to_string()),
            ("count", count.to_string()),
            ("offset", "0".into()),
        ],
    )?;
    let items = resp
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(items.iter().filter_map(track_from).collect())
}

/// Проверка токена: имя и фамилия профиля.
pub fn check_token(token: &str) -> Result<String, VkError> {
    let resp = api_get(token, "account.getProfileInfo", &[])?;
    let first = resp.get("first_name").and_then(Value::as_str).unwrap_or("");
    let last = resp.get("last_name").and_then(Value::as_str).unwrap_or("");
    let name = format!("{} {}", first, last).trim().to_string();
    Ok(if name.is_empty() {
        "токен действителен".into()
    } else {
        name
    })
}

fn track_from(v: &Value) -> Option<Track> {
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let artist = v
        .get("artist")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = v
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if title.is_empty() || url.is_empty() {
        return None;
    }
    // У VK-трека нет стабильного числового id в audio.search; генерируем его из
    // owner_id и id, если доступны, иначе из title+artist (уникальный ключ).
    let id = v
        .get("id")
        .and_then(Value::as_u64)
        .map(|i| i.to_string())
        .unwrap_or_else(|| format!("{}|{}", artist, title));
    // Обложка трека: VK отдаёт её в альбоме (`album.thumb.photo_...`) либо в
    // списке `track_covers`. Забираем наибольшую доступную версию.
    let cover = v
        .get("album")
        .and_then(|a| a.get("thumb"))
        .and_then(Value::as_object)
        .or_else(|| {
            v.get("track_covers")
                .and_then(Value::as_array)
                .and_then(|c| c.first())
                .and_then(Value::as_object)
        })
        .and_then(cover_url)
        .unwrap_or_default();
    Some(Track {
        id,
        title,
        artist,
        url,
        duration: v.get("duration").and_then(Value::as_u64).unwrap_or(0),
        cover,
    })
}

/// Выбрать наибольший из вариантов обложки `photo_<размер>` (чем больше ключ, тем больше фото).
fn cover_url(thumb: &Map<String, Value>) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    for (k, val) in thumb {
        if let Some(size) = k
            .strip_prefix("photo_")
            .and_then(|s| s.parse::<u64>().ok())
        {
            if let Some(url) = val.as_str() {
                if best.as_ref().map(|(s, _)| size > *s).unwrap_or(true) {
                    best = Some((size, url.to_string()));
                }
            }
        }
    }
    best.map(|(_, url)| url)
}

/// Отформатированный список треков для голосового ответа.
pub fn format_tracks(tracks: &[Track], limit: usize) -> String {
    if tracks.is_empty() {
        return "Ничего не найдено.".to_string();
    }
    let mut out = Vec::new();
    for (i, t) in tracks.iter().take(limit).enumerate() {
        out.push(format!("{}. {} - {}", i + 1, t.artist, t.title));
    }
    out.join("; ")
}

/// Собрать очередь популярных треков по запросу (обычно — название артиста).
/// Ищет `count` треков, оставляет те, чей исполнитель содержит `query` (как
/// подстроку, регистронезависимо), убирает дубликаты по id и возвращает до
/// `limit` уникальных треков — это и есть очередь «популярное исполнителя».
pub fn popular_tracks(
    token: &str,
    query: &str,
    count: u32,
    limit: usize,
) -> Result<Vec<Track>, VkError> {
    if count == 0 {
        return Ok(Vec::new());
    }
    // Ищем с запасом, чтобы после фильтрации по исполнителю и дедупликации
    // осталось достаточно треков.
    let resp = api_get(
        token,
        "audio.search",
        &[
            ("q", query.to_string()),
            ("count", count.to_string()),
            ("offset", "0".into()),
            ("sort", "0".into()),
            ("autocomplete", "1".into()),
        ],
    )?;
    let items = resp
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let q = query.to_lowercase();
    let mut seen = HashSet::new();
    let mut out: Vec<Track> = Vec::new();
    for v in items.iter().filter_map(track_from) {
        if out.len() >= limit {
            break;
        }
        // Отсекаем треки других исполнителей (в выдаче бывает микс).
        if !v.artist.to_lowercase().contains(&q) {
            continue;
        }
        if !seen.insert(v.id.clone()) {
            continue;
        }
        out.push(v);
    }
    Ok(out)
}

/// Собрать настройки токена из мапы настроек.
pub fn token_from(settings: &Map<String, Value>) -> Option<String> {
    settings
        .get("token")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
