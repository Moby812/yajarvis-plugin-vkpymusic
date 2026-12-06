//! Точка входа плагина: инструменты для модели, быстрые команды и связывание
//! VK API, авторизации, плеера и паузы на разговор.
//!
//! Разделяемое состояние (токен, креды) хранится в `Arc<Mutex<..>>`, чтобы клоны
//! внутри async-будущего из `request()` ссылались на одни и те же данные и могли
//! обновлять токен после ввода СМС-кода.

use crate::auth::{self, AuthErr, Creds};
use crate::player::Player;
use crate::talk::TalkWatcher;
use crate::vk::{self};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const NO_TOKEN: &str = "Не получен VK токен для аудио. Укажите логин и пароль в настройках (или готовый токен) и проверьте токен командой «проверь вк токен».";

pub struct VkPlugin {
    player: Arc<Player>,
    data_dir: PathBuf,
    token: Arc<Mutex<String>>,
    creds: Arc<Mutex<Creds>>,
    talk_enabled: Arc<AtomicBool>,
}

impl VkPlugin {
    pub fn new(settings: &Map<String, Value>) -> VkPlugin {
        VkPlugin {
            player: Player::new(),
            data_dir: auth::data_dir(),
            token: Arc::new(Mutex::new(resolve_initial_token(settings))),
            creds: Arc::new(Mutex::new(Creds::from_settings(settings))),
            talk_enabled: Arc::new(AtomicBool::new(
                settings
                    .get("pause_on_talk")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            )),
        }
    }

    /// Запустить фоновый наблюдатель паузы на разговор.
    pub fn start_talk_watcher(&self) {
        let enabled = self.talk_enabled.load(Ordering::SeqCst);
        TalkWatcher::new(enabled, Arc::clone(&self.player)).spawn();
    }

    fn settings_changed(&self, settings: &Map<String, Value>) {
        *self.token.lock().unwrap() = resolve_initial_token(settings);
        *self.creds.lock().unwrap() = Creds::from_settings(settings);
        let on = settings
            .get("pause_on_talk")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.talk_enabled.store(on, Ordering::SeqCst);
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
            "name": "vk_play",
            "description": "ВКонтакте — основной источник музыки. Любую музыку, песню, трек или исполнителя сначала включай этим инструментом (он играет прямо на колонке). play_music (YouTube) — только если просят видео, ролик, клип, обзор или «на ютубе». Управление воспроизведением (пауза, дальше, стоп) — через быстрые команды плагина.",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Название песни или исполнитель"}
                },
                "required": ["query"]
            }
        }),
        json!({
            "type": "function",
            "name": "vk_search",
            "description": "Ищет музыку в ВКонтакте и возвращает короткий список найденных треков (без воспроизведения).",
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Название песни или исполнитель"}
                },
                "required": ["query"]
            }
        }),
        json!({
            "type": "function",
            "name": "vk_status",
            "description": "Показывает, что сейчас играет из ВКонтакте.",
            "parameters": {
                "type": "object",
                "properties": {}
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
        let method = method.to_owned();
        let params = params.clone();
        let player = Arc::clone(&self.player);
        let token = Arc::clone(&self.token);
        let creds = Arc::clone(&self.creds);
        let data_dir = self.data_dir.clone();

        Box::pin(async move {
            match method.as_str() {
                "command" => {
                    let text = params.as_str().unwrap_or("");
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
                            player.stop();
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
                        "vk_play" => {
                            let q = args["query"].as_str().unwrap_or("");
                            if q.is_empty() {
                                "Укажите, что включить.".to_string()
                            } else {
                                let msg = ensure_token(&creds, &token, &data_dir);
                                if !msg.is_empty() {
                                    msg
                                } else {
                                    let t = current_token(&token, &data_dir);
                                    Self::play_with(&t, &player, q)
                                }
                            }
                        }
                        "vk_search" => {
                            let msg = ensure_token(&creds, &token, &data_dir);
                            if !msg.is_empty() {
                                msg
                            } else {
                                let t = current_token(&token, &data_dir);
                                let q = args["query"].as_str().unwrap_or("");
                                match vk::search(&t, q, 5) {
                                    Ok(tracks) => vk::format_tracks(&tracks, 5),
                                    Err(e) => e.to_string(),
                                }
                            }
                        }
                        "vk_status" => status(&player),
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
                _ => Ok(Value::Null),
            }
        })
    }

    fn stop(&self) {
        self.player.stop();
    }
}

impl VkPlugin {
    /// Поиск и запуск трека (по токену).
    fn play_with(token: &str, player: &Arc<Player>, query: &str) -> String {
        if token.is_empty() {
            return NO_TOKEN.into();
        }
        let tracks = match vk::search(token, query, 1) {
            Ok(t) => t,
            Err(e) => return e.to_string(),
        };
        match tracks.into_iter().next() {
            Some(t) => {
                let what = format!("{} - {}", t.artist, t.title);
                player.play(t);
                format!("Включил: {}.", what)
            }
            None => format!("По запросу «{}» ничего не найдено.", query),
        }
    }
}

fn status(player: &Player) -> String {
    let n = player.status();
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
