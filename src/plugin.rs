//! Точка входа плагина: инструменты для модели, быстрые команды и связывание
//! VK API, авторизации, плеера и паузы на разговор.
//!
//! Разделяемое состояние (токен, креды) хранится в `Arc<Mutex<..>>`, чтобы клоны
//! внутри async-будущего из `request()` ссылались на одни и те же данные и могли
//! обновлять токен после ввода СМС-кода.

use crate::auth::{self, AuthErr, Creds};
use crate::mix;
use crate::player::{Now, Player};
use crate::talk::DialogPause;
use crate::vk::{self, Track};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const NO_TOKEN: &str = "Не получен VK токен для аудио. Укажите логин и пароль в настройках (или готовый токен) и проверьте токен командой «проверь вк токен».";

const LIKED_SECTION: &str = "liked";
const MIX_SECTION: &str = "vk-mix";

const LIBRARY_CACHE_TTL: Duration = Duration::from_secs(180);
const MAX_CACHED_PLAYLISTS: usize = 4;
const MAX_CACHED_SEARCH_TRACKS: usize = 300;
const SEARCH_TRACK_TTL: Duration = Duration::from_secs(900);

#[derive(Default)]
struct LibraryCache {
    known_likes: VecDeque<(String, bool)>,
    token: String,
    listing: Option<(Instant, vk::LibraryPage<vk::Playlist>)>,
    opened: VecDeque<(String, Instant, vk::LibraryPage<Track>)>,
    search_tracks: VecDeque<(Instant, Track)>,
    liked: Option<(Instant, vk::LibraryPage<Track>)>,
    mix_preview: Option<(Instant, usize, vk::LibraryPage<Track>)>,
}

impl LibraryCache {
    fn for_token(&mut self, token: &str) {
        if self.token != token {
            *self = Self { token: token.to_owned(), ..Self::default() };
        }
    }

    fn track_origin(&self, id: &str) -> Option<(&str, bool, &Track)> {
        self.opened.iter().find_map(|(key, at, page)| {
            page.entries.iter().find(|t| t.id == id)
                .map(|t| (key.as_str(), at.elapsed() < LIBRARY_CACHE_TTL, t))
        })
    }

    fn search_track(&self, id: &str) -> Option<Track> {
        self.search_tracks.iter()
            .find(|(at, t)| t.id == id && at.elapsed() < SEARCH_TRACK_TTL)
            .map(|(_, t)| t.clone())
    }

    // VK может выдать сохранённой копии другой ID. Сохраняем также ID
    // оригинала из поиска, ограничивая память долгоживущего процесса.
    fn remember_like(&mut self, id: &str, liked: bool) {
        self.known_likes.retain(|(key, _)| key != id);
        self.known_likes.push_front((id.to_owned(), liked));
        self.known_likes.truncate(512);
    }

    fn set_liked(&mut self, id: &str, liked: bool) {
        self.remember_like(id, liked);
        if let Some((at, _)) = &mut self.liked {
            *at = at.checked_sub(LIBRARY_CACHE_TTL).unwrap_or(*at);
        }
        for (_, track) in self.search_tracks.iter_mut().filter(|(_, t)| t.id == id) {
            track.liked = liked;
        }
        for (_, _, page) in &mut self.opened {
            for t in page.entries.iter_mut().filter(|t| t.id == id) {
                t.liked = liked;
            }
        }
    }
}

fn autoplay_from(settings: &Map<String, Value>) -> String {
    settings.get("autoplay").and_then(Value::as_str).unwrap_or("Мой микс").to_owned()
}

fn autoplay_request(mode: &str, player: &Player) -> (&'static str, Value) {
    match mode {
        "Мне нравится" => ("play_liked", Value::Null),
        "Продолжить очередь" if player.status().paused => ("resume", Value::Null),
        "Продолжить очередь" if player.status().playing => ("state", Value::Null),
        "Продолжить очередь" if player.queue_len() > 0 => ("next", Value::Null),
        _ => ("play", json!({"query":"Мой микс"})),
    }
}

pub struct VkPlugin {
    player: Arc<Player>,
    data_dir: PathBuf,
    token: Arc<Mutex<String>>,
    creds: Arc<Mutex<Creds>>,
    autoplay: Mutex<String>,
    talk_enabled: AtomicBool,
    dialog_pause: Mutex<DialogPause>,
    library: Arc<Mutex<LibraryCache>>,
    /// Сколько треков «Моего микса» набирать в очередь (настройка `mix_queue`).
    /// Меняется на лету через `configure`, поэтому в `AtomicUsize`.
    mix_queue: Arc<AtomicUsize>,
}

impl VkPlugin {
    pub fn new(settings: &Map<String, Value>) -> VkPlugin {
        let player = Player::new();
        player.set_cache_max(cache_max_from(settings));
        VkPlugin {
            player,
            data_dir: auth::data_dir(),
            token: Arc::new(Mutex::new(resolve_initial_token(settings))),
            creds: Arc::new(Mutex::new(Creds::from_settings(settings))),
            library: Arc::new(Mutex::new(LibraryCache::default())),
            dialog_pause: Mutex::new(DialogPause::default()),
            autoplay: Mutex::new(autoplay_from(settings)),
            talk_enabled: AtomicBool::new(
                settings
                    .get("pause_on_talk")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            ),
            mix_queue: Arc::new(AtomicUsize::new(mix_queue_from(settings))),
        }
    }

    fn settings_changed(&self, settings: &Map<String, Value>) {
        *self.token.lock().unwrap() = resolve_initial_token(settings);
        *self.creds.lock().unwrap() = Creds::from_settings(settings);
        let on = settings
            .get("pause_on_talk")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        *self.autoplay.lock().unwrap() = autoplay_from(settings);
        self.talk_enabled.store(on, Ordering::SeqCst);
        self.player.set_cache_max(cache_max_from(settings));
        self.mix_queue.store(mix_queue_from(settings), Ordering::SeqCst);
    }
}

/// Прочитать лимит кеша декодированных треков из настроек (по умолчанию 1).
fn cache_max_from(settings: &Map<String, Value>) -> usize {
    match settings.get("cache_tracks").and_then(Value::as_u64) {
        Some(n) => n.min(20) as usize,
        None => 1,
    }
}

/// Сколько треков «Моего микса» набирать в очередь (настройка `mix_queue`).
///
/// VK отдаёт микс порциями и часто меньше запрошенного, поэтому плагин добирает
/// порции, пока не наберёт этот размер. 0 и слишком большие значения
/// ограничиваем: 1 — минимум (иначе очередь всегда пуста), 50 — потолок, чтобы
/// не заваливать колонку запросами к VK и памятью.
fn mix_queue_from(settings: &Map<String, Value>) -> usize {
    match settings.get("mix_queue").and_then(Value::as_u64) {
        Some(n) => (n as usize).clamp(1, 50),
        None => mix::MIX_QUEUE_TARGET,
    }
}

/// Начальный токен: настройки → сохранённый в файле.
fn resolve_initial_token(settings: &Map<String, Value>) -> String {
    if let Some(t) = vk::token_from(settings) {
        return t;
    }
    auth::load_token(&auth::data_dir()).unwrap_or_default()
}

fn tools() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "name": "vk_search",
            "description": "Ищет музыку в ВКонтакте по названию песни или исполнителю и возвращает короткий список найденных треков (без воспроизведения). Не используй для «моего микса»: «микс» без названия жанра или исполнителя — это персональная подборка, её включает play_music с запросом «мой микс».",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Название песни или исполнитель. Не передавай сюда «микс»/«мой микс»."}
                },
                "required": ["query"]
            }
        }),
        json!({
            "type": "function",
            "name": "vk_login",
            "description": "Входит во ВКонтакте по логину и паролю из настроек, получает токен и сохраняет его. Вызывай, если токен ещё не получен.",
            "parameters": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "type": "function",
            "name": "vk_submit_code",
            "description": "Вводит код подтверждения входа ВКонтакте: СМС, приложение-аутентификатор или последние цифры входящего звонка.",
            "parameters": {
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "Цифровой код подтверждения VK"}
                },
                "required": ["code"]
            }
        }),
    ]
}

impl Plugin for VkPlugin {
    fn tools(&self) -> Vec<Value> {
        tools()
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.settings_changed(&settings);
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        if method == "event" {
            return Box::pin(async move {
                self.dialog_pause.lock().unwrap().on_event(
                    &params,
                    self.talk_enabled.load(Ordering::SeqCst),
                    &self.player,
                );
                Ok(Value::Null)
            });
        }
        let autoplay = self.autoplay.lock().unwrap().clone();
        let method = method.to_owned();
        let params = params.clone();
        let player = Arc::clone(&self.player);
        let token = Arc::clone(&self.token);
        let creds = Arc::clone(&self.creds);
        let data_dir = self.data_dir.clone();
        let library = Arc::clone(&self.library);
        // Размер очереди микса читаем на каждый запрос: настройку можно
        // поменять в панели, не перезапуская плагин.
        let mix_queue = Arc::clone(&self.mix_queue);

        Box::pin(async move {
            match method.as_str() {
                "command" => {
                    let text = params.as_str().unwrap_or("");
                    eprintln!("vkpymusic: command <<< {:?}", text);
                    let mix_queue = mix_queue.load(Ordering::SeqCst);
                    // «вк код <число>» — ввод кода двухфакторного подтверждения VK.
                    if let Some(code) = text.strip_prefix("вк код ") {
                        let code = code.trim();
                        if !code.is_empty() && code.chars().all(|c| c.is_ascii_digit()) {
                            return match submit_code(&creds, &token, &data_dir, code) {
                                Ok(msg) => Ok(json!(msg)),
                                Err(AuthErr::Message(m)) => Ok(json!(m)),
                                Err(AuthErr::CodeRequested(m)) => Ok(json!(m)),
                            };
                        }
                    }
                    match text {
                        "стоп музыка" | "останови музыку" => {
                            player.stop_and_clear();
                            Ok(json!("Остановил музыку."))
                        }
                        "пауза" => {
                            if player.pause() {
                                Ok(json!("Пауза."))
                            } else {
                                Ok(Value::Null)
                            }
                        }
                        "продолжи музыку" | "продолжить" => {
                            if player.resume() {
                                Ok(json!("Продолжил."))
                            } else {
                                Ok(Value::Null)
                            }
                        }
                        "что играет" | "какая музыка" => {
                            Ok(json!(status(&player)))
                        }
                        // «включи мой микс», «мой микс», «включи микс», «микс».
                        //
                        // ВАЖНО: быстрая команда вызывается с таймаутом 2 с
                        // (plugins/mod.rs → command_outcome), а микс делает
                        // несколько сетевых запросов к VK. Поэтому здесь только
                        // явные формулировки, а полноценное включение — через
                        // op `play`/`play_playlist` (там таймаут 70 с). Если
                        // микс не успел, ядро откатится к модели, и та вызовет
                        // play_music с «мой микс».
                        "включи мой микс" | "мой микс" | "включи микс" | "микс" => {
                            let msg = ensure_token(&creds, &token, &data_dir);
                            if !msg.is_empty() {
                                return Ok(json!(msg));
                            }
                            let t = current_token(&token, &data_dir);
                            match play_mix(&player, &t, mix_queue) {
                                Ok((found, track)) => Ok(json!(format!(
                                    "Включил {}: {} - {}.",
                                    found.title, track.artist, track.title
                                ))),
                                Err(e) => Ok(json!(e)),
                            }
                        }
                        "проверь вк токен" | "статус вк музыки" => {
                            let msg = ensure_token(&creds, &token, &data_dir);
                            if !msg.is_empty() {
                                return Ok(json!(msg));
                            }
                            let t = current_token(&token, &data_dir);
                            match vk::check_token(&t) {
                                Ok(name) => {
                                    Ok(json!(format!("Токен действителен. Профиль: {}", name)))
                                }
                                Err(e) => Ok(json!(e.to_string())),
                            }
                        }
                        _ => Ok(Value::Null),
                    }
                }
                "tool" => {
                    let name = params["name"].as_str().unwrap_or("");
                    let args = &params["arguments"];
                    let result = match name {
                        "vk_search" => {
                            let q = args["query"].as_str().unwrap_or("");
                            // «микс» — это не название трека, а персональная
                            // подборка VK. Поиск по такому запросу вернул бы
                            // случайные треки со словом «микс» в названии,
                            // поэтому направляем модель в play_music.
                            if mix::mix_hint(q).is_some() {
                                "«Микс» — это не название трека, а персональная подборка ВКонтакте. \
                                 Чтобы её включить, вызови play_music с query «мой микс»."
                                    .to_string()
                            } else {
                                let msg = ensure_token(&creds, &token, &data_dir);
                                if !msg.is_empty() {
                                    msg
                                } else {
                                    let t = current_token(&token, &data_dir);
                                    match vk::search(&t, q, 5) {
                                        Ok(tracks) => vk::format_tracks(&tracks, 5),
                                        Err(e) => e.to_string(),
                                    }
                                }
                            }
                        }
                        "vk_login" => {
                            let msg = ensure_token(&creds, &token, &data_dir);
                            if msg.is_empty() {
                                "Токен уже получен.".to_string()
                            } else {
                                msg
                            }
                        }
                        "vk_submit_code" => {
                            let code = args["code"].as_str().unwrap_or("").trim();
                            if code.is_empty() || !code.chars().all(|c| c.is_ascii_digit()) {
                                "Укажите цифровой код из СМС.".to_string()
                            } else {
                                match submit_code(&creds, &token, &data_dir, code) {
                                    Ok(msg) => msg,
                                    Err(AuthErr::Message(m)) => m,
                                    Err(AuthErr::CodeRequested(m)) => m,
                                }
                            }
                        }
                        _ => "Неизвестный инструмент.".to_string(),
                    };
                    Ok(json!(result))
                }
                // Контракт музыкального провайдера ядра (provides: ["music"]).
                // Ядро вызывает Plugin::request("music", {op, args}).
                "music" => {
                    let op = params.get("op").and_then(Value::as_str).unwrap_or("");
                    let args = params.get("args").cloned().unwrap_or(Value::Null);
                    let mix_queue = mix_queue.load(Ordering::SeqCst);
                    let (op, args) = if op == "play" && args["autoplay"] == true {
                        autoplay_request(&autoplay, &player)
                    } else {
                        (op, args)
                    };
                    match handle_music(op, &args, &player, &token, &creds, &data_dir, mix_queue, &library) {
                        Ok(v) => Ok(v),
                        Err(e) => Err(e),
                    }
                }
                // Приглушение во время речи (provides: ["music"], опционально).
                // Плеер выводит через aplay без отдельного управления громкостью —
                // возвращаем "неизвестная команда", и ядро перестанет слать "volume".
                "volume" => Err("неизвестная команда".into()),
                _ => Ok(Value::Null),
            }
        })
    }

    fn stop(&self) {
        self.player.stop();
    }
}

/// Ответ музыкального провайдера: текущее состояние (Remote) по контракту ядра.
fn remote(player: &Player) -> Value {
    let mut state = remote_state(&player.status(), player.pos());
    state["pcm_released"] = json!(player.pcm_released());
    state
}

fn remote_state(n: &Now, pos: f64) -> Value {
    let cover = if n.ring_cover.is_empty() { &n.cover } else { &n.ring_cover };
    json!({
        // Кнопка YaJarvis проверяет playing раньше paused.
        "playing": n.playing && !n.paused,
        "active": n.playing,
        "paused": n.paused,
        "repeat": false,
        "cur": {
            "art": (!cover.is_empty()).then_some(cover.as_str()),
            "ID": n.id,
            "Title": n.title,
            "Author": n.artist,
        },
        "dur": n.duration as f64,
        "pos": pos,
        // Основной статус нужен YaJarvis для палитры; отдельный snapshot не обязателен.
        "cover": (!cover.trim().is_empty()).then_some(cover.as_str()),
        "status": format_status(n),
    })
}

fn snapshot_track(n: &Now) -> Value {
    // Ядро берёт track.art до верхнего cover для палитры.
    // Веб-плеер нормализует Thumb до Art раньше, чем проверяет track.art.
    json!({
        "ID": n.id, "Title": n.title, "Author": n.artist,
        "Thumb": n.cover,
        "art": (!n.ring_cover.is_empty()).then_some(n.ring_cover.as_str()),
    })
}

/// Снапшот для веб-панели (op "snapshot").
fn snapshot(player: &Player, cache: &LibraryCache) -> Value {
    let n = player.status();
    // Следующие треки очереди (для веб-панели и can_next).
    let next: Vec<Value> = player
        .queue_preview(20)
        .into_iter()
        .map(|t| track_to_json(&t))
        .collect();
    let queue_len = player.queue_len();
    // Недавно проигранные треки («недавно играло») — с обложками.
    let history: Vec<Value> = player
        .recent_tracks(12)
        .into_iter()
        .map(|t| track_to_json(&t))
        .collect();
    let mut ids = std::collections::BTreeSet::new();
    if let Some((_, page)) = &cache.liked {
        ids.extend(page.entries.iter().map(|t| t.id.as_str()));
    }
    if n.liked { ids.insert(&n.id); }
    for (id, liked) in &cache.known_likes {
        if *liked { ids.insert(id); } else { ids.remove(id.as_str()); }
    }
    json!({
        "source": "vkpymusic",
        "can_reorder": true,
        "liked_ids": ids,
        "source_name": "ВКонтакте",
        "playing": n.playing,
        "paused": n.paused,
        "loading": false,
        "track": snapshot_track(&n),
        "pos": player.pos(),
        "dur": n.duration as f64,
        "next": next,
        "history": history,
        "queue": queue_len,
        "can_next": player.can_next(),
        "can_prev": player.can_previous(),
        "can_like": true,
        "liked": ids.contains(n.id.as_str()),
        "repeat": false,
        "cover": n.cover.clone(),
        "link": n.cover.clone(),
        "error": "",
    })
}

/// Обновить статус лайка текущего трека из VK («Мои аудиозаписи»). Статус
/// живёт на сервере, поэтому корректно переживает перезапуск плагина без
/// хранения на диске: сверяем текущий трек со списком лайкнутых.
fn sync_liked(player: &Arc<Player>, token: &str, library: &Mutex<LibraryCache>) {
    let Some(track) = player.current_track() else {
        return;
    };
    if track.owner_id == 0 || track.audio_id == 0 {
        return;
    }
    // Точная проверка по исходным owner_id+audio_id трека из поиска. Сверка
    // с «Моими аудиозаписями» не надёжна: при добавлении в библиотеку VK
    // выдаёт треку другой идентификатор.
    if let Ok(liked) = vk::is_liked(token, &track) {
        let mut cache = library.lock().unwrap();
        cache.for_token(token);
        cache.remember_like(&track.id, liked);
        if player.status().id == track.id && liked != player.status().liked {
            player.set_liked(liked);
        }
    }
}

fn playlist_json(p: &vk::Playlist) -> Value {
    json!({"ID":p.key(),"Title":p.title,"Author":p.author,"Thumb":p.cover,"Count":p.count})
}

fn playlist_track_json(t: &Track) -> Value {
    // Только метаданные: URL потока остаётся внутри плагина.
    json!({"ID":t.id,"Title":t.title,"Author":t.artist,"Art":t.cover,"Duration":t.duration,"Liked":t.liked})
}

fn search_player(
    cache: &Mutex<LibraryCache>,
    token: &str,
    args: &Value,
    fetch: impl FnOnce(&str, &str) -> Result<Vec<Track>, vk::VkError>,
) -> Result<Value, String> {
    let query = args["query"].as_str().unwrap_or("").trim();
    if query.is_empty() {
        return Err("Введите поисковый запрос.".into());
    }
    if token.is_empty() {
        return Err(NO_TOKEN.into());
    }
    let tracks = fetch(token, query).map_err(|e| e.to_string())?;
    let mut seen = std::collections::HashSet::new();
    let mut cache = cache.lock().unwrap();
    cache.for_token(token);
    cache.search_tracks.retain(|(at, _)| at.elapsed() < SEARCH_TRACK_TTL);
    let at = Instant::now();
    let items: Vec<_> = tracks.into_iter().map(vk::with_catalog_id)
        .filter(|t| seen.insert(t.id.clone()))
        .map(|track| {
            let item = playlist_track_json(&track);
            cache.search_tracks.retain(|(_, existing)| existing.id != track.id);
            cache.search_tracks.push_front((at, track));
            item
        })
        .collect();
    cache.search_tracks.truncate(MAX_CACHED_SEARCH_TRACKS);
    Ok(json!({"value": {"items": items}}))
}


fn library_listing(
    cache: &Mutex<LibraryCache>, token: &str, refresh: bool,
) -> Result<vk::LibraryPage<vk::Playlist>, String> {
    {
        let mut c = cache.lock().unwrap();
        c.for_token(token);
        if !refresh {
            if let Some((at, page)) = &c.listing {
                if at.elapsed() < LIBRARY_CACHE_TTL { return Ok(page.clone()); }
            }
        }
    }
    let page = vk::saved_playlists(token).map_err(|e| format!("Не удалось получить плейлисты VK: {e}"))?;
    let mut c = cache.lock().unwrap();
    c.for_token(token);
    c.listing = Some((Instant::now(), page.clone()));
    Ok(page)
}

fn find_playlist(cache: &Mutex<LibraryCache>, token: &str, key: &str, name: &str) -> Result<vk::Playlist, String> {
    let list = library_listing(cache, token, false)?.entries;
    if !key.is_empty() {
        return list.into_iter().find(|p| p.key() == key).ok_or_else(|| "Плейлист VK не найден. Обнови список плейлистов.".into());
    }
    let name = name.to_lowercase();
    let mut found = list.into_iter().filter(|p| p.title.to_lowercase() == name);
    let first = found.next().ok_or_else(|| "Плейлист с таким названием не найден.".to_string())?;
    if found.next().is_some() { return Err("Найдено несколько плейлистов с этим названием. Выбери нужный в плеере.".into()); }
    Ok(first)
}

fn read_playlist(
    cache: &Mutex<LibraryCache>, token: &str, playlist: &vk::Playlist, refresh: bool,
) -> Result<vk::LibraryPage<Track>, String> {
    let key = playlist.key();
    {
        let mut c = cache.lock().unwrap();
        c.for_token(token);
        if !refresh {
            if let Some((_, _, page)) = c.opened.iter()
                .find(|(id, at, _)| id == &key && at.elapsed() < LIBRARY_CACHE_TTL)
            { return Ok(page.clone()); }
        }
    }
    let page = vk::playlist_tracks(token, playlist)
        .map_err(|e| format!("Не удалось открыть «{}»: {e}", playlist.title))?;
    let mut c = cache.lock().unwrap();
    c.for_token(token);
    c.opened.retain(|(id, _, _)| id != &key);
    c.opened.push_front((key, Instant::now(), page.clone()));
    c.opened.truncate(MAX_CACHED_PLAYLISTS);
    Ok(page)
}

fn read_liked(
    cache: &Mutex<LibraryCache>, token: &str, refresh: bool,
) -> Result<vk::LibraryPage<Track>, String> {
    {
        let mut c = cache.lock().unwrap();
        c.for_token(token);
        if !refresh && let Some((at, page)) = &c.liked
            && at.elapsed() < LIBRARY_CACHE_TTL
        {
            return Ok(page.clone());
        }
    }
    let page = vk::saved_audio(token).map_err(|e| format!("Не удалось получить аудиозаписи VK: {e}"))?;
    let mut c = cache.lock().unwrap();
    c.for_token(token);
    c.liked = Some((Instant::now(), page.clone()));
    Ok(page)
}

fn liked_section_json() -> Value {
    json!({"ID": LIKED_SECTION, "Title": "Мне нравится", "Author": "Моя музыка VK"})
}

fn mix_section_json() -> Value {
    json!({"ID": MIX_SECTION, "Title": "Мой микс", "Author": "VK", "Count": "Персональный поток", "Generated": true})
}

fn targets_mix(key: &str, name: &str) -> bool {
    key == MIX_SECTION || (key.is_empty() && is_mix_playlist(name))
}

fn read_mix_preview(
    cache: &Mutex<LibraryCache>, token: &str, target: usize, refresh: bool,
) -> Result<vk::LibraryPage<Track>, String> {
    {
        let mut c = cache.lock().unwrap();
        c.for_token(token);
        if !refresh && let Some((at, limit, page)) = &c.mix_preview
            && *limit == target
            && at.elapsed() < LIBRARY_CACHE_TTL
        {
            return Ok(page.clone());
        }
    }
    let tracks = mix::preview_my_mix(token, target).map_err(|e| format!("Не удалось открыть «Мой микс»: {e}"))?;
    let page = vk::LibraryPage { entries: tracks, partial: true };
    let mut c = cache.lock().unwrap();
    c.for_token(token);
    c.mix_preview = Some((Instant::now(), target, page.clone()));
    Ok(page)
}

fn known_catalog_track(cache: &Mutex<LibraryCache>, token: &str, id: &str) -> Result<Option<Track>, String> {
    if token.is_empty() { return Ok(None); }
    let key = {
        let mut c = cache.lock().unwrap();
        c.for_token(token);
        let liked_origin = c.liked.as_ref().and_then(|(at, page)| {
            page.entries.iter().find(|t| t.id == id).map(|t| (at.elapsed() < LIBRARY_CACHE_TTL, t))
        });
        if let Some((true, track)) = liked_origin {
            return Ok(Some(track.clone()));
        }
        if let Some(track) = c.search_track(id) { return Ok(Some(track)); }
        if let Some((at, _, page)) = &c.mix_preview
            && at.elapsed() < LIBRARY_CACHE_TTL
            && let Some(track) = page.entries.iter().find(|t| t.id == id)
        {
            return Ok(Some(track.clone()));
        }
        match c.track_origin(id) {
            Some((_, true, track)) => return Ok(Some(track.clone())),
            Some((key, false, _)) => key.to_owned(),
            None if liked_origin.is_some() => LIKED_SECTION.to_owned(),
            None => return Ok(None),
        }
    };
    if key == LIKED_SECTION {
        return Ok(read_liked(cache, token, true)?.entries.into_iter().find(|t| t.id == id));
    }
    let playlist = find_playlist(cache, token, &key, "")?;
    Ok(read_playlist(cache, token, &playlist, true)?.entries.into_iter().find(|t| t.id == id))
}

fn cached_playback_track(player: &Player, id: &str) -> Option<Track> {
    player.current_track().filter(|t| t.id == id)
        .or_else(|| player.queue_preview(player.queue_len()).into_iter().find(|t| t.id == id))
        .or_else(|| player.recent_tracks(12).into_iter().find(|t| t.id == id))
}

/// Обработать RPC-запрос "music" от ядра (контракт provides: ["music"]).
fn handle_music(
    op: &str,
    args: &Value,
    player: &Arc<Player>,
    token: &Arc<Mutex<String>>,
    creds: &Arc<Mutex<Creds>>,
    data_dir: &std::path::Path,
    mix_queue: usize,
    library: &Mutex<LibraryCache>,
) -> Result<Value, String> {
    match op {
        "play" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
            if query.is_empty() {
                return Err("Укажите, что включить.".into());
            }
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() {
                return Err(msg);
            }
            let t = current_token(token, data_dir);
            // Алгоритм: сначала ищем по жанру (если запрос — известный жанр
            // вроде «джаз», «рок-н-ролл»), а если жанр не дал результатов —
            // проваливаемся в обычный поиск по группе/названию ниже.
            // Особый случай — «мой микс» / «микс»: это не поисковый запрос, а
            // персональная бесконечная подборка VK (см. `play_mix`).
            if mix::mix_hint(query).is_some() {
                match play_mix(player, &t, mix_queue) {
                    Ok((found, track)) => {
                        sync_liked(player, &t, library);
                        return Ok(json!({
                            "value": track_to_json(&track),
                            "state": remote(player),
                            "mix": found.title,
                        }));
                    }
                    Err(e) => return Err(e),
                }
            }
            if vk::genre_id(query).is_some() {
                let tracks =
                    vk::genre_tracks(&t, query, 44, 44).map_err(|e| e.to_string())?;
                if !tracks.is_empty() {
                    let mut queue = tracks.into_iter();
                    let track = queue.next().unwrap();
                    let rest: Vec<_> = queue.collect();
                    if rest.is_empty() {
                        player.play(track.clone());
                    } else {
                        player.play_queue(track.clone(), rest);
                    }
                    sync_liked(player, &t, library);
                    return Ok(json!({
                        "value": track_to_json(&track),
                        "state": remote(player),
                    }));
                }
                // Жанр пуст — переходим к обычному поиску по названию/группе.
            }
            // Иначе — обычный поиск. `specific` — true, если запрос указывал
            // на конкретную песню (название трека в запросе). Тогда играем
            // одиночно без очереди. Иначе — это артист/группа: собираем очередь
            // популярных треков (первый играет, остальные в очереди).
            let res = vk::play_result(&t, query, 50, 44).map_err(|e| e.to_string())?;
            let mut queue = res.tracks.into_iter();
            match queue.next() {
                Some(track) => {
                    let rest: Vec<_> = queue.collect();
                    if res.specific || rest.is_empty() {
                        player.play(track.clone());
                    } else {
                        player.play_queue(track.clone(), rest);
                    }
                    sync_liked(player, &t, library);
                    Ok(json!({
                        "value": track_to_json(&track),
                        "state": remote(player),
                    }))
                }
                None => Err(format!("По запросу «{}» ничего не найдено.", query)),
            }
        }
        "pause" => {
            let applied = player.pause();
            Ok(json!({"value": applied, "state": remote(player)}))
        }
        "resume" => {
            let applied = player.resume();
            Ok(json!({"value": applied, "state": remote(player)}))
        }
        "stop" => {
            player.stop_and_clear();
            Ok(json!({"value": true, "state": remote(player)}))
        }
        // Только кнопка «Играть похожие» передаёт play=true. Голосовое
        // «Дальше» и жесты тоже используют related, но передают expected.
        "related" if args["play"] == true => {
            let seed = player.current_track().filter(|_| player.status().playing)
                .ok_or("Сначала включите трек VK.")?;
            let mut radio = mix::TrackRadio::new(&seed)?;
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() { return Err(msg); }
            let tk = current_token(token, data_dir);
            let (page, offset) = radio.page(&tk, 0)?;
            let mut tracks = page.into_iter();
            let first = tracks.next().ok_or("VK не нашёл похожих треков.")?;
            let source = crate::player::Refill {
                append: offset,
                load: Box::new(move |offset| {
                    radio.page(&tk, offset).map(|(tracks, next)| (tracks, Some(next)))
                }),
            };
            if !player.start_radio(&seed.id, first.clone(), tracks.collect(), source) {
                return Err("Трек уже сменился. Запустите подборку ещё раз.".into());
            }
            Ok(json!({"value":track_to_json(&first), "state":remote(player)}))
        }
        "prev" | "next" | "related" => {
            // `next` — кнопка веб-панели; `related` — голосовая команда
            // «следующий»/«дальше»/«переключи», которую ядро шлёт как op `related`
            // (music.rs). Обе — переключение на следующий трек очереди.
            let changed = if op == "prev" { player.previous() } else { player.next() };
            if changed {
                // Для `related` ядро строит ответ через format_related_reply,
                // читая `title` трека из value, поэтому отдаём сам трек.
                let track = player.current_track();
                match track {
                    Some(t) => Ok(json!({
                        "value": track_to_json(&t),
                        "state": remote(player),
                    })),
                    None => Ok(json!({"value": true, "state": remote(player)})),
                }
            } else {
                Err(if op == "prev" { "Нет предыдущего трека." } else { "Очередь пуста." }.into())
            }
        }
        "state" => Ok(json!({"state": remote(player)})),
        "snapshot" | "suggest" => {
            let t = current_token(token, data_dir);
            let mut cache = library.lock().unwrap();
            cache.for_token(&t);
            if op == "snapshot" {
                return Ok(json!({"value": snapshot(player, &cache)}));
            }
            let query = args["query"].as_str().unwrap_or("").trim().to_lowercase();
            let recent = player.recent_tracks(12);
            let mut suggestions = Vec::new();
            if !query.is_empty() {
                let tracks = recent.iter()
                    .chain(cache.search_tracks.iter().filter(|(at, _)| at.elapsed() < SEARCH_TRACK_TTL).map(|(_, t)| t))
                    .chain(cache.liked.iter().flat_map(|(_, page)| &page.entries))
                    .chain(cache.opened.iter().flat_map(|(_, _, page)| &page.entries))
                    .chain(cache.mix_preview.iter().flat_map(|(_, _, page)| &page.entries));
                for track in tracks {
                    let label = format!("{} - {}", track.artist, track.title);
                    if label.to_lowercase().contains(&query) && !suggestions.contains(&label) {
                        suggestions.push(label);
                        if suggestions.len() == 8 { break; }
                    }
                }
            }
            Ok(json!({"value":{"suggestions":suggestions}}))
        }
        "queue_move" | "queue_play" => {
            let index = args["index"].as_u64().ok_or("Не указан номер трека.")? as usize;
            let expected = args["expected"].as_str().filter(|id| !id.is_empty()).ok_or("Не указан ID трека.")?;
            let applied = if op == "queue_move" {
                let to = args["to"].as_u64().ok_or("Не указана позиция.")? as usize;
                let target = args["target"].as_str().ok_or("Не указан ID цели.")?;
                player.move_queued(index, to, expected, target)
            } else {
                player.play_queued(index, expected)
            };
            if !applied { return Err("Очередь изменилась. Обновите список.".into()); }
            Ok(json!({"value":true, "state":remote(player)}))
        }
        "search" => search_player(library, &current_token(token, data_dir), args, vk::search_for_player),
        "library" => {
            let t = current_token(token, data_dir);
            if t.is_empty() { return Err(NO_TOKEN.into()); }
            let page = library_listing(library, &t, args["refresh"] == true)?;
            // «Мне нравится» и «Мой микс» уже открываются из бокового меню.
            // Здесь отдаём только плейлисты из медиатеки VK.
            let playlists: Vec<_> = page.entries.iter().map(playlist_json).collect();
            // Запрос списка не должен менять активный источник или сеанс воспроизведения.
            let mut value = json!({
                "signed_in": true,
                "liked": true,
                // Без query: панель откроет playlist_items и покажет треки микса.
                "sections": [{ "id": MIX_SECTION, "label": "Мой микс", "kind": "mix", "icon": "radio" }],
                "playlists": playlists,
                "partial": page.partial,
            });
            // Не делаем отдельный сетевой вызов при каждом открытии плеера.
            if let Some((at, liked)) = &library.lock().unwrap().liked
                && at.elapsed() < LIBRARY_CACHE_TTL && !liked.partial
            {
                value["liked_count"] = json!(liked.entries.len());
            }
            Ok(json!({"value": value}))
        }
        "playlist_items" => {
            let key = args["id"].as_str().unwrap_or("").trim();
            if key.is_empty() { return Err("Не указан ID плейлиста VK.".into()); }
            let t = current_token(token, data_dir);
            if t.is_empty() { return Err(NO_TOKEN.into()); }
            let refresh = args["refresh"] == true;
            let (playlist, page) = if key == LIKED_SECTION {
                (liked_section_json(), read_liked(library, &t, refresh)?)
            } else if key == MIX_SECTION {
                (mix_section_json(), read_mix_preview(library, &t, mix_queue, refresh)?)
            } else {
                let playlist = find_playlist(library, &t, key, "")?;
                let page = read_playlist(library, &t, &playlist, refresh)?;
                (playlist_json(&playlist), page)
            };
            let tracks: Vec<_> = page.entries.iter().map(playlist_track_json).collect();
            Ok(json!({"value":{"playlist":playlist,"tracks":tracks,"partial":page.partial}}))
        }
        "seek" => {
            // Контракт ядра: {"delta": <сек>, "abs": <bool>}.
            // abs=true — delta это абсолютная позиция; abs=false — относительный
            // сдвиг от текущей позиции (pos + delta).
            match args.get("delta").and_then(Value::as_f64) {
                Some(delta) => {
                    let abs = args.get("abs").and_then(Value::as_bool).unwrap_or(false);
                    let pos = if abs { delta } else { player.pos() + delta };
                    if player.seek(pos) {
                        Ok(json!({"value": true, "state": remote(player)}))
                    } else {
                        Err("Сейчас нечего перематывать.".into())
                    }
                }
                None => Err("Не указана позиция для перемотки.".into()),
            }
        }
        "like" => {
            // Контракт ядра: args = {"liked": <bool>} — поставить/убрать лайк.
            let liked = args.get("liked").and_then(Value::as_bool).unwrap_or(true);
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() {
                return Err(msg);
            }
            let t = current_token(token, data_dir);
            let id = args["id"].as_str().unwrap_or("").trim();
            let track = if id.is_empty() {
                player.current_track().ok_or_else(|| "Сейчас ничего не играет.".to_string())?
            } else {
                match cached_playback_track(player, id) {
                    Some(track) => track,
                    None => known_catalog_track(library, &t, id)?
                        .ok_or_else(|| "Трек для лайка не найден.".to_string())?,
                }
            };
            let new_liked = vk::set_like(&t, &track, liked).map_err(|e| e.to_string())?;
            if player.current_track().is_some_and(|cur| cur.id == track.id) {
                player.set_liked(new_liked);
            }
            let mut cache = library.lock().unwrap();
            cache.for_token(&t);
            cache.set_liked(&track.id, new_liked);
            Ok(json!({
                "value": true,
                "liked": new_liked,
                "state": remote(player),
            }))
        }
        "play_liked" => {
            // Контракт ядра: args = {"shuffle": bool, "queue": bool}.
            // Берём «Мои аудиозаписи» (лайкнутые через audio.add), перемешиваем
            // и собираем полную очередь. «Понравившиеся» всегда играем в
            // случайном порядке, поэтому перемешиваем независимо от флага
            // shuffle, который ядро передаёт (true только если явно попросили
            // «вперемешку»).
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() {
                return Err(msg);
            }
            let t = current_token(token, data_dir);
            let mut tracks = vk::liked_music(&t, 200).map_err(|e| e.to_string())?;
            if tracks.is_empty() {
                return Err("В понравившихся пока нет треков.".into());
            }
            // Все треки из «Моих аудиозаписей» — «понравившиеся» по определению.
            // Помечаем каждый, чтобы признак сохранялся при авто-переходе по
            // очереди, а не только у первого трека.
            {
                let mut cache = library.lock().unwrap();
                cache.for_token(&t);
                for tr in &mut tracks {
                    tr.liked = true;
                    cache.remember_like(&tr.id, true);
                }
            }
            if tracks.len() > 1 {
                shuffle_tracks(&mut tracks);
            }
            let mut queue = tracks.into_iter();
            match queue.next() {
                Some(track) => {
                    let rest: Vec<_> = queue.collect();
                    if rest.is_empty() {
                        player.play(track.clone());
                    } else {
                        player.play_queue(track.clone(), rest);
                    }
                    Ok(json!({
                        "value": track_to_json(&track),
                        "state": remote(player),
                    }))
                }
                None => Err("В понравившихся нет треков.".into()),
            }
        }
        "play_id" => {
            // Клик по треку в списке «Очередь»/«Недавно играло»: ядро шлёт
            // {"id": <ID>, "title": ..., "author": ...}. Ищем трек в плеере
            // (current/queue/recent) и ставим его играть.
            let id = args.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            if id.is_empty() {
                return Err("Не указан id трека.".into());
            }
            // После `unqueue` трек уже изъят из очереди — проверяем и его.
            let track = match player.take_removed(&id).or_else(|| player.take_by_id(&id)) {
                Some(track) => Some(track),
                None => known_catalog_track(library, &current_token(token, data_dir), &id)?,
            };
            match track {
                Some(track) => {
                    player.play(track.clone());
                    if current_token(token, data_dir).is_empty() {
                        let msg = ensure_token(creds, token, data_dir);
                        if !msg.is_empty() {
                            return Err(msg);
                        }
                    }
                    let t = current_token(token, data_dir);
                    sync_liked(player, &t, library);
                    Ok(json!({
                        "value": track_to_json(&track),
                        "state": remote(player),
                    }))
                }
                None => Err("Трек не найден.".into()),
            }
        }
        "unqueue" => {
            // Убрать трек из очереди по индексу (UI «Очередь» → «Убрать» / клик).
            // Удалённый трек сохраняется в `removed` для последующего play_id.
            match args.get("index").and_then(Value::as_u64) {
                Some(i) => {
                    if player.unqueue_checked(i as usize, args["expected"].as_str()) {
                        Ok(json!({"value": true, "state": remote(player)}))
                    } else {
                        Err("Неверный номер в очереди.".into())
                    }
                }
                None => Err("Не указан номер в очереди.".into()),
            }
        }
        "play_playlist" => {
            let key = args["id"].as_str().unwrap_or("").trim();
            let name = ["query", "name", "title"].iter().filter_map(|k| args[*k].as_str())
                .map(str::trim).find(|s| !s.is_empty()).unwrap_or("");
            if key.is_empty() && name.is_empty() { return Err("Не указан плейлист VK.".into()); }
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() { return Err(msg); }
            let t = current_token(token, data_dir);
            if targets_mix(key, name) {
                if key == MIX_SECTION && args["queue"] == true {
                    return Err("Мой микс — бесконечный поток. Запусти его кнопкой воспроизведения.".into());
                }
                let (found, track) = play_mix(player, &t, mix_queue)?;
                sync_liked(player, &t, library);
                return Ok(json!({
                    "value": track_to_json(&track), "track": track_to_json(&track),
                    "playlist": found.title, "state": remote(player),
                }));
            }
            let (title, mut tracks) = if key == LIKED_SECTION {
                ("Мне нравится".to_owned(), read_liked(library, &t, false)?.entries)
            } else {
                let playlist = find_playlist(library, &t, key, name)?;
                let tracks = read_playlist(library, &t, &playlist, false)?.entries;
                (playlist.title, tracks)
            };
            if tracks.is_empty() { return Err("В плейлисте нет доступных треков.".into()); }
            if let Some(index) = args["index"].as_u64() {
                let i = usize::try_from(index).map_err(|_| "Неверная позиция в плейлисте.")?;
                if i >= tracks.len() { return Err("Неверная позиция в плейлисте.".into()); }
                tracks.drain(..i);
            } else if args["shuffle"] == true {
                shuffle_tracks(&mut tracks);
            }
            let first = tracks.remove(0);
            let mut queued = false;
            if args["queue"] == true && player.status().playing {
                tracks.insert(0, first.clone());
                player.enqueue_tracks(tracks);
                queued = true;
            } else {
                player.play_queue(first.clone(), tracks);
                if key != LIKED_SECTION { sync_liked(player, &t, library); }
            }
            Ok(json!({
                "value": track_to_json(&first), "track": track_to_json(&first),
                "playlist": title, "queued": queued, "state": remote(player),
            }))
        }
        "enqueue" => {
            let id = ["id", "query"].iter().filter_map(|k| args[*k].as_str())
                .map(str::trim).find(|s| !s.is_empty()).ok_or("Не указан трек VK.")?;
            let t = current_token(token, data_dir);
            let track = match cached_playback_track(player, id) {
                Some(track) => track,
                None => known_catalog_track(library, &t, id)?
                    .ok_or("Трек не найден. Повтори поиск или открой плейлист ещё раз.")?,
            };
            player.enqueue_tracks([track]);
            Ok(json!({"value": true, "state": remote(player)}))
        }
        "repeat" | "propose" | "respond" => Err("неизвестная команда".into()),
        _ => Err(format!("неизвестная команда: {}", op)),
    }
}

/// Track в формате контракта ядра.
fn track_to_json(t: &Track) -> Value {
    json!({
        "ID": t.id,
        "Title": t.title,
        "Author": t.artist,
        "Url": t.url,
        "cover": t.cover,
        "Art": t.cover,
        "art": t.cover,
    })
}

fn is_mix_playlist(name: &str) -> bool {
    matches!(name.to_lowercase().replace('ё', "е").as_str(),
        "мой микс" | "микс" | "включи мой микс" | "включи микс" | "мой микс vk" | "мой микс вк")
}

/// Включить «Мой микс» VK — бесконечную персональную подборку.
///
/// Микс не является обычным плейлистом: VK отдаёт его порциями
/// (`audio.getStreamMixAudios` с `append` = 0, 1, 2, ...). Поэтому первый трек
/// играет сразу, остальные первой порции встают в очередь, а следующие порции
/// плеер подгружает сам, когда очередь заканчивается (`Player::play_stream`).
///
/// Возвращает `Err` с понятным сообщением, если микс недоступен: например,
/// токен получен для публичного API и внутренние методы его не принимают.
fn play_mix(
    player: &Arc<Player>,
    token: &str,
    queue_size: usize,
) -> Result<(mix::Mix, Track), String> {
    let found = mix::find_my_mix(token).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("ошибка 5") || msg.contains("error 5") {
            "VK не принял токен для внутреннего API микса. Войдите заново («проверь вк токен») или вставьте токен из приложения VK Музыка.".to_string()
        } else {
            format!("Не удалось получить «Мой микс»: {}", msg)
        }
    })?;

    // VK часто отдаёт меньше запрошенного (иногда 2–3 трека), поэтому первую
    // порцию добираем до размера из настроек: иначе очередь кончается сразу.
    // `queue_size` уже ограничен в `mix_queue_from`.
    let (mut page, next_append) = mix::fetch_filled(token, &found.id, 0, queue_size)
        .map_err(|e| format!("Не удалось получить треки микса: {}", e))?;
    if page.is_empty() {
        return Err("VK вернул пустой микс. Попробуйте позже.".to_string());
    }

    let first = page.remove(0);
    let rest = page;

    // Подкачка следующих порций. Клонируем токен и mix_id: замыкание живёт в
    // плеере до остановки и не должно зависеть от наших `Arc<Mutex<..>>`.
    // Стартуем с `next_append`: добор первой порции мог уйти вперёд.
    let mix_id = found.id.clone();
    let tk = token.to_string();
    player.play_stream_from(first.clone(), rest, next_append, move |append| {
        // Следующие порции тоже добираем — по той же причине, что и первую.
        mix::fetch_filled(&tk, &mix_id, append, queue_size)
            .map(|(tracks, next)| (tracks, Some(next)))
            .map_err(|e| e.to_string())
    });

    Ok((found, first))
}

/// Перемешать треки в случайном порядке (in-place) без внешних зависимостей
/// (xorshift32 + Фишер-Йетс, семя из системных часов).
fn shuffle_tracks(tracks: &mut [Track]) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0x9E3779B9);
    let mut state = seed | 1;
    // xorshift32
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    for i in (1..tracks.len()).rev() {
        let j = (next() as usize) % (i + 1);
        tracks.swap(i, j);
    }
}

fn status(player: &Player) -> String {
    format_status(&player.status())
}

fn format_status(n: &Now) -> String {
    if !n.playing {
        "Сейчас ничего не играет.".to_string()
    } else if n.paused {
        format!("На паузе: {} - {}.", n.artist, n.title)
    } else {
        format!("Играет: {} - {}.", n.artist, n.title)
    }
}

/// Текущий токен: из памяти или из файла.
fn current_token(token: &Arc<Mutex<String>>, data_dir: &std::path::Path) -> String {
    let mem = token.lock().unwrap().clone();
    if !mem.is_empty() {
        return mem;
    }
    auth::load_token(data_dir).unwrap_or_default()
}

/// Если токена нет — попытка автовхода по логину/паролю. Возвращает непустое сообщение
/// об ошибке, либо пустую строку, если токен теперь есть.
fn ensure_token(
    creds: &Arc<Mutex<Creds>>,
    token: &Arc<Mutex<String>>,
    data_dir: &std::path::Path,
) -> String {
    if !current_token(token, data_dir).is_empty() {
        return String::new();
    }
    let c = creds.lock().unwrap().clone();
    if !c.valid() {
        return NO_TOKEN.to_string();
    }
    match auth::request_token(&c) {
        Ok(tok) => {
            *token.lock().unwrap() = tok.clone();
            auth::save_token(data_dir, &tok);
            String::new()
        }
        // VK запросил подтверждение (2FA/OTP). Если код уже задан в конфиге
        // (otp_code), отправляем его автоматически, не требуя голосовой команды.
        Err(AuthErr::CodeRequested(_)) if c.has_otp() => {
            match auth::submit_code(&c, &c.otp_code) {
                Ok(tok) => {
                    *token.lock().unwrap() = tok.clone();
                    auth::save_token(data_dir, &tok);
                    String::new()
                }
                Err(AuthErr::CodeRequested(m)) => m,
                Err(AuthErr::Message(m)) => m,
            }
        }
        Err(AuthErr::Message(m)) => m,
        Err(AuthErr::CodeRequested(m)) => m,
    }
}

/// Ввод СМС-кода и сохранение токена.
fn submit_code(
    creds: &Arc<Mutex<Creds>>,
    token: &Arc<Mutex<String>>,
    data_dir: &std::path::Path,
    code: &str,
) -> Result<String, AuthErr> {
    let c = creds.lock().unwrap().clone();
    match auth::submit_code(&c, code) {
        Ok(tok) => {
            *token.lock().unwrap() = tok.clone();
            auth::save_token(data_dir, &tok);
            Ok("Токен получен и сохранён.".to_string())
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn remote_reports_pause_without_losing_the_active_track() {
        let mut track = Now {
            id: "track-1".into(),
            playing: true,
            ..Now::default()
        };
        let playing = remote_state(&track, 12.0);
        assert_eq!(playing["playing"], true);
        assert_eq!(playing["active"], true);
        assert_eq!(playing["paused"], false);

        track.paused = true;
        let paused = remote_state(&track, 12.0);
        assert_eq!(paused["playing"], false);
        assert_eq!(paused["active"], true);
        assert_eq!(paused["paused"], true);
        assert_eq!(paused["cur"]["ID"], "track-1");
        assert_eq!(paused["pos"], 12.0);

        let idle = remote_state(&Now::default(), 0.0);
        assert_eq!(idle["playing"], false);
        assert_eq!(idle["active"], false);
        assert_eq!(idle["paused"], false);
    }

    #[test]
    fn autoplay_defaults_to_mix_and_respects_the_selected_mode() {
        let player = Player::new();
        let mode = autoplay_from(&Map::new());
        assert_eq!(autoplay_request(&mode, &player), ("play", json!({"query":"Мой микс"})));
        assert_eq!(autoplay_request("Мне нравится", &player).0, "play_liked");
        assert_eq!(autoplay_request("Продолжить очередь", &player).0, "play");
        assert_eq!(remote(&player)["pcm_released"], true);
    }

    #[test]
    fn queue_protocol_checks_ids_and_accepts_legacy_unqueue() {
        let player = Player::new();
        let token = Arc::new(Mutex::new("mock-token".to_owned()));
        let creds = Arc::new(Mutex::new(Creds::from_settings(&Map::new())));
        let cache = Mutex::new(LibraryCache::default());
        let call = |op, args| handle_music(op, &args, &player, &token, &creds, std::path::Path::new(""), 25, &cache);
        player.enqueue_tracks(["a", "b", "c"].map(|id| Track {
            id: id.into(), title: id.into(), artist: "A".into(), duration: 10,
            url: String::new(), cover: String::new(), ring_cover: String::new(),
            owner_id: 1, audio_id: 3, genre: 0, liked: false,
        }));
        assert!(call("related", json!({"play":true})).unwrap_err().contains("Сначала"));
        assert_eq!(player.queue_len(), 3);
        assert_eq!(autoplay_request("Продолжить очередь", &player).0, "next");
        let view = call("snapshot", Value::Null).unwrap();
        assert_eq!(view["value"]["source"], "vkpymusic");
        assert_eq!(view["value"]["can_reorder"], true);
        assert!(call("queue_move", json!({"index":0,"to":2,"expected":"a","target":"b"})).is_err());
        assert!(call("queue_play", json!({"index":0,"expected":"b"})).is_err());
        assert!(call("unqueue", json!({"index":0,"expected":"c"})).is_err());
        call("queue_move", json!({"index":0,"to":2,"expected":"a","target":"c"})).unwrap();
        assert_eq!(player.queue_preview(3).into_iter().map(|t| t.id).collect::<Vec<_>>(), ["b","c","a"]);
        call("unqueue", json!({"index":1})).unwrap();
        assert_eq!(player.take_removed("c").unwrap().id, "c");
        call("queue_play", json!({"index":1,"expected":"a"})).unwrap();
        assert_eq!(player.recent_tracks(1)[0].id, "a");
        assert_eq!(player.queue_preview(3).len(), 1);
        assert_eq!(call("prev", Value::Null).unwrap_err(), "Нет предыдущего трека.");
        call("next", Value::Null).unwrap();
        assert_eq!(call("prev", Value::Null).unwrap()["value"]["ID"], "a");
        assert_eq!(player.queue_preview(1)[0].id, "b");
        assert_eq!(call("related", json!({"expected":""})).unwrap()["value"]["ID"], "b");
        player.stop_and_clear();
    }

    #[test]
    fn snapshot_likes_follow_changes_and_reset_with_account() {
        let player = Player::new();
        let mut cache = LibraryCache::default();
        cache.for_token("one");
        cache.set_liked("07", true);
        cache.set_liked("7", true);
        cache.set_liked("7", false);
        assert_eq!(snapshot(&player, &cache)["liked_ids"], json!(["07"]));
        cache.for_token("two");
        assert_eq!(snapshot(&player, &cache)["liked_ids"], json!([]));
    }

    #[test]
    fn remote_exposes_cover_without_snapshot() {
        let cover = "https://cdn.example.com/art.jpg?size=1200x1200&sign=sample";
        let track = Now { id: "track-1".into(), cover: cover.into(), playing: true, ..Now::default() };
        let state = remote_state(&track, 5.0);
        assert_eq!(state["cover"], cover);
        assert_eq!(state["cur"]["ID"], "track-1");
        assert_eq!(state["playing"], true);
        assert!(remote_state(&Now::default(), 0.0)["cover"].is_null());
    }

    #[test]
    fn ring_and_web_player_get_different_cover_sizes() {
        let art = "https://cdn.example.com/full.jpg?size=1184x1184";
        let mini = "https://cdn.example.com/mini.jpg?size=600x600";
        let n = Now { id: "track-1".into(), cover: art.into(), ring_cover: mini.into(), playing: true, ..Now::default() };
        assert_eq!(remote_state(&n, 0.0)["cover"], mini);
        assert_eq!(remote_state(&n, 0.0)["cur"]["art"], mini);
        let row = snapshot_track(&n);
        assert!(row.get("Art").is_none());
        assert_eq!(row["art"], mini);
        assert_eq!(row["Thumb"], art);
    }

    #[test]
    fn only_explicit_mix_aliases_route_to_mix() {
        assert!(is_mix_playlist("Мой микс"));
        assert!(!is_mix_playlist("Рок из моей медиатеки"));
        assert!(!is_mix_playlist("vkpl:-1:42"));
    }

    #[test]
    fn playlist_track_for_ui_does_not_contain_stream_url() {
        let t = Track {
            id: "vktrack:-1:3".into(), title: "Трек".into(), artist: "Артист".into(),
            url: "https://cdn.example.com/audio?key=private".into(), duration: 10,
            cover: "https://cdn.example.com/art.jpg".into(), ring_cover: String::new(), owner_id: -1, audio_id: 3,
            genre: 0, liked: false,
        };
        let row = playlist_track_json(&t);
        assert_eq!(row["ID"], t.id);
        assert_eq!(row["Art"], t.cover);
        assert!(row.get("Url").is_none());
        assert!(!row.to_string().contains("private"));
    }

    #[test]
    fn library_rpc_matches_jarvis_without_switching_playback() {
        let token = Arc::new(Mutex::new("mock-token".to_owned()));
        let creds = Arc::new(Mutex::new(Creds::from_settings(&Map::new())));
        let player = Player::new();
        let playlist = vk::playlist_from(&json!({
            "owner_id":-2,"id":18,"title":"Saved","count":1,"access_key":"keep-private"
        })).unwrap();
        let track = Track {
            id: "vktrack:-1:3".into(), title: "Трек".into(), artist: "Артист".into(),
            url: "https://cdn.example.com/audio?key=private".into(), duration: 10,
            cover: String::new(), ring_cover: String::new(), owner_id: -1, audio_id: 3, genre: 0, liked: false,
        };
        let key = playlist.key();
        let cache = Mutex::new(LibraryCache {
            token: "mock-token".into(),
            listing: Some((Instant::now(), vk::LibraryPage { entries: vec![playlist], partial: false })),
            opened: VecDeque::from([(key.clone(), Instant::now(), vk::LibraryPage { entries: vec![track], partial: false })]),
            ..LibraryCache::default()
        });
        let call = |op, args| handle_music(op, &args, &player, &token, &creds, std::path::Path::new(""), 25, &cache);
        let list = call("library", json!({})).unwrap();
        assert_eq!(list["value"]["liked"], true);
        assert!(list["value"].get("liked_count").is_none());
        assert_eq!(list["value"]["sections"][0], json!({
            "id": MIX_SECTION, "label": "Мой микс", "kind": "mix", "icon": "radio",
        }));
        assert_eq!(list["value"]["playlists"].as_array().unwrap().len(), 1);
        assert_eq!(list["value"]["playlists"][0]["ID"], key);
        assert!(list.get("state").is_none());
        assert!(!list.to_string().contains("keep-private"));
        let items = call("playlist_items", json!({"id":key})).unwrap();
        assert_eq!(items["value"]["tracks"][0]["ID"], "vktrack:-1:3");
        assert!(items.get("state").is_none());
        assert!(!items.to_string().contains("key=private"));
        assert!(!player.status().playing);
        call("enqueue", json!({"id":"vktrack:-1:3"})).unwrap();
        assert_eq!(player.queue_len(), 1);
    }

    #[test]
    fn liked_section_can_be_read_and_queued_without_playback() {
        let token = Arc::new(Mutex::new("mock-token".to_owned()));
        let creds = Arc::new(Mutex::new(Creds::from_settings(&Map::new())));
        let player = Player::new();
        let track = Track {
            id: "vktrack:-1:42".into(), title: "Трек".into(), artist: "VK".into(),
            url: "https://cdn.example.com/audio?key=private".into(), duration: 10,
            cover: String::new(), ring_cover: String::new(), owner_id: -1,
            audio_id: 42, genre: 0, liked: true,
        };
        let cache = Mutex::new(LibraryCache {
            token: "mock-token".into(),
            liked: Some((Instant::now(), vk::LibraryPage { entries: vec![track], partial: false })),
            ..LibraryCache::default()
        });
        let call = |op, args| handle_music(op, &args, &player, &token, &creds, std::path::Path::new(""), 25, &cache);
        let list = call("playlist_items", json!({"id":"liked"})).unwrap();
        assert_eq!(list["value"]["playlist"]["ID"], "liked");
        let row = &list["value"]["tracks"][0];
        assert_eq!(row["ID"], "vktrack:-1:42");
        assert_eq!(row["Liked"], true);
        assert!(list.get("state").is_none());
        assert!(!list.to_string().contains("key=private"));
        call("enqueue", json!({"id":row["ID"]})).unwrap();
        assert_eq!(player.queue_preview(1)[0].audio_id, 42);
        assert!(!player.status().playing);
    }

    #[test]
    fn mix_card_opens_cached_preview_without_starting_playback() {
        let token = Arc::new(Mutex::new("mock-token".to_owned()));
        let creds = Arc::new(Mutex::new(Creds::from_settings(&Map::new())));
        let player = Player::new();
        let track = Track {
            id: "1_42".into(), title: "Трек микса".into(), artist: "VK".into(),
            url: "https://cdn.example.com/audio?key=private".into(), duration: 10,
            cover: String::new(), ring_cover: String::new(), owner_id: 1,
            audio_id: 42, genre: 0, liked: false,
        };
        let empty = vk::LibraryPage { entries: Vec::new(), partial: false };
        let cache = Mutex::new(LibraryCache {
            token: "mock-token".into(),
            listing: Some((Instant::now(), empty)),
            mix_preview: Some((Instant::now(), 25, vk::LibraryPage { entries: vec![track], partial: true })),
            ..LibraryCache::default()
        });
        let call = |op, args| handle_music(op, &args, &player, &token, &creds, std::path::Path::new(""), 25, &cache);
        assert!(targets_mix("vk-mix", ""));
        assert!(targets_mix("", "Мой микс"));
        assert!(!targets_mix("vkpl:1:2", "Мой микс"));
        let lib = call("library", json!({})).unwrap();
        assert_eq!(lib["value"]["playlists"], json!([]));
        assert_eq!(lib["value"]["sections"][0]["id"], MIX_SECTION);
        let list = call("playlist_items", json!({"id": MIX_SECTION})).unwrap();
        assert_eq!(list["value"]["playlist"]["ID"], MIX_SECTION);
        assert_eq!(list["value"]["playlist"]["Generated"], true);
        let row = &list["value"]["tracks"][0];
        assert_eq!(row["ID"], "1_42");
        assert!(list.get("state").is_none());
        assert!(!list.to_string().contains("key=private"));
        call("enqueue", json!({"id":row["ID"]})).unwrap();
        assert_eq!(player.queue_preview(1)[0].audio_id, 42);
        assert!(!player.status().playing);
    }

    #[test]
    fn search_for_player_returns_clickable_tracks_without_changing_playback() {
        let player = Player::new();
        let token = Arc::new(Mutex::new("mock-token".to_owned()));
        let creds = Arc::new(Mutex::new(Creds::from_settings(&Map::new())));
        let cache = Mutex::new(LibraryCache::default());
        let track = |owner_id| Track {
            id: "3".into(), title: "Трек".into(), artist: "Артист".into(),
            url: "https://cdn.example.com/audio?key=private".into(), duration: 10,
            cover: "https://cdn.example.com/art.jpg".into(), ring_cover: String::new(), owner_id, audio_id: 3,
            genre: 0, liked: false,
        };
        let args = json!({"query":"  Scooter  ","type":"all"});
        let out = search_player(&cache, "mock-token", &args, |t, q| {
            assert_eq!(t, "mock-token");
            assert_eq!(q, "Scooter");
            Ok(vec![track(-1), track(-1), track(-2)])
        }).unwrap();
        let items = out["value"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["ID"], "vktrack:-1:3");
        assert_eq!(items[0]["Art"], "https://cdn.example.com/art.jpg");
        assert_eq!(items[0]["Duration"], 10);
        assert_eq!(items[1]["ID"], "vktrack:-2:3");
        assert!(!out.to_string().contains("key=private"));
        assert!(out.get("state").is_none());
        assert!(!player.status().playing);
        assert_eq!(player.queue_len(), 0);

        let call = |op, args| handle_music(op, &args, &player, &token, &creds, std::path::Path::new(""), 25, &cache);
        let hints = call("suggest", json!({"query":"арТИ"})).unwrap();
        assert_eq!(hints["value"]["suggestions"], json!(["Артист - Трек"]));
        assert_eq!(call("suggest", json!({"query":" "})).unwrap()["value"]["suggestions"], json!([]));
        assert!(call("search", json!({"query":"   "})).unwrap_err().contains("поисковый запрос"));
        call("enqueue", json!({"id":items[1]["ID"],"query":items[1]["ID"]})).unwrap();
        assert_eq!(player.queue_preview(1)[0].owner_id, -2);
        assert_eq!(known_catalog_track(&cache, "mock-token", "vktrack:-1:3").unwrap().unwrap().owner_id, -1);
        assert!(known_catalog_track(&cache, "another-token", "vktrack:-1:3").unwrap().is_none());
    }

    #[test]
    fn search_for_player_handles_empty_results_and_propagates_errors() {
        let cache = Mutex::new(LibraryCache::default());
        let args = json!({"query":"q"});
        assert_eq!(search_player(&cache, "mock-token", &args, |_, _| Ok(vec![])).unwrap(),
            json!({"value":{"items":[]}}));
        assert_eq!(search_player(&cache, "mock-token", &args, |_, _| Err(vk::VkError("VK mock error".into()))).unwrap_err(),
            "VK mock error");
        assert_eq!(search_player(&cache, "", &args, |_, _| panic!("must not fetch without token")).unwrap_err(), NO_TOKEN);
    }

    /// Размер очереди микса берётся из настройки `mix_queue`.
    #[test]
    fn mix_queue_reads_setting() {
        assert_eq!(mix_queue_from(&settings(json!({"mix_queue": 30}))), 30);
        assert_eq!(mix_queue_from(&settings(json!({"mix_queue": 1}))), 1);
        assert_eq!(mix_queue_from(&settings(json!({"mix_queue": 50}))), 50);
    }

    /// Без настройки — значение по умолчанию.
    #[test]
    fn mix_queue_defaults_when_absent() {
        assert_eq!(mix_queue_from(&settings(json!({}))), mix::MIX_QUEUE_TARGET);
        // Нечисловое значение тоже даёт значение по умолчанию, а не панику.
        assert_eq!(
            mix_queue_from(&settings(json!({"mix_queue": "много"}))),
            mix::MIX_QUEUE_TARGET
        );
    }

    /// 0 и завышенные значения ограничиваются: очередь из 0 треков бессмысленна,
    /// а сотни — лишние запросы к VK и память.
    #[test]
    fn mix_queue_is_clamped() {
        assert_eq!(mix_queue_from(&settings(json!({"mix_queue": 0}))), 1);
        assert_eq!(mix_queue_from(&settings(json!({"mix_queue": 999}))), 50);
    }

    /// Ограничение кеша треков осталось прежним (настройка над новой).
    #[test]
    fn cache_max_unchanged() {
        assert_eq!(cache_max_from(&settings(json!({"cache_tracks": 5}))), 5);
        assert_eq!(cache_max_from(&settings(json!({"cache_tracks": 99}))), 20);
        assert_eq!(cache_max_from(&settings(json!({}))), 1);
    }
}
