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
            ("sort", "0".into()),
            ("autocomplete", "1".into()),
        ],
        fetch,
    )?;
    Ok(items_from(&resp))
}

/// Сопоставить текстовый запрос жанра с `genre_id` VK.
///
/// ВАЖНО: у VK две разные схемы идентификаторов жанра.
///  - В поле `genre_id` ОБЪЕКТА трека (в выдаче `audio.search`, `audio.get`)
///    жанры пронумерованы 1..22 (джаз/блюз = 17, классика = 21 и т.д.).
///  - В параметре `genre_id` метода `audio.getPopular` используется отдельный
///    список 1000+ (джаз = 1001).
/// Эта функция возвращает id из первой (объектной) схемы — именно по нему мы
/// фильтруем результаты обычного поиска. Для `audio.getPopular` id не подходит.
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
        ("драм-н-бейс", 9),
        ("drum and bass", 9),
        ("dnb", 9),
        ("транс", 10),
        ("trance", 10),
        ("техно", 11),
        ("techno", 11),
        ("электро", 12),
        ("electro", 12),
        ("электронная", 12),
        ("инди", 13),
        ("indie", 13),
        ("альтернатива", 14),
        ("alternative", 14),
        ("панк", 15),
        ("punk", 15),
        ("фолк", 16),
        ("folk", 16),
        ("джаз", 17),
        ("jazz", 17),
        ("блюз", 17),
        ("blues", 17),
        ("латина", 18),
        ("latin", 18),
        ("латино", 18),
        ("регги", 19),
        ("reggae", 19),
        ("этно", 20),
        ("world", 20),
        ("классика", 21),
        ("классическая", 21),
        ("classical", 21),
        ("саундтрек", 22),
        ("soundtrack", 22),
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
    // В `audio.getPopular` жанр передаётся по отдельной схеме 1000+.
    // Пробуем параметр как есть; если не сработает — вернёмся к фолбэку.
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

pub(crate) fn saved_playlists(token: &str) -> Result<LibraryPage<Playlist>, VkError> {
    let deadline = Instant::now() + LIBRARY_BUDGET;
    let user = library_get(token, "users.get", &[], deadline)?
        .as_array().and_then(|v| v.first()).and_then(|v| v.get("id")).and_then(number)
        .filter(|n| *n > 0).ok_or_else(|| VkError("VK не вернул ID текущего пользователя.".into()))?;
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
    Some(Track {
        id,
        title,
        artist,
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

/// Поставить или убрать лайк треку через VK API.
///
/// Используем оба механизма сразу:
/// - `likes.add` / `likes.delete` (`type=audio`) — собственно лайк;
/// - `audio.add` — добавление в «Мои аудиозаписи» (для него нужен доступ к
///   аудио в токене). Именно `audio.add` попадает в «понравившиеся».
///
/// VK по-разному разрешает лайкать треки из очереди: на часть прав нет
/// (access denied). Это не сбой, поэтому на такие треки не падаем сырой
/// ошибкой, а даём понятное сообщение. Если `likes.add` запрещён, но
/// `audio.add` прошёл — лайк всё равно считается поставленным.
///
/// Возвращает новое состояние лайка (`true` — лайк стоит).
pub fn set_like(token: &str, track: &Track, liked: bool) -> Result<bool, VkError> {
    if track.owner_id == 0 || track.audio_id == 0 {
        return Err(VkError(
            "У трека нет идентификатора VK, поставить лайк нельзя.".into(),
        ));
    }
    let owner = track.owner_id.to_string();
    let item = track.audio_id.to_string();
    if liked {
        // 1) Лайк. Access denied не пробрасываем — всё равно пробуем сохранить
        //    в «Мои аудиозаписи»; другие ошибки — это настоящий сбой.
        match api_get(
            token,
            "likes.add",
            &[
                ("type", "audio".to_string()),
                ("owner_id", owner.clone()),
                ("item_id", item.clone()),
            ],
        ) {
            Err(e) if !is_access_denied(&e) => return Err(e),
            _ => {}
        }
        // 2) Сохранение в «Мои аудиозаписи». Это основная операция: именно она
        //    добавляет трек в «понравившиеся». Если и она запрещена — понятная
        //    ошибка вместо сырого «VK ошибка 15».
        // Сначала проверяем, не добавлен ли трек уже (лайк уже стоит) — иначе
        // повторный лайк добавит дубликат в «Мою музыку».
        if let Ok(true) = is_liked(token, track) {
            return Ok(true);
        }
        if let Err(e) = api_get(
            token,
            "audio.add",
            &[
                ("audio_id", item.clone()),
                ("owner_id", owner.clone()),
            ],
        ) {
            if is_access_denied(&e) {
                return Err(VkError(
                    "VK не позволяет сохранить этот трек (доступ запрещён).".into(),
                ));
            }
            return Err(e);
        }
        Ok(true)
    } else {
        api_get(
            token,
            "likes.delete",
            &[
                ("type", "audio".to_string()),
                ("owner_id", owner),
                ("item_id", item),
            ],
        )?;
        Ok(false)
    }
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

pub(crate) fn track_covers(v: &Value) -> (String, String) {
    let album = v.get("album").and_then(|a| a.get("thumb")).and_then(Value::as_object);
    let extra = v.get("track_covers").and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_object);
    // Используем только URL, который увидит веб-плеер: даже соседние
    // photo_* могут указывать на разные кадры/оформление. Если точный
    // оригинал крупный, загрузчик уменьшит его в памяти.
    let Some((size, cover)) = album.into_iter().chain(extra)
        .find_map(|thumb| photos(thumb).max_by_key(|&(size, _)| size))
    else {
        return (String::new(), String::new());
    };
    let ring = if photo_size(size, cover) <= 1024 {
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

/// Собрать очередь треков по запросу (обычно — название артиста).
/// Ищет `count` треков, убирает дубликаты по id и возвращает до `limit`
/// уникальных треков. Треки, чей исполнитель или название содержит `query`
/// (регистронезависимо), идут первыми (это и есть «популярное исполнителя»),
/// остальные — добираем, чтобы очередь гарантированно не была пустой
/// (у VK-групп поле `artist` в выдаче часто пустое, поэтому полагаться только
/// на него нельзя).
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
    if count == 0 {
        return Ok(PlayResult {
            tracks: Vec::new(),
            specific: false,
        });
    }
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

    // Определяем, конкретная ли это песня. Запрос — конкретный трек, если
    // название какой-то песни целиком содержится в запросе (например, запрос
    // «Кино Кукушка», трек «Кукушка»), и при этом запрос НЕ совпадает с
    // исполнителем. Иначе считаем запрос артистом/группой и собираем очередь.
    let mut artist_is_query = false;
    let mut has_song = false;
    for v in items.iter().filter_map(track_from) {
        let artist = v.artist.trim().to_lowercase();
        let title = v.title.to_lowercase();
        if !artist.is_empty() && artist == q {
            artist_is_query = true;
        }
        // Название трека целиком встречается в запросе; длина >= 3, чтобы не
        // ловить ложные совпадения вроде односимвольного «кино».
        if title.len() >= 3 && q.contains(&title) {
            has_song = true;
        }
    }
    // Конкретный трек: запрос содержит название песни и НЕ является просто
    // именем артиста. Для «Кино Кукушка» → has_song=true (title «кукушка» в
    // запросе), artist_is_query=false («кино» != «кино кукушка») → specific=true.
    // Для «Кино» → artist_is_query=true → specific=false (собираем очередь).
    let specific = has_song && !artist_is_query;

    // Первый проход — треки, чей исполнитель ИЛИ название содержит запрос.
    // В `seen` записываем только совпавшие треки, чтобы fallback мог добавить
    // остальные (иначе после первого прохода все id уже в `seen`, и fallback
    // не сможет ничего дописать).
    let mut matched: Vec<Track> = Vec::new();
    let mut seen = HashSet::new();
    for v in items.iter().filter_map(track_from) {
        let artist = v.artist.to_lowercase();
        let title = v.title.to_lowercase();
        if (artist.contains(&q) || title.contains(&q)) && seen.insert(v.id.clone()) {
            matched.push(v);
            if matched.len() >= limit {
                break;
            }
        }
    }

    // Fallback — если по запросу нашлось мало, добираем остальные уникальные,
    // чтобы гарантированно было что играть (как раньше, без жёсткого фильтра).
    if matched.len() < limit {
        for v in items.iter().filter_map(track_from) {
            if matched.len() >= limit {
                break;
            }
            if seen.insert(v.id.clone()) {
                matched.push(v);
            }
        }
    }

    Ok(PlayResult {
        tracks: matched,
        specific,
    })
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

    #[test]
    fn track_art_uses_the_same_original_even_if_a_smaller_url_exists() {
        let original = "https://cdn.example/full.jpg?size=1184x1184&sign=full";
        let small = "https://cdn.example/small.jpg?size=600x580&sign=small";
        let track = json!({"album":{"thumb":{
            "photo_1184":original,"photo_600":original,"photo_720":small,
            "photo_1000":"https://cdn.example/almost.jpg?size=1000x1000",
            "photo_800":""
        }}});
        assert_eq!(track_covers(&track), (original.into(), String::new()));
        assert_eq!(track_covers(&json!({"album":{"thumb":{"photo_1200":original}}})),
            (original.into(), String::new()));
    }

    #[test]
    fn ring_does_not_use_a_different_artwork_if_original_needs_resize() {
        let album = "https://cdn.example/album.jpg?size=1200x1200";
        let alternate = "https://cdn.example/different.jpg?size=600x600";
        let track = json!({
            "album":{"thumb":{"photo_1200":album}},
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
}
