//! Точка входа плагина: инструменты для модели, быстрые команды и связывание
//! VK API, авторизации, плеера и паузы на разговор.
//!
//! Разделяемое состояние (токен, креды) хранится в `Arc<Mutex<..>>`, чтобы клоны
//! внутри async-будущего из `request()` ссылались на одни и те же данные и могли
//! обновлять токен после ввода СМС-кода.

use crate::auth::{self, AuthErr, Creds};
use crate::mix;
use crate::player::{Now, Player};
use crate::talk::TalkWatcher;
use crate::vk::{self, Track};
use jarvis_plugin_sdk::{Map, Plugin, Response, Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const NO_TOKEN: &str = "Не получен VK токен для аудио. Укажите логин и пароль в настройках (или готовый токен) и проверьте токен командой «проверь вк токен».";

pub struct VkPlugin {
    player: Arc<Player>,
    data_dir: PathBuf,
    token: Arc<Mutex<String>>,
    creds: Arc<Mutex<Creds>>,
    talk_enabled: Arc<AtomicBool>,
    /// Сколько треков «Моего микса» набирать в очередь (настройка `mix_queue`).
    /// Меняется на лету через `configure`, поэтому в `AtomicUsize`.
    mix_queue: Arc<AtomicUsize>,
}

impl VkPlugin {
    pub fn new(settings: &Map<String, Value>) -> VkPlugin {
        // Разово прибираем aplay, оставшиеся от прошлого запуска: если плагин
        // падал, его процессы могли пережить родителя и накопиться.
        crate::player::reap_orphan_aplay();
        let player = Player::new();
        player.set_cache_max(cache_max_from(settings));
        VkPlugin {
            player,
            data_dir: auth::data_dir(),
            token: Arc::new(Mutex::new(resolve_initial_token(settings))),
            creds: Arc::new(Mutex::new(Creds::from_settings(settings))),
            talk_enabled: Arc::new(AtomicBool::new(
                settings
                    .get("pause_on_talk")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            )),
            mix_queue: Arc::new(AtomicUsize::new(mix_queue_from(settings))),
        }
    }

    /// Запустить фоновый наблюдатель паузы на разговор.
    pub fn start_talk_watcher(&self) {
        TalkWatcher::new(Arc::clone(&self.talk_enabled), Arc::clone(&self.player)).spawn();
    }

    fn settings_changed(&self, settings: &Map<String, Value>) {
        *self.token.lock().unwrap() = resolve_initial_token(settings);
        *self.creds.lock().unwrap() = Creds::from_settings(settings);
        let on = settings
            .get("pause_on_talk")
            .and_then(Value::as_bool)
            .unwrap_or(true);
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
        let method = method.to_owned();
        let params = params.clone();
        let player = Arc::clone(&self.player);
        let token = Arc::clone(&self.token);
        let creds = Arc::clone(&self.creds);
        let data_dir = self.data_dir.clone();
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
                    match handle_music(op, &args, &player, &token, &creds, &data_dir, mix_queue) {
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
    remote_state(&player.status(), player.pos())
}

fn remote_state(n: &Now, pos: f64) -> Value {
    json!({
        // Кнопка YaJarvis проверяет playing раньше paused.
        "playing": n.playing && !n.paused,
        "active": n.playing,
        "paused": n.paused,
        "repeat": false,
        "cur": {
            "ID": n.id,
            "Title": n.title,
            "Author": n.artist,
        },
        "dur": n.duration as f64,
        "pos": pos,
        // Основной статус нужен YaJarvis для палитры; отдельный snapshot не обязателен.
        "cover": (!n.cover.trim().is_empty()).then_some(n.cover.as_str()),
        "status": format_status(n),
    })
}

/// Снапшот для веб-панели (op "snapshot").
fn snapshot(player: &Player) -> Value {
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
    json!({
        "source": "vk",
        "source_name": "ВКонтакте",
        "playing": n.playing,
        "paused": n.paused,
        "loading": false,
        "track": {
            "ID": n.id,
            "Title": n.title,
            "Author": n.artist,
        },
        "pos": player.pos(),
        "dur": n.duration as f64,
        "next": next,
        "history": history,
        "queue": queue_len,
        "can_next": queue_len > 0,
        "can_like": true,
        "liked": n.liked,
        "repeat": false,
        "cover": n.cover.clone(),
        "link": n.cover.clone(),
        "error": "",
    })
}

/// Обновить статус лайка текущего трека из VK («Мои аудиозаписи»). Статус
/// живёт на сервере, поэтому корректно переживает перезапуск плагина без
/// хранения на диске: сверяем текущий трек со списком лайкнутых.
fn sync_liked(player: &Arc<Player>, token: &str) {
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
        if liked != player.status().liked {
            player.set_liked(liked);
        }
    }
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
                        sync_liked(player, &t);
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
                    sync_liked(player, &t);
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
                    sync_liked(player, &t);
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
        "next" | "related" => {
            // `next` — кнопка веб-панели; `related` — голосовая команда
            // «следующий»/«дальше»/«переключи», которую ядро шлёт как op `related`
            // (music.rs). Обе — переключение на следующий трек очереди.
            if player.next() {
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
                Err("Очередь пуста.".into())
            }
        }
        "state" => Ok(json!({"state": remote(player)})),
        "snapshot" => Ok(json!({"value": snapshot(player)})),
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
            let track = player
                .current_track()
                .ok_or_else(|| "Сейчас ничего не играет.".to_string())?;
            let new_liked = vk::set_like(&t, &track, liked).map_err(|e| e.to_string())?;
            player.set_liked(new_liked);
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
            for tr in tracks.iter_mut() {
                tr.liked = true;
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
            let track = player.take_removed().or_else(|| player.take_by_id(&id));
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
                    sync_liked(player, &t);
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
                    if player.unqueue(i as usize) {
                        Ok(json!({"value": true, "state": remote(player)}))
                    } else {
                        Err("Неверный номер в очереди.".into())
                    }
                }
                None => Err("Не указан номер в очереди.".into()),
            }
        }
        "play_playlist" => {
            // Контракт ядра (music.rs → Music::play_playlist): args = {query,
            // shuffle, queue}, ответ читается так:
            //   track = v["track"] (или сам v), playlist = v["playlist"].
            // У VK-музыки единственный «плейлист» такого рода — персональный
            // микс, поэтому любой запрос здесь ведёт в «Мой микс».
            //
            // ВАЖНО: именно этот путь (как и op "play") обновляет плеер ядра —
            // ядро само берёт поле `state` из ответа и перерисовывает панель.
            // Отдельный инструмент vk_mix этого не делал: музыка играла, а
            // ядро о ней не знало, и в плеере Джарвиса было пусто.
            let name = args
                .get("query")
                .or_else(|| args.get("name"))
                .or_else(|| args.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let msg = ensure_token(creds, token, data_dir);
            if !msg.is_empty() {
                return Err(msg);
            }
            let t = current_token(token, data_dir);
            match play_mix(player, &t, mix_queue) {
                Ok((found, track)) => {
                    sync_liked(player, &t);
                    Ok(json!({
                        // `track` — ключ, который читает ядро для заголовка.
                        "value": track_to_json(&track),
                        "track": track_to_json(&track),
                        "playlist": found.title,
                        "state": remote(player),
                        "name": if name.is_empty() { found.title.clone() } else { name.to_string() },
                    }))
                }
                Err(e) => Err(e),
            }
        }
        "enqueue" | "prev" | "repeat" | "propose" | "respond" => {
            Err("неизвестная команда".into())
        }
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
    fn remote_exposes_cover_without_snapshot() {
        let cover = "https://cdn.example.com/art.jpg?size=1200x1200&sign=sample";
        let track = Now { id: "track-1".into(), cover: cover.into(), playing: true, ..Now::default() };
        let state = remote_state(&track, 5.0);
        assert_eq!(state["cover"], cover);
        assert_eq!(state["cur"]["ID"], "track-1");
        assert_eq!(state["playing"], true);
        assert!(remote_state(&Now::default(), 0.0)["cover"].is_null());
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
