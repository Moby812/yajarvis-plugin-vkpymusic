//! VK Audio API: поиск треков, музыка пользователя, проверка токена.
//! Повторяет вызовы Python-библиотеки vkpymusic (VkMobileClient-параметры).

use serde_json::{Map, Value};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const BASE: &str = "https://api.vk.com/method/";
const V: &str = "5.131";

#[derive(Clone, Debug)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    /// Название альбома (VK `album.title`, пустая строка если нет).
    pub album: String,
    pub url: String,
    pub duration: u64,
    /// URL обложки трека (пустая строка, если недоступна).
    pub cover: String,
    pub ring_cover: String,
    /// Владелец трека (VK `owner_id`), нужен для лайков/сохранения.
    pub owner_id: i64,
    /// ID аудиозаписи (VK `id`), нужен для лайков/сохранения.
    pub audio_id: i64,
    /// Жанр трека (VK `genre_id`), нужен для фильтрации по жанру.
    pub genre: i64,
    /// «Понравившийся» ли трек (в «Моих аудиозаписях»). Несётся в самом треке,
    /// чтобы статус сохранялся при авто-переходе по очереди, а не только для
    /// первого трека.
    pub liked: bool,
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
    api_get_with(token, method, params, crate::curl::get_text)
}

fn api_get_with(
    token: &str, method: &str, params: &[(&str, String)],
    fetch: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Value, VkError> {
    let mut q = query(params);
    q.push_str(&format!("&access_token={}", urlencode(token)));
    let url = format!("{}{}?{}", BASE, method, q);

    let body = fetch(&url).map_err(VkError)?;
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
        let mut safe = msg.to_owned();
        for secret in std::iter::once(token).chain(
            params.iter().filter(|(k, _)| *k == "access_key").map(|(_, v)| v.as_str())
        ).filter(|s| !s.is_empty()) {
            safe = safe.replace(secret, "[скрыто]").replace(&urlencode(secret), "[скрыто]");
        }
        return Err(VkError(format!("VK ошибка {}: {}", code, safe)));
    }
    Ok(data.get("response").cloned().unwrap_or(Value::Null))
}

/// Достать массив треков из ответа метода, который кладёт их в `response.items`
/// (как `audio.search`, `audio.get`), и преобразовать в `Vec<Track>`.
fn items_from(resp: &Value) -> Vec<Track> {
    resp.get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(track_from)
        .collect()
}

/// Поиск треков по тексту запроса.
pub fn search(token: &str, query: &str, count: u32) -> Result<Vec<Track>, VkError> {
    search_with(token, query, count, crate::curl::get_text)
}

pub(crate) fn search_for_player(token: &str, query: &str) -> Result<Vec<Track>, VkError> {
    search_with(token, query, 30, |url| crate::curl::get_text_limited(url, 20))
}

fn search_with(
    token: &str, query: &str, count: u32,
    fetch: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Vec<Track>, VkError> {
    let resp = api_get_with(
        token,
        "audio.search",
        &[
            ("q", query.to_string()),
            ("count", count.to_string()),
            ("offset", "0".into()),
            ("sort", "2".into()),
            ("autocomplete", "1".into()),
        ],
        fetch,
    )?;
    Ok(items_from(&resp))
}

/// Сопоставить текстовый запрос жанра с официальным `genre_id` VK Audio API.
///
/// Используется как в `audio.getPopular(genre_id=...)`, так и в поле `genre_id`
/// объектов треков (например: 1 — Rock, 10 — Drum & Bass, 16 — Classical,
/// 21 — Alternative, 1001 — Jazz & Blues).
pub fn genre_id(query: &str) -> Option<i64> {
    let q = query.trim().to_lowercase();
    let map: &[(&str, i64)] = &[
        ("рок", 1),
        ("rock", 1),
        ("рок-н-ролл", 1),
        ("рок-н-рол", 1),
        ("рокнролл", 1),
        ("рок-н-рольный", 1),
        ("rock-n-roll", 1),
        ("rock and roll", 1),
        ("rock'n'roll", 1),
        ("поп", 2),
        ("pop", 2),
        ("эстрада", 2),
        ("рэп", 3),
        ("реп", 3),
        ("хип-хоп", 3),
        ("хип хоп", 3),
        ("hip-hop", 3),
        ("hip hop", 3),
        ("rap", 3),
        ("лаунж", 4),
        ("lounge", 4),
        ("easy listening", 4),
        ("хаус", 5),
        ("house", 5),
        ("клубная", 5),
        ("танцевальная", 5),
        ("dance", 5),
        ("инструментал", 6),
        ("instrumental", 6),
        ("метал", 7),
        ("металл", 7),
        ("metal", 7),
        ("дабстеп", 8),
        ("dubstep", 8),
        ("драм-н-бейс", 10),
        ("drum and bass", 10),
        ("dnb", 10),
        ("транс", 11),
        ("trance", 11),
        ("шансон", 12),
        ("chanson", 12),
        ("этно", 13),
        ("фолк", 13),
        ("folk", 13),
        ("world", 13),
        ("акустика", 14),
        ("вокал", 14),
        ("acoustic", 14),
        ("регги", 15),
        ("reggae", 15),
        ("классика", 16),
        ("классическая", 16),
        ("classical", 16),
        ("инди", 17),
        ("indie", 17),
        ("речь", 19),
        ("разговорное", 19),
        ("speech", 19),
        ("альтернатива", 21),
        ("alternative", 21),
        ("панк", 21),
        ("punk", 21),
        ("электро", 22),
        ("электронная", 22),
        ("electro", 22),
        ("диско", 22),
        ("disco", 22),
        ("техно", 22),
        ("techno", 22),
        ("джаз", 1001),
        ("jazz", 1001),
        ("блюз", 1001),
        ("blues", 1001),
    ];
    map.iter().find(|(name, _)| *name == q).map(|(_, id)| *id)
}

/// Популярные треки по жанру через `audio.getPopular`.
///
/// Формат ответа `audio.getPopular` нестабилен: он может вернуть объект
/// `{count, items}` (как `audio.search`) либо плоский массив треков с
/// `next_from` в конце. Распознаём оба варианта. Метод доступен не для всех
/// токенов — может вернуть пусто, тогда вызывающий использует фолбэк-поиск.
pub fn popular_by_genre(token: &str, genre: i64, count: u32) -> Result<Vec<Track>, VkError> {
    let resp = api_get(
        token,
        "audio.getPopular",
        &[
            ("genre_id", genre.to_string()),
            ("count", count.to_string()),
            ("offset", "0".into()),
            ("only_eng", "0".into()),
        ],
    )?;
    let tracks = match &resp {
        Value::Object(_) => items_from(&resp),
        Value::Array(a) => a
            .iter()
            .filter(|v| v.is_object())
            .cloned()
            .filter_map(|v| track_from(&v))
            .collect(),
        _ => Vec::new(),
    };
    Ok(tracks)
}

/// Собрать очередь треков для запроса жанра («включи джаз»).
///
/// Берём «настоящий» жанровый раздел через `audio.getPopular`. Пустой список —
/// это корректный результат (жанр ничего не вернул), без фолбэка на текстовый
/// поиск: он подхватывает случайные треки, просто содержащие слово запроса.
pub fn genre_tracks(token: &str, query: &str, count: u32, limit: usize) -> Result<Vec<Track>, VkError> {
    let Some(genre) = genre_id(query) else {
        return Ok(Vec::new());
    };

    let popular = popular_by_genre(token, genre, count)?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in popular {
        if seen.insert(t.id.clone()) {
            out.push(t);
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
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
    Ok(items_from(&resp))
}

const LIBRARY_PAGE_SIZE: usize = 100;
const LIBRARY_MAX_ITEMS: usize = 600;
const LIBRARY_BUDGET: Duration = Duration::from_secs(22);

#[derive(Clone)]
pub(crate) struct Playlist {
    owner: i64,
    id: i64,
    access_key: String,
    pub(crate) title: String,
    pub(crate) author: String,
    pub(crate) cover: String,
    pub(crate) count: Option<u64>,
}

impl Playlist {
    pub(crate) fn key(&self) -> String {
        format!("vkpl:{}:{}", self.owner, self.id)
    }

    fn item_args(&self) -> Vec<(&'static str, String)> {
        let mut args = vec![("owner_id", self.owner.to_string()), ("playlist_id", self.id.to_string())];
        if !self.access_key.is_empty() {
            args.push(("access_key", self.access_key.clone()));
        }
        args
    }
}

#[derive(Clone)]
pub(crate) struct LibraryPage<T> {
    pub(crate) entries: Vec<T>,
    pub(crate) partial: bool,
}

fn number(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

pub(crate) fn playlist_from(v: &Value) -> Option<Playlist> {
    let owner = v.get("owner_id").and_then(number).filter(|n| *n != 0)?;
    let id = v.get("id").or_else(|| v.get("playlist_id")).and_then(number).filter(|n| *n >= 0)?;
    let title = v.get("title").and_then(Value::as_str)?.trim();
    if title.is_empty() { return None; }
    let cover = ["photo", "thumb", "cover"]
        .iter()
        .filter_map(|k| v.get(k))
        .find_map(|p| p.as_object().and_then(cover_url).or_else(|| p.as_str().map(str::to_owned)))
        .unwrap_or_default();
    Some(Playlist {
        owner, id, cover,
        title: title.into(),
        access_key: v.get("access_key").and_then(Value::as_str).unwrap_or("").into(),
        author: v.get("author").and_then(Value::as_str).unwrap_or("").into(),
        count: v.get("count").and_then(number).and_then(|n| u64::try_from(n).ok()),
    })
}

fn library_get(
    token: &str, method: &str, params: &[(&str, String)], deadline: Instant,
) -> Result<Value, VkError> {
    let left = deadline.saturating_duration_since(Instant::now()).as_secs();
    if left == 0 { return Err(VkError("VK не успел вернуть медиатеку.".into())); }
    api_get_with(token, method, params, |url| crate::curl::get_text_limited(url, left))
}

fn read_library_pages<T>(
    mut fetch: impl FnMut(usize, usize) -> Result<Value, VkError>,
    mut decode: impl FnMut(&Value) -> Option<T>,
) -> Result<LibraryPage<T>, VkError> {
    let mut offset = 0;
    let mut entries = Vec::new();
    loop {
        let count = LIBRARY_PAGE_SIZE.min(LIBRARY_MAX_ITEMS - offset);
        let response = fetch(offset, count)?;
        let rows = response.get("items").and_then(Value::as_array).or_else(|| response.as_array())
            .ok_or_else(|| VkError("VK вернул неизвестный формат списка.".into()))?;
        let visible = rows.len().min(count);
        entries.extend(rows.iter().take(visible).filter_map(&mut decode));
        offset += visible;
        let total = response.get("count").and_then(number).and_then(|n| usize::try_from(n).ok());
        let more = visible != 0 && (rows.len() > count || total.map_or(visible == count, |n| offset < n));
        if !more || offset == LIBRARY_MAX_ITEMS {
            return Ok(LibraryPage { entries, partial: more });
        }
    }
}

pub(crate) fn current_user_id(token: &str, deadline: Instant) -> Result<i64, VkError> {
    library_get(token, "users.get", &[], deadline)?
        .as_array().and_then(|v| v.first()).and_then(|v| v.get("id")).and_then(number)
        .filter(|n| *n > 0).ok_or_else(|| VkError("VK не вернул ID текущего пользователя.".into()))
}

pub(crate) fn saved_playlists(token: &str) -> Result<LibraryPage<Playlist>, VkError> {
    let deadline = Instant::now() + LIBRARY_BUDGET;
    let user = current_user_id(token, deadline)?;
    let mut seen = HashSet::new();
    read_library_pages(
        |offset, count| library_get(token, "audio.getPlaylists", &[
            ("owner_id", user.to_string()), ("offset", offset.to_string()), ("count", count.to_string()),
        ], deadline),
        |row| playlist_from(row).filter(|p| seen.insert(p.key())),
    )
}

fn playlist_track(v: &Value) -> Option<Track> {
    track_from(v).map(with_catalog_id)
}

pub(crate) fn track_id(owner: i64, audio: i64, artist: &str, title: &str) -> String {
    if owner != 0 && audio > 0 {
        format!("vktrack:{owner}:{audio}")
    } else if audio > 0 {
        audio.to_string()
    } else {
        format!("{artist}|{title}")
    }
}

impl Track {
    /// Старые панели хранят owner_audio или только число. Сам кеш всегда
    /// использует полный ключ, а не его сокращённый вариант.
    pub(crate) fn matches_id(&self, id: &str) -> bool {
        if self.id == id { return true; }
        if self.audio_id <= 0 { return false; }
        let (owner, audio) = match id.split_once('_') {
            Some((owner, audio)) => (owner.parse::<i64>().ok(), audio),
            None => (Some(self.owner_id), id),
        };
        owner == Some(self.owner_id) && audio.parse::<i64>() == Ok(self.audio_id)
    }
}

pub(crate) fn with_catalog_id(mut t: Track) -> Track {
    t.id = track_id(t.owner_id, t.audio_id, &t.artist, &t.title);
    t
}

pub(crate) fn playlist_tracks(token: &str, p: &Playlist) -> Result<LibraryPage<Track>, VkError> {
    let deadline = Instant::now() + LIBRARY_BUDGET;
    read_library_pages(|offset, count| {
        let mut args = p.item_args();
        args.push(("offset", offset.to_string()));
        args.push(("count", count.to_string()));
        library_get(token, "audio.get", &args, deadline)
    }, playlist_track)
}

pub(crate) fn saved_audio(token: &str) -> Result<LibraryPage<Track>, VkError> {
    let deadline = Instant::now() + LIBRARY_BUDGET;
    let mut seen = HashSet::new();
    read_library_pages(
        |offset, count| library_get(token, "audio.get", &[
            ("offset", offset.to_string()), ("count", count.to_string()),
        ], deadline),
        |row| {
            let mut track = playlist_track(row)?;
            track.liked = true;
            seen.insert(track.id.clone()).then_some(track)
        },
    )
}

/// Понравившиеся треки текущего пользователя («Мои аудиозаписи»).
/// `audio.get` без `owner_id` возвращает треки авторизованного пользователя —
/// это те, что добавлены в «Мою музыку» через `audio.add` (т.е. лайкнутые).
pub fn liked_music(token: &str, count: u32) -> Result<Vec<Track>, VkError> {
    let resp = api_get(
        token,
        "audio.get",
        &[
            ("count", count.to_string()),
            ("offset", "0".into()),
        ],
    )?;
    Ok(items_from(&resp))
}

/// Проверить, лайкнут ли трек, по его исходным `owner_id`+`audio_id`.
///
/// В отличие от сверки с «Моими аудиозаписями», `likes.isLiked` проверяет
/// именно исходную запись трека из поиска. Это надёжно, потому что при
/// добавлении в библиотеку VK выдаёт треку другой идентификатор, и сверка по
/// `audio_id` не находила бы совпадение.
pub fn is_liked(token: &str, track: &Track) -> Result<bool, VkError> {
    if track.owner_id == 0 || track.audio_id == 0 {
        return Ok(false);
    }
    let resp = api_get(
        token,
        "likes.isLiked",
        &[
            ("type", "audio".to_string()),
            ("owner_id", track.owner_id.to_string()),
            ("item_id", track.audio_id.to_string()),
        ],
    )?;
    Ok(resp
        .get("liked")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0)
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
    // Извлекаем реальный VK-идентификатор трека (если есть): owner_id и id.
    let owner_id = v.get("owner_id").and_then(Value::as_i64).unwrap_or(0);
    let audio_id = v.get("id").and_then(Value::as_i64).unwrap_or(0);
    // Если числового id нет, генерируем стабильный ключ из title+artist.
    let id = track_id(owner_id, audio_id, &artist, &title);
    let (cover, ring_cover) = track_covers(v);
    let album = track_album(v);
    Some(Track {
        id,
        title,
        artist,
        album,
        url,
        duration: v.get("duration").and_then(Value::as_u64).unwrap_or(0),
        cover,
        ring_cover,
        owner_id,
        audio_id,
        genre: v.get("genre_id").and_then(Value::as_i64).unwrap_or(0),
        liked: false,
    })
}

/// Признак того, что VK-ошибка — это «доступ запрещён» (код 15).
/// На такие треки VK не даёт лайкнуть/сохранить, и это не сбой, а ограничение
/// конкретного трека (сообщество, эксклюзив, недоступность для токена).
fn is_access_denied(e: &VkError) -> bool {
    e.0.contains("ошибка 15")
        || e.0.contains("error 15")
        || e.0.to_lowercase().contains("access denied")
}

/// Лайк относится к исходному треку, удалять можно только свою копию.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LikeTarget {
    pub original: (i64, i64),
    pub user: Option<i64>,
    pub copy: Option<i64>,
}

impl LikeTarget {
    pub fn new(track: &Track, user: Option<i64>) -> Self {
        Self {
            original: (track.owner_id, track.audio_id),
            user,
            copy: (user == Some(track.owner_id)).then_some(track.audio_id),
        }
    }
}

// Подпись ссылки и сервер CDN могут меняться. У разных версий песни
// может быть одна обложка альбома, поэтому сравниваем путь к самому аудио.
fn audio_path(url: &str) -> Option<&str> {
    let url = url.split(['?', '#']).next()?;
    let url = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = url.split_once('/')?;
    if host.is_empty() || path.is_empty() || path.ends_with('/') { return None; }
    if matches!(path, "index.m3u8" | "playlist.m3u8" | "audio.mp3") { return None; }
    Some(path)
}

fn same_recording(track: &Track, row: &Value) -> bool {
    if row["duration"].as_u64() != Some(track.duration)
        || row["artist"].as_str().map(str::trim) != Some(track.artist.trim())
        || row["title"].as_str().map(str::trim) != Some(track.title.trim())
    {
        return false;
    }
    audio_path(&track.url).is_some_and(|path| row["url"].as_str().and_then(audio_path) == Some(path))
}

// Ищем старую копию без кеширования всей медиатеки. Незавершённый поиск
// не доказывает уникальность, даже если на первой странице было совпадение.
fn find_old_copy(
    track: &Track, user: i64, mut fetch: impl FnMut(usize) -> Option<Value>,
) -> Option<i64> {
    audio_path(&track.url)?;
    if track.duration == 0 || track.artist.trim().is_empty() || track.title.trim().is_empty() {
        return None;
    }
    let mut found = None;
    let mut offset = 0;
    let mut total = None;
    loop {
        let response = fetch(offset)?;
        let rows = response["items"].as_array()?;
        let count = usize::try_from(number(&response["count"])?).ok()?;
        if count > 10_000 || total.is_some_and(|n| n != count) || rows.is_empty()
            || rows.len() > LIBRARY_PAGE_SIZE || offset + rows.len() > count
        {
            return None;
        }
        total = Some(count);
        for row in rows {
            if number(&row["owner_id"]) == Some(user) && same_recording(track, row) {
                if found.is_some() { return None; }
                found = Some(number(&row["id"]).filter(|id| *id > 0)?);
            }
        }
        offset += rows.len();
        if offset == count { return found; }
    }
}

pub(crate) fn old_copy(token: &str, track: &Track, user: i64) -> Option<i64> {
    let deadline = Instant::now() + Duration::from_secs(5);
    find_old_copy(track, user, |offset| {
        library_get(token, "audio.get", &[
            ("owner_id", user.to_string()), ("offset", offset.to_string()),
            ("count", LIBRARY_PAGE_SIZE.to_string()),
        ], deadline).ok()
    })
}

pub fn set_like(token: &str, track: &Track, liked: bool) -> Result<bool, VkError> {
    let user = current_user_id(token, Instant::now() + Duration::from_secs(5)).ok();
    let mut target = LikeTarget::new(track, user);
    if !liked && target.copy.is_none() && let Some(user) = user {
        target.copy = old_copy(token, track, user);
    }
    set_like_with_saved(token, target, liked).map(|_| liked)
}

pub(crate) fn set_like_with_saved(
    token: &str, target: LikeTarget, liked: bool,
) -> Result<Option<i64>, VkError> {
    let deadline = Instant::now() + Duration::from_secs(9);
    change_like(target, liked, |method, params| {
        let left = deadline.saturating_duration_since(Instant::now()).as_secs();
        if left == 0 { return Err(VkError("VK не успел подтвердить операцию.".into())); }
        api_get_with(token, method, params, |url| crate::curl::get_text_limited(url, left))
    })
}

fn change_like(
    target: LikeTarget, liked: bool,
    mut call: impl FnMut(&str, &[(&str, String)]) -> Result<Value, VkError>,
) -> Result<Option<i64>, VkError> {
    let LikeTarget { original: (owner, audio), user, copy: saved_id } = target;
    if owner == 0 || audio <= 0 {
        return Err(VkError("У трека нет идентификатора VK, поставить лайк нельзя.".into()));
    }
    let params = [
        ("type", "audio".to_owned()),
        ("owner_id", owner.to_string()),
        ("item_id", audio.to_string()),
    ];
    if !liked {
        let user = user.filter(|id| *id > 0)
            .ok_or_else(|| VkError("Не удалось проверить владельца «Моей музыки». Повторите ещё раз.".into()))?;
        let marked = match call("likes.delete", &params) {
            Ok(_) => true,
            // Некоторые записи VK позволяет только сохранить, без likes.add.
            Err(e) if saved_id.is_some() && is_access_denied(&e) => false,
            Err(e) => return Err(e),
        };
        if let Some(copy) = saved_id.filter(|id| *id > 0) {
            let result = call("audio.delete", &[
                ("owner_id", user.to_string()),
                ("audio_id", copy.to_string()),
            ]);
            match result {
                Ok(v) if v == true || number(&v) == Some(1) => {}
                _ if marked => return Err(VkError(
                    "Лайк снят, но VK не подтвердил удаление песни из «Моей музыки». Повторите удаление.".into(),
                )),
                _ => return Err(VkError("VK не подтвердил удаление песни из «Моей музыки».".into())),
            }
        }
        return Ok(None);
    }

    // VK иногда разрешает сохранить трек, но запрещает поставить отметку.
    let marked = match call("likes.add", &params) {
        Ok(_) => true,
        Err(e) if saved_id.is_none() && is_access_denied(&e) => false,
        Err(e) => return Err(e),
    };
    if saved_id.is_some() { return Ok(saved_id); }
    let saved = call("audio.add", &[
        ("audio_id", audio.to_string()),
        ("owner_id", owner.to_string()),
    ]).and_then(|v| {
        number(&v).or_else(|| number(&v["id"])).or_else(|| number(&v["audio_id"]))
            .filter(|id| *id > 0)
            .ok_or_else(|| VkError("VK не подтвердил добавление трека.".into()))
    });
    saved.map(Some).map_err(|e| {
        let reason = if is_access_denied(&e) {
            "VK не разрешает сохранить этот трек.".to_owned()
        } else {
            e.to_string()
        };
        if marked {
            VkError(format!("Лайк поставлен, но добавление в «Мою музыку» не подтверждено. {reason}"))
        } else {
            VkError(reason)
        }
    })
}

/// Выбрать наибольший из вариантов обложки `photo_<размер>` (чем больше ключ, тем больше фото).
fn photos(thumb: &Map<String, Value>) -> impl Iterator<Item = (u64, &str)> {
    thumb.iter().filter_map(|(key, value)| {
        let size = key.strip_prefix("photo_")?.parse::<u64>().ok()?;
        let url = value.as_str()?;
        (size > 0 && !url.trim().is_empty()).then_some((size, url))
    })
}

fn cover_url(thumb: &Map<String, Value>) -> Option<String> {
    photos(thumb).max_by_key(|&(size, _)| size).map(|(_, url)| url.to_owned())
}

// Параметр размера может отличаться от имени поля. Подписанный URL не меняем.
fn photo_size(field_size: u64, url: &str) -> u64 {
    url.split_once('?')
        .and_then(|(_, query)| query.split('#').next())
        .and_then(|query| query.split('&').find_map(|part| part.strip_prefix("size=")))
        .and_then(|size| size.split_once('x'))
        .and_then(|(w, h)| Some(w.parse::<u64>().ok()?.max(h.parse::<u64>().ok()?)))
        .filter(|&size| size > 0)
        .unwrap_or(field_size)
}

pub(crate) fn track_album(v: &Value) -> String {
    v.get("album")
        .and_then(|a| a.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

pub(crate) fn track_covers(v: &Value) -> (String, String) {
    let album = v.get("album").and_then(|a| a.get("thumb")).and_then(Value::as_object);
    let extra = v.get("track_covers").and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_object);
    // Ядро YaJarvis (music_art.rs) само скачивает и декодирует обложки до 2400×2400 px.
    // Используем URL того же оригинала, который показывает веб-плеер.
    let Some((size, cover)) = album.into_iter().chain(extra)
        .find_map(|thumb| photos(thumb).max_by_key(|&(size, _)| size))
    else {
        return (String::new(), String::new());
    };
    let ring = if photo_size(size, cover) <= 2400 {
        cover.to_owned()
    } else {
        String::new()
    };
    (cover.to_owned(), ring)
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

/// Результат поиска для воспроизведения: список треков и признак того, что
/// запрос был конкретной песней (а не артистом).
pub struct PlayResult {
    /// Очередь треков (первый — тот, что играет сразу).
    pub tracks: Vec<Track>,
    /// `true`, если запрос указывал на конкретную песню (название трека
    /// содержится в запросе) — тогда очередь не нужна, играем один трек.
    pub specific: bool,
}

/// Нормализовать строку для сопоставления поисковых запросов:
/// нижний регистр, `ё` → `е`, разделители и пунктуация → одиночные пробелы.
fn normalize_search(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = true;
    for ch in s.chars().flat_map(char::to_lowercase) {
        let ch = if ch == 'ё' { 'е' } else { ch };
        if ch.is_alphanumeric() {
            out.push(ch);
            space = false;
        } else if !space {
            out.push(' ');
            space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Признак битой кодировки / кракозябр в тегах трека (например, `?4??4?...`,
/// `????????` или символы замены `\u{FFFD}`). Обычные названия с вопросами
/// вроде «Что такое осень?» или «Что? Где? Когда?» не считаются битыми.
fn is_garbled_text(s: &str) -> bool {
    if s.contains('\u{FFFD}') {
        return true;
    }
    let mut total = 0usize;
    let mut qmarks = 0usize;
    let mut letters = 0usize;
    let mut interleaved_q = 0usize;
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_whitespace() {
            continue;
        }
        total += 1;
        if ch == '?' {
            qmarks += 1;
            let prev_sep = i == 0 || chars[i - 1].is_whitespace();
            let next_alnum = chars.get(i + 1).is_some_and(|c| c.is_alphanumeric());
            if prev_sep || next_alnum {
                interleaved_q += 1;
            }
        } else if ch.is_alphabetic() {
            letters += 1;
        }
    }
    qmarks >= 3 && qmarks * 3 >= total && (qmarks >= letters || interleaved_q >= 2)
}

fn is_garbled_track(track: &Track, query: &str) -> bool {
    if query.contains('?') {
        return track.title.contains('\u{FFFD}') || track.artist.contains('\u{FFFD}');
    }
    is_garbled_text(&track.title) || is_garbled_text(&track.artist)
}

fn matches_all_words(haystack_words: &[&str], query_words: &[&str]) -> bool {
    if query_words.is_empty() {
        return false;
    }
    query_words.iter().all(|qw| {
        let long = qw.chars().count() >= 3;
        haystack_words
            .iter()
            .any(|hw| hw == qw || (long && hw.contains(qw)))
    })
}

fn select_play_result(query: &str, items: &[Value], limit: usize) -> PlayResult {
    let q_raw = query.trim().to_lowercase();
    let q_norm = normalize_search(query);
    let q_words: Vec<&str> = q_norm.split_whitespace().collect();

    let mut seen = HashSet::new();
    let mut tracks: Vec<Track> = Vec::new();
    for v in items.iter().filter_map(track_from) {
        if seen.insert(v.id.clone()) {
            tracks.push(v);
        }
    }

    // Определяем, конкретная ли это песня. Запрос — конкретный трек, если
    // название какой-то песни целиком содержится в запросе (например, запрос
    // «Кино Кукушка», трек «Кукушка»), и при этом запрос НЕ совпадает с
    // исполнителем. Иначе считаем запрос артистом/группой и собираем очередь.
    let mut artist_is_query = false;
    let mut has_song = false;
    for v in &tracks {
        if is_garbled_track(v, query) {
            continue;
        }
        let artist_norm = normalize_search(&v.artist);
        let title_norm = normalize_search(&v.title);
        if !artist_norm.is_empty() && !q_norm.is_empty() && artist_norm == q_norm {
            artist_is_query = true;
        }
        // Название трека целиком встречается в запросе; длина >= 3, чтобы не
        // ловить ложные совпадения вроде односимвольного «кино».
        if title_norm.chars().count() >= 3 && !q_norm.is_empty() && q_norm.contains(&title_norm) {
            has_song = true;
        }
    }
    // Конкретный трек: запрос содержит название песни и НЕ является просто
    // именем артиста. Для «Кино Кукушка» → has_song=true (title «кукушка» в
    // запросе), artist_is_query=false («кино» != «кино кукушка») → specific=true.
    // Для «Кино» → artist_is_query=true → specific=false (собираем очередь).
    let specific = has_song && !artist_is_query;

    // Ранжируем выдачу:
    // 1) чистые теги выше битой кодировки;
    // 2) совпадение фразы (artist / title / artist+title) выше совпадения по
    //    всем словам запроса, а оба выше fallback;
    // 3) внутри каждой группы официальные треки с обложкой идут раньше
    //    пользовательских заливок без обложки (с сохранением порядка VK).
    // Битые записи, не совпавшие с запросом, в fallback не попадают.
    let mut ranked: Vec<((bool, u8, bool), Track)> = Vec::with_capacity(tracks.len());
    for v in tracks {
        let garbled = is_garbled_track(&v, query);
        let artist_norm = normalize_search(&v.artist);
        let title_norm = normalize_search(&v.title);
        let combined_norm = match (artist_norm.is_empty(), title_norm.is_empty()) {
            (true, _) => title_norm.clone(),
            (_, true) => artist_norm.clone(),
            (false, false) => format!("{artist_norm} {title_norm}"),
        };
        let phrase_match = if !q_norm.is_empty() {
            artist_norm.contains(&q_norm)
                || title_norm.contains(&q_norm)
                || combined_norm.contains(&q_norm)
        } else if !q_raw.is_empty() {
            v.artist.to_lowercase().contains(&q_raw) || v.title.to_lowercase().contains(&q_raw)
        } else {
            false
        };
        let combined_words: Vec<&str> = combined_norm.split_whitespace().collect();
        let words_match = matches_all_words(&combined_words, &q_words);

        if garbled && !phrase_match && !words_match {
            continue;
        }

        let match_tier = if phrase_match {
            0
        } else if words_match {
            1
        } else {
            2
        };
        let no_cover = v.cover.is_empty();
        ranked.push(((garbled, match_tier, no_cover), v));
    }

    ranked.sort_by_key(|(key, _)| *key);
    let matched = ranked.into_iter().take(limit).map(|(_, t)| t).collect();

    PlayResult {
        tracks: matched,
        specific,
    }
}

/// Собрать очередь треков по запросу (обычно — название артиста).
/// Ищет `count` треков с сортировкой по популярности (`sort=2`), убирает
/// дубликаты по id и возвращает до `limit` уникальных треков: сначала точные
/// совпадения фразы и совпадения по всем словам запроса (с приоритетом треков
/// с обложкой официального каталога), затем чистый fallback без битых тегов.
///
/// Если запрос совпал с названием трека (какой-то `title` содержит `query`),
/// `specific` становится `true` — это значит, пользователь просил конкретную
/// песню, и очередь формировать не надо.
pub fn play_result(
    token: &str,
    query: &str,
    count: u32,
    limit: usize,
) -> Result<PlayResult, VkError> {
    play_result_with(token, query, count, limit, crate::curl::get_text)
}

fn play_result_with(
    token: &str,
    query: &str,
    count: u32,
    limit: usize,
    fetch: impl FnOnce(&str) -> Result<String, String>,
) -> Result<PlayResult, VkError> {
    if count == 0 {
        return Ok(PlayResult {
            tracks: Vec::new(),
            specific: false,
        });
    }
    let resp = api_get_with(
        token,
        "audio.search",
        &[
            ("q", query.to_string()),
            ("count", count.to_string()),
            ("offset", "0".into()),
            ("sort", "2".into()),
            ("autocomplete", "1".into()),
        ],
        fetch,
    )?;
    let items = resp
        .get("items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(select_play_result(query, &items, limit))
}

/// Собрать настройки токена из мапы настроек.
pub fn token_from(settings: &Map<String, Value>) -> Option<String> {
    settings
        .get("token")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}
#[cfg(test)]
mod library_tests {
    use super::*;
    use serde_json::json;

    fn original() -> LikeTarget {
        LikeTarget { original: (-7, 18), user: Some(10), copy: None }
    }

    #[test]
    fn shared_album_art_and_generic_urls_never_identify_a_copy() {
        let mut row = json!({"artist":"A","title":"B","duration":180,"id":909,"owner_id":10,
                             "url":"https://cdn.test/music/123/index.m3u8?key=old",
                             "album":{"thumb":{"photo_600":"https://cdn.test/album.jpg"}}});
        let mut track = track_from(&row).unwrap();
        assert!(!track.cover.is_empty());
        row["url"] = json!("https://cdn.test/music/456/index.m3u8");
        assert!(!same_recording(&track, &row));
        track.url = "https://cdn.test/index.m3u8?track=123".into();
        row["url"] = json!("https://cdn.test/index.m3u8?track=456");
        assert!(!same_recording(&track, &row));
    }

    #[test]
    fn old_copy_requires_a_unique_owned_recording_and_complete_pages() {
        let row = json!({"artist":"A","title":"B","duration":180,"id":909,"owner_id":10,
                         "url":"https://cdn.test/music/123/index.m3u8?key=old"});
        let mut track = track_from(&row).unwrap();
        track.owner_id = -7;
        track.audio_id = 18;
        track.url = "https://other.test/music/123/index.m3u8?key=new".into();
        let mut other = row.clone();
        other["id"] = json!(777);
        other["url"] = json!("https://cdn.test/music/456/index.m3u8");
        let fetch = |offset| Some(json!({"count":2,"items":[if offset == 0 { &other } else { &row }]}));
        assert_eq!(find_old_copy(&track, 10, fetch), Some(909));
        assert_eq!(find_old_copy(&track, 11, fetch), None);
        assert_eq!(find_old_copy(&track, 10, |offset| (offset == 0).then(|| json!({"count":2,"items":[row]}))), None);
        other["url"] = row["url"].clone();
        assert_eq!(find_old_copy(&track, 10, |_| Some(json!({"count":2,"items":[row,other]}))), None);
        track.duration += 1;
        assert!(!same_recording(&track, &row));
    }

    #[test]
    fn a_like_must_also_save_the_original_audio() {
        let mut calls = Vec::new();
        let copy = change_like(original(), true, |method, params| {
            calls.push(method.to_owned());
            assert!(params.contains(&("owner_id", "-7".into())));
            match method {
                "likes.add" => {
                    assert!(params.contains(&("item_id", "18".into())));
                    Ok(json!({"likes":1}))
                }
                "audio.add" => {
                    assert!(params.contains(&("audio_id", "18".into())));
                    Ok(json!(909))
                }
                _ => panic!("unexpected call {method}"),
            }
        }).unwrap();
        assert_eq!(calls, ["likes.add", "audio.add"]);
        assert_eq!(copy, Some(909));
        let target = LikeTarget { copy, ..original() };
        assert_eq!(change_like(target, true, |method, _| {
            assert_eq!(method, "likes.add");
            Ok(json!({"likes":1}))
        }).unwrap(), copy);
        calls.clear();
        let result = change_like(target, false, |method, params| {
            calls.push(method.to_owned());
            match method {
                "likes.delete" => {
                    assert!(params.contains(&("owner_id", "-7".into())));
                    assert!(params.contains(&("item_id", "18".into())));
                    Ok(json!({"likes":0}))
                }
                "audio.delete" => {
                    assert!(params.contains(&("owner_id", "10".into())));
                    assert!(params.contains(&("audio_id", "909".into())));
                    Ok(json!(1))
                }
                _ => panic!(),
            }
        }).unwrap();
        assert_eq!(calls, ["likes.delete", "audio.delete"]);
        assert_eq!(result, None);
    }

    #[test]
    fn unlike_requires_exact_copy_and_confirmed_delete() {
        change_like(original(), false, |method, _| {
            assert_eq!(method, "likes.delete");
            Ok(json!({"likes":0}))
        }).unwrap();
        let target = LikeTarget { copy: Some(909), ..original() };
        assert!(change_like(LikeTarget { user: None, ..target }, false, |_, _| panic!()).is_err());
        for result in [json!(false), json!(0), Value::Null] {
            let err = change_like(target, false, |method, _| match method {
                "likes.delete" => Ok(json!({"likes":0})),
                "audio.delete" => Ok(result.clone()),
                _ => panic!(),
            }).unwrap_err();
            assert!(err.0.contains("не подтвердил удаление"));
        }
        change_like(target, false, |method, _| match method {
            "likes.delete" => Err(VkError("VK ошибка 15".into())),
            "audio.delete" => Ok(json!(true)),
            _ => panic!(),
        }).unwrap();
    }

    #[test]
    fn denied_reaction_still_attempts_save_but_failed_save_is_not_success() {
        let copy = change_like(original(), true, |method, _| match method {
            "likes.add" => Err(VkError("VK ошибка 15: Access denied".into())),
            "audio.add" => Ok(json!("909")),
            _ => panic!(),
        }).unwrap();
        assert_eq!(copy, Some(909));
        for response in [Ok(Value::Null), Ok(json!(0)), Err(VkError("Таймаут".into()))] {
            let mut save = Some(response);
            let error = change_like(original(), true, |method, _| match method {
                "likes.add" => Ok(json!({"likes":1})),
                "audio.add" => save.take().unwrap(),
                _ => panic!(),
            }).unwrap_err();
            assert!(error.0.contains("Лайк поставлен"));
        }
    }

    #[test]
    fn genre_ids_match_vk_audio_popular_table() {
        assert_eq!(genre_id("рок"), Some(1));
        assert_eq!(genre_id("драм-н-бейс"), Some(10));
        assert_eq!(genre_id("транс"), Some(11));
        assert_eq!(genre_id("классика"), Some(16));
        assert_eq!(genre_id("инди"), Some(17));
        assert_eq!(genre_id("альтернатива"), Some(21));
        assert_eq!(genre_id("электронная"), Some(22));
        assert_eq!(genre_id("джаз"), Some(1001));
        assert_eq!(genre_id("блюз"), Some(1001));
        assert_eq!(genre_id("неизвестный"), None);
    }

    #[test]
    fn track_art_uses_core_direct_url_up_to_2400px() {
        let original = "https://cdn.example/full.jpg?size=1184x1184&sign=full";
        let huge = "https://cdn.example/huge.jpg?size=3000x3000&sign=huge";
        let small = "https://cdn.example/small.jpg?size=600x580&sign=small";
        let track = json!({"album":{"thumb":{
            "photo_1184":original,"photo_600":original,"photo_720":small,
            "photo_800":""
        }}});
        assert_eq!(track_covers(&track), (original.into(), original.into()));
        assert_eq!(
            track_covers(&json!({"album":{"thumb":{"photo_3000":huge}}})),
            (huge.into(), String::new())
        );
    }

    #[test]
    fn ring_does_not_use_a_different_artwork_if_original_exceeds_core_limit() {
        let album = "https://cdn.example/album.jpg?size=3000x3000";
        let alternate = "https://cdn.example/different.jpg?size=600x600";
        let track = json!({
            "album":{"thumb":{"photo_3000":album}},
            "track_covers":[{"photo_600":alternate}]
        });
        assert_eq!(track_covers(&track), (album.into(), String::new()));
    }

    #[test]
    fn track_covers_are_still_used_when_album_art_is_missing() {
        let original = "https://cdn.example/full.jpg?size=1200x1200";
        let small = "https://cdn.example/small.jpg?size=600x600";
        assert_eq!(track_covers(&json!({
            "album":{"thumb":{"photo_600":""}},
            "track_covers":[{"photo_600":small}, {"photo_1200":original}]
        })), (small.into(), small.into()));
    }

    #[test]
    fn playlist_identity_and_private_key_are_separate() {
        let p = playlist_from(&json!({
            "owner_id":-123,"id":"45","title":"Альбом","count":12,"access_key":"private",
            "photo":{"photo_300":"https://cdn.example.com/art.jpg"}
        })).unwrap();
        assert_eq!(p.key(), "vkpl:-123:45");
        assert_eq!(p.count, Some(12));
        assert_eq!(p.cover, "https://cdn.example.com/art.jpg");
        assert_eq!(p.item_args(), vec![
            ("owner_id", "-123".into()), ("playlist_id", "45".into()), ("access_key", "private".into())
        ]);
    }

    #[test]
    fn library_paginates_short_pages_using_the_server_count() {
        let mut offsets = Vec::new();
        let p = read_library_pages(|offset, _| {
            offsets.push(offset);
            Ok(match offset {
                0 => json!({"count":4,"items":[1,2]}),
                2 => json!({"count":4,"items":[3,4]}),
                _ => panic!("unexpected offset"),
            })
        }, Value::as_u64).unwrap();
        assert_eq!(p.entries, [1,2,3,4]);
        assert_eq!(offsets, [0,2]);
        assert!(!p.partial);
    }

    #[test]
    fn library_does_not_confuse_empty_with_unrecognized_response() {
        let empty = read_library_pages(|_, _| Ok(json!({"count":0,"items":[]})), Value::as_u64).unwrap();
        assert!(empty.entries.is_empty() && !empty.partial);
        assert!(read_library_pages(|_, _| Ok(json!({"unexpected":[] })), Value::as_u64).is_err());
    }

    #[test]
    fn same_audio_id_for_different_owners_does_not_collide() {
        let track = |owner| playlist_track(&json!({
            "owner_id":owner,"id":5,"title":"Title","url":"https://cdn.example.com/track.mp3"
        })).unwrap();
        assert_ne!(track(-1).id, track(1).id);
    }

    fn search_item(owner: i64, id: i64, artist: &str, title: &str, cover: bool) -> Value {
        let mut v = json!({
            "owner_id": owner,
            "id": id,
            "artist": artist,
            "title": title,
            "url": format!("https://cdn.example.com/{owner}_{id}.m3u8"),
            "duration": 210
        });
        if cover {
            v["album"] = json!({"thumb": {"photo_600": format!("https://cdn.example.com/{owner}_{id}.jpg")}});
        }
        v
    }

    #[test]
    fn audio_search_requests_popularity_sort() {
        let mut urls = Vec::new();
        let _ = search_with("tok", "Король и Шут", 10, |url| {
            urls.push(url.to_owned());
            Ok(r#"{"response":{"items":[]}}"#.into())
        }).unwrap();
        let _ = play_result_with("tok", "Король и Шут", 50, 44, |url| {
            urls.push(url.to_owned());
            Ok(r#"{"response":{"items":[]}}"#.into())
        }).unwrap();
        assert_eq!(urls.len(), 2);
        for url in urls {
            assert!(url.contains("&sort=2&"), "ожидался sort=2 в URL: {url}");
            assert!(!url.contains("&sort=0&"), "не должно быть sort=0 в URL: {url}");
        }
    }

    #[test]
    fn play_result_prioritizes_cover_and_drops_garbled_fallback() {
        let items = vec![
            search_item(
                1109098968,
                456239068,
                "?4??4??1? ?4??4??4??4??5?",
                "?4??4??4??4??4??4??5? ?4??4??1? ?4??1?. ?4??4??1?z?4??4??6?",
                false,
            ),
            search_item(12345, 1, "Король и Шут", "Лесник", false),
            search_item(474499145, 456854039, "Король и Шут", "Прыгну со скалы", true),
            search_item(-2001001, 2, "КиШ", "Кукла колдуна", true),
        ];
        let res = select_play_result("Король и Шут", &items, 10);
        assert!(!res.specific);
        let titles: Vec<&str> = res.tracks.iter().map(|t| t.title.as_str()).collect();
        assert_eq!(titles, ["Прыгну со скалы", "Лесник", "Кукла колдуна"]);
    }

    #[test]
    fn play_result_drops_all_garbled_non_matching_fallback() {
        let items = vec![
            search_item(
                1109098968,
                456239068,
                "?4??4??1? ?4??4??4??4??5?",
                "?4??4??4??4??4??4??5? ?4??4??1? ?4??1?. ?4??4??1?z?4??4??6?",
                false,
            ),
            search_item(999, 2, "?????", "????????", false),
            search_item(999, 3, "Artist", "Broken \u{FFFD} Title", true),
        ];
        let res = select_play_result("Король и Шут", &items, 10);
        assert!(res.tracks.is_empty());
    }

    #[test]
    fn play_result_matches_all_words_yo_and_reversed_order_with_cover_priority() {
        let items = vec![
            search_item(-2001, 1, "Полина Гагарина", "Кукушка", true),
            search_item(100, 2, "Кино", "Кукушка", false),
            search_item(-2002, 3, "Кино", "Кукушка", true),
        ];
        let res = select_play_result("Кукушка Кино", &items, 10);
        assert!(res.specific);
        let keys: Vec<(&str, bool)> = res
            .tracks
            .iter()
            .map(|t| (t.artist.as_str(), !t.cover.is_empty()))
            .collect();
        assert_eq!(keys, [("Кино", true), ("Кино", false), ("Полина Гагарина", true)]);

        let yo_items = vec![
            search_item(101, 1, "Король и Шут", "Лесник", true),
            search_item(474499145, 2, "Король и Шут", "Мёртвый анархист", true),
        ];
        let yo = select_play_result("Король и Шут - Мертвый анархист", &yo_items, 10);
        assert!(yo.specific);
        assert_eq!(yo.tracks[0].title, "Мёртвый анархист");
    }

    #[test]
    fn garbled_detector_preserves_normal_question_titles_and_explicit_question_queries() {
        for clean in ["Что такое осень?", "Что? Где? Когда?", "Почему???", "Why?"] {
            assert!(!is_garbled_text(clean), "ложное срабатывание на «{clean}»");
        }
        for bad in [
            "?4??4??4??4??4??4??5? ?4??4??1? ?4??1?. ?4??4??1?z?4??4??6?",
            "?4??4??1? ?4??4??4??4??5?",
            "????????",
            "Track \u{FFFD}",
        ] {
            assert!(is_garbled_text(bad), "должно определяться как битое: «{bad}»");
        }
        let items = vec![search_item(1, 1, "Band", "???", true)];
        assert!(select_play_result("Король и Шут", &items, 5).tracks.is_empty());
        assert_eq!(select_play_result("???", &items, 5).tracks.len(), 1);
    }
}
