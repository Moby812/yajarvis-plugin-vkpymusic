//! Запуск бандл-бинаря curl_chrome110 (проект curl-impersonate).
//!
//! VK отклоняет запросы, чей TLS-отпечаток (JA3/JA4) и HTTP/2-заголовки выглядят
//! как у ботов (обычный curl, ureq). Библиотека vkpymusic обходит это через
//! `curl_cffi` с `impersonate="chrome110"`. Плагин делает то же самое, но бандлит
//! бинарь `curl_chrome110` и вызывает его для всех запросов к oauth и API аудио.

use std::path::Path;

/// User-Agent мобильного VK-клиента, как в TokenReceiver (VkMobileClient).
const USER_AGENT: &str =
    "VKAndroidApp/4.13.1-1206 (Android 4.4.3; SDK 19; armeabi; ; ru)";

/// Гарантировать право на исполнение для curl_chrome110 и curl-impersonate.
/// Некоторые zip-установщики плагинов не сохраняют exec-бит, и запуск падает
/// с "Permission denied (os error 13)". Поэтому выставляем его перед каждым запуском.
#[cfg(unix)]
fn ensure_executable(bin: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let wrapper = std::fs::canonicalize(bin)
        .map_err(|e| format!("не найден бандл curl-impersonate: {e}"))?;
    let parent = wrapper
        .parent()
        .ok_or_else(|| "нет каталога бандла".to_string())?;

    // Сам бинарь curl-impersonate — в том же каталоге, что и обёртка.
    let imp = parent.join("curl-impersonate");

    for f in [&wrapper, &imp] {
        let mut perm = std::fs::metadata(f)
            .map_err(|e| format!("метаданные {}: {e}", f.display()))?
            .permissions();
        perm.set_mode(perm.mode() | 0o111); // +x
        std::fs::set_permissions(f, perm).map_err(|e| format!("chmod {}: {e}", f.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_executable(_bin: &Path) -> Result<(), String> {
    Ok(())
}

/// Выполнить GET-запрос к VK и вернуть тело ответа (stdout).
///
/// Обёртка curl_chrome110 имитирует Chrome на десктопе (Windows) и шлёт
/// браузерные заголовки, из-за чего VK отказывает аудио-методам («приложение
/// недоступно для прослушивания музыки»). Поэтому здесь вызывается сам бинарь
/// `curl-impersonate` с TLS/HTTP2-флагами Chrome 110 (тот же отпечаток), но с
/// мобильными VK-заголовками — как у curl_cffi(impersonate="chrome110") в vkpymusic.
///
/// Обрабатываются все HTTP-статусы: VK возвращает полезное тело даже при 401/403.
pub fn get_text(url: &str) -> Result<String, String> {
    let bytes = get_bytes(url)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Выполнить GET-запрос и вернуть сырые байты тела ответа.
/// Используется для скачивания mp3: VK-CDN тоже может отвергнуть обычный ureq,
/// поэтому качаем через curl-impersonate с тем же мобильным UA и отпечатком Chrome 110.
pub fn get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let dir = std::env::current_dir().map_err(|_| "Нет текущего каталога.".to_string())?;
    let imp = dir.join("..").join("curl-impersonate");
    ensure_executable(&imp)?;

    let output = std::process::Command::new(&imp)
        .arg("--silent")
        // -k: статический musl-бинарь не встраивает корневые CA-сертификаты, а на
        // колонке системного CA-бандла нет — curl падает с exit 77 (CURLE_SSL_CACERT_BADFILE).
        // Отключение проверки сертификата НЕ меняет TLS-отпечаток (JA3/JA4), т.к. тот
        // задаётся ciphers/расширениями в ClientHello — имитация Chrome 110 сохраняется.
        .arg("--insecure")
        .arg("--location")
        .arg("--max-time")
        .arg("60")
        // TLS/HTTP2-отпечаток Chrome 110 (как в обёртке curl_chrome110)
        .arg("--ciphers")
        .arg("TLS_AES_128_GCM_SHA256:TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-RSA-CHACHA20-POLY1305:ECDHE-RSA-AES128-SHA:ECDHE-RSA-AES256-SHA:AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA:AES256-SHA")
        .arg("--split-cookies")
        .arg("--http2")
        .arg("--http2-settings")
        .arg("1:65536;2:0;3:1000;4:6291456;6:262144")
        .arg("--http2-window-update")
        .arg("15663105")
        .arg("--http2-stream-weight")
        .arg("256")
        .arg("--http2-stream-exclusive")
        .arg("1")
        .arg("--compressed")
        .arg("--tlsv1.2")
        .arg("--alps")
        .arg("--tls-permute-extensions")
        .arg("--cert-compression")
        .arg("brotli")
        .arg("--tls-grease")
        .arg("--tls-signed-cert-timestamps")
        // Мобильные VK-заголовки (как VkMobileClient в vkpymusic) вместо десктопных.
        .arg("-H")
        .arg(format!("User-Agent: {USER_AGENT}"))
        .arg("-H")
        .arg("Accept: */*")
        .arg("-H")
        .arg("Accept-Language: ru-RU,ru;q=0.9")
        .arg("-H")
        .arg("Accept-Encoding: gzip, deflate, br")
        .arg("-H")
        .arg("Connection: keep-alive")
        // Собираем тело в stdout отдельно от диагностики (--fail выключен,
        // чтобы читать JSON даже при ошибках статуса).
        .arg("--output")
        .arg("-")
        .arg(url)
        .output()
        .map_err(|e| format!("Не удалось запустить curl-impersonate: {e}"))?;

    // Если тело пустое — выводим диагностику: код возврата и stderr (иначе
    // непонятно, что вернул curl).
    if output.stdout.is_empty() {
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into());
        let err = String::from_utf8_lossy(&output.stderr);
        eprintln!(
            "vkpymusic: curl пустой ответ (exit {code}), url={url}\nstderr: {}",
            err.trim()
        );
    }

    Ok(output.stdout)
}