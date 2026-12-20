//! Запуск бандл-бинаря curl_chrome110 (проект curl-impersonate).
//!
//! VK отклоняет запросы, чей TLS-отпечаток (JA3/JA4) и HTTP/2-заголовки выглядят
//! как у ботов (обычный curl, ureq). Библиотека vkpymusic обходит это через
//! `curl_cffi` с `impersonate="chrome110"`. Плагин делает то же самое, но бандлит
//! бинарь `curl_chrome110` и вызывает его для всех запросов к oauth и API аудио.

use std::path::{Path, PathBuf};

/// User-Agent мобильного VK-клиента, как в TokenReceiver (VkMobileClient).
const USER_AGENT: &str =
    "VKAndroidApp/4.13.1-1206 (Android 4.4.3; SDK 19; armeabi; ; ru)";

/// User-Agent Android-клиента для внутреннего музыкального API (`v=8.154`).
///
/// Каталог и миксы VK включаются на сервере только для «нового» Android-клиента:
/// с публичной версией 5.x `catalog.*` отвечает ошибкой 8, а `audio.*` — пустыми
/// списками. Помимо UA нужен заголовок `X-VK-Android-Client: new`.
const INTERNAL_USER_AGENT: &str =
    "VKAndroidApp/8.154 (Android 13; SDK 33; arm64-v8a; ; ru; 1080x2340)";

/// `device_id` для внутреннего API: произвольный, но стабильный идентификатор
/// установки в формате `<android_id>:<gcm_id>`. Генерируется один раз и
/// сохраняется в рабочей папке плагина, чтобы VK не считал каждый запрос новой
/// установкой.
const DEVICE_FILE: &str = "vk_device.txt";

/// Гарантировать право на исполнение для curl_chrome110 и curl-impersonate.
/// Некоторые zip-установщики плагинов не сохраняют exec-бит, и запуск падает
/// с "Permission denied (os error 13)". Поэтому выставляем его перед каждым запуском.
///
/// `bin` — путь к каталогу бандла (`<data>/../curl-impersonate`). Внутри лежат
/// два файла: обёртка `curl_chrome110` и сам бинарь `curl-impersonate`.
///
/// ВАЖНО: раньше здесь вызывался `canonicalize(bin)` и результат трактовался как
/// файл-обёртка. Если `bin` — каталог (а это штатная раскладка плагина), то
/// `canonicalize` возвращает сам каталог, и `Command::new` пытался запустить
/// каталог: «Permission denied (os error 13)». Теперь ищем исполняемые файлы
/// внутри каталога, а если передан файл — работаем с ним и его соседом.
#[cfg(unix)]
fn ensure_executable(bin: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let path = std::fs::canonicalize(bin)
        .map_err(|e| format!("не найден бандл curl-impersonate: {e}"))?;

    // Каталог бандла: передан каталог — берём его, передан файл — его каталог.
    let dir = if path.is_dir() {
        path
    } else {
        path.parent()
            .ok_or_else(|| "нет каталога бандла".to_string())?
            .to_path_buf()
    };

    // Оба файла бандла: обёртка и сам бинарь. Отсутствие хотя бы одного — ошибка:
    // без бинаря обёртка всё равно не запустится, а понятное сообщение лучше
    // «Permission denied».
    let files = [dir.join("curl_chrome110"), dir.join("curl-impersonate")];
    for f in &files {
        if !f.is_file() {
            return Err(format!("в бандле нет файла {}", f.display()));
        }
    }

    for f in &files {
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

    let output = run_curl(&imp, &[], false, url, 60)?;

    Ok(output)
}

/// У HLS тело пригодно для декодирования только после успешной передачи.
pub(crate) fn get_hls_segment(url: &str) -> Result<Vec<u8>, String> {
    let dir = std::env::current_dir().map_err(|_| "Нет текущего каталога.".to_string())?;
    let imp = dir.join("..").join("curl-impersonate");
    ensure_executable(&imp)?;
    run_curl_inner(&imp, &["--fail", "--connect-timeout", "3"], false, url, 8, true)
}

/// Библиотека должна ответить до тайм-аута вызова плагина.
pub(crate) fn get_text_limited(url: &str, seconds: u64) -> Result<String, String> {
    let dir = std::env::current_dir().map_err(|_| "Нет текущего каталога.".to_string())?;
    let imp = dir.join("..").join("curl-impersonate");
    ensure_executable(&imp)?;
    let bytes = run_curl(&imp, &[], false, url, seconds)?;
    if bytes.is_empty() { return Err("VK не прислал ответ за отведённое время.".into()); }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Выполнить POST-запрос с телом `application/x-www-form-urlencoded`.
///
/// Используется для внутреннего музыкального API VK (`api.vk.ru`, `v=8.154`):
/// эти методы принимаются только POST-ом и только с заголовками Android-клиента.
pub(crate) fn post_form(url: &str, body: &str, headers: &[(&str, &str)], seconds: u64) -> Result<Vec<u8>, String> {
    let dir = std::env::current_dir().map_err(|_| "Нет текущего каталога.".to_string())?;
    let imp = dir.join("..").join("curl-impersonate");
    ensure_executable(&imp)?;

    let mut args: Vec<String> = vec![
        "--request".into(),
        "POST".into(),
        "--header".into(),
        "Content-Type: application/x-www-form-urlencoded".into(),
        "--data-raw".into(),
        body.to_string(),
    ];
    for (k, v) in headers {
        args.push("--header".into());
        args.push(format!("{}: {}", k, v));
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_curl(&imp, &refs, true, url, seconds)
}

/// Заголовки Android-клиента для внутреннего музыкального API.
pub fn internal_headers(device_id: &str) -> Vec<(&'static str, String)> {
    vec![
        ("User-Agent", INTERNAL_USER_AGENT.to_string()),
        ("X-VK-Android-Client", "new".to_string()),
        ("Accept", "*/*".to_string()),
        ("Accept-Language", "ru-RU,ru;q=0.9".to_string()),
        ("Referer", "https://id.vk.ru".to_string()),
        ("Origin", "https://id.vk.ru".to_string()),
        ("X-VK-Device-Id", device_id.to_string()),
    ]
}

/// `device_id` установки: читается из рабочей папки, при отсутствии —
/// генерируется и сохраняется. Ошибки записи не критичны: тогда идентификатор
/// будет жить только в пределах текущего запуска.
pub fn device_id() -> String {
    let dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let path = dir.join(DEVICE_FILE);
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    let id = random_device_id();
    let _ = std::fs::write(&path, &id);
    id
}

/// Сгенерировать `device_id` вида `<android_id>:<gcm_id>` без внешних
/// зависимостей (xorshift32 от системных часов).
fn random_device_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9);
    let mut state = (seed as u32) | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state
    };
    let mut hex = String::new();
    for _ in 0..2 {
        hex.push_str(&format!("{:08x}", next()));
    }
    // android_id — 16 hex-символов; gcm_id — числовой, как в реальных клиентах.
    let android_id = &hex[..16];
    let gcm = (next() as u64) * 1000 + (next() as u64 % 1000);
    format!("{}:{}", android_id, gcm)
}

/// Путь, который нужно передать в `Command::new`.
///
/// `imp` — каталог бандла (`<data>/../curl-impersonate`), но может прийти и
/// файл-обёртка. Если это каталог, запускаем бинарь `curl-impersonate` внутри
/// него; иначе — переданный путь как есть.
///
/// Регрессия: раньше путь не разрешался и в `Command::new` попадал каталог —
/// ядро пыталось выполнить его и падало с «Permission denied (os error 13)»,
/// из-за чего не работал ни один запрос к VK.
fn resolve_exe(imp: &Path) -> PathBuf {
    if imp.is_dir() {
        imp.join("curl-impersonate")
    } else {
        imp.to_path_buf()
    }
}

/// Общая обёртка запуска curl-impersonate с отпечатком Chrome 110.
fn run_curl(
    imp: &Path,
    extra: &[&str],
    custom_headers: bool,
    url: &str,
    seconds: u64,
) -> Result<Vec<u8>, String> {
    run_curl_inner(imp, extra, custom_headers, url, seconds, false)
}

fn curl_command(imp: &Path, extra: &[&str], custom_headers: bool, seconds: u64, encoding: &str) -> std::process::Command {
    let exe = resolve_exe(imp);
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("--silent")
        // -k: статический musl-бинарь не встраивает корневые CA-сертификаты, а на
        // колонке системного CA-бандла нет — curl падает с exit 77 (CURLE_SSL_CACERT_BADFILE).
        // Отключение проверки сертификата НЕ меняет TLS-отпечаток (JA3/JA4), т.к. тот
        // задаётся ciphers/расширениями в ClientHello — имитация Chrome 110 сохраняется.
        .arg("--insecure")
        .arg("--location")
        .arg("--max-time")
        .arg(seconds.to_string())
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
        .arg("--tls-signed-cert-timestamps");

    if !custom_headers {
        // Мобильные VK-заголовки (как VkMobileClient в vkpymusic) вместо десктопных.
        cmd.arg("-H")
            .arg(format!("User-Agent: {USER_AGENT}"))
            .arg("-H")
            .arg("Accept: */*")
            .arg("-H")
            .arg("Accept-Language: ru-RU,ru;q=0.9")
            .arg("-H")
            .arg(format!("Accept-Encoding: {encoding}"))
            .arg("-H")
            .arg("Connection: keep-alive");
    }

    for a in extra {
        cmd.arg(a);
    }

    cmd
}

fn run_curl_inner(
    imp: &Path,
    extra: &[&str],
    custom_headers: bool,
    url: &str,
    seconds: u64,
    require_complete: bool,
) -> Result<Vec<u8>, String> {
    let mut cmd = curl_command(imp, extra, custom_headers, seconds.max(1), "gzip, deflate, br");
    let output = cmd
        // Собираем тело в stdout отдельно от диагностики (--fail выключен,
        // чтобы читать JSON даже при ошибках статуса).
        .arg("--output")
        .arg("-")
        .arg(url)
        .output()
        .map_err(|e| format!("Не удалось запустить curl-impersonate: {e}"))?;

    if require_complete {
        // Не пишем подписанную ссылку и stderr curl в журнал.
        return checked_segment_response(output);
    }

    // Для диагностики пустого ответа достаточно кода завершения.
    if output.stdout.is_empty() {
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into());
        // Подписанный адрес CDN и параметры авторизации могут попасть и в stderr.
        eprintln!("vkpymusic: curl вернул пустой ответ (exit {code})");
    }

    Ok(output.stdout)
}

/// Потоковый вывод curl для предзагрузки и MP3. Отмена завершает только
/// дочерний процесс этого запроса, без ожидания сетевого таймаута.
pub(crate) struct Media<'a> {
    child: std::process::Child,
    cancelled: &'a dyn Fn() -> bool,
    done: bool,
}

impl<'a> Media<'a> {
    pub(crate) fn open(url: &str, offset: usize, cancelled: &'a dyn Fn() -> bool) -> std::io::Result<Self> {
        use std::{io::Error, process::Stdio};
        if cancelled() { return Err(Error::other("загрузка отменена")); }
        let imp = std::env::current_dir()?.join("../curl-impersonate");
        ensure_executable(&imp).map_err(Error::other)?;
        // Потребитель читает MP3 в темпе воспроизведения. Ограничиваем ожидание
        // очередного блока, а не время жизни соединения целиком.
        let mut cmd = curl_command(&imp, &["--fail", "--connect-timeout", "4"], false, 0, "identity");
        if offset != 0 {
            cmd.args(["--include", "--range", &format!("{offset}-")]);
        }
        let child = cmd.args(["--output", "-", "--url", url])
            .stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        Ok(Self { child, cancelled, done: false })
    }
}

impl std::io::Read for Media<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::{Error, ErrorKind};
        if self.done || buf.is_empty() { return Ok(0); }
        let out = self.child.stdout.as_mut().unwrap();
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let mut fd = libc::pollfd { fd: out.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let start = std::time::Instant::now();
            loop {
                if (self.cancelled)() { return Err(Error::other("загрузка отменена")); }
                if start.elapsed().as_secs() >= 10 { return Err(ErrorKind::TimedOut.into()); }
                // SAFETY: fd доступен для записи и живёт до возврата poll.
                match unsafe { libc::poll(&mut fd, 1, 80) } {
                    0 => continue,
                    -1 => {
                        let e = Error::last_os_error();
                        if e.kind() != ErrorKind::Interrupted { return Err(e); }
                    }
                    _ => break,
                }
            }
        }
        let n = out.read(buf)?;
        if n == 0 {
            self.done = true;
            if !self.child.wait()?.success() { return Err(Error::other("неполная загрузка аудио")); }
        }
        Ok(n)
    }
}

impl Drop for Media<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub(crate) fn media_bytes(url: &str, limit: usize, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    Media::open(url, 0, cancelled).and_then(|stream| stream.take(limit as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.is_empty() || bytes.len() > limit { return Err("недопустимый размер ответа CDN".into()); }
    Ok(bytes)
}

fn checked_segment_response(output: std::process::Output) -> Result<Vec<u8>, String> {
    if !output.status.success() {
        let code = output.status.code().map_or_else(|| "сигнал".into(), |c| c.to_string());
        return Err(format!("загрузка не завершена (curl exit {code})"));
    }
    if output.stdout.is_empty() {
        return Err("CDN вернул пустой сегмент".into());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn strict_segment_rejects_empty_or_partial_transfer() {
        use std::{os::unix::process::ExitStatusExt, process::{ExitStatus, Output}};
        let response = |code: i32, stdout: &[u8]| Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.to_vec(),
            stderr: b"private signed URL".to_vec(),
        };
        assert_eq!(checked_segment_response(response(7, b"")).unwrap_err(),
                   "загрузка не завершена (curl exit 7)");
        assert!(checked_segment_response(response(18, b"partial")).is_err());
        assert!(checked_segment_response(response(0, b"")).is_err());
        assert_eq!(checked_segment_response(response(0, b"complete")).unwrap(), b"complete");
    }

    /// Регрессия: `run_curl` должен запускать ФАЙЛ бандла, а не каталог.
    ///
    /// Раньше в `Command::new` попадал каталог `<data>/../curl-impersonate`, и
    /// любой запрос к VK падал с «Permission denied (os error 13)»: ядро
    /// пыталось выполнить каталог. Тест фиксирует, что путь резолвится в файл.
    #[test]
    fn resolves_bundle_dir_to_executable() {
        let dir = std::env::temp_dir().join(format!("vkpymusic-curl-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Каталог бандла с двумя файлами, как в релизном архиве.
        let wrapper = dir.join("curl_chrome110");
        let binary = dir.join("curl-impersonate");
        std::fs::write(&wrapper, b"#!/bin/sh\n").unwrap();
        std::fs::write(&binary, b"#!/bin/sh\n").unwrap();

        // Передан каталог — запускать нужно файл внутри, а не сам каталог.
        let resolved = resolve_exe(&dir);
        assert_eq!(resolved, binary);
        assert!(resolved.is_file(), "должен резолвиться в файл, а не в каталог");

        // Передан файл — возвращается он сам.
        assert_eq!(resolve_exe(&binary), binary);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
