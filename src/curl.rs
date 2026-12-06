//! Запуск бандл-бинаря curl_chrome110 (проект curl-impersonate).
//!
//! VK отклоняет запросы, чей TLS-отпечаток (JA3/JA4) и HTTP/2-заголовки выглядят
//! как у ботов (обычный curl, ureq). Библиотека vkpymusic обходит это через
//! `curl_cffi` с `impersonate="chrome110"`. Плагин делает то же самое, но бандлит
//! бинарь `curl_chrome110` и вызывает его для всех запросов к oauth и API аудио.

use std::path::PathBuf;

/// Имя бандл-бинаря curl-impersonate с отпечатком Chrome 110.
/// Он лежит рядом с исполняемым файлом плагина (на уровень выше data/).
pub const CURL_BIN: &str = "curl_chrome110";

/// User-Agent мобильного VK-клиента, как в TokenReceiver (VkMobileClient).
const USER_AGENT: &str =
    "VKAndroidApp/4.13.1-1206 (Android 4.4.3; SDK 19; armeabi; ; ru)";

/// Путь к бандл-бинарю. Плагин запускается с current_dir = <plugin>/data,
/// значит бинарь лежит на уровень выше.
fn curl_bin() -> Result<PathBuf, String> {
    let dir = std::env::current_dir().map_err(|_| "Нет текущего каталога.".to_string())?;
    Ok(dir.join("..").join(CURL_BIN))
}

/// Выполнить GET-запрос через curl_chrome110 и вернуть тело ответа (stdout).
/// Отпечаток TLS (JA3/JA4) и HTTP/2-заголовки имитируют Chrome 110.
/// Обрабатываются все HTTP-статусы: VK возвращает полезное тело даже при 401/403.
pub fn get_text(url: &str) -> Result<String, String> {
    let bin = curl_bin()?;

    let output = std::process::Command::new(&bin)
        .arg("--silent")
        .arg("--location")
        .arg("--max-time")
        .arg("20")
        // --compressed распакует gzip/br, как в curl_cffi
        .arg("--compressed")
        // Тот же User-Agent, что и у TokenReceiver (VkMobileClient)
        .arg("-H")
        .arg(format!("User-Agent: {USER_AGENT}"))
        // Собираем тело в stdout отдельно от диагностики (--fail выключен,
        // чтобы читать JSON даже при ошибках статуса)
        .arg("--output")
        .arg("-")
        .arg(url)
        .output()
        .map_err(|e| format!("Не удалось запустить {CURL_BIN}: {e}"))?;

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}