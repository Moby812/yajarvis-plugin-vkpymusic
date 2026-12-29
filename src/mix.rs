//! «Мой микс» VK — персональная бесконечная подборка рекомендаций.
//!
//! В отличие от обычных плейлистов, микс не имеет фиксированного списка треков:
//! VK отдаёт его порциями, а следующую порцию формирует на ходу. Поэтому здесь
//! две вещи: обнаружение микса (какой `mix_id` соответствует «Моему миксу»
//! пользователя) и постраничная выдача треков.
//!
//! Используется внутренний музыкальный API VK (`api.vk.ru`, `v=8.154`,
//! заголовки Android-клиента, POST). Публичный API 5.x микси не знает: `catalog.*`
//! на нём отвечает ошибкой 8, а `audio.*` — пустыми списками.
//!
//! Последовательность вызовов:
//!  1. `catalog.getAudio` — корневой каталог, список разделов;
//!  2. `catalog.getSection(section_id)` — разделы «Главная»/«Моя музыка», в блоках
//!     которых лежит пакет `audio_stream_mixes` с карточками миксов;
//!  3. `audio.getStreamMixSettings(mix_id)` — название микса (необязательно);
//!  4. `audio.getStreamMixAudios(mix_id, append, count)` — порция треков.

use crate::vk::{Track, VkError};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

/// Эндпоинт внутреннего API: методы каталога и миксов работают только по POST.
const INTERNAL_BASE: &str = "https://api.vk.ru/method/";
/// Версия API для запросов микса.
///
/// Проверено живыми запросами: токен, который плагин получает через
/// `oauth.vk.com/token` (VkMobileClient), **принимается на 5.131 и отвергается
/// на 8.154** (ошибка 1117 «Access token has expired»). На 5.131 каталог и
/// `audio.getStreamMixAudios` работают, поэтому используем его.
///
/// 8.154 из документации VK Музыки рассчитана на токены Android-клиента
/// VK Музыка, а не на токены сторонних приложений.
const INTERNAL_V: &str = "5.131";
/// Сколько разделов каталога просматривать в поисках микса.
const MAX_SECTIONS: usize = 6;
/// Порция треков микса за один запрос.
///
/// ВАЖНО: VK игнорирует этот параметр и отдаёт по 3–5 треков на порцию
/// (`append`), а начиная с `append=2` отвечает ошибкой 10 (internal error).
/// Поэтому одного микса не хватает на очередь — см. `fetch_filled`.
pub const MIX_BATCH: u32 = 25;

/// Сколько треков стараемся держать в очереди, пока играет микс.
///
/// VK трактует `count` как пожелание и может отдать 2–3 трека вместо 25. Без
/// добирающих запросов очередь опустеет через пару треков, и подкачка будет
/// срабатывать на каждом переходе. Поэтому первую порцию добираем до этого
/// размера.
pub const MIX_QUEUE_TARGET: usize = 20;

/// Максимум запросов на добор одной порции (защита от зацикливания, если VK
/// упорно отдаёт пустоту или дубликаты).
const MIX_FILL_ATTEMPTS: u32 = 4;

/// Карточка микса из пакета `audio_stream_mixes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mix {
    /// Значение для параметра `mix_id` (`common`, `my_music` или id карточки).
    pub id: String,
    /// Название, как его показывает VK.
    pub title: String,
}

/// Явные значения `mix_id`, которые VK принимает для «Моего микса».
/// Проверяются раньше похода в каталог: если токен их принимает, это самый
/// быстрый путь.
const DIRECT_IDS: &[&str] = &["common", "my_music"];

/// Сформировать строку запроса `application/x-www-form-urlencoded`.
fn form(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", k, crate::vk::urlencode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Выполнить метод внутреннего API и вернуть `response`.
///
/// Отличие от `vk::api_get` (публичный API 5.131): другой хост, версия, метод
/// передачи (POST), заголовки Android-клиента и обязательный `device_id`.
fn api_post(token: &str, method: &str, params: &[(&str, String)]) -> Result<Value, VkError> {
    api_post_before(token, method, params, None)
}

fn api_post_before(
    token: &str, method: &str, params: &[(&str, String)], deadline: Option<Instant>,
) -> Result<Value, VkError> {
    let seconds = deadline.map_or(60, |d| d.saturating_duration_since(Instant::now()).as_secs());
    if seconds == 0 { return Err(VkError("VK не успел вернуть микс.".into())); }
    let device = crate::curl::device_id();
    let mut all: Vec<(&str, String)> = vec![
        ("access_token", token.to_string()),
        ("v", INTERNAL_V.to_string()),
        ("lang", "ru".to_string()),
        ("device_id", device.clone()),
        ("https", "1".to_string()),
    ];
    all.extend(params.iter().cloned());

    let body = form(&all);
    let headers = crate::curl::internal_headers(&device);
    let refs: Vec<(&str, &str)> = headers
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();

    let raw = crate::curl::post_form(&format!("{}{}", INTERNAL_BASE, method), &body, &refs, seconds)
        .map_err(VkError)?;
    let data: Value =
        serde_json::from_str(&String::from_utf8_lossy(&raw)).map_err(|e| VkError(format!("JSON: {e}")))?;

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
        return Err(VkError(format!("VK ошибка {}: {}", code, msg.replace(token, "[скрыто]"))));
    }
    Ok(data.get("response").cloned().unwrap_or(Value::Null))
}

/// Признак «метод/версия не подходит» — ошибка 8 (invalid version) и 3 (unknown
/// method). Для них нет смысла повторять вызов.
fn is_unsupported(e: &VkError) -> bool {
    e.0.contains("ошибка 8")
        || e.0.contains("error 8")
        || e.0.contains("ошибка 3")
        || e.0.contains("error 3")
}

/// Собрать карточки миксов из конверта каталога.
///
/// Конверт каталожных методов устроен как «скелет + пакеты»: блоки содержат
/// только списки id (`audio_stream_mixes_ids`), а сами карточки лежат в
/// корневом пакете `audio_stream_mixes`. Разрешаем ссылки в том порядке, в
/// котором их отдал VK, — это порядок отрисовки.
fn mixes_from(env: &Value) -> Vec<Mix> {
    let pack = env
        .get("audio_stream_mixes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if pack.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Mix> = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |card: &Value| {
        let id = card
            .get("id")
            .map(value_to_string)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                card.get("stream_mix")
                    .and_then(|m| m.get("id"))
                    .map(value_to_string)
                    .filter(|s| !s.is_empty())
            });
        let title = card
            .get("title")
            .and_then(Value::as_str)
            .or_else(|| {
                card.get("stream_mix")
                    .and_then(|m| m.get("title"))
                    .and_then(Value::as_str)
            })
            .or_else(|| {
                card.get("settings")
                    .and_then(|s| s.get("title"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("")
            .trim()
            .to_string();
        if let Some(id) = id
            && seen.insert(id.clone())
        {
            out.push(Mix { id, title });
        }
    };

    // Сначала — в порядке блоков скелета, затем — то, что осталось в пакете.
    for ids in block_id_lists(env) {
        for id in ids {
            if let Some(card) = pack
                .iter()
                .find(|c| c.get("id").map(value_to_string).as_deref() == Some(id.as_str()))
            {
                push(card);
            }
        }
    }
    for card in &pack {
        push(card);
    }
    out
}

/// Все списки `audio_stream_mixes_ids` из блоков конверта (в порядке следования).
fn block_id_lists(env: &Value) -> Vec<Vec<String>> {
    let mut lists = Vec::new();
    let mut visit = |blocks: &Value| {
        let Some(blocks) = blocks.as_array() else {
            return;
        };
        for b in blocks {
            if let Some(ids) = b.get("audio_stream_mixes_ids").and_then(Value::as_array) {
                lists.push(ids.iter().map(value_to_string).collect());
            }
        }
    };
    if let Some(section) = env.get("section") {
        visit(&section.get("blocks").cloned().unwrap_or(Value::Null));
    }
    if let Some(block) = env.get("block") {
        visit(&Value::Array(vec![block.clone()]));
    }
    if let Some(sections) = env.get("sections").and_then(Value::as_array) {
        for s in sections {
            visit(&s.get("blocks").cloned().unwrap_or(Value::Null));
        }
    }
    lists
}

/// Значение как строка: VK отдаёт id то числом, то строкой.
fn value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// Название микса из `audio.getStreamMixSettings` (может вернуться `[]`).
fn settings_title(resp: &Value) -> Option<String> {
    resp.get("settings")
        .and_then(|s| s.get("title"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Похоже ли название карточки на «Мой микс».
///
/// Учитываем разные формулировки VK: «Мой микс», «Микс дня», «Мой микс 2024».
/// Сравниваем по нормализованной строке, чтобы не зависеть от регистра и
/// дефисов/пробелов.
fn looks_like_my_mix(title: &str) -> bool {
    let t = title.to_lowercase();
    let t = t.replace(['-', '–', '_'], " ");
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }
    let has_mix = words.iter().any(|w| w.starts_with("микс"));
    if !has_mix {
        return false;
    }
    // «мой/моя/моё/мое» — личный микс пользователя.
    words
        .iter()
        .any(|w| matches!(*w, "мой" | "моя" | "моё" | "мое" | "моего"))
        // «микс дня» — тоже персональная подборка, VK её показывает первой.
        || words.contains(&"дня")
}

/// Найти «Мой микс» пользователя.
///
/// Порядок попыток:
///  1. Явные `mix_id`, которые принимает VK (`common`, `my_music`) — их
///     существование подтверждается запросом порции треков;
///  2. каталог: разделы «Главная»/«Моя музыка», в блоках которых VK кладёт
///     карточки `audio_stream_mixes`. Микс ищем по названию («Мой микс»), а
///     если подходящего названия нет — берём первую карточку: в каталоге она
///     и есть персональный микс.
///
/// Возвращает найденный микс. Ошибка — только если ни один способ не сработал.
pub fn find_my_mix(token: &str) -> Result<Mix, VkError> {
    // 1. Прямые идентификаторы.
    let mut last_err: Option<VkError> = None;
    for id in DIRECT_IDS {
        match fetch_page(token, id, 0, 1) {
            Ok(page) if !page.is_empty() => {
                let title = settings_title(
                    &api_post(token, "audio.getStreamMixSettings", &[("mix_id", (*id).into())])
                        .unwrap_or(Value::Null),
                )
                .unwrap_or_else(|| "Мой микс".to_string());
                return Ok(Mix {
                    id: (*id).to_string(),
                    title,
                });
            }
            Ok(_) => {}
            Err(e) => {
                if is_unsupported(&e) {
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
    }

    // 2. Каталог VK.
    let mixes = catalog_mixes(token)?;
    if mixes.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            VkError("VK не вернул список миксов. Возможно, у аккаунта нет доступа к «Миксу».".into())
        }));
    }
    let picked = mixes
        .iter()
        .find(|m| looks_like_my_mix(&m.title))
        .or_else(|| mixes.first())
        .cloned()
        .expect("список миксов непуст");
    // Уточняем название через настройки микса (в каталоге оно бывает пустым).
    let title = settings_title(
        &api_post(
            token,
            "audio.getStreamMixSettings",
            &[("mix_id", picked.id.clone())],
        )
        .unwrap_or(Value::Null),
    )
    .or_else(|| Some(picked.title.clone()).filter(|t| !t.is_empty()))
    .unwrap_or_else(|| "Мой микс".to_string());
    Ok(Mix {
        id: picked.id,
        title,
    })
}

/// Все доступные пользователю миксы из каталога VK.
///
/// Обходит разделы каталога (`catalog.getAudio` → `catalog.getSection`) и
/// собирает карточки `audio_stream_mixes`. Ошибки отдельных разделов не
/// прерывают обход: VK может отдать 104 на устаревший `section_id`.
pub fn catalog_mixes(token: &str) -> Result<Vec<Mix>, VkError> {
    catalog_mixes_before(token, None)
}

fn catalog_mixes_before(token: &str, deadline: Option<Instant>) -> Result<Vec<Mix>, VkError> {
    let root = api_post_before(token, "catalog.getAudio", &[("extended", "1".into())], deadline)?;
    let mut sections: Vec<String> = Vec::new();
    if let Some(catalog) = root.get("catalog") {
        if let Some(default) = catalog.get("default_section").and_then(Value::as_str) {
            sections.push(default.to_string());
        }
        if let Some(list) = catalog.get("sections").and_then(Value::as_array) {
            for s in list {
                if let Some(id) = s.get("id").and_then(Value::as_str)
                    && !sections.iter().any(|x| x == id)
                {
                    sections.push(id.to_string());
                }
            }
        }
    }
    // Миксы лежат не в каждом разделе: «Главная» и «Моя музыка» — первые
    // кандидаты, остальные смотрим, пока не нашли ни одной карточки.
    let mut out: Vec<Mix> = Vec::new();
    for (i, id) in sections.iter().take(MAX_SECTIONS).enumerate() {
        if i > 0 && !out.is_empty() {
            break;
        }
        let env = match api_post_before(
            token,
            "catalog.getSection",
            &[
                ("section_id", id.clone()),
                ("need_blocks", "1".into()),
                ("extended", "1".into()),
            ],
            deadline,
        ) {
            Ok(v) => v,
            Err(e) if is_unsupported(&e) => return Err(e),
            Err(_) => continue,
        };
        for m in mixes_from(&env) {
            if !out.iter().any(|x| x.id == m.id) {
                out.push(m);
            }
        }
    }
    Ok(out)
}

/// Получить порцию треков микса.
///
/// `append` — номер порции: 0 для первой, далее увеличивается на 1 — так VK
/// продолжает бесконечный поток. `count` — сколько треков запросить.
///
/// Ответ — массив `[Audio]` (без обёртки `items`). Помимо `url`, элементы
/// содержат `audio_streams` с вариантами потока; берём `hls_ts`/`hls_range`,
/// иначе `mp3` — ровно то, что умеет декодировать плеер плагина.
pub fn fetch_page(token: &str, mix_id: &str, append: u32, count: u32) -> Result<Vec<Track>, VkError> {
    fetch_page_before(token, mix_id, append, count, None)
}

fn fetch_page_before(token: &str, mix_id: &str, append: u32, count: u32, deadline: Option<Instant>) -> Result<Vec<Track>, VkError> {
    let resp = api_post_before(
        token,
        "audio.getStreamMixAudios",
        &[
            ("mix_id", mix_id.to_string()),
            ("append", append.to_string()),
            ("count", count.to_string()),
        ],
        deadline,
    )?;
    Ok(tracks_from(&resp))
}

/// Подборка для просмотра в штатной панели. Не меняет очередь и состояние.
pub(crate) fn preview_my_mix(token: &str, target: usize) -> Result<Vec<Track>, VkError> {
    // У ядра 30 секунд на playlist_items: все запросы делят один бюджет.
    let deadline = Instant::now() + Duration::from_secs(22);
    let (id, first) = open_mix_preview(token, Some(deadline))?;
    fill_preview(
        first, target,
        |page, ask| fetch_page_before(token, &id, page, ask, Some(preview_request_deadline(deadline))),
        |count| recommendations_before(token, count, Some(deadline)),
    )
}

fn open_mix_preview(token: &str, deadline: Option<Instant>) -> Result<(String, Vec<Track>), VkError> {
    let mut last_error = None;
    for id in DIRECT_IDS {
        match fetch_page_before(token, id, 0, MIX_BATCH, deadline) {
            Ok(tracks) if !tracks.is_empty() => return Ok(((*id).to_owned(), tracks)),
            Ok(_) => {}
            Err(e) if is_unsupported(&e) => return Err(e),
            Err(e) => last_error = Some(e),
        }
    }
    let mixes = catalog_mixes_before(token, deadline)?;
    let Some(mix) = mixes.iter().find(|mix| looks_like_my_mix(&mix.title)).or_else(|| mixes.first()) else {
        return Err(last_error.unwrap_or_else(|| VkError("VK не вернул «Мой микс».".into())));
    };
    let tracks = fetch_page_before(token, &mix.id, 0, MIX_BATCH, deadline)?;
    Ok((mix.id.clone(), tracks))
}

fn preview_request_deadline(deadline: Instant) -> Instant {
    // Не тратим весь остаток на медленную следующую порцию микса.
    deadline.min(Instant::now() + Duration::from_secs(5))
}

fn fill_preview<F, R>(first: Vec<Track>, target: usize, fetch: F, recommend: R) -> Result<Vec<Track>, VkError>
where
    F: Fn(u32, u32) -> Result<Vec<Track>, VkError>,
    R: FnOnce(u32) -> Result<Vec<Track>, VkError>,
{
    // Страница 0 уже загружена при выборе микса. Не запрашиваем её дважды.
    // Если добор не удался, всё равно показываем успешно загруженные треки.
    let mut first = Some(first);
    let (mut out, _) = fill_from(0, target, |page, ask| {
        if page == 0 { Ok(first.take().unwrap_or_default()) } else { Ok(fetch(page, ask).unwrap_or_default()) }
    })?;
    if out.len() < target
        && let Ok(extra) = recommend((target as u32).max(MIX_BATCH))
    {
        add_recommendations(&mut out, extra, target);
    }
    out.truncate(target);
    Ok(out)
}

/// Загрузить порцию микса, добирая её до `target` треков.
///
/// Что показали живые запросы к VK:
///  - `count` игнорируется: микс всегда отдаёт 3–5 треков на порцию;
///  - `append` работает только как 0 и 1, дальше VK отвечает ошибкой 10
///    (internal error) — то есть с одного микса набрать 20 треков невозможно.
///
/// Поэтому добор двухступенчатый: сначала берём порции микса, пока VK отдаёт,
/// затем добираем остаток из `audio.getRecommendations` — это тоже персональные
/// рекомендации пользователя (проверено: отдаёт 25 треков за запрос), и они
/// логично продолжают микс.
///
/// Возвращает `(треки, следующий append)`.
pub fn fetch_filled(
    token: &str,
    mix_id: &str,
    append: u32,
    target: usize,
) -> Result<(Vec<Track>, u32), VkError> {
    // Шаг 1 — сам микс. Ошибка 10 означает «порции кончились», а не сбой:
    // накопленное сохраняем и переходим к добору из рекомендаций.
    let (mut out, next) = fill_from(append, target, |page, ask| {
        fetch_page(token, mix_id, page, ask)
    })?;

    // Шаг 2 — рекомендации, если микс не дал нужного размера очереди.
    if out.len() < target {
        let need = target - out.len();
        if let Ok(extra) = recommendations(token, need as u32) {
            add_recommendations(&mut out, extra, target);
        }
    }

    Ok((out, next))
}

fn add_recommendations(out: &mut Vec<Track>, extra: Vec<Track>, target: usize) {
    let mut seen: HashSet<String> = out.iter().map(|t| t.id.clone()).collect();
    for t in extra {
        if out.len() >= target { break; }
        if seen.insert(t.id.clone()) {
            out.push(t);
        }
    }
}

/// Ошибка 10 — внутренняя ошибка VK. Для микса это штатный признак того, что
/// порции закончились (проверено: `append` >= 2 всегда даёт её).
fn is_internal_error(e: &VkError) -> bool {
    e.0.contains("ошибка 10") || e.0.contains("error 10")
}

/// Радио всегда привязано к исходной записи VK, даже после смены трека.
pub(crate) struct TrackRadio {
    target: String,
    seed: (i64, i64),
    recent: VecDeque<(i64, i64)>,
}

impl TrackRadio {
    pub(crate) fn new(track: &Track) -> Result<Self, String> {
        if track.owner_id == 0 || track.audio_id <= 0 {
            return Err("Для этой записи нет идентификатора VK.".into());
        }
        let target = format!("{}_{}", track.owner_id, track.audio_id);
        Ok(Self { target, seed: (track.owner_id, track.audio_id), recent: VecDeque::new() })
    }

    fn accept(&mut self, t: &Track) -> bool {
        const WINDOW: usize = 512;
        let key = (t.owner_id, t.audio_id);
        if key.0 == 0 || key.1 <= 0 || key == self.seed || self.recent.contains(&key) {
            return false;
        }
        if self.recent.len() == WINDOW { self.recent.pop_front(); }
        self.recent.push_back(key);
        true
    }

    pub(crate) fn page(&mut self, token: &str, offset: u32) -> Result<(Vec<Track>, u32), String> {
        let deadline = Instant::now() + Duration::from_secs(8);
        self.page_with(offset, |params| {
            api_post_before(token, "audio.getRecommendations", params, Some(deadline))
                .map_err(|e| format!("Не удалось получить похожие треки: {e}"))
        })
    }

    fn page_with(
        &mut self, mut offset: u32,
        mut fetch: impl FnMut(&[(&str, String)]) -> Result<Value, String>,
    ) -> Result<(Vec<Track>, u32), String> {
        // Не зацикливаемся, если VK игнорирует offset или возвращает только дубли.
        for _ in 0..3 {
            let response = fetch(&[
                ("target_audio", self.target.clone()),
                ("offset", offset.to_string()),
                ("count", MIX_BATCH.to_string()),
                ("shuffle", "0".into()),
            ])?;
            let rows = response.as_array().or_else(|| response["items"].as_array())
                .ok_or("VK вернул неожиданный формат рекомендаций.")?;
            if rows.is_empty() { break; }
            // Смещение считается по ответу VK до фильтрации дублей и недоступных записей.
            offset = offset.saturating_add(rows.len() as u32);
            let tracks: Vec<_> = tracks_from(&response).into_iter()
                .filter(|t| self.accept(t))
                .collect();
            if !tracks.is_empty() { return Ok((tracks, offset)); }
            if response["count"].as_u64().is_some_and(|n| n <= u64::from(offset)) { break; }
        }
        Ok((Vec::new(), offset))
    }
}

/// Персональные рекомендации пользователя (`audio.getRecommendations`).
///
/// Резервный источник для добора очереди микса: отдаёт по 25 треков за запрос
/// и работает на том же токене, что и микс.
pub fn recommendations(token: &str, count: u32) -> Result<Vec<Track>, VkError> {
    recommendations_before(token, count, None)
}

fn recommendations_before(token: &str, count: u32, deadline: Option<Instant>) -> Result<Vec<Track>, VkError> {
    let resp = api_post_before(token, "audio.getRecommendations", &[("count", count.to_string())], deadline)?;
    Ok(tracks_from(&resp))
}

/// Ядро добора, отделённое от сети ради тестов.
///
/// `fetch(page, ask)` загружает одну порцию (`ask` — сколько просим).
/// Возвращает накопленные треки и номер следующей порции.
///
/// Ошибка 10 (внутренняя ошибка VK) считается **концом порций**, а не сбоем:
/// для микса это штатное поведение (`append` >= 2 всегда даёт её), и терять
/// уже набранные треки нельзя. Прочие ошибки пробрасываются.
fn fill_from<F>(append: u32, target: usize, mut fetch: F) -> Result<(Vec<Track>, u32), VkError>
where
    F: FnMut(u32, u32) -> Result<Vec<Track>, VkError>,
{
    let mut out: Vec<Track> = Vec::new();
    let mut next = append;
    let mut seen = HashSet::new();

    for _ in 0..MIX_FILL_ATTEMPTS {
        let need = target.saturating_sub(out.len());
        if need == 0 {
            break;
        }
        // Просим с запасом: часть треков отфильтруется (нет потока, дубликат).
        let ask = (need as u32).saturating_mul(2).max(MIX_BATCH.min(need as u32));
        let page = match fetch(next, ask) {
            Ok(v) => v,
            // Порции кончились — отдаём то, что уже набрали.
            Err(e) if is_internal_error(&e) => break,
            Err(e) => return Err(e),
        };
        if page.is_empty() {
            // Поток исчерпан или VK не даёт больше — дальше просить нечего.
            return Ok((out, next));
        }
        let before = out.len();
        for t in page {
            if seen.insert(t.id.clone()) {
                out.push(t);
            }
        }
        next += 1;
        // Если порция не дала ни одного нового трека — дальше будет то же
        // самое, прекращаем добор.
        if out.len() == before {
            break;
        }
    }
    Ok((out, next))
}

/// Разобрать ответ `audio.getStreamMixAudios` в треки плеера.
///
/// Форма ответа — плоский массив `[Audio]`; на всякий случай поддерживаем и
/// обёртку `{items: [...]}`: формат внутреннего API может меняться.
pub fn tracks_from(resp: &Value) -> Vec<Track> {
    let items: Vec<&Value> = match resp {
        Value::Array(a) => a.iter().collect(),
        Value::Object(_) => resp
            .get("items")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for v in items {
        if let Some(t) = track_from(v)
            && seen.insert(t.id.clone())
        {
            out.push(t);
        }
    }
    out
}

/// Собрать `Track` из объекта `Audio` внутреннего API.
///
/// Отличия от публичного `audio.search`: ссылка на поток лежит не в `url`, а в
/// массиве `audio_streams` (`{type, url, fallback_url}`), где `type` — `hls_ts`,
/// `hls_range`, `mp3`, `aac`, `flac` и т.п. Предпочитаем HLS: его плагин умеет
/// играть потоково, а обычный mp3 качает и декодирует целиком.
fn track_from(v: &Value) -> Option<Track> {
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let artist = v
        .get("artist")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let url = stream_url(v);
    if title.is_empty() || url.is_empty() {
        return None;
    }
    let owner_id = v.get("owner_id").and_then(Value::as_i64).unwrap_or(0);
    let audio_id = v.get("id").and_then(Value::as_i64).unwrap_or(0);
    let id = crate::vk::track_id(owner_id, audio_id, &artist, &title);
    let (cover, ring_cover) = crate::vk::track_covers(v);
    let album = crate::vk::track_album(v);
    Some(Track {
        id,
        title,
        artist,
        album,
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

/// Выбрать ссылку на поток из `audio_streams` (или одиночных полей `url`/`hls`).
///
/// Порядок предпочтений: HLS (потоковое воспроизведение без полной загрузки),
/// затем прямой mp3. Если потока нет вовсе (трек ограничен по региону или
/// подписке), возвращаем пустую строку — такой трек отфильтруется.
fn stream_url(v: &Value) -> String {
    let mut hls: Option<String> = None;
    let mut mp3: Option<String> = None;
    let mut other: Option<String> = None;

    if let Some(streams) = v.get("audio_streams").and_then(Value::as_array) {
        for s in streams {
            let kind = s.get("type").and_then(Value::as_str).unwrap_or("");
            let url = s
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())
                .or_else(|| s.get("fallback_url").and_then(Value::as_str))
                .unwrap_or("");
            if url.is_empty() {
                continue;
            }
            match kind {
                "hls_ts" | "hls_range" | "dash" => {
                    hls.get_or_insert_with(|| url.to_string());
                }
                "mp3" => {
                    mp3.get_or_insert_with(|| url.to_string());
                }
                _ => {
                    other.get_or_insert_with(|| url.to_string());
                }
            }
        }
    }
    // Одиночные поля (старая/упрощённая форма ответа).
    if hls.is_none()
        && let Some(u) = v.get("hls").and_then(Value::as_str).filter(|u| !u.is_empty())
    {
        hls = Some(u.to_string());
    }
    if mp3.is_none()
        && let Some(u) = v.get("url").and_then(Value::as_str).filter(|u| !u.is_empty())
    {
        mp3 = Some(u.to_string());
    }
    hls.or(mp3).or(other).unwrap_or_default()
}

/// Наибольший вариант обложки `photo_<размер>`.
/// Разобрать запрос пользователя вида «мой микс» / «микс дня» / «моя волна».
///
/// Возвращает `Some(остаток)` для запросов, которые нужно вести в микс: пустая
/// строка — обычный «мой микс», непустая — подсказка для названия (например,
/// «дня» в «микс дня»). `None` — запрос к миксу не относится.
pub fn mix_hint(query: &str) -> Option<String> {
    // Модель может прислать запрос как угодно: «микс», «Микс», «мой микс»,
    // «включи в вк мой микс», «микс дня», «my mix», а также «моя волна» /
    // «включи мою волну» (привычка от Алисы/Яндекс Музыки). Нормализуем так же,
    // как ядро (`fastcmd::norm_text`): нижний регистр, ё→е, пунктуация в пробел.
    let normalized = normalize(query);
    if normalized.is_empty() {
        return None;
    }
    let words: Vec<&str> = normalized.split_whitespace().collect();

    if is_my_wave(&words) {
        return Some(String::new());
    }

    // Слово «микс» может стоять не первым (перед ним глагол, «вк», «мой»),
    // поэтому ищем его в списке слов, а не по префиксу всей строки.
    let pos = words
        .iter()
        .position(|w| w.starts_with("микс") || *w == "mix")?;

    // Слова перед «микс» должны быть служебными, иначе это обычный запрос
    // («микс рока» — жанровая подборка, её должен искать обычный поиск).
    let lead_ok = words[..pos].iter().all(|w| {
        matches!(
            *w,
            "включи"
                | "включить"
                | "включение"
                | "включай"
                | "включите"
                | "вруби"
                | "поставь"
                | "запусти"
                | "сыграй"
                | "давай"
                // Предлоги: «включи в вк мой микс», «включи на вк микс».
                | "в"
                | "на"
                | "с"
                | "из"
                | "вк"
                | "vk"
                | "вконтакте"
                | "вконтакт"
                | "мой"
                | "моя"
                | "моё"
                | "мое"
                | "моймикс"
                | "my"
                | "пожалуйста"
        )
    });
    if !lead_ok {
        return None;
    }

    // Хвост после слова «микс». Пустой — обычный «мой микс». Личные эпитеты
    // («микс дня») тоже ведут в персональный микс. Жанровые уточнения
    // («микс рока», «микс джаза») — нет, это поиск.
    let tail = &words[pos + 1..];
    if tail.is_empty() {
        return Some(String::new());
    }
    if tail.iter().all(|w| {
        matches!(
            *w,
            "дня"
                | "день"
                | "утра"
                | "вечера"
                | "ночи"
                | "в"
                | "на"
                | "вк"
                | "vk"
                | "вконтакте"
                | "вконтакт"
                | "пожалуйста"
        )
    }) {
        // «вк»/«вконтакте»/«пожалуйста» — не эпитет; в подсказку не идут.
        let hint: Vec<&str> = tail
            .iter()
            .copied()
            .filter(|w| !matches!(*w, "в" | "на" | "вк" | "vk" | "вконтакте" | "вконтакт" | "пожалуйста"))
            .collect();
        return Some(hint.join(" "));
    }
    None
}

/// Распознаёт «моя волна» / «мою волну» (без лишних уточнений вроде «моя волна кино»
/// и без срабатывания на одиночное «волна» / «новая волна»).
fn is_my_wave(words: &[&str]) -> bool {
    let Some(pos) = words.windows(2).position(|pair| {
        matches!(pair[0], "моя" | "мою" | "моей") && matches!(pair[1], "волна" | "волну" | "волны")
    }) else {
        return false;
    };
    let lead_ok = words[..pos].iter().all(|w| {
        matches!(
            *w,
            "включи"
                | "включить"
                | "включение"
                | "включай"
                | "включите"
                | "вруби"
                | "поставь"
                | "запусти"
                | "сыграй"
                | "давай"
                | "в"
                | "на"
                | "с"
                | "из"
                | "вк"
                | "vk"
                | "вконтакте"
                | "вконтакт"
                | "пожалуйста"
        )
    });
    let tail_ok = words[pos + 2..].iter().all(|w| {
        matches!(*w, "в" | "на" | "вк" | "vk" | "вконтакте" | "вконтакт" | "пожалуйста")
    });
    lead_ok && tail_ok
}

/// Нормализация запроса: как `fastcmd::norm_text` в ядре — нижний регистр,
/// ё→е, пунктуация превращается в пробел, лишние пробелы убираются.
fn normalize(s: &str) -> String {
    let lowered = s.to_lowercase().replace('ё', "е");
    let cleaned: String = lowered
        .chars()
        .map(|c| if c.is_alphanumeric() || c.is_whitespace() { c } else { ' ' })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn radio_bounds_recent_ids_and_never_repeats_seed() {
        let seed = fake_track("1_1");
        let mut radio = TrackRadio::new(&seed).unwrap();
        let mut t = seed.clone();
        for n in 2..=1025 {
            t.audio_id = n;
            assert!(radio.accept(&t));
        }
        assert_eq!(radio.recent.len(), 512);
        assert!(!radio.accept(&seed));
        assert!(!radio.accept(&t));
        t.audio_id = 2;
        assert!(radio.accept(&t));
    }

    #[test]
    fn track_radio_uses_original_vk_ids_and_raw_page_offsets() {
        let mut seed = fake_track("vktrack:-12:8");
        seed.owner_id = -12;
        seed.audio_id = 8;
        let mut radio = TrackRadio::new(&seed).unwrap();
        let row = |id| json!({"owner_id":-12,"id":id,"title":"Song","url":"https://cdn/song.mp3"});
        let (first, offset) = radio.page_with(0, |params| {
            assert!(params.contains(&("target_audio", "-12_8".into())));
            assert!(params.contains(&("offset", "0".into())));
            Ok(json!({"items":[row(8), row(9), row(9), {"id":10}]}))
        }).unwrap();
        assert_eq!(offset, 4);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, "vktrack:-12:9");
        let (second, offset) = radio.page_with(offset, |params| {
            assert!(params.contains(&("target_audio", "-12_8".into())));
            assert!(params.contains(&("offset", "4".into())));
            Ok(json!([row(9),row(11)]))
        }).unwrap();
        assert_eq!(offset, 6);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].id, "vktrack:-12:11");
    }

    #[test]
    fn track_radio_stops_on_repeated_pages_and_propagates_errors() {
        let mut seed = fake_track("1_1");
        let mut radio = TrackRadio::new(&seed).unwrap();
        let mut calls = 0;
        let (tracks, _) = radio.page_with(0, |_| {
            calls += 1;
            Ok(json!([{"owner_id":1,"id":1,"title":"Seed","url":"https://cdn/seed"}]))
        }).unwrap();
        assert!(tracks.is_empty());
        assert_eq!(calls, 3);
        assert!(radio.page_with(0, |_| Err("offline".into())).is_err());
        assert!(radio.page_with(0, |_| Ok(json!({"items":[]}))).unwrap().0.is_empty());
        seed.audio_id = 0;
        assert!(TrackRadio::new(&seed).is_err());
    }

    #[test]
    fn resolves_mix_cards_in_block_order() {
        let env = json!({
            "section": {
                "blocks": [
                    {"data_type": "audio_stream_mixes", "audio_stream_mixes_ids": ["b", "a"]}
                ]
            },
            "audio_stream_mixes": [
                {"id": "a", "title": "Мой микс"},
                {"id": "b", "title": "Микс дня"}
            ]
        });
        let mixes = mixes_from(&env);
        assert_eq!(
            mixes,
            vec![
                Mix { id: "b".into(), title: "Микс дня".into() },
                Mix { id: "a".into(), title: "Мой микс".into() },
            ]
        );
    }

    #[test]
    fn detects_my_mix_titles() {
        assert!(looks_like_my_mix("Мой микс"));
        assert!(looks_like_my_mix("Мой микс 2024"));
        assert!(looks_like_my_mix("Микс дня"));
        assert!(looks_like_my_mix("мой-микс"));
        assert!(!looks_like_my_mix("Микс рока"));
        assert!(!looks_like_my_mix(""));
    }

    #[test]
    fn parses_mix_track_with_hls_stream() {
        let v = json!({
            "id": 42,
            "owner_id": -2000,
            "title": "Трек",
            "artist": "Артист",
            "duration": 200,
            "genre_id": 17,
            "album": {"thumb": {"photo_68": "small.jpg", "photo_600": "big.jpg"}},
            "audio_streams": [
                {"type": "mp3", "url": "https://cdn/a.mp3"},
                {"type": "hls_ts", "url": "https://cdn/a.m3u8"}
            ]
        });
        let t = track_from(&v).expect("трек разобран");
        assert_eq!(t.id, "vktrack:-2000:42");
        assert_eq!(t.url, "https://cdn/a.m3u8");
        assert_eq!(t.cover, "big.jpg");
        assert_eq!(t.duration, 200);
        assert_eq!(t.genre, 17);
        assert_eq!(t.owner_id, -2000);
        assert_eq!(t.audio_id, 42);
    }

    #[test]
    fn parses_mix_track_falls_back_to_mp3() {
        let v = json!({
            "id": 1,
            "owner_id": 2,
            "title": "T",
            "artist": "A",
            "audio_streams": [{"type": "mp3", "url": "https://cdn/a.mp3"}]
        });
        assert_eq!(track_from(&v).unwrap().url, "https://cdn/a.mp3");
    }

    #[test]
    fn skips_tracks_without_stream() {
        let v = json!({"id": 1, "owner_id": 2, "title": "T", "artist": "A", "url": ""});
        assert!(track_from(&v).is_none());
    }

    #[test]
    fn dedups_page_tracks() {
        let resp = json!([
            {"id": 1, "owner_id": 2, "title": "T", "artist": "A", "url": "https://x/1.mp3"},
            {"id": 1, "owner_id": 2, "title": "T", "artist": "A", "url": "https://x/1.mp3"}
        ]);
        assert_eq!(tracks_from(&resp).len(), 1);
    }

    #[test]
    fn recognizes_mix_requests() {
        assert_eq!(mix_hint("включи мой микс"), Some(String::new()));
        assert_eq!(mix_hint("Мой микс"), Some(String::new()));
        assert_eq!(mix_hint("вк микс"), Some(String::new()));
        assert_eq!(mix_hint("микс"), Some(String::new()));
        assert_eq!(mix_hint("включи микс"), Some(String::new()));
        assert_eq!(mix_hint("микс дня"), Some("дня".into()));
        // Жанровые подборки — это обычный поиск, а не персональный микс.
        assert_eq!(mix_hint("микс рока"), None);
        assert_eq!(mix_hint("включи кино"), None);
        assert_eq!(mix_hint(""), None);
    }

    /// Модель переформулирует запрос: регистр, пунктуация, лишние глаголы и
    /// «вк» не должны мешать распознать «микс».
    #[test]
    fn recognizes_mix_with_variations() {
        for q in [
            "Микс",
            "МИКС",
            "микс.",
            "включи в вк мой микс",
            "включи вконтакте микс",
            "поставь микс",
            "запусти мой микс",
            "my mix",
            "включи микс дня",
            "включи мой микс вк",
            "  микс  ",
            "Микс ВКонтакте",
            "включи мой микс вконтакте",
        ] {
            assert!(mix_hint(q).is_some(), "должно распознаться: {q:?}");
        }
        // А это по-прежнему обычный поиск.
        for q in [
            "микс рока",
            "микс джаза",
            "микс хип-хоп",
            "включи кино",
            "король и шут",
            "волна",
            "новая волна",
            "моя волна кино",
            "волна рока",
            "на волне",
        ] {
            assert!(mix_hint(q).is_none(), "не должно распознаваться: {q:?}");
        }
    }

    #[test]
    fn mix_hint_intercepts_my_wave_queries() {
        for q in [
            "моя волна",
            "Мою волну!",
            "включи мою волну",
            "поставь мою волну в вк",
            "включи в вк мою волну",
            "запусти мою волну пожалуйста",
            "моя волна vk",
        ] {
            assert_eq!(mix_hint(q).as_deref(), Some(""), "должно вести в микс: {q:?}");
        }
    }

    /// Добор порции: VK отдаёт по 3 трека, а нужно 20 — значит несколько
    /// запросов подряд, и следующий `append` возвращается корректно.
    ///
    /// Проверяем саму `fill_from` (её использует `fetch_filled`), подменив
    /// сетевой запрос: так тест бьёт по реальной логике, а не по эмуляции.
    #[test]
    fn fill_from_accumulates_small_pages() {
        let calls = std::cell::RefCell::new(Vec::new());
        // VK игнорирует count и всегда отдаёт 3 трека.
        let (tracks, next) = fill_from(0, MIX_QUEUE_TARGET, |append, _ask| {
            calls.borrow_mut().push(append);
            Ok((0..3).map(|i| fake_track(&format!("t{append}_{i}"))).collect())
        })
        .unwrap();
        // Попыток не больше MIX_FILL_ATTEMPTS, каждая — следующая порция.
        assert_eq!(calls.borrow().len(), MIX_FILL_ATTEMPTS as usize);
        assert_eq!(*calls.borrow(), (0..MIX_FILL_ATTEMPTS).collect::<Vec<_>>());
        assert_eq!(tracks.len(), 3 * MIX_FILL_ATTEMPTS as usize);
        // Следующая порция — сразу после последней забранной.
        assert_eq!(next, MIX_FILL_ATTEMPTS);
    }

    /// Пустая порция означает конец потока: добор останавливается и не
    /// увеличивает `append` (чтобы не пропустить треки).
    #[test]
    fn fill_from_stops_on_empty_page() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (tracks, next) = fill_from(3, 20, |append, _ask| {
            calls.borrow_mut().push(append);
            Ok(Vec::new())
        })
        .unwrap();
        assert!(tracks.is_empty());
        assert_eq!(calls.borrow().len(), 1);
        assert_eq!(next, 3);
    }

    /// Порция без новых треков (только дубликаты) прекращает добор.
    #[test]
    fn fill_from_stops_on_duplicates() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (tracks, _next) = fill_from(0, 20, |append, _ask| {
            calls.borrow_mut().push(append);
            // Каждая порция — одни и те же треки.
            Ok(vec![fake_track("same1"), fake_track("same2")])
        })
        .unwrap();
        assert_eq!(tracks.len(), 2, "дубликаты не должны накапливаться");
        assert_eq!(calls.borrow().len(), 2, "вторая порция дубликатов — стоп");
    }

    /// Ошибка 10 от VK — штатный конец порций микса, а не сбой: накопленное
    /// сохраняется, добор завершается без ошибки.
    #[test]
    fn internal_error_is_treated_as_end_of_pages() {
        let calls = std::cell::RefCell::new(Vec::new());
        let (tracks, next) = fill_from(0, 20, |append, _ask| {
            calls.borrow_mut().push(append);
            match append {
                // VK отдаёт 3 трека на порциях 0 и 1...
                0 | 1 => Ok((0..3).map(|i| fake_track(&format!("t{append}_{i}"))).collect()),
                // ...а дальше — ошибка 10.
                _ => Err(VkError("VK ошибка 10: internal error".into())),
            }
        })
        .unwrap();
        assert_eq!(tracks.len(), 6, "накопленное не должно теряться");
        assert_eq!(next, 2, "следующая порция — после успешных");
    }

    /// Ошибка, отличная от 10, остаётся ошибкой (её не глотаем).
    #[test]
    fn real_error_propagates() {
        let r = fill_from(0, 20, |_append, _ask| {
            Err(VkError("VK ошибка 5: авторизация не удалась".into()))
        });
        assert!(r.is_err(), "ошибка авторизации должна пробрасываться");
    }

    #[test]
    fn preview_tops_up_three_track_pages_to_configured_twenty() {
        let pages = std::cell::RefCell::new(Vec::new());
        let tracks = fill_preview(
            (0..3).map(|i| fake_track(&format!("t{i}"))).collect(),
            20,
            |page, _| {
                pages.borrow_mut().push(page);
                match page {
                    1 => Ok((3..6).map(|i| fake_track(&format!("t{i}"))).collect()),
                    2 => Err(VkError("VK ошибка 10: internal error".into())),
                    _ => panic!("повторный запрос первой порции"),
                }
            },
            |count| {
                assert!(count >= 20);
                Ok((0..count).map(|i| fake_track(&format!("t{i}"))).collect())
            },
        ).unwrap();
        assert_eq!(*pages.borrow(), [1, 2]);
        assert_eq!(tracks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                   (0..20).map(|i| format!("t{i}")).collect::<Vec<_>>());
    }

    #[test]
    fn preview_caps_to_requested_limit_without_extra_requests() {
        let tracks = fill_preview(
            vec![fake_track("a"), fake_track("b"), fake_track("c")], 1,
            |_, _| panic!("лимит уже достигнут"),
            |_| panic!("добор не нужен"),
        ).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "a");
    }

    #[test]
    fn preview_keeps_available_tracks_if_later_requests_fail() {
        let tracks = fill_preview(
            vec![fake_track("a")], 20,
            |_, _| Err(VkError("timeout".into())),
            |_| Err(VkError("timeout".into())),
        ).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "a");
    }

    fn fake_track(id: &str) -> Track {
        Track {
            id: id.to_string(),
            title: id.to_string(),
            artist: "A".into(),
            album: String::new(),
            url: format!("https://cdn/{id}.m3u8"),
            duration: 10,
            cover: String::new(),
            ring_cover: String::new(),
            owner_id: 1,
            audio_id: 1,
            genre: 0,
            liked: false,
        }
    }
}
