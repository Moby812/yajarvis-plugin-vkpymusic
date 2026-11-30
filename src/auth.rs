//! Авторизация VK: повторяет flow `TokenReceiver` из библиотеки vkpymusic.
//! Вход по логину и паролю (oauth.vk.com/token, VkMobileClient), при запросе
//! двухфакторной аутентификации — запрос SMS-кода и повтор с кодом.
//! Captcha через браузер на колонке решить нельзя — нужен готовый токен.

use crate::vk::urlencode;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

const OAUTH: &str = "https://oauth.vk.com/token";
const API: &str = "https://api.vk.com/method/";
const CLIENT_ID: &str = "2274003"; // VkMobileClient
const CLIENT_SECRET: &str = "hHbZxrka2uZ6jB1inYsH";
const V: &str = "5.131";

/// Имя файла, куда сохраняется полученный токен (в рабочей папке плагина).
const TOKEN_FILE: &str = "vk_token.txt";

fn query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Выполнить GET-запрос и вернуть тело как JSON.
/// vkpymusic отправляет auth как POST-метод, но фактически выполняет
/// `curl_requests.get(url, params=...)` — то есть GET с query-параметрами.
fn get_json(url: &str, params: &[(&str, String)]) -> Result<Value, String> {
    let full = format!("{}?{}", url, query(params));
    let resp = ureq::get(&full)
        .timeout(Duration::from_secs(20))
        .call()
        .map_err(|e| format!("Сеть VK: {e}"))?;
    let text = resp
        .into_string()
        .map_err(|e| format!("Чтение ответа: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("JSON: {e}"))
}

/// Данные для авторизации из настроек.
#[derive(Clone, Debug, Default)]
pub struct Creds {
    pub login: String,
    pub password: String,
}

impl Creds {
    pub fn from_settings(settings: &Map<String, Value>) -> Creds {
        Creds {
            login: settings.get("login").and_then(Value::as_str).unwrap_or("").trim().to_string(),
            password: settings
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        }
    }

    pub fn valid(&self) -> bool {
        !self.login.is_empty() && !self.password.is_empty()
    }
}

/// Параметры oauth-запроса (без кода подтверждения).
fn auth_params(creds: &Creds) -> Vec<(&'static str, String)> {
    vec![
        ("grant_type", "password".into()),
        ("client_id", CLIENT_ID.into()),
        ("client_secret", CLIENT_SECRET.into()),
        ("username", creds.login.clone()),
        ("password", creds.password.clone()),
        ("scope", "audio,offline".into()),
        ("2fa_supported", "1".into()),
        ("force_sms", "1".into()),
        ("v", V.into()),
    ]
}

/// Первый шаг: запрашиваем токен по логину/паролю.
pub fn request_token(creds: &Creds) -> Result<String, AuthErr> {
    if !creds.valid() {
        return Err(AuthErr::Message("Не заданы логин и пароль.".into()));
    }
    finish_auth(&auth_params(creds))
}

/// Повтор с введённым СМС-кодом.
pub fn submit_code(creds: &Creds, code: &str) -> Result<String, AuthErr> {
    if !creds.valid() {
        return Err(AuthErr::Message("Не заданы логин и пароль.".into()));
    }
    let mut params = auth_params(creds);
    params.push(("code", code.to_string()));
    finish_auth(&params)
}

/// Разобрать ответ oauth и либо вернуть токен, либо запросить SMS, либо отдать ошибку.
fn finish_auth(params: &[(&str, String)]) -> Result<String, AuthErr> {
    let data = get_json(OAUTH, params).map_err(AuthErr::Message)?;

    if let Some(tok) = data.get("access_token").and_then(Value::as_str) {
        if !tok.is_empty() {
            return Ok(tok.to_string());
        }
    }

    let error = data.get("error").and_then(Value::as_str).unwrap_or("");
    if error == "need_validation" {
        if let Some(sid) = data.get("validation_sid").and_then(Value::as_str) {
            // Запрашиваем SMS.
            let _ = request_sms(sid);
            return Err(AuthErr::SmsRequested);
        }
        return Err(AuthErr::Message("Требуется подтверждение, но код не получен.".into()));
    }
    if error == "need_captcha" {
        return Err(AuthErr::Message(
            "VK запросил captcha, которую на колонке решить нельзя. Вставьте готовый токен из vkpymusic (TokenReceiver).".into(),
        ));
    }
    let msg = data.get("error_description").and_then(Value::as_str).unwrap_or(error);
    if msg.is_empty() {
        return Err(AuthErr::Message("Не удалось войти: неизвестная ошибка VK.".into()));
    }
    Err(AuthErr::Message(format!("Не удалось войти: {}", msg)))
}

/// Запрос SMS-кода по sid (auth.validatePhone).
fn request_sms(sid: &str) -> Result<Value, String> {
    get_json(&format!("{}auth.validatePhone", API), &[("sid", sid.to_string()), ("v", V.into())])
}

/// Ошибка авторизации: либо просто сообщение, либо «жду код».
pub enum AuthErr {
    Message(String),
    SmsRequested,
}

impl std::fmt::Display for AuthErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthErr::Message(m) => write!(f, "{}", m),
            AuthErr::SmsRequested => write!(f, "Вам отправлен СМС-код. Введите его командой «вк код <число>»."),
        }
    }
}

/// Сохранить токен в файл рабочей папки плагина.
pub fn save_token(dir: &Path, token: &str) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(TOKEN_FILE), token);
}

/// Прочитать ранее сохранённый токен.
pub fn load_token(dir: &Path) -> Option<String> {
    let p = dir.join(TOKEN_FILE);
    if !p.exists() {
        return None;
    }
    std::fs::read_to_string(p)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Рабочая папка плагина: текущая директория (ядро запускает процесс в data/).
pub fn data_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}