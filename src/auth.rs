//! Авторизация VK: повторяет flow `TokenReceiver` из библиотеки vkpymusic.
//! Вход по логину и паролю (oauth.vk.com/token, VkMobileClient), при запросе
//! двухфакторной аутентификации — запрос SMS-кода и повтор с кодом.
//! Captcha через браузер на колонке решить нельзя — нужен готовый токен.

use crate::vk::urlencode;
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

const OAUTH: &str = "https://oauth.vk.com/token";
const API: &str = "https://api.vk.com/method/";
const CLIENT_ID: &str = "2274003"; // VkMobileClient
const CLIENT_SECRET: &str = "hHbZxrka2uZ6jB1inYsH";
const V: &str = "5.131";

/// Имя файла, куда сохраняется полученный токен (в рабочей папке плагина).
const TOKEN_FILE: &str = "vk_token.txt";
/// Маркер явного выхода: запрещает повторно подхватывать старые поля из `settings`.
const LOGGED_OUT_FILE: &str = "vk_logged_out";

fn query(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Выполнить GET-запрос с параметрами в URL через curl_chrome110 и вернуть JSON.
/// Отпечаток TLS (JA3/JA4) и HTTP/2-заголовки имитируют Chrome 110 — так же, как
/// curl_cffi(impersonate="chrome110") в TokenReceiver. Важно: VK возвращает
/// полезное тело ответа даже при HTTP 401, поэтому обрабатываем все статусы.
fn get_json(url: &str, params: &[(&str, String)]) -> Result<Value, String> {
    let full = format!("{}?{}", url, query(params));
    let text = crate::curl::get_text(&full)?;
    serde_json::from_str(&text).map_err(|_| "VK вернул некорректный JSON.".to_string())
}

/// Данные для авторизации из настроек.
#[derive(Clone, Debug, Default)]
pub struct Creds {
    pub login: String,
    pub password: String,
    /// Код подтверждения входа (2FA/OTP): последние 4 цифры входящего звонка,
    /// СМС-код или код из приложения-аутентификатора. Заполняется в конфиге,
    /// чтобы не вводить его голосовой командой.
    pub otp_code: String,
}

impl Creds {
    pub fn from_settings(settings: &Map<String, Value>) -> Creds {
        Creds {
            login: settings
                .get("login")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            password: settings
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            otp_code: settings
                .get("otp_code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
        }
    }

    pub fn valid(&self) -> bool {
        !self.login.is_empty() && !self.password.is_empty()
    }

    /// Валидный ли код подтверждения (только цифры).
    pub fn has_otp(&self) -> bool {
        !self.otp_code.is_empty() && self.otp_code.chars().all(|c| c.is_ascii_digit())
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

/// Разобрать ответ OAuth: токен, двухфакторное подтверждение или ошибку.
fn finish_auth(params: &[(&str, String)]) -> Result<String, AuthErr> {
    let data = get_json(OAUTH, params).map_err(AuthErr::Message)?;

    if let Some(tok) = data.get("access_token").and_then(Value::as_str) {
        if !tok.is_empty() {
            return Ok(tok.to_string());
        }
    }

    let error = data.get("error").and_then(Value::as_str).unwrap_or("");

    let error_type = data.get("error_type").and_then(Value::as_str).unwrap_or("");

    if error == "invalid_client" {
        return Err(AuthErr::Message(
            "Неверный логин или пароль VK. Попробуйте войти заново.".into(),
        ));
    }

    if error == "9;Flood control" || error_type == "password_bruteforce_attempt" {
        return Err(AuthErr::Message(
            "VK временно ограничил попытки входа из-за слишком большого числа запросов. Не повторяйте авторизацию некоторое время.".into(),
        ));
    }

    if error == "need_validation" {
        let sid = data
            .get("validation_sid")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                data.get("validation_sid")
                    .and_then(Value::as_i64)
                    .map(|v| v.to_string())
            });

        let Some(sid) = sid else {
            return Err(AuthErr::Message(
                "VK запросил подтверждение, но не вернул идентификатор проверки.".into(),
            ));
        };

        // Аналог Python TokenReceiver.__request_code().
        let validation = request_sms(&sid).map_err(AuthErr::Message)?;

        if let Some(api_error) = validation.get("error") {
            let description = api_error
                .get("error_msg")
                .and_then(Value::as_str)
                .or_else(|| api_error.as_str())
                .unwrap_or("неизвестная ошибка");

            return Err(AuthErr::Message(format!(
                "VK не смог запросить подтверждение: {}",
                description
            )));
        }

        let validation_type = data
            .get("validation_type")
            .and_then(Value::as_str)
            .unwrap_or("");

        let description = data
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or("");

        let message = match validation_type {
            "2fa_callreset" => {
                "VK ожидает последние 4 цифры номера входящего звонка. Введите код в панели (кнопка «Войти в VK») или голосом.".to_string()
            }
            "2fa_app" => {
                "VK ожидает код из приложения двухфакторной аутентификации. Введите код в панели (кнопка «Войти в VK») или голосом.".to_string()
            }
            "sms" | "2fa_sms" => {
                "VK запросил СМС-код. Введите код в панели (кнопка «Войти в VK») или голосом.".to_string()
            }
            _ if !description.is_empty() => {
                format!(
                    "VK запросил дополнительное подтверждение ({}). {}",
                    validation_type,
                    description
                )
            }
            _ => {
                format!(
                    "VK запросил дополнительное подтверждение ({}). Введите код подтверждения.",
                    validation_type
                )
            }
        };

        return Err(AuthErr::CodeRequested(message));
    }

    if error == "invalid_request" {
        return Err(AuthErr::CodeRequested(
            "Код подтверждения неверный или устарел. Попробуйте ввести новый код.".into()
        ));
    }

    if error == "need_captcha" {
        return Err(AuthErr::Message(
            "VK запросил captcha, которую на колонке решить нельзя. Нажмите «Токен VK» и вставьте готовый токен из vkpymusic (TokenReceiver).".into()
        ));
    }

    let msg = data
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or(error);

    if msg.is_empty() {
        return Err(AuthErr::Message(
            "Не удалось войти: неизвестная ошибка VK.".into(),
        ));
    }

    Err(AuthErr::Message(format!("Не удалось войти: {}", msg)))
}

/// Запрос подтверждения через auth.validatePhone.
fn request_sms(sid: &str) -> Result<Value, String> {
    get_json(
        &format!("{}auth.validatePhone", API),
        &[("sid", sid.to_string()), ("v", V.into())],
    )
}

/// Ошибка авторизации.
pub enum AuthErr {
    Message(String),
    CodeRequested(String),
}

impl std::fmt::Display for AuthErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthErr::Message(message) => write!(f, "{}", message),
            AuthErr::CodeRequested(message) => write!(f, "{}", message),
        }
    }
}

/// Токен и его владелец обновляются одной заменой файла. Пароль и OTP не сохраняем.
pub(crate) fn save_token(dir: &Path, login: &str, token: &str) {
    use std::io::Write;
    let save = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join("vk_token.tmp");
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        let record = serde_json::json!({"login": login, "token": token});
        file.write_all(record.to_string().as_bytes())?;
        drop(file);
        std::fs::rename(tmp, dir.join(TOKEN_FILE))
    };
    if save().is_err() {
        eprintln!("vkpymusic: не удалось сохранить авторизацию VK");
    } else {
        clear_logged_out(dir);
    }
}

pub(crate) fn forget_token(dir: &Path) {
    if let Err(e) = std::fs::remove_file(dir.join(TOKEN_FILE))
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("vkpymusic: не удалось удалить старую авторизацию VK");
    }
}

pub(crate) fn mark_logged_out(dir: &Path) {
    if dir.as_os_str().is_empty() {
        return;
    }
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let _ = options.open(dir.join(LOGGED_OUT_FILE))?;
        Ok(())
    };
    if write().is_err() {
        eprintln!("vkpymusic: не удалось сохранить отметку выхода VK");
    }
}

pub(crate) fn clear_logged_out(dir: &Path) {
    if dir.as_os_str().is_empty() {
        return;
    }
    if let Err(e) = std::fs::remove_file(dir.join(LOGGED_OUT_FILE))
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("vkpymusic: не удалось удалить отметку выхода VK");
    }
}

pub(crate) fn is_logged_out(dir: &Path) -> bool {
    !dir.as_os_str().is_empty() && dir.join(LOGGED_OUT_FILE).exists()
}

/// Прочитать сохранённый токен из `vk_token.txt` (поддерживает и формат JSON, и старый текстовый).
pub(crate) fn load_any_token(dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join(TOKEN_FILE)).ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('{') {
        let saved: Value = serde_json::from_str(raw).ok()?;
        let tok = saved["token"].as_str()?.trim();
        return (!tok.is_empty()).then(|| tok.to_owned());
    }
    save_token(dir, "", raw);
    Some(raw.to_owned())
}

/// Рабочая папка плагина: текущая директория (ядро запускает процесс в data/).
pub fn data_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
