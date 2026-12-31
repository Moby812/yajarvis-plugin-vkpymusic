//! Точка входа плагина: инструменты для модели, быстрые команды и связывание
//! VK API, авторизации, плеера и паузы на разговор.
//!
//! Разделяемое состояние (токен, креды) хранится в `Arc<Mutex<..>>`, чтобы клоны
//! внутри async-будущего из `request()` ссылались на одни и те же данные и могли
//! обновлять токен после ввода СМС-кода.

use crate::auth::{self, AuthErr, Creds};
use crate::bridge::HostBridge;
use crate::loudness::NormMode;
use crate::mix;
use crate::player::{Now, Player, RECENT_MAX, Repeat, TalkMode};
use crate::talk::DialogPause;
use crate::vk::{self, Track};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const NO_TOKEN: &str = "Вход в VK не выполнен. Откройте карточку плагина в веб-панели и нажмите «Войти в VK» или «Токен VK».";

const LOGIN_DRAFT_TTL: Duration = Duration::from_secs(300);

const LIKED_SECTION: &str = "liked";
const MIX_SECTION: &str = "vk-mix";

const LIBRARY_CACHE_TTL: Duration = Duration::from_secs(180);
const MAX_CACHED_PLAYLISTS: usize = 4;
const MAX_CACHED_SEARCH_TRACKS: usize = 300;
const SEARCH_TRACK_TTL: Duration = Duration::from_secs(900);
type SavedCopies = VecDeque<((i64, i64), i64)>;
const MAX_SAVED_COPIES: usize = 512;

#[derive(Default)]
struct LibraryCache {
    known_likes: VecDeque<(String, bool)>,
    // (Владелец оригинала, ID трека) → ID собственной записи из audio.add.
    saved_copies: SavedCopies,
    // Удалённая копия может ещё играть. Повторный лайк сохраняет оригинал заново.
    removed_copies: SavedCopies,
    account: Option<i64>,
    copies_path: Option<PathBuf>,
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
            page.entries.iter().find(|t| t.matches_id(id))
                .map(|t| (key.as_str(), at.elapsed() < LIBRARY_CACHE_TTL, t))
        })
    }

    fn search_track(&self, id: &str) -> Option<Track> {
        self.search_tracks.iter()
            .find(|(at, t)| t.matches_id(id) && at.elapsed() < SEARCH_TRACK_TTL)
            .map(|(_, t)| t.clone())
    }

    // У старой панели в play_id нет индекса. Восстанавливаем порядок, только
    // если трек однозначно относится к одному свежему списку.
    fn library_tail(&self, id: &str) -> Vec<Track> {
        let lists = self.opened.iter().map(|(_, at, page)| (at, page))
            .chain(self.liked.iter().map(|(at, page)| (at, page)));
        let mut matches = lists.filter(|(at, _)| at.elapsed() < LIBRARY_CACHE_TTL)
            .flat_map(|(_, page)| page.entries.iter().enumerate()
                .filter(move |(_, t)| t.matches_id(id))
                .map(move |(i, _)| &page.entries[i+1..]));
        match (matches.next(), matches.next()) {
            (Some(tail), None) => tail.to_vec(),
            _ => Vec::new(),
        }
    }

    // Resolve only the IDs from this click. Searches from other tabs may have
    // updated cache order, and audio URLs must never come from the panel.
    fn search_selection(&self, id: &str, next: &Value) -> Result<(Track, Vec<Track>), String> {
        let ids = next.as_array().filter(|v| v.len() <= 50)
            .ok_or("Неверный список треков.")?;
        let find = |key: &str| self.search_track(key)
            .filter(|t| t.id == key)
            .ok_or_else(|| "Результаты поиска устарели. Повторите поиск.".to_owned());
        let first = find(id)?;
        let mut rest = Vec::with_capacity(ids.len());
        for raw in ids {
            let key = raw.as_str().ok_or("Неверный ID трека.")?;
            if key != id && !rest.iter().any(|t: &Track| t.id == key) {
                rest.push(find(key)?);
            }
        }
        Ok((first, rest))
    }

    fn bind_account(&mut self, user: i64, dir: &Path) {
        self.account = Some(user);
        if dir.as_os_str().is_empty() { return; }
        let path = dir.join("vk_copies.json");
        self.copies_path = Some(path.clone());
        if std::fs::metadata(&path).is_ok_and(|m| m.len() <= 64 * 1024)
            && let Ok(data) = std::fs::read(path)
            && let Ok((owner, records)) = serde_json::from_slice::<(i64, SavedCopies)>(&data)
            && owner == user
        {
            for (key, copy) in records.into_iter().take(MAX_SAVED_COPIES) {
                if self.saved_copies.len() == MAX_SAVED_COPIES { break; }
                if key.0 != 0 && key.0 != user && key.1 > 0 && copy > 0
                    && !self.saved_copies.iter().any(|&(k, c)| k == key || c == copy)
                {
                    self.saved_copies.push_back((key, copy));
                }
            }
        }
    }

    fn persist_copies(&self) {
        let (Some(user), Some(path)) = (self.account, &self.copies_path) else { return };
        let tmp = path.with_extension("tmp");
        let data = serde_json::to_vec(&(user, &self.saved_copies)).expect("numeric VK IDs");
        if std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
            eprintln!("vkpymusic: не удалось сохранить ID добавленных песен");
        }
    }

    fn like_target(&self, track: &Track) -> vk::LikeTarget {
        let mut target = vk::LikeTarget::new(track, self.account);
        if let Some(id) = target.copy {
            // Снятие лайка из «Моей музыки» должно затронуть и исходный трек.
            if let Some(&(key, _)) = self.saved_copies.iter().find(|(_, copy)| *copy == id) {
                target.original = key;
            } else if let Some(&(key, _)) = self.removed_copies.iter().find(|(_, copy)| *copy == id) {
                target.original = key;
                target.copy = None;
            }
        }
        if target.copy.is_none() {
            target.copy = self.saved_copies.iter().find(|(key, _)| *key == target.original)
                .map(|&(_, copy)| copy);
        }
        target
    }

    fn remember_copy(&mut self, key: (i64, i64), id: i64) {
        self.saved_copies.retain(|&(k, c)| k != key && c != id);
        self.removed_copies.retain(|&(_, c)| c != id);
        self.saved_copies.truncate(MAX_SAVED_COPIES - 1);
        self.saved_copies.push_front((key, id));
        self.persist_copies();
    }

    fn forget_copy(&mut self, key: (i64, i64), id: i64) {
        // Старая запись могла быть найдена только сейчас, без связки на диске.
        self.removed_copies.push_front((key, id));
        self.removed_copies.truncate(RECENT_MAX);
        if let Some(index) = self.saved_copies.iter().position(|&entry| entry == (key, id)) {
            self.saved_copies.remove(index);
            self.persist_copies();
        }
    }

    fn store_liked_page(&mut self, page: vk::LibraryPage<Track>) {
        // Только полный ответ позволяет заметить удаление копии в приложении VK.
        if !page.partial && let Some(user) = self.account {
            let ids: std::collections::HashSet<_> = page.entries.iter()
                .filter(|t| t.owner_id == user).map(|t| t.audio_id).collect();
            let before = self.saved_copies.len();
            self.saved_copies.retain(|(_, copy)| ids.contains(copy));
            if before != self.saved_copies.len() { self.persist_copies(); }
        }
        self.liked = Some((Instant::now(), page));
    }

    fn remember_like(&mut self, id: &str, liked: bool) {
        self.known_likes.retain(|(key, _)| key != id);
        self.known_likes.push_front((id.to_owned(), liked));
        self.known_likes.truncate(512);
    }

    fn set_liked(&mut self, id: &str, liked: bool) {
        self.remember_like(id, liked);
        if let Some((at, page)) = &mut self.liked {
            *at = at.checked_sub(LIBRARY_CACHE_TTL).unwrap_or(*at);
            if !liked { page.entries.retain(|t| !t.matches_id(id)); }
        }
        if let Some((_, _, page)) = &mut self.mix_preview {
            for t in page.entries.iter_mut().filter(|t| t.matches_id(id)) {
                t.liked = liked;
            }
        }
        for (_, track) in self.search_tracks.iter_mut().filter(|(_, t)| t.matches_id(id)) {
            track.liked = liked;
        }
        for (_, _, page) in &mut self.opened {
            for t in page.entries.iter_mut().filter(|t| t.matches_id(id)) {
                t.liked = liked;
            }
        }
    }
}

fn talk_mode_from(settings: &Map<String, Value>) -> TalkMode {
    match settings.get("talk_mode").and_then(Value::as_str) {
        Some("Приглушение") => TalkMode::Duck,
        Some("Без изменений") => TalkMode::Unchanged,
        // До первого сохранения новой настройки ядро передаёт старые флаги.
        None if settings.get("pause_on_talk") == Some(&Value::Bool(false)) => {
            if settings.get("duck_on_talk") == Some(&Value::Bool(true)) {
                TalkMode::Duck
            } else {
                TalkMode::Unchanged
            }
        }
        _ => TalkMode::Pause,
    }
}

fn norm_mode_from(settings: &Map<String, Value>) -> NormMode {
    NormMode::from_setting(settings.get("normalize").and_then(Value::as_str))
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

/// Временный черновик логина/пароля в ОЗУ во время пошагового входа в карточке.
/// На диск не сохраняется, сбрасывается сразу после входа, ошибки, выхода или по таймауту.
#[derive(Default)]
struct PendingLogin {
    login: String,
    password: String,
    updated_at: Option<Instant>,
}

impl PendingLogin {
    fn expired(&self) -> bool {
        self.updated_at.is_some_and(|at| at.elapsed() > LOGIN_DRAFT_TTL)
    }

    fn set_login(&mut self, login: String) {
        self.login = login;
        self.password.clear();
        self.updated_at = Some(Instant::now());
    }

    fn take_for_password(&mut self, password: String) -> Option<Creds> {
        if self.expired() || self.login.is_empty() {
            self.clear();
            return None;
        }
        self.password = password;
        self.updated_at = Some(Instant::now());
        Some(Creds {
            login: self.login.clone(),
            password: self.password.clone(),
            otp_code: String::new(),
        })
    }

    fn creds(&mut self) -> Option<Creds> {
        if self.expired() || self.login.is_empty() || self.password.is_empty() {
            self.clear();
            return None;
        }
        self.updated_at = Some(Instant::now());
        Some(Creds {
            login: self.login.clone(),
            password: self.password.clone(),
            otp_code: String::new(),
        })
    }

    fn clear(&mut self) {
        self.login.clear();
        self.password.clear();
        self.updated_at = None;
    }
}

pub struct VkPlugin {
    player: Arc<Player>,
    data_dir: PathBuf,
    token: Arc<Mutex<String>>,
    creds: Arc<Mutex<Creds>>,
    pending_login: Arc<Mutex<PendingLogin>>,
    /// Кешированное имя профиля VK (заполняется после проверки токена, очищается при выходе).
    profile_name: Arc<Mutex<Option<String>>>,
    /// Последний активный режим нормализации (для тумблера виджета на главной).
    last_active_norm: Arc<Mutex<NormMode>>,
    autoplay: Mutex<String>,
    dialog_pause: Arc<Mutex<DialogPause>>,
    library: Arc<Mutex<LibraryCache>>,
    /// Сколько треков «Моего микса» набирать в очередь (настройка `mix_queue`).
    /// Меняется на лету через `configure`, поэтому в `AtomicUsize`.
    mix_queue: Arc<AtomicUsize>,
}

impl VkPlugin {
    pub fn new(settings: &Map<String, Value>) -> VkPlugin {
        Self::with_bridge(settings, None)
    }

    pub fn with_bridge(settings: &Map<String, Value>, bridge: Option<HostBridge>) -> VkPlugin {
        Self::with_data_dir_and_bridge(settings, auth::data_dir(), bridge)
    }

    #[cfg(test)]
    fn with_data_dir(settings: &Map<String, Value>, data_dir: PathBuf) -> VkPlugin {
        Self::with_data_dir_and_bridge(settings, data_dir, None)
    }

    fn with_data_dir_and_bridge(
        settings: &Map<String, Value>,
        data_dir: PathBuf,
        bridge: Option<HostBridge>,
    ) -> VkPlugin {
        let logged_out = auth::is_logged_out(&data_dir);
        let (token, creds) = if let Some(saved) = auth::load_any_token(&data_dir) {
            (saved, Creds::default())
        } else if !logged_out {
            if let Some(legacy_tok) = vk::token_from(settings) {
                // Бесшовная миграция готового токена из настроек прошлых версий (<= 2.1.0).
                auth::save_token(&data_dir, "", &legacy_tok);
                (legacy_tok, Creds::default())
            } else {
                (String::new(), Creds::from_settings(settings))
            }
        } else {
            (String::new(), Creds::default())
        };
        let norm = norm_mode_from(settings);
        let player = Player::with_bridge(bridge);
        player.set_loudness_dir(&data_dir);
        player.set_preload(preload_from(settings));
        player.set_talk_mode(talk_mode_from(settings));
        player.set_norm_mode(norm);
        let last_active_norm = if norm == NormMode::Off { NormMode::Standard } else { norm };
        VkPlugin {
            player,
            data_dir,
            token: Arc::new(Mutex::new(token)),
            creds: Arc::new(Mutex::new(creds)),
            pending_login: Arc::new(Mutex::new(PendingLogin::default())),
            profile_name: Arc::new(Mutex::new(None)),
            last_active_norm: Arc::new(Mutex::new(last_active_norm)),
            library: Arc::new(Mutex::new(LibraryCache::default())),
            dialog_pause: Arc::new(Mutex::new(DialogPause::default())),
            autoplay: Mutex::new(autoplay_from(settings)),
            mix_queue: Arc::new(AtomicUsize::new(mix_queue_from(settings))),
        }
    }

    fn settings_changed(&self, settings: &Map<String, Value>) {
        // Авторизация управляется кнопками карточки (vk-login / vk-token / vk-status / vk-logout),
        // поэтому сохранение настроек плеера не сбрасывает вход и не трогает сеанс.
        self.player.set_talk_mode(talk_mode_from(settings));
        let norm = norm_mode_from(settings);
        self.player.set_norm_mode(norm);
        if norm != NormMode::Off {
            *self.last_active_norm.lock().unwrap() = norm;
        }
        *self.autoplay.lock().unwrap() = autoplay_from(settings);
        self.player.set_preload(preload_from(settings));
        self.mix_queue.store(mix_queue_from(settings), Ordering::SeqCst);
    }
}

fn preload_from(settings: &Map<String, Value>) -> usize {
    settings.get("preload_tracks").and_then(Value::as_u64)
        .unwrap_or(1).min(crate::preload::MAX_AHEAD as u64) as usize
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

fn tools() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "name": "vk_search",
            "description": "Ищет музыку в ВКонтакте по названию песни или исполнителю и возвращает короткий список найденных треков (без воспроизведения). Не используй для «моего микса» или «моей волны»: это персональная подборка, её включает play_music с запросом «мой микс».",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Название песни или исполнитель. Не передавай сюда «микс»/«мой микс»/«мою волну»."}
                },
                "required": ["query"]
            }
        }),
        json!({
            "type": "function",
            "name": "vk_login",
            "description": "Проверяет наличие входа ВКонтакте или подсказывает, как войти через карточку плагина в веб-панели.",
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
        json!({
            "type": "function",
            "name": "vk_check_token",
            "description": "Проверяет действительность текущего токена ВКонтакте и возвращает имя профиля.",
            "parameters": {
                "type": "object",
                "properties": {}
            }
        }),
    ]
}

fn handle_command(text: &str, player: &Arc<Player>) -> Value {
    // Быстрые команды вызываются ядром с жёстким таймаутом 2 с — здесь допустимы
    // только мгновенные локальные действия без сетевых обращений к VK.
    // Запросы вроде «включи мой микс», «проверь вк токен» и «вк код ...»
    // возвращают null и идут через music.play / инструменты / panel.action.
    match text {
        "стоп музыка" | "останови музыку" => {
            player.stop_and_clear();
            json!("Остановил музыку.")
        }
        "пауза" => {
            if player.pause() {
                json!("Пауза.")
            } else {
                Value::Null
            }
        }
        "продолжи музыку" | "продолжить" => {
            if player.resume() {
                json!("Продолжил.")
            } else {
                Value::Null
            }
        }
        "что играет" | "какая музыка" => json!(status(player)),
        _ => Value::Null,
    }
}

fn clip_message(msg: &str) -> String {
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        return "Готово.".into();
    }
    let clipped: String = trimmed.chars().take(480).collect();
    clipped
}

fn panel_reply(message: &str, prompt: Option<Value>) -> Value {
    let mut out = json!({"message": clip_message(message)});
    if let Some(p) = prompt {
        out["prompt"] = p;
    }
    out
}

fn login_prompt() -> Value {
    json!({
        "step": "login",
        "label": "Логин VK (телефон или email)",
        "type": "text",
    })
}

fn password_prompt() -> Value {
    json!({
        "step": "password",
        "label": "Пароль VK",
        "type": "password",
    })
}

fn code_prompt() -> Value {
    json!({
        "step": "code",
        "label": "Код подтверждения VK",
        "type": "password",
    })
}

fn token_prompt() -> Value {
    json!({
        "step": "token",
        "label": "Готовый VK токен для аудио",
        "type": "password",
    })
}

fn logout_confirm_prompt() -> Value {
    json!({
        "step": "confirm",
        "label": "Подтвердите выход из VK",
        "type": "select",
        "options": [
            {"value": "confirm", "label": "Выйти из VK"},
            {"value": "cancel", "label": "Отмена"},
        ],
    })
}

struct PanelCtx<'a> {
    player: &'a Arc<Player>,
    token: &'a Arc<Mutex<String>>,
    creds: &'a Arc<Mutex<Creds>>,
    pending: &'a Arc<Mutex<PendingLogin>>,
    profile_name: &'a Arc<Mutex<Option<String>>>,
    library: &'a Arc<Mutex<LibraryCache>>,
    dialog_pause: &'a Arc<Mutex<DialogPause>>,
    data_dir: &'a Path,
}

impl PanelCtx<'_> {
    fn reset_session(&self) {
        self.player.reset_account();
        *self.library.lock().unwrap() = LibraryCache::default();
        *self.dialog_pause.lock().unwrap() = DialogPause::default();
        self.player.set_dialog_active(false);
    }

    fn remember_profile(&self, name: &str) {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            *self.profile_name.lock().unwrap() = Some(trimmed.to_owned());
        }
    }

    fn apply_token(&self, login: &str, new_token: String) {
        let prev = current_token(self.token);
        if !prev.is_empty() && prev != new_token {
            self.reset_session();
            *self.profile_name.lock().unwrap() = None;
        }
        *self.token.lock().unwrap() = new_token.clone();
        *self.creds.lock().unwrap() = Creds::default();
        self.pending.lock().unwrap().clear();
        auth::save_token(self.data_dir, login, &new_token);
    }

    fn logout(&self) {
        self.reset_session();
        self.token.lock().unwrap().clear();
        *self.creds.lock().unwrap() = Creds::default();
        self.pending.lock().unwrap().clear();
        *self.profile_name.lock().unwrap() = None;
        auth::forget_token(self.data_dir);
        auth::mark_logged_out(self.data_dir);
    }

    /// Уборка при удалении плагина (`uninstall` RPC в YaJarvis 0.11.6+):
    /// мягко гасим плеер и аудиовыход, очищаем секреты из памяти и удаляем файл токена
    /// до того, как ядро остановит процесс и сотрёт папку плагина.
    fn uninstall(&self) {
        self.reset_session();
        self.token.lock().unwrap().clear();
        *self.creds.lock().unwrap() = Creds::default();
        self.pending.lock().unwrap().clear();
        *self.profile_name.lock().unwrap() = None;
        auth::forget_token(self.data_dir);
    }
}

/// Динамическое состояние карточки плагина (`provides: ["panel_state"]`, YaJarvis 0.11.9+).
/// Работает мгновенно из памяти без сетевых вызовов (таймаут ядра 2 с).
fn handle_panel_state(token: &Arc<Mutex<String>>, profile_name: &Arc<Mutex<Option<String>>>) -> Value {
    if current_token(token).is_empty() {
        json!({
            "message": "Вход в VK не выполнен. Войдите по логину и паролю или вставьте готовый токен.",
            "visible": ["vk-login", "vk-token"],
        })
    } else {
        let message = match profile_name.lock().unwrap().as_deref() {
            Some(name) if !name.is_empty() => format!("Вход в VK выполнен ({name})."),
            _ => "Вход в VK выполнен.".to_owned(),
        };
        json!({
            "message": clip_message(&message),
            "visible": ["vk-status", "vk-logout"],
        })
    }
}

const WIDGET_ID: &str = "vk-music";

fn norm_mode_short(mode: NormMode) -> &'static str {
    match mode {
        NormMode::Off => "Выкл",
        NormMode::Standard => "−14 LUFS",
        NormMode::Loud => "−11 LUFS",
    }
}

fn norm_mode_hint(mode: NormMode) -> &'static str {
    match mode {
        NormMode::Off => "Выключено",
        NormMode::Standard => "Стандарт (−14 LUFS)",
        NormMode::Loud => "Погромче (−11 LUFS)",
    }
}

/// Отрисовка виджета «VK Музыка» для главной страницы YaJarvis 0.11.9+ (`panel.widget.render`).
/// Только данные из памяти без сетевых запросов.
fn render_vk_widget(
    player: &Player,
    token: &Arc<Mutex<String>>,
    profile_name: &Arc<Mutex<Option<String>>>,
) -> Value {
    if current_token(token).is_empty() {
        return json!({
            "title": "VK Музыка",
            "badge": "Нет входа",
            "accent": "warn",
            "blocks": [
                {
                    "type": "text",
                    "text": "Откройте карточку VKpyMusic в «Подключениях» и нажмите «Войти в VK» или «Токен VK».",
                    "muted": true
                }
            ]
        });
    }

    let now = player.status();
    let (badge, accent) = if now.playing && !now.paused {
        ("Играет", "ok")
    } else if now.playing && now.paused {
        ("Пауза", "warn")
    } else {
        ("Готово", "acc")
    };
    let subtitle = if now.playing {
        if now.artist.is_empty() {
            now.title.clone()
        } else {
            format!("{} — {}", now.artist, now.title)
        }
    } else {
        profile_name
            .lock()
            .unwrap()
            .as_deref()
            .map(|name| format!("Профиль: {name}"))
            .unwrap_or_default()
    };

    let mut actions = vec![
        json!({"label": "Мой микс", "action": "play-mix", "primary": true}),
        json!({"label": "Мне нравится", "action": "play-liked"}),
    ];
    if now.playing {
        actions.push(json!({"label": "Похожие", "action": "play-radio"}));
        actions.push(json!({
            "label": if now.paused { "Продолжить" } else { "Пауза" },
            "action": "toggle-pause"
        }));
    }

    let norm = player.norm_mode();
    let queue_len = player.queue_len();
    let queue_val = if player.has_refill() {
        format!("{queue_len}+ (поток)")
    } else {
        queue_len.to_string()
    };
    let mut list_items = vec![
        json!({"label": "В очереди", "value": queue_val}),
        json!({"label": "Громкость", "value": norm_mode_short(norm)}),
    ];
    if now.playing && !now.album.is_empty() {
        list_items.push(json!({"label": "Альбом", "value": now.album}));
    }

    json!({
        "title": "VK Музыка",
        "subtitle": subtitle,
        "badge": badge,
        "accent": accent,
        "blocks": [
            {"type": "actions", "items": actions},
            {
                "type": "toggle",
                "label": "Выравнивание громкости",
                "hint": norm_mode_hint(norm),
                "action": "toggle-norm",
                "checked": norm != NormMode::Off
            },
            {"type": "list", "items": list_items}
        ]
    })
}

fn handle_widget_action(
    params: &Value,
    player: &Arc<Player>,
    token: &Arc<Mutex<String>>,
    creds: &Arc<Mutex<Creds>>,
    profile_name: &Arc<Mutex<Option<String>>>,
    last_active_norm: &Arc<Mutex<NormMode>>,
    data_dir: &Path,
    mix_queue: usize,
    library: &Mutex<LibraryCache>,
) -> Result<Value, String> {
    let widget_id = params["id"].as_str().unwrap_or(WIDGET_ID);
    if !widget_id.is_empty() && widget_id != WIDGET_ID {
        return Err(format!("Неизвестный виджет «{widget_id}»."));
    }
    let action = params["action"].as_str().unwrap_or("");
    let message = match action {
        "play-mix" => {
            handle_music(
                "play",
                &json!({"query": "Мой микс"}),
                player,
                token,
                creds,
                data_dir,
                mix_queue,
                library,
            )?;
            "Включил «Мой микс».".to_owned()
        }
        "play-liked" => {
            handle_music(
                "play_liked",
                &json!({"shuffle": false}),
                player,
                token,
                creds,
                data_dir,
                mix_queue,
                library,
            )?;
            "Включил «Мне нравится».".to_owned()
        }
        "play-radio" => {
            handle_music(
                "related",
                &json!({"play": true}),
                player,
                token,
                creds,
                data_dir,
                mix_queue,
                library,
            )?;
            "Включил похожие треки.".to_owned()
        }
        "toggle-pause" => {
            let now = player.status();
            if now.playing && now.paused {
                if player.resume() { "Продолжил воспроизведение.".to_owned() } else { "Не удалось продолжить.".to_owned() }
            } else if now.playing {
                if player.pause() { "Поставил на паузу.".to_owned() } else { "Сейчас ничего не играет.".to_owned() }
            } else {
                "Сейчас ничего не играет.".to_owned()
            }
        }
        "toggle-norm" => {
            let enable = params
                .get("payload")
                .and_then(|p| p.get("checked"))
                .and_then(Value::as_bool)
                .unwrap_or_else(|| player.norm_mode() == NormMode::Off);
            let next = if enable {
                let saved = *last_active_norm.lock().unwrap();
                if saved == NormMode::Off { NormMode::Standard } else { saved }
            } else {
                let cur = player.norm_mode();
                if cur != NormMode::Off {
                    *last_active_norm.lock().unwrap() = cur;
                }
                NormMode::Off
            };
            player.set_norm_mode(next);
            format!("Выравнивание громкости: {}.", norm_mode_hint(next))
        }
        _ => return Err(format!("Неизвестное действие виджета «{action}».")),
    };
    let mut view = render_vk_widget(player, token, profile_name);
    view["message"] = json!(clip_message(&message));
    Ok(view)
}

fn handle_panel_action(params: &Value, ctx: &PanelCtx<'_>) -> Value {
    handle_panel_action_with(
        params,
        ctx,
        auth::request_token,
        auth::submit_code,
        vk::check_token,
    )
}

fn handle_panel_action_with(
    params: &Value,
    ctx: &PanelCtx<'_>,
    req_token: impl Fn(&Creds) -> Result<String, AuthErr>,
    send_code: impl Fn(&Creds, &str) -> Result<String, AuthErr>,
    verify_token: impl Fn(&str) -> Result<String, vk::VkError>,
) -> Value {
    let action = params["action"].as_str().unwrap_or("");
    let step = params["step"].as_str().unwrap_or("");
    let raw_value = params["value"].as_str().unwrap_or("");
    let value = raw_value.trim();

    match action {
        "vk-login" => match step {
            "" => {
                ctx.pending.lock().unwrap().clear();
                let existing = current_token(ctx.token);
                if !existing.is_empty() {
                    return match verify_token(&existing) {
                        Ok(name) => {
                            ctx.remember_profile(&name);
                            panel_reply(&format!("Вход выполнен. Профиль: {name}."), None)
                        }
                        Err(e) => panel_reply(
                            &format!(
                                "Текущий токен недействителен ({e}). Введите логин VK для повторного входа."
                            ),
                            Some(login_prompt()),
                        ),
                    };
                }
                panel_reply("Введите логин VK (телефон или email).", Some(login_prompt()))
            }
            "login" => {
                if value.is_empty() {
                    return panel_reply(
                        "Укажите логин VK (телефон или email).",
                        Some(login_prompt()),
                    );
                }
                ctx.pending.lock().unwrap().set_login(value.to_owned());
                panel_reply("Теперь введите пароль VK.", Some(password_prompt()))
            }
            "password" => {
                if raw_value.is_empty() {
                    return panel_reply("Введите пароль VK.", Some(password_prompt()));
                }
                let Some(c) = ctx
                    .pending
                    .lock()
                    .unwrap()
                    .take_for_password(raw_value.to_owned())
                else {
                    return panel_reply(
                        "Сеанс ввода истёк. Введите логин VK заново.",
                        Some(login_prompt()),
                    );
                };
                match req_token(&c) {
                    Ok(tok) => {
                        ctx.apply_token(&c.login, tok);
                        panel_reply("Вход выполнен, токен VK сохранён.", None)
                    }
                    Err(AuthErr::CodeRequested(m)) => panel_reply(&m, Some(code_prompt())),
                    Err(AuthErr::Message(m)) => {
                        ctx.pending.lock().unwrap().clear();
                        panel_reply(&m, None)
                    }
                }
            }
            "code" => {
                if value.is_empty() || !value.chars().all(|c| c.is_ascii_digit()) {
                    return panel_reply(
                        "Укажите цифровой код подтверждения VK.",
                        Some(code_prompt()),
                    );
                }
                let c = ctx
                    .pending
                    .lock()
                    .unwrap()
                    .creds()
                    .or_else(|| {
                        let legacy = ctx.creds.lock().unwrap().clone();
                        legacy.valid().then_some(legacy)
                    });
                let Some(c) = c else {
                    return panel_reply(
                        "Сеанс входа истёк. Нажмите «Войти в VK» и введите логин с паролем заново.",
                        None,
                    );
                };
                match send_code(&c, value) {
                    Ok(tok) => {
                        ctx.apply_token(&c.login, tok);
                        panel_reply("Вход выполнен, токен VK сохранён.", None)
                    }
                    Err(AuthErr::CodeRequested(m)) => panel_reply(&m, Some(code_prompt())),
                    Err(AuthErr::Message(m)) => {
                        ctx.pending.lock().unwrap().clear();
                        panel_reply(&m, None)
                    }
                }
            }
            _ => panel_reply("Неизвестный шаг входа.", None),
        },
        "vk-token" => match step {
            "" => {
                ctx.pending.lock().unwrap().clear();
                let existing = current_token(ctx.token);
                if existing.is_empty() {
                    return panel_reply(
                        "Токен не задан. Вставьте готовый VK токен для аудио (например, из vkpymusic TokenReceiver).",
                        Some(token_prompt()),
                    );
                }
                match verify_token(&existing) {
                    Ok(name) => {
                        ctx.remember_profile(&name);
                        panel_reply(&format!("Токен действителен. Профиль: {name}."), None)
                    }
                    Err(e) => panel_reply(
                        &format!("{e} Вставьте новый токен VK."),
                        Some(token_prompt()),
                    ),
                }
            }
            "token" => {
                if value.is_empty() {
                    return panel_reply("Вставьте готовый токен VK.", Some(token_prompt()));
                }
                match verify_token(value) {
                    Ok(name) => {
                        ctx.apply_token("", value.to_owned());
                        ctx.remember_profile(&name);
                        panel_reply(
                            &format!("Токен проверен и сохранён. Профиль: {name}."),
                            None,
                        )
                    }
                    Err(e) => panel_reply(
                        &format!("Токен не подошёл: {e}"),
                        Some(token_prompt()),
                    ),
                }
            }
            _ => panel_reply("Неизвестный шаг проверки токена.", None),
        },
        "vk-status" => match step {
            "" => {
                ctx.pending.lock().unwrap().clear();
                let existing = current_token(ctx.token);
                if existing.is_empty() {
                    return panel_reply(
                        "Вход в VK не выполнен. Нажмите «Войти в VK» или «Токен VK».",
                        None,
                    );
                }
                match verify_token(&existing) {
                    Ok(name) => {
                        ctx.remember_profile(&name);
                        panel_reply(&format!("Токен действителен. Профиль: {name}."), None)
                    }
                    Err(e) => panel_reply(
                        &format!("{e} Вставьте новый токен VK или выйдите из аккаунта."),
                        Some(token_prompt()),
                    ),
                }
            }
            "token" => {
                if value.is_empty() {
                    return panel_reply("Вставьте готовый токен VK.", Some(token_prompt()));
                }
                match verify_token(value) {
                    Ok(name) => {
                        ctx.apply_token("", value.to_owned());
                        ctx.remember_profile(&name);
                        panel_reply(
                            &format!("Токен проверен и сохранён. Профиль: {name}."),
                            None,
                        )
                    }
                    Err(e) => panel_reply(
                        &format!("Токен не подошёл: {e}"),
                        Some(token_prompt()),
                    ),
                }
            }
            _ => panel_reply("Неизвестный шаг проверки статуса.", None),
        },
        "vk-logout" => match step {
            "" => {
                let signed_in = !current_token(ctx.token).is_empty()
                    || ctx.creds.lock().unwrap().valid()
                    || auth::load_any_token(ctx.data_dir).is_some();
                if !signed_in {
                    ctx.pending.lock().unwrap().clear();
                    return panel_reply("Вход в VK не выполнен — выходить не из чего.", None);
                }
                panel_reply(
                    "Выйти из аккаунта VK? Сохранённый токен, текущая очередь и кеш медиатеки будут очищены.",
                    Some(logout_confirm_prompt()),
                )
            }
            "confirm" => {
                if value == "confirm" {
                    ctx.logout();
                    panel_reply("Выход из VK выполнен. Сохранённый токен удалён.", None)
                } else {
                    panel_reply("Выход отменён.", None)
                }
            }
            _ => panel_reply("Неизвестный шаг выхода.", None),
        },
        _ => panel_reply("Неизвестное действие плагина.", None),
    }
}

impl Plugin for VkPlugin {
    fn tools(&self) -> Vec<Value> {
        tools()
    }

    fn configure(&self, settings: Map<String, Value>) {
        self.settings_changed(&settings);
    }

    fn request(&self, method: &str, params: Value) -> Response<'_> {
        if method == "volume" {
            let player = Arc::clone(&self.player);
            return Box::pin(async move {
                let gain = params["v"].as_f64().ok_or("Не указана громкость.")?;
                player.set_gain(gain);
                Ok(Value::Null)
            });
        }
        if method == "event" {
            let dialog_pause = Arc::clone(&self.dialog_pause);
            let player = Arc::clone(&self.player);
            return Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    dialog_pause.lock().unwrap().on_event(
                        &params,
                        player.talk_mode() == TalkMode::Pause,
                        &player,
                    );
                })
                .await
                .map_err(|e| format!("Ошибка обработки события: {e}"))?;
                Ok(Value::Null)
            });
        }
        if method == "panel.state" {
            let token = Arc::clone(&self.token);
            let profile_name = Arc::clone(&self.profile_name);
            return Box::pin(async move { Ok(handle_panel_state(&token, &profile_name)) });
        }
        if method == "panel.widget.render" {
            let player = Arc::clone(&self.player);
            let token = Arc::clone(&self.token);
            let profile_name = Arc::clone(&self.profile_name);
            return Box::pin(async move {
                let widget_id = params["id"].as_str().unwrap_or(WIDGET_ID);
                if !widget_id.is_empty() && widget_id != WIDGET_ID {
                    return Err(format!("Неизвестный виджет «{widget_id}»."));
                }
                Ok(render_vk_widget(&player, &token, &profile_name))
            });
        }
        let autoplay = self.autoplay.lock().unwrap().clone();
        let method = method.to_owned();
        let player = Arc::clone(&self.player);
        let token = Arc::clone(&self.token);
        let creds = Arc::clone(&self.creds);
        let pending_login = Arc::clone(&self.pending_login);
        let profile_name = Arc::clone(&self.profile_name);
        let last_active_norm = Arc::clone(&self.last_active_norm);
        let dialog_pause = Arc::clone(&self.dialog_pause);
        let data_dir = self.data_dir.clone();
        let library = Arc::clone(&self.library);
        // Размер очереди микса читаем на каждый запрос: настройку можно
        // поменять в панели, не перезапуская плагин.
        let mix_queue = Arc::clone(&self.mix_queue);

        Box::pin(async move {
            tokio::task::spawn_blocking(move || match method.as_str() {
                "command" => {
                    let text = params.as_str().unwrap_or("");
                    eprintln!("vkpymusic: command <<< {:?}", text);
                    Ok(handle_command(text, &player))
                }
                "panel.action" => {
                    let ctx = PanelCtx {
                        player: &player,
                        token: &token,
                        creds: &creds,
                        pending: &pending_login,
                        profile_name: &profile_name,
                        library: &library,
                        dialog_pause: &dialog_pause,
                        data_dir: &data_dir,
                    };
                    Ok(handle_panel_action(&params, &ctx))
                }
                "panel.widget.action" => {
                    let mix_queue = mix_queue.load(Ordering::SeqCst);
                    handle_widget_action(
                        &params,
                        &player,
                        &token,
                        &creds,
                        &profile_name,
                        &last_active_norm,
                        &data_dir,
                        mix_queue,
                        &library,
                    )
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
                                "«Мой микс» / «Моя волна» — это не название трека, а персональная подборка ВКонтакте. \
                                 Чтобы её включить, вызови play_music с query «мой микс»."
                                    .to_string()
                            } else {
                                let msg = ensure_token(&creds, &token, &data_dir);
                                if !msg.is_empty() {
                                    msg
                                } else {
                                    let t = current_token(&token);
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
                                match submit_code(&creds, &pending_login, &token, &data_dir, code) {
                                    Ok(msg) => msg,
                                    Err(AuthErr::Message(m)) => m,
                                    Err(AuthErr::CodeRequested(m)) => m,
                                }
                            }
                        }
                        "vk_check_token" => {
                            let msg = ensure_token(&creds, &token, &data_dir);
                            if !msg.is_empty() {
                                msg
                            } else {
                                let t = current_token(&token);
                                match vk::check_token(&t) {
                                    Ok(name) => {
                                        if !name.trim().is_empty() {
                                            *profile_name.lock().unwrap() = Some(name.trim().to_owned());
                                        }
                                        format!("Токен действителен. Профиль: {name}")
                                    }
                                    Err(e) => e.to_string(),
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
                    handle_music(op, &args, &player, &token, &creds, &data_dir, mix_queue, &library)
                }
                "uninstall" => {
                    eprintln!("vkpymusic: получено уведомление uninstall, останавливаю плеер и очищаю сеанс");
                    let ctx = PanelCtx {
                        player: &player,
                        token: &token,
                        creds: &creds,
                        pending: &pending_login,
                        profile_name: &profile_name,
                        library: &library,
                        dialog_pause: &dialog_pause,
                        data_dir: &data_dir,
                    };
                    ctx.uninstall();
                    Ok(Value::Null)
                }
                _ => Ok(Value::Null),
            })
            .await
            .map_err(|e| format!("Ошибка выполнения запроса: {e}"))?
        })
    }

    fn stop(&self) {
        self.player.stop_and_clear();
    }
}

/// Ответ музыкального провайдера: текущее состояние (Remote) по контракту ядра.
fn remote(player: &Player) -> Value {
    player.remote_state()
}

#[cfg(test)]
fn remote_state(n: &Now, pos: f64) -> Value {
    crate::player::remote_state_for(n, pos)
}

fn snapshot_track(n: &Now) -> Value {
    // Ядро берёт track.art до верхнего cover для палитры.
    // Веб-плеер нормализует Thumb до Art раньше, чем проверяет track.art.
    let mut obj = json!({
        "ID": n.id, "Title": n.title, "Author": n.artist,
        "Thumb": n.cover,
        "art": (!n.ring_cover.is_empty()).then_some(n.ring_cover.as_str()),
    });
    if !n.album.is_empty() {
        obj["Album"] = json!(n.album);
    }
    obj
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
    let (pos, loading) = player.progress();
    // Недавно проигранные треки («недавно играло») — с обложками.
    let history: Vec<Value> = player
        .history()
        .into_iter()
        .map(|(track, ms)| {
            let mut item = track_to_json(&track);
            item["Updated"] = json!(ms);
            item
        })
        .collect();
    let repeat = player.repeat();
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
        "playing": n.playing && !n.paused,
        "paused": n.paused,
        "loading": loading,
        "track": snapshot_track(&n),
        "pos": pos,
        "dur": n.duration as f64,
        "next": next,
        "history": history,
        "queue": queue_len,
        "can_next": player.can_next(),
        "can_prev": player.can_previous(),
        "can_like": true,
        "liked": ids.contains(n.id.as_str()),
        "repeat": repeat == Repeat::One,
        "repeat_mode": repeat.mode(),
        "cover": n.cover.clone(),
        "link": n.cover.clone(),
        "error": "",
    })
}

/// Обновить отметку на оригинале. Она не доказывает наличие копии в медиатеке.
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
        player.set_liked(&track.id, liked);
    }
}

fn playlist_json(p: &vk::Playlist) -> Value {
    json!({"ID":p.key(),"Title":p.title,"Author":p.author,"Thumb":p.cover,"Count":p.count})
}

fn playlist_track_json(t: &Track) -> Value {
    // Только метаданные: URL потока остаётся внутри плагина.
    let mut obj = json!({"ID":t.id,"Title":t.title,"Author":t.artist,"Art":t.cover,"Duration":t.duration,"Liked":t.liked});
    if !t.album.is_empty() {
        obj["Album"] = json!(t.album);
    }
    obj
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
    c.store_liked_page(page.clone());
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
            page.entries.iter().find(|t| t.matches_id(id)).map(|t| (at.elapsed() < LIBRARY_CACHE_TTL, t))
        });
        if let Some((true, track)) = liked_origin {
            return Ok(Some(track.clone()));
        }
        if let Some(track) = c.search_track(id) { return Ok(Some(track)); }
        if let Some((at, _, page)) = &c.mix_preview
            && at.elapsed() < LIBRARY_CACHE_TTL
            && let Some(track) = page.entries.iter().find(|t| t.matches_id(id))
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
        return Ok(read_liked(cache, token, true)?.entries.into_iter().find(|t| t.matches_id(id)));
    }
    let playlist = find_playlist(cache, token, &key, "")?;
    Ok(read_playlist(cache, token, &playlist, true)?.entries.into_iter().find(|t| t.matches_id(id)))
}

fn cached_playback_track(player: &Player, id: &str) -> Option<Track> {
    player.current_track().filter(|t| t.matches_id(id))
        .or_else(|| player.queue_preview(player.queue_len()).into_iter().find(|t| t.matches_id(id)))
        .or_else(|| player.recent_tracks(RECENT_MAX).into_iter().find(|t| t.matches_id(id)))
}

/// Старые числовые ID неоднозначны, если сохранены записи разных владельцев.
fn resolve_track_id(player: &Player, library: &Mutex<LibraryCache>, raw: &Value) -> Result<String, String> {
    let id = match raw {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        Value::Null => return Ok(String::new()),
        _ => return Err("Неверный ID трека.".into()),
    };
    let Ok(audio) = id.parse::<i64>() else { return Ok(id) };
    let mut ids = player.legacy_ids(audio);
    let cache = library.lock().unwrap();
    let tracks = cache.search_tracks.iter().filter(|(at, _)| at.elapsed() < SEARCH_TRACK_TTL).map(|(_, t)| t)
        .chain(cache.liked.iter().flat_map(|(_, page)| &page.entries))
        .chain(cache.opened.iter().flat_map(|(_, _, page)| &page.entries))
        .chain(cache.mix_preview.iter().flat_map(|(_, _, page)| &page.entries));
    ids.extend(tracks.filter(|t| t.audio_id == audio).map(|t| t.id.clone()));
    if ids.windows(2).any(|pair| pair[0] != pair[1]) {
        return Err("У нескольких записей одинаковый номер. Выберите трек заново.".into());
    }
    Ok(ids.pop().unwrap_or(id))
}

fn radio_source(mut radio: mix::TrackRadio, token: String, append: u32) -> crate::player::Refill {
    crate::player::Refill {
        append,
        load: Box::new(move |offset| {
            radio.page(&token, offset).map(|(tracks, next)| (tracks, Some(next)))
        }),
    }
}

fn play_list(player: &Arc<Player>, first: Track, rest: Vec<Track>, token: &str) {
    let token = token.to_owned();
    player.play_selection(first, rest, Some(Box::new(move |last| {
        mix::TrackRadio::new(last).ok().map(|radio| radio_source(radio, token.clone(), 0))
    })));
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
            let t = current_token(token);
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
                    let queued = if res.specific || rest.is_empty() {
                        player.play(track.clone());
                        0
                    } else {
                        let count = rest.len();
                        player.play_queue(track.clone(), rest);
                        count
                    };
                    eprintln!(
                        "vkpymusic: play query={:?} specific={} queue={} first={} - {}",
                        query, res.specific, queued, track.artist, track.title
                    );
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
            // В 0.11.2 pause_for_voice и ручная пауза передают одинаковые args.
            if player.talk_mode() != TalkMode::Pause {
                eprintln!("vkpymusic: команда music.pause от ядра, режим {:?}", player.talk_mode());
            }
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
            let expected = resolve_track_id(player, library, &args["expected"])?;
            if !expected.is_empty() && !seed.matches_id(&expected) {
                return Err("Трек уже сменился.".into());
            }
            let mut radio = mix::TrackRadio::new(&seed)?;
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() { return Err(msg); }
            let tk = current_token(token);
            let (page, offset) = radio.page(&tk, 0)?;
            let mut tracks = page.into_iter();
            let first = tracks.next().ok_or("VK не нашёл похожих треков.")?;
            let source = radio_source(radio, tk, offset);
            if !player.start_radio(&seed.id, first.clone(), tracks.collect(), source) {
                return Err("Трек уже сменился. Запустите подборку ещё раз.".into());
            }
            Ok(json!({"value":track_to_json(&first), "state":remote(player)}))
        }
        "prev" | "next" | "related" => {
            // В старых ядрах голосовая команда «Дальше» приходит как related.
            let track = if op == "prev" {
                if !player.previous() { return Err("Нет предыдущего трека.".into()); }
                player.current_track()
            } else {
                let expected = resolve_track_id(player, library, &args["expected"])?;
                player.next_command(&expected)?
            };
            let value = track.as_ref().map(track_to_json).unwrap_or(Value::Bool(true));
            Ok(json!({"value":value, "state":remote(player)}))
        }
        "state" => Ok(json!({"state": remote(player)})),
        "snapshot" | "suggest" => {
            let t = current_token(token);
            let mut cache = library.lock().unwrap();
            cache.for_token(&t);
            if op == "snapshot" {
                return Ok(json!({"value": snapshot(player, &cache)}));
            }
            let query = args["query"].as_str().unwrap_or("").trim().to_lowercase();
            let recent = player.recent_tracks(RECENT_MAX);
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
            let expected = match &args["expected"] {
                Value::Null => None,
                Value::String(id) if !id.is_empty() => Some(id.as_str()),
                _ => return Err("Неверный ID трека.".into()),
            };
            let applied = if op == "queue_move" {
                let expected = expected.ok_or("Не указан ID трека.")?;
                let to = args["to"].as_u64().ok_or("Не указана позиция.")? as usize;
                let target = args["target"].as_str().ok_or("Не указан ID цели.")?;
                player.move_queued(index, to, expected, target)
            } else {
                player.play_queued(index, expected)
            };
            if !applied { return Err("Очередь изменилась. Обновите список.".into()); }
            Ok(json!({"value":true, "state":remote(player)}))
        }
        "search" => search_player(library, &current_token(token), args, vk::search_for_player),
        "library" => {
            let t = current_token(token);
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
            let t = current_token(token);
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
        // Иначе ядро может повторить неподдерживаемый dislike как like(false).
        "dislike" => Err("Дизлайк не удаляет песню из VK. Для удаления скажите «Убери лайк».".into()),
        "like" => {
            // Контракт ядра: args = {"liked": <bool>} — поставить/убрать лайк.
            let liked = args.get("liked").and_then(Value::as_bool).unwrap_or(true);
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() {
                return Err(msg);
            }
            let t = current_token(token);
            let key = resolve_track_id(player, library, &args["id"])?;
            let id = key.as_str();
            let track = if id.is_empty() {
                player.current_track().ok_or_else(|| "Сейчас ничего не играет.".to_string())?
            } else {
                match cached_playback_track(player, id) {
                    Some(track) => track,
                    None => known_catalog_track(library, &t, id)?
                        .ok_or_else(|| "Трек для лайка не найден.".to_string())?,
                }
            };
            let needs_account = {
                let mut cache = library.lock().unwrap();
                cache.for_token(&t);
                cache.account.is_none()
            };
            if needs_account && let Ok(user) = vk::current_user_id(&t, Instant::now() + Duration::from_secs(5)) {
                let mut cache = library.lock().unwrap();
                if cache.token == t && cache.account.is_none() { cache.bind_account(user, data_dir); }
            }
            let mut target = {
                let cache = library.lock().unwrap();
                if cache.token != t { return Err("Аккаунт VK изменился.".into()); }
                cache.like_target(&track)
            };
            if !liked && target.copy.is_none() && let Some(user) = target.user {
                let candidate = vk::old_copy(&t, &track, user);
                let cache = library.lock().unwrap();
                if cache.token != t { return Err("Аккаунт VK изменился.".into()); }
                if let Some(id) = candidate
                    && !cache.saved_copies.iter().any(|&(key, c)| c == id && key != target.original)
                {
                    target.copy = Some(id);
                }
            }
            let copy = vk::set_like_with_saved(&t, target, liked).map_err(|e| e.to_string())?;
            let mut cache = library.lock().unwrap();
            if cache.token != t { return Err("Аккаунт VK изменился.".into()); }
            match (target.copy, copy) {
                (Some(id), None) => cache.forget_copy(target.original, id),
                (None, Some(id)) => cache.remember_copy(target.original, id),
                _ => {}
            }
            let mut ids = vec![track.id, vk::track_id(target.original.0, target.original.1, "", "")];
            if let (Some(user), Some(id)) = (target.user, target.copy.or(copy)) {
                ids.push(vk::track_id(user, id, "", ""));
            }
            ids.sort_unstable();
            ids.dedup();
            for id in ids {
                player.set_liked(&id, liked);
                cache.set_liked(&id, liked);
            }
            drop(cache);
            Ok(json!({
                "value": true,
                "liked": liked,
                "state": remote(player),
            }))
        }
        "play_id" => {
            // Клик по треку в списке «Очередь»/«Недавно играло»: ядро шлёт
            // {"id": <ID>, "title": ..., "author": ...}. Ищем трек в плеере
            // (current/queue/recent) и ставим его играть.
            let id = resolve_track_id(player, library, &args["id"])?;
            if id.is_empty() {
                return Err("Не указан id трека.".into());
            }
            // Старая панель вызывает unqueue → play_id. Для перехода внутри
            // плеера сохраняем оставшуюся очередь и источник рекомендаций.
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() { return Err(msg); }
            let t = current_token(token);
            let track = if let Some(ids) = args.get("next_ids") {
                let (track, rest) = {
                    let mut cache = library.lock().unwrap();
                    cache.for_token(&t);
                    cache.search_selection(&id, ids)?
                };
                play_list(player, track.clone(), rest, &t);
                track
            } else if player.can_next() && let Some(track) = player.play_known(&id) {
                track
            } else {
                let track = match player.take_removed(&id).or_else(|| cached_playback_track(player, &id)) {
                    Some(track) => track,
                    None => known_catalog_track(library, &t, &id)?.ok_or("Трек не найден.")?,
                };
                let rest = library.lock().unwrap().library_tail(&id);
                play_list(player, track.clone(), rest, &t);
                track
            };
            sync_liked(player, &t, library);
            Ok(json!({"value":track_to_json(&track), "state":remote(player)}))
        }
        "unqueue" | "queue_remove" => {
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
        "play_playlist" | "play_liked" => {
            let key = if op == "play_liked" { LIKED_SECTION } else { args["id"].as_str().unwrap_or("").trim() };
            let name = ["query", "name", "title"].iter().filter_map(|k| args[*k].as_str())
                .map(str::trim).find(|s| !s.is_empty()).unwrap_or("");
            if key.is_empty() && name.is_empty() { return Err("Не указан плейлист VK.".into()); }
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() { return Err(msg); }
            let t = current_token(token);
            if key != LIKED_SECTION && targets_mix(key, name) {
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
                if args["expected"].as_str().is_some_and(|id| tracks[i].id != id) {
                    return Err("Плейлист изменился. Обновите список треков.".into());
                }
                tracks.drain(..i);
            } else if args["shuffle"] == true {
                shuffle_tracks(&mut tracks);
            }
            let first = tracks[0].clone();
            let queued = args["queue"] == true;
            if queued {
                player.enqueue_tracks(tracks);
            } else {
                play_list(player, tracks.remove(0), tracks, &t);
                if key != LIKED_SECTION { sync_liked(player, &t, library); }
            }
            Ok(json!({
                "value": track_to_json(&first), "track": track_to_json(&first),
                "playlist": title, "queued": queued, "state": remote(player),
            }))
        }
        "enqueue" => {
            let mut key = resolve_track_id(player, library, &args["id"])?;
            if key.is_empty() { key = resolve_track_id(player, library, &args["query"])?; }
            if key.is_empty() { return Err("Не указан трек VK.".into()); }
            let id = key.as_str();
            let t = current_token(token);
            let track = match cached_playback_track(player, id) {
                Some(track) => track,
                None => known_catalog_track(library, &t, id)?
                    .ok_or("Трек не найден. Повтори поиск или открой плейлист ещё раз.")?,
            };
            player.enqueue_tracks([track]);
            Ok(json!({"value": true, "state": remote(player)}))
        }
        "repeat" => {
            let mode = match args.get("mode") {
                Some(mode) if mode == "one" => Repeat::One,
                Some(mode) if mode == "all" => Repeat::All,
                Some(mode) if mode == "off" => Repeat::Off,
                None if args["on"] == true => Repeat::One,
                None if args["on"] == false => Repeat::Off,
                _ => return Err("Неизвестный режим повтора.".into()),
            };
            player.set_repeat(mode);
            Ok(json!({"value":true, "state":remote(player)}))
        }
        "propose" | "respond" => Err("неизвестная команда".into()),
        _ => Err(format!("неизвестная команда: {}", op)),
    }
}

/// Track в формате контракта ядра.
fn track_to_json(t: &Track) -> Value {
    let mut obj = json!({
        "ID": t.id,
        "Title": t.title,
        "Author": t.artist,
        "cover": t.cover,
        "Art": t.cover,
        "art": t.cover,
    });
    if !t.album.is_empty() {
        obj["Album"] = json!(t.album);
    }
    obj
}

fn is_mix_playlist(name: &str) -> bool {
    matches!(
        name.trim().to_lowercase().replace('ё', "е").as_str(),
        "мой микс"
            | "микс"
            | "включи мой микс"
            | "включи микс"
            | "мой микс vk"
            | "мой микс вк"
            | "моя волна"
            | "мою волну"
            | "включи мою волну"
            | "моя волна vk"
            | "моя волна вк"
    )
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
    crate::player::format_status(&player.status())
}

/// Диск читаем только при старте с проверкой владельца.
fn current_token(token: &Arc<Mutex<String>>) -> String {
    token.lock().unwrap().clone()
}

/// Если токена нет — попытка автовхода по логину/паролю. Возвращает непустое сообщение
/// об ошибке, либо пустую строку, если токен теперь есть.
fn ensure_token(
    creds: &Arc<Mutex<Creds>>,
    token: &Arc<Mutex<String>>,
    data_dir: &std::path::Path,
) -> String {
    if !current_token(token).is_empty() {
        return String::new();
    }
    let c = creds.lock().unwrap().clone();
    if !c.valid() {
        return NO_TOKEN.to_string();
    }
    match auth::request_token(&c) {
        Ok(tok) => {
            *token.lock().unwrap() = tok.clone();
            auth::save_token(data_dir, &c.login, &tok);
            String::new()
        }
        // VK запросил подтверждение (2FA/OTP). Если код уже задан в конфиге
        // (otp_code), отправляем его автоматически, не требуя голосовой команды.
        Err(AuthErr::CodeRequested(_)) if c.has_otp() => {
            match auth::submit_code(&c, &c.otp_code) {
                Ok(tok) => {
                    *token.lock().unwrap() = tok.clone();
                    auth::save_token(data_dir, &c.login, &tok);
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
    pending: &Arc<Mutex<PendingLogin>>,
    token: &Arc<Mutex<String>>,
    data_dir: &std::path::Path,
    code: &str,
) -> Result<String, AuthErr> {
    let c = pending
        .lock()
        .unwrap()
        .creds()
        .unwrap_or_else(|| creds.lock().unwrap().clone());
    match auth::submit_code(&c, code) {
        Ok(tok) => {
            *token.lock().unwrap() = tok.clone();
            pending.lock().unwrap().clear();
            *creds.lock().unwrap() = Creds::default();
            auth::save_token(data_dir, &c.login, &tok);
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

    fn sample_track(owner: i64) -> Track {
        Track {
            id: vk::track_id(owner, 42, "A", "B"), owner_id: owner, audio_id: 42,
            artist: "A".into(), title: "B".into(), album: String::new(), duration: 10, genre: 0, liked: false,
            cover: String::new(), ring_cover: String::new(),
            url: "https://cdn.invalid/track.m3u8?key=private".into(),
        }
    }

    #[test]
    fn one_talk_selector_overrides_both_legacy_flags() {
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        let fields: Vec<_> = manifest["settings"].as_array().unwrap().iter()
            .filter(|s| matches!(s["key"].as_str(), Some("talk_mode" | "pause_on_talk" | "duck_on_talk")))
            .collect();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0]["key"], "talk_mode");
        assert_eq!(fields[0]["type"], "select");
        assert_eq!(fields[0]["options"], json!(["Пауза", "Приглушение", "Без изменений"]));
        // Ядро подставляет default до чтения старых настроек.
        assert!(fields[0].get("default").is_none());
        for (index, expected) in [TalkMode::Pause, TalkMode::Duck, TalkMode::Unchanged].into_iter().enumerate() {
            let input = settings(json!({
                "talk_mode": fields[0]["options"][index],
                "pause_on_talk": expected != TalkMode::Pause,
                "duck_on_talk": true,
            }));
            assert_eq!(talk_mode_from(&input), expected);
        }
    }

    #[test]
    fn upgrade_preserves_legacy_talk_behavior_until_selection() {
        assert_eq!(talk_mode_from(&Map::new()), TalkMode::Pause);
        for (pause, duck, mode) in [
            (true, false, TalkMode::Pause), (true, true, TalkMode::Pause),
            (false, true, TalkMode::Duck), (false, false, TalkMode::Unchanged),
        ] {
            let input = settings(json!({"pause_on_talk":pause, "duck_on_talk":duck}));
            assert_eq!(talk_mode_from(&input), mode);
        }
    }

    #[test]
    fn legacy_token_migrates_and_logout_prevents_resurrection() {
        let dir = std::env::temp_dir().join(format!(
            "vk-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();

        // 1. Старый текстовый vk_token.txt (до 1.4.3) мигрирует автоматически.
        std::fs::write(dir.join("vk_token.txt"), "fake-A").unwrap();
        let legacy_settings = settings(json!({"login": "first", "password": "demo"}));
        let p = VkPlugin::with_data_dir(&legacy_settings, dir.clone());
        assert_eq!(current_token(&p.token), "fake-A");
        assert_eq!(auth::load_any_token(&dir).as_deref(), Some("fake-A"));

        // Сохранение настроек плеера не сбрасывает вход и очередь.
        p.player.play_stream(sample_track(1), vec![sample_track(2)], |_| Ok(vec![]));
        p.library.lock().unwrap().remember_like("test", true);
        p.settings_changed(&settings(json!({"mix_queue": 10, "normalize": "Стандарт (−14 LUFS)"})));
        assert_eq!(current_token(&p.token), "fake-A");
        assert_eq!(p.player.queue_len(), 1);
        assert_eq!(p.player.norm_mode(), NormMode::Standard);

        // 2. Выход через карточку очищает сеанс, токен и ставит маркер выхода.
        let ctx = PanelCtx {
            player: &p.player,
            token: &p.token,
            creds: &p.creds,
            pending: &p.pending_login,
            profile_name: &p.profile_name,
            library: &p.library,
            dialog_pause: &p.dialog_pause,
            data_dir: &p.data_dir,
        };
        let ask = handle_panel_action_with(
            &json!({"action": "vk-logout", "step": "", "value": ""}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(ask["prompt"]["step"], "confirm");
        assert_eq!(ask["prompt"]["type"], "select");
        let done = handle_panel_action_with(
            &json!({"action": "vk-logout", "step": "confirm", "value": "confirm"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert!(done["prompt"].is_null());
        assert!(current_token(&p.token).is_empty());
        assert!(auth::load_any_token(&dir).is_none());
        assert!(auth::is_logged_out(&dir));
        assert!(p.player.recent_tracks(RECENT_MAX).is_empty());
        assert_eq!(p.player.queue_len(), 0);
        assert!(!p.player.has_refill());
        assert!(!p.player.can_previous());
        assert!(p.library.lock().unwrap().known_likes.is_empty());

        // 3. После перезапуска старый токен в plugins.json НЕ воскрешает сессию.
        let legacy_tok_settings = settings(json!({"token": "legacy-C"}));
        let after_logout = VkPlugin::with_data_dir(&legacy_tok_settings, dir.clone());
        assert!(current_token(&after_logout.token).is_empty());

        // 4. А на чистой папке (обновление с 2.1.0 без выхода) старый token из настроек мигрирует.
        auth::clear_logged_out(&dir);
        let migrated = VkPlugin::with_data_dir(&legacy_tok_settings, dir.clone());
        assert_eq!(current_token(&migrated.token), "legacy-C");
        assert_eq!(auth::load_any_token(&dir).as_deref(), Some("legacy-C"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_ids_are_accepted_but_ambiguous_numbers_are_rejected() {
        let player = Player::new();
        let cache = Mutex::new(LibraryCache::default());
        let t = sample_track(-5);
        assert!(t.matches_id("-5_42") && t.matches_id("42") && t.matches_id("vktrack:-5:42"));
        assert!(!t.matches_id("5_42"));
        player.enqueue_tracks([t]);
        assert_eq!(resolve_track_id(&player, &cache, &json!(42)).unwrap(), "vktrack:-5:42");
        player.enqueue_tracks([sample_track(5)]);
        assert!(resolve_track_id(&player, &cache, &json!("42")).is_err());
        assert!(player.move_queued(0, 1, "-5_42", "5_42"));
        assert_eq!(player.queue_preview(1)[0].id, "vktrack:5:42");
    }

    #[test]
    fn snapshot_and_transport_replies_hide_stream_urls_and_reject_stale_skips() {
        let player = Player::new();
        let token = Arc::new(Mutex::new("mock".into()));
        let creds = Arc::new(Mutex::new(Creds::default()));
        let cache = Mutex::new(LibraryCache::default());
        let call = |op, args| handle_music(op, &args, &player, &token, &creds, std::path::Path::new(""), 20, &cache);
        player.play_queue(sample_track(-1), vec![sample_track(2)]);
        let view = call("snapshot", Value::Null).unwrap();
        assert!(!view.to_string().contains("key=private"));
        assert_eq!(view["value"]["history"][0]["ID"], "vktrack:-1:42");
        let timestamp = view["value"]["history"][0]["Updated"].as_u64().unwrap();
        assert!(timestamp > 1_600_000_000_000);
        assert!(player.seek(5.0));
        assert_eq!(call("snapshot", Value::Null).unwrap()["value"]["history"][0]["Updated"], timestamp);
        assert!(call("related", json!({"expected":"2_42"})).is_err());
        assert_eq!(player.queue_len(), 1);
        let result = call("related", json!({"expected":"-1_42"})).unwrap();
        assert!(!result.to_string().contains("key=private"));
        assert_eq!(result["value"]["ID"], "vktrack:2:42");
        player.stop_and_clear();
    }

    #[test]
    fn repeat_accepts_panel_modes_and_legacy_voice_commands() {
        let player = Player::new();
        let token = Arc::new(Mutex::new(String::new()));
        let creds = Arc::new(Mutex::new(Creds::default()));
        let cache = Mutex::new(LibraryCache::default());
        let call = |op, args| handle_music(op, &args, &player, &token, &creds, std::path::Path::new(""), 20, &cache);
        for (args, mode) in [
            (json!({"on":true}), "one"), (json!({"mode":"all","on":false}), "all"),
            (json!({"mode":"off"}), "off"), (json!({"mode":"one"}), "one"), (json!({"on":false}), "off"),
        ] {
            let result = call("repeat", args).unwrap();
            assert_eq!(result["state"]["repeat_mode"], mode);
            assert_eq!(result["state"]["repeat"], mode == "one");
            assert_eq!(call("snapshot", Value::Null).unwrap()["value"]["repeat_mode"], mode);
        }
        assert!(call("repeat", json!({"mode":"other"})).is_err());
    }

    #[test]
    fn saved_playlist_and_legacy_id_expose_the_same_tail_in_snapshot() {
        let player = Player::new();
        let token = Arc::new(Mutex::new("mock".into()));
        let creds = Arc::new(Mutex::new(Creds::default()));
        let playlist = vk::playlist_from(&json!({"owner_id":-2,"id":18,"title":"Saved","count":3})).unwrap();
        let key = playlist.key();
        let entries = (1..=3).map(|id| Track { audio_id: 0, ..sample_track(id) }).collect();
        let page = vk::LibraryPage { entries, partial: false };
        let cache = Mutex::new(LibraryCache {
            token: "mock".into(),
            listing: Some((Instant::now(), vk::LibraryPage { entries: vec![playlist], partial: false })),
            opened: VecDeque::from([(key.clone(), Instant::now(), page.clone())]),
            ..LibraryCache::default()
        });
        let call = |op, args| handle_music(op, &args, &player, &token, &creds, Path::new(""), 20, &cache);
        for (op, args) in [
            ("play_id", json!({"id":"vktrack:2:42"})),
            ("play_playlist", json!({"id":key,"index":1,"expected":"vktrack:2:42"})),
        ] {
            call(op, args).unwrap();
            let snapshot = call("snapshot", Value::Null).unwrap();
            assert_eq!(snapshot["value"]["queue"], 1);
            assert_eq!(snapshot["value"]["can_next"], true);
            assert_eq!(snapshot["value"]["next"][0]["ID"], "vktrack:3:42");
            player.stop_and_clear();
        }
        call("play_id", json!({"id":"vktrack:2:42"})).unwrap();
        assert_eq!(player.queue_preview(1)[0].id, "vktrack:3:42");
        player.stop_and_clear();
        let mut cache = cache.lock().unwrap();
        cache.liked = Some((Instant::now(), page));
        assert!(cache.library_tail("vktrack:2:42").is_empty());
        cache.opened.clear();
        assert_eq!(cache.library_tail("vktrack:2:42")[0].id, "vktrack:3:42");
    }

    #[test]
    fn liked_uses_displayed_order_and_queues_without_replacing_playback() {
        let player = Player::new();
        let token = Arc::new(Mutex::new("mock".into()));
        let creds = Arc::new(Mutex::new(Creds::default()));
        let entries = (1..=205).map(|owner| Track { liked: true, ..sample_track(owner) }).collect();
        let cache = Mutex::new(LibraryCache {
            token: "mock".into(),
            liked: Some((Instant::now(), vk::LibraryPage { entries, partial: false })),
            ..LibraryCache::default()
        });
        let call = |args| handle_music("play_liked", &args, &player, &token, &creds, std::path::Path::new(""), 20, &cache);
        assert!(call(json!({"index":202,"expected":"vktrack:1:42"})).is_err());
        assert!(!player.status().playing);
        let result = call(json!({"index":202,"expected":"vktrack:203:42","shuffle":true})).unwrap();
        assert_eq!(result["value"]["ID"], "vktrack:203:42");
        assert!(player.status().liked);
        assert_eq!(player.queue_len(), 2);
        assert!(call(json!({"index":205})).is_err());
        assert_eq!(call(json!({"queue":true,"shuffle":false})).unwrap()["queued"], true);
        assert_eq!(player.status().id, "vktrack:203:42");
        assert_eq!(player.queue_len(), 207);
        assert_eq!(player.queue_preview(3)[2].owner_id, 1);
        player.stop_and_clear();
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
            id: id.into(), title: id.into(), artist: "A".into(), album: String::new(), duration: 10,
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
    fn only_a_confirmed_library_copy_prevents_another_save() {
        let mut cache = LibraryCache::default();
        cache.for_token("first");
        let original = sample_track(-5);
        cache.bind_account(7, Path::new(""));
        let copy = Track { id: "vktrack:7:909".into(), audio_id: 909, ..sample_track(7) };
        cache.remember_like(&original.id, true);
        assert_eq!(cache.like_target(&original).copy, None);
        cache.remember_copy((-5, 42), copy.audio_id);
        cache.set_liked(&original.id, false);
        cache.store_liked_page(vk::LibraryPage { entries: vec![], partial: true });
        assert_eq!(cache.like_target(&original).copy, Some(copy.audio_id));
        cache.store_liked_page(vk::LibraryPage { entries: vec![copy.clone()], partial: false });
        assert_eq!(cache.like_target(&copy), cache.like_target(&original));
        assert_eq!(cache.like_target(&original).copy, Some(copy.audio_id));
        assert_eq!(cache.like_target(&sample_track(-7)).copy, None);
        cache.store_liked_page(vk::LibraryPage { entries: vec![], partial: false });
        assert_eq!(cache.like_target(&original).copy, None);
        assert_eq!(cache.like_target(&copy).original, (7, 909));
        cache.remember_copy((-5, 42), copy.audio_id);
        cache.for_token("second");
        assert_eq!(cache.like_target(&original).copy, None);
    }

    #[test]
    fn reliking_a_still_playing_removed_copy_resaves_the_original() {
        let mut cache = LibraryCache::default();
        cache.bind_account(7, Path::new(""));
        let copy = sample_track(7);
        cache.forget_copy((-5, 18), 42);
        assert_eq!(cache.like_target(&copy), vk::LikeTarget {
            original: (-5, 18), user: Some(7), copy: None,
        });
        cache.remember_copy((-5, 18), 909);
        assert_eq!(cache.like_target(&copy).copy, Some(909));
    }

    #[test]
    fn copy_storage_stays_bounded_after_many_likes() {
        let mut cache = LibraryCache::default();
        for id in 1..=2048 {
            cache.remember_copy((i64::MIN, i64::MAX - id), i64::MAX - id);
        }
        assert_eq!(cache.saved_copies.len(), 512);
        assert_eq!(cache.saved_copies.capacity() * std::mem::size_of::<((i64, i64), i64)>(), 12288);
        assert_eq!(serde_json::to_vec(&(i64::MAX, &cache.saved_copies)).unwrap().len(), 33303);
    }

    #[test]
    fn saved_copy_survives_restart_only_for_the_same_account() {
        let dir = std::env::temp_dir().join(format!("vk-copies-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let mut cache = LibraryCache::default();
        cache.for_token("first");
        cache.bind_account(7, &dir);
        cache.remember_copy((-5, 42), 909);
        let mut restarted = LibraryCache::default();
        restarted.for_token("other");
        restarted.bind_account(8, &dir);
        assert_eq!(restarted.like_target(&sample_track(-5)).copy, None);
        restarted.for_token("renewed");
        restarted.bind_account(7, &dir);
        assert_eq!(restarted.like_target(&sample_track(-5)).copy, Some(909));
        restarted.forget_copy((-5, 42), 909);
        cache.for_token("again");
        cache.bind_account(7, &dir);
        assert!(cache.saved_copies.is_empty());
        std::fs::remove_file(dir.join("vk_copies.json")).unwrap();
        std::fs::remove_dir(dir).unwrap();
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
        assert!(is_mix_playlist("Моя волна"));
        assert!(is_mix_playlist("Мою волну"));
        assert!(!is_mix_playlist("Рок из моей медиатеки"));
        assert!(!is_mix_playlist("Новая волна"));
        assert!(!is_mix_playlist("vkpl:-1:42"));
    }

    #[test]
    fn playlist_track_for_ui_does_not_contain_stream_url() {
        let t = Track {
            id: "vktrack:-1:3".into(), title: "Трек".into(), artist: "Артист".into(), album: "Альбом".into(),
            url: "https://cdn.example.com/audio?key=private".into(), duration: 10,
            cover: "https://cdn.example.com/art.jpg".into(), ring_cover: String::new(), owner_id: -1, audio_id: 3,
            genre: 0, liked: false,
        };
        let row = playlist_track_json(&t);
        assert_eq!(row["ID"], t.id);
        assert_eq!(row["Art"], t.cover);
        assert_eq!(row["Album"], "Альбом");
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
            id: "vktrack:-1:3".into(), title: "Трек".into(), artist: "Артист".into(), album: String::new(),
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
            id: "vktrack:-1:42".into(), title: "Трек".into(), artist: "VK".into(), album: String::new(),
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
            id: "1_42".into(), title: "Трек микса".into(), artist: "VK".into(), album: String::new(),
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
            id: "3".into(), title: "Трек".into(), artist: "Артист".into(), album: String::new(),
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
    fn search_click_replaces_queue_in_visible_order_even_for_known_tracks() {
        let player = Player::new();
        let token = Arc::new(Mutex::new("mock".into()));
        let creds = Arc::new(Mutex::new(Creds::default()));
        let cache = Mutex::new(LibraryCache::default());
        let search = |ids: &[i64]| search_player(&cache, "mock", &json!({"query":"test"}), |_, _| {
            Ok(ids.iter().map(|&id| Track { audio_id: 0, owner_id: 0,
                title: id.to_string(), ..sample_track(id) }).collect())
        }).unwrap();
        let results = search(&[1, 2, 3, 4]);
        let id = |i: usize| results["value"]["items"][i]["ID"].as_str().unwrap();
        search(&[3, 8, 2]); // a second panel has changed the cache order
        let play = |i, next| handle_music("play_id", &json!({"id":id(i),"next_ids":next}),
            &player, &token, &creds, Path::new(""), 20, &cache);
        play(1, json!([id(2),id(3),id(1),id(3)])).unwrap();
        assert_eq!(player.status().id, id(1));
        assert_eq!(player.queue_preview(5).iter().map(|t| t.id.clone()).collect::<Vec<_>>(), [id(2),id(3)]);
        assert!(play(0, json!(["missing"])).is_err());
        assert!(play(0, json!(vec![id(1);51])).is_err());
        assert_eq!(player.status().id, id(1));
        assert_eq!(player.queue_len(), 2);
        play(3, json!([])).unwrap();
        assert_eq!(player.status().id, id(3));
        assert_eq!(player.queue_len(), 0);
        player.stop_and_clear();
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

    /// Старый размер кеша не задаёт число будущих треков.
    #[test]
    fn preload_defaults_and_legacy_settings() {
        assert_eq!(preload_from(&settings(json!({}))), 1);
        assert_eq!(preload_from(&settings(json!({"cache_tracks": 10}))), 1);
        assert_eq!(preload_from(&settings(json!({"preload_tracks": 0}))), 0);
        assert_eq!(preload_from(&settings(json!({"preload_tracks": 2}))), 2);
        assert_eq!(preload_from(&settings(json!({"preload_tracks": 99}))), 20);
    }

    #[test]
    fn normalize_setting_defaults_to_off_and_maps_modes() {
        assert_eq!(norm_mode_from(&settings(json!({}))), NormMode::Off);
        assert_eq!(norm_mode_from(&settings(json!({"normalize": "Выкл"}))), NormMode::Off);
        assert_eq!(
            norm_mode_from(&settings(json!({"normalize": "Стандарт (−14 LUFS)"}))),
            NormMode::Standard
        );
        assert_eq!(
            norm_mode_from(&settings(json!({"normalize": "Погромче (−11 LUFS)"}))),
            NormMode::Loud
        );
    }

    #[test]
    fn manifest_declares_api_2_min_core_permissions_and_panel_actions() {
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        assert_eq!(manifest["version"], "2.4.0");
        assert_eq!(manifest["api"], 2);
        assert_eq!(manifest["min_core"], "0.11.2");
        assert_eq!(manifest["types"], json!(["music", "widget"]));
        assert_eq!(
            manifest["provides"],
            json!(["tools", "commands", "music", "events", "panel_state"])
        );
        assert_eq!(manifest["permissions"], json!(["music.pcm"]));
        let actions = manifest["actions"].as_array().unwrap();
        assert_eq!(actions.len(), 4);
        assert_eq!(actions[0]["id"], "vk-login");
        assert_eq!(actions[1]["id"], "vk-token");
        assert_eq!(actions[2]["id"], "vk-status");
        assert_eq!(actions[3]["id"], "vk-logout");
        let widgets = manifest["widgets"].as_array().unwrap();
        assert_eq!(widgets.len(), 1);
        assert_eq!(widgets[0]["id"], WIDGET_ID);
        assert_eq!(widgets[0]["default_size"], "sm");
        let settings = manifest["settings"].as_array().unwrap();
        let find = |k: &str| settings.iter().find(|s| s["key"] == k);
        // Поля авторизации вынесены в интерактивные действия карточки.
        for hidden in ["login", "password", "token", "otp_code"] {
            assert!(find(hidden).is_none(), "setting {hidden} should be hidden");
        }
        let preload = find("preload_tracks").unwrap();
        assert_eq!(preload["type"], "number");
        assert_eq!(preload["min"], 0);
        assert_eq!(preload["max"], 20);
        assert_eq!(preload["step"], 1);
        assert!(!preload["section"].as_str().unwrap_or("").is_empty());
        let mix_q = find("mix_queue").unwrap();
        assert_eq!(mix_q["type"], "number");
        assert_eq!(mix_q["min"], 1);
        assert_eq!(mix_q["max"], 50);
        assert_eq!(mix_q["step"], 1);
        assert!(!mix_q["section"].as_str().unwrap_or("").is_empty());
        let norm = find("normalize").unwrap();
        assert_eq!(norm["type"], "select");
        assert_eq!(norm["default"], "Выкл");
        assert_eq!(
            norm["options"],
            json!(["Выкл", "Стандарт (−14 LUFS)", "Погромче (−11 LUFS)"])
        );
        assert!(!norm["section"].as_str().unwrap_or("").is_empty());
    }

    #[test]
    fn fast_commands_never_trigger_network_calls() {
        let player = Player::new();
        assert_eq!(handle_command("что играет", &player), json!("Сейчас ничего не играет."));
        assert_eq!(handle_command("стоп музыка", &player), json!("Остановил музыку."));
        assert_eq!(handle_command("включи мой микс", &player), Value::Null);
        assert_eq!(handle_command("мой микс", &player), Value::Null);
        assert_eq!(handle_command("проверь вк токен", &player), Value::Null);
        assert_eq!(handle_command("вк код 1234", &player), Value::Null);
    }

    #[test]
    fn panel_actions_handle_interactive_login_token_and_confirmed_logout() {
        let dir = std::env::temp_dir().join(format!(
            "vk-panel-action-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let player = Player::new();
        let token = Arc::new(Mutex::new(String::new()));
        let creds = Arc::new(Mutex::new(Creds::default()));
        let pending = Arc::new(Mutex::new(PendingLogin::default()));
        let profile_name = Arc::new(Mutex::new(None));
        let library = Arc::new(Mutex::new(LibraryCache::default()));
        let dialog_pause = Arc::new(Mutex::new(DialogPause::default()));
        let ctx = PanelCtx {
            player: &player,
            token: &token,
            creds: &creds,
            pending: &pending,
            profile_name: &profile_name,
            library: &library,
            dialog_pause: &dialog_pause,
            data_dir: &dir,
        };

        // 1. Выход до входа не спрашивает подтверждение.
        let logout_empty = handle_panel_action_with(
            &json!({"action": "vk-logout", "step": "", "value": ""}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert!(logout_empty["prompt"].is_null());

        // 2. «Токен VK» без токена сразу предлагает вставить токен, валидирует и сохраняет.
        let tok_ask = handle_panel_action_with(
            &json!({"action": "vk-token", "step": "", "value": ""}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(tok_ask["prompt"]["step"], "token");
        assert_eq!(tok_ask["prompt"]["type"], "password");

        // Плохой токен не сохраняется и просит ввести снова.
        let tok_bad = handle_panel_action_with(
            &json!({"action": "vk-token", "step": "token", "value": "bad-tok"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| Err(vk::VkError("VK ошибка 5".into())),
        );
        assert_eq!(tok_bad["prompt"]["step"], "token");
        assert!(current_token(&token).is_empty());

        // Валидный токен сохраняется и показывает профиль.
        let tok_ok = handle_panel_action_with(
            &json!({"action": "vk-token", "step": "token", "value": "good-tok"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |t| {
                assert_eq!(t, "good-tok");
                Ok("Иван Иванов".into())
            },
        );
        assert!(tok_ok["prompt"].is_null());
        assert!(tok_ok["message"].as_str().unwrap().contains("Иван Иванов"));
        assert_eq!(current_token(&token), "good-tok");

        // Повторное нажатие «Токен VK» и «Войти в VK» показывает статус профиля без ввода.
        for act in ["vk-token", "vk-login"] {
            let status = handle_panel_action_with(
                &json!({"action": act, "step": "", "value": ""}),
                &ctx,
                |_| panic!(),
                |_, _| panic!(),
                |t| {
                    assert_eq!(t, "good-tok");
                    Ok("Иван Иванов".into())
                },
            );
            assert!(status["prompt"].is_null());
            assert!(status["message"].as_str().unwrap().contains("Иван Иванов"));
        }

        // 3. «Выйти из VK» с отменой сохраняет вход, с подтверждением — стирает.
        let ask_out = handle_panel_action_with(
            &json!({"action": "vk-logout", "step": "", "value": ""}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(ask_out["prompt"]["step"], "confirm");
        assert_eq!(ask_out["prompt"]["type"], "select");
        let cancel_out = handle_panel_action_with(
            &json!({"action": "vk-logout", "step": "confirm", "value": "cancel"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert!(cancel_out["prompt"].is_null());
        assert_eq!(current_token(&token), "good-tok");
        let confirm_out = handle_panel_action_with(
            &json!({"action": "vk-logout", "step": "confirm", "value": "confirm"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert!(confirm_out["prompt"].is_null());
        assert!(current_token(&token).is_empty());
        assert!(auth::load_any_token(&dir).is_none());

        // 4. «Войти в VK» пошагово: логин → пароль → 2FA код → вход, черновик очищается.
        let s1 = handle_panel_action_with(
            &json!({"action": "vk-login", "step": "", "value": ""}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(s1["prompt"]["step"], "login");
        assert_eq!(s1["prompt"]["type"], "text");

        let s2 = handle_panel_action_with(
            &json!({"action": "vk-login", "step": "login", "value": "user@example.com"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(s2["prompt"]["step"], "password");
        assert_eq!(s2["prompt"]["type"], "password");

        let s3 = handle_panel_action_with(
            &json!({"action": "vk-login", "step": "password", "value": "secret"}),
            &ctx,
            |c| {
                assert_eq!(c.login, "user@example.com");
                assert_eq!(c.password, "secret");
                Err(AuthErr::CodeRequested("Введите код из СМС.".into()))
            },
            |_, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(s3["prompt"]["step"], "code");

        // Нецифровой код просит ввести снова без похода в VK.
        let bad_code = handle_panel_action_with(
            &json!({"action": "vk-login", "step": "code", "value": "abc"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        assert_eq!(bad_code["prompt"]["step"], "code");

        let s4 = handle_panel_action_with(
            &json!({"action": "vk-login", "step": "code", "value": "1234"}),
            &ctx,
            |_| panic!(),
            |c, code| {
                assert_eq!(c.login, "user@example.com");
                assert_eq!(c.password, "secret");
                assert_eq!(code, "1234");
                Ok("fresh-tok".into())
            },
            |_| panic!(),
        );
        assert!(s4["prompt"].is_null());
        assert_eq!(current_token(&token), "fresh-tok");
        assert_eq!(auth::load_any_token(&dir).as_deref(), Some("fresh-tok"));
        assert!(!auth::is_logged_out(&dir));
        // Пароль и логин стёрты из оперативной памяти после успешного входа.
        assert!(pending.lock().unwrap().password.is_empty());
        assert!(pending.lock().unwrap().login.is_empty());

        // 5. Вход без 2FA завершается сразу на шаге пароля (OTP не спрашивается).
        ctx.logout();
        let _ = handle_panel_action_with(
            &json!({"action": "vk-login", "step": "login", "value": "no2fa@example.com"}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| panic!(),
        );
        let direct = handle_panel_action_with(
            &json!({"action": "vk-login", "step": "password", "value": "pass"}),
            &ctx,
            |_| Ok("direct-tok".into()),
            |_, _| panic!("OTP must not be called when VK grants token directly"),
            |_| panic!(),
        );
        assert!(direct["prompt"].is_null());
        assert_eq!(current_token(&token), "direct-tok");
        assert!(pending.lock().unwrap().password.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn uninstall_rpc_stops_player_and_scrubs_token_without_logout_marker() {
        let dir = std::env::temp_dir().join(format!(
            "vk-uninstall-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        auth::save_token(&dir, "user@example.com", "secret-tok");

        let plugin = VkPlugin::with_data_dir(&Map::new(), dir.clone());
        assert_eq!(current_token(&plugin.token), "secret-tok");
        plugin.player.play_queue(sample_track(1), vec![sample_track(2)]);
        plugin.library.lock().unwrap().remember_like("vktrack:1:42", true);
        assert_eq!(plugin.player.queue_len(), 1);

        let reply = plugin.request("uninstall", Value::Null).await.unwrap();
        assert_eq!(reply, Value::Null);
        assert!(current_token(&plugin.token).is_empty());
        assert!(auth::load_any_token(&dir).is_none());
        assert!(!auth::is_logged_out(&dir));
        assert_eq!(plugin.player.queue_len(), 0);
        assert!(!plugin.player.status().playing);
        assert!(plugin.library.lock().unwrap().known_likes.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_version_and_custom_svg_icon_pass_yajarvis_rules() {
        let manifest: Value = serde_json::from_str(include_str!("../plugin.json")).unwrap();
        assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest["icon"], "icon.svg");

        let svg = include_str!("../icon.svg");
        assert!(svg.len() <= 16 * 1024);
        let low = svg.to_ascii_lowercase();
        let head = low.trim_start();
        assert!(head.starts_with("<svg") && low.contains("viewbox=\"0 0 24 24\""));
        for banned in [
            "<script", "javascript:", "<foreignobject", "<iframe", "<object", "<embed",
            "<!entity", "<!doctype", "href=\"http", "href='http", "href=\"//", "href='//",
            "url(http", "url(//", "url(\"http", "url('http", "@import",
        ] {
            assert!(!low.contains(banned), "banned SVG token: {banned}");
        }
        // Повторяем проверку ядра YaJarvis на обработчики событий on<letters>=.
        let bytes = low.as_bytes();
        for i in 1..bytes.len().saturating_sub(2) {
            if bytes[i - 1].is_ascii_whitespace() && bytes[i] == b'o' && bytes[i + 1] == b'n' {
                let rest = &bytes[i + 2..];
                let letters = rest.iter().take_while(|c| c.is_ascii_lowercase()).count();
                let after = rest[letters..].iter().find(|c| !c.is_ascii_whitespace());
                assert!(!(letters > 0 && after == Some(&b'=')), "event handler attribute in SVG");
            }
        }
    }

    #[test]
    fn album_metadata_propagates_to_remote_state_snapshot_and_track_json() {
        let mut t = sample_track(1);
        t.artist = "Кино".into();
        t.title = "Кукушка".into();
        t.album = "Чёрный альбом".into();
        assert_eq!(track_to_json(&t)["Album"], "Чёрный альбом");

        let now = Now {
            id: t.id.clone(),
            artist: t.artist.clone(),
            title: t.title.clone(),
            album: t.album.clone(),
            duration: 400,
            playing: true,
            ..Now::default()
        };
        assert_eq!(remote_state(&now, 15.0)["cur"]["Album"], "Чёрный альбом");
        assert_eq!(snapshot_track(&now)["Album"], "Чёрный альбом");

        let no_album = Now { album: String::new(), ..now };
        assert!(remote_state(&no_album, 15.0)["cur"].get("Album").is_none());
        assert!(snapshot_track(&no_album).get("Album").is_none());
    }

    #[tokio::test]
    async fn panel_state_and_vk_status_switch_visible_actions_and_cache_profile() {
        let dir = std::env::temp_dir().join(format!(
            "vk-panel-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let plugin = VkPlugin::with_data_dir(&Map::new(), dir.clone());

        // До входа показаны только «Войти в VK» и «Токен VK».
        let s0 = plugin.request("panel.state", Value::Null).await.unwrap();
        assert_eq!(s0["visible"], json!(["vk-login", "vk-token"]));
        assert!(s0["message"].as_str().unwrap().contains("не выполнен"));

        // После сохранения токена и проверки через vk-status кешируется имя профиля,
        // а видимыми становятся «Проверить статус VK» и «Выйти из VK».
        let ctx = PanelCtx {
            player: &plugin.player,
            token: &plugin.token,
            creds: &plugin.creds,
            pending: &plugin.pending_login,
            profile_name: &plugin.profile_name,
            library: &plugin.library,
            dialog_pause: &plugin.dialog_pause,
            data_dir: &plugin.data_dir,
        };
        ctx.apply_token("", "tok-1".into());
        let s1 = plugin.request("panel.state", Value::Null).await.unwrap();
        assert_eq!(s1["visible"], json!(["vk-status", "vk-logout"]));
        assert!(s1["message"].as_str().unwrap().contains("выполнен"));

        let check = handle_panel_action_with(
            &json!({"action": "vk-status", "step": "", "value": ""}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |tok| {
                assert_eq!(tok, "tok-1");
                Ok("Мария Смирнова".into())
            },
        );
        assert!(check["prompt"].is_null());
        let s2 = plugin.request("panel.state", Value::Null).await.unwrap();
        assert!(s2["message"].as_str().unwrap().contains("Мария Смирнова"));

        // Истёкший токен в vk-status сразу открывает ввод нового токена.
        let expired = handle_panel_action_with(
            &json!({"action": "vk-status", "step": "", "value": ""}),
            &ctx,
            |_| panic!(),
            |_, _| panic!(),
            |_| Err(vk::VkError("VK ошибка 5".into())),
        );
        assert_eq!(expired["prompt"]["step"], "token");

        // Выход сбрасывает кеш профиля и возвращает кнопки входа.
        ctx.logout();
        let s3 = plugin.request("panel.state", Value::Null).await.unwrap();
        assert_eq!(s3["visible"], json!(["vk-login", "vk-token"]));
        assert!(!s3["message"].as_str().unwrap().contains("Мария"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn vk_music_widget_renders_states_and_handles_toggle_and_pause() {
        let dir = std::env::temp_dir().join(format!(
            "vk-widget-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let plugin = VkPlugin::with_data_dir(&settings(json!({"normalize": "Погромче (−11 LUFS)"})), dir.clone());

        // Без токена — подсказка про вход.
        let unauth = plugin
            .request("panel.widget.render", json!({"id": WIDGET_ID}))
            .await
            .unwrap();
        assert_eq!(unauth["badge"], "Нет входа");
        assert_eq!(unauth["blocks"][0]["type"], "text");

        // Неизвестный виджет отклоняется.
        assert!(plugin.request("panel.widget.render", json!({"id": "other"})).await.is_err());

        // После входа виджет показывает кнопки запуска, тумблер нормализации, очередь и альбом.
        *plugin.token.lock().unwrap() = "tok".into();
        let mut t = sample_track(1);
        t.artist = "Кино".into();
        t.title = "Группа крови".into();
        t.album = "Группа крови".into();
        plugin.player.play_queue(t, vec![sample_track(2)]);
        // Ставим на паузу, чтобы отменить фоновый поток загрузки в тестовом окружении без curl-impersonate.
        assert!(plugin.player.pause());

        let paused_view = plugin
            .request("panel.widget.render", json!({"id": WIDGET_ID}))
            .await
            .unwrap();
        assert_eq!(paused_view["badge"], "Пауза");
        assert_eq!(paused_view["subtitle"], "Кино — Группа крови");
        assert_eq!(paused_view["blocks"][0]["type"], "actions");
        assert_eq!(paused_view["blocks"][0]["items"][3]["label"], "Продолжить");
        assert_eq!(paused_view["blocks"][1]["type"], "toggle");
        assert_eq!(paused_view["blocks"][1]["checked"], true);
        assert_eq!(paused_view["blocks"][2]["items"][2]["label"], "Альбом");
        assert_eq!(paused_view["blocks"][2]["items"][2]["value"], "Группа крови");

        // Выключаем и снова включаем нормализацию через тумблер — запоминает режим Loud (−11 LUFS).
        let norm_off = plugin
            .request(
                "panel.widget.action",
                json!({"id": WIDGET_ID, "action": "toggle-norm", "payload": {"checked": false}}),
            )
            .await
            .unwrap();
        assert_eq!(plugin.player.norm_mode(), NormMode::Off);
        assert_eq!(norm_off["blocks"][1]["checked"], false);

        let norm_on = plugin
            .request(
                "panel.widget.action",
                json!({"id": WIDGET_ID, "action": "toggle-norm", "payload": {"checked": true}}),
            )
            .await
            .unwrap();
        assert_eq!(plugin.player.norm_mode(), NormMode::Loud);
        assert_eq!(norm_on["blocks"][1]["checked"], true);

        // Кнопка продолжения из виджета снимает паузу, а после полной остановки виджет показывает «Готово».
        let resumed = plugin
            .request("panel.widget.action", json!({"id": WIDGET_ID, "action": "toggle-pause"}))
            .await
            .unwrap();
        assert_eq!(resumed["message"], "Продолжил воспроизведение.");

        plugin.player.stop_and_clear();
        let idle = plugin
            .request("panel.widget.render", json!({"id": WIDGET_ID}))
            .await
            .unwrap();
        assert_eq!(idle["badge"], "Готово");
        assert_eq!(idle["blocks"][0]["items"].as_array().unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
