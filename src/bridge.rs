//! Обратные вызовы в ядро YaJarvis 0.11.3+ (API 2, право `music.pcm`):
//! маршрутизация 48 кГц стерео PCM через мультирум / стереопару / Room EQ / Bluetooth
//! и отправка событий `music.state` / `music.play`.

use jarvis_plugin_sdk::process::HostLink;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

const RPC_TIMEOUT: Duration = Duration::from_secs(2);
const RPC_WAIT_TIMEOUT: Duration = Duration::from_millis(2500);
const PROBE_INTERVAL: Duration = Duration::from_millis(350);

type RpcFn = Arc<dyn Fn(&str, Value) -> Result<Value, String> + Send + Sync>;
type EventFn = Arc<dyn Fn(&str, Value) + Send + Sync>;

/// Связь с ядром для фоновых потоков плеера (без `block_on` на `current_thread` runtime).
#[derive(Clone)]
pub struct HostBridge {
    rpc: RpcFn,
    events: EventFn,
}

impl HostBridge {
    pub fn from_sdk(host: HostLink, handle: tokio::runtime::Handle) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
        let event_host = host.clone();
        handle.spawn(async move {
            let mut last_state: Option<Value> = None;
            let mut last_playing = false;
            let mut disabled = false;
            while let Some((method, payload)) = rx.recv().await {
                if disabled {
                    continue;
                }
                if method == "music.state" {
                    if last_state.as_ref() == Some(&payload) {
                        continue;
                    }
                    let playing = payload["playing"] == true;
                    if playing && !last_playing {
                        if let Err(e) = event_host.call("music.play", Value::Null, RPC_TIMEOUT).await
                            && is_unavailable(&e)
                        {
                            disabled = true;
                            continue;
                        }
                    }
                    last_playing = playing;
                    last_state = Some(payload.clone());
                }
                if let Err(e) = event_host.call(&method, payload, RPC_TIMEOUT).await
                    && is_unavailable(&e)
                {
                    disabled = true;
                }
            }
        });

        let rpc_host = host;
        let rpc_handle = handle;
        let rpc: RpcFn = Arc::new(move |method, params| {
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            let host = rpc_host.clone();
            let method = method.to_owned();
            rpc_handle.spawn(async move {
                let res = host.call(&method, params, RPC_TIMEOUT).await;
                let _ = reply_tx.send(res);
            });
            reply_rx
                .recv_timeout(RPC_WAIT_TIMEOUT)
                .map_err(|_| "Ядро не ответило на обратный вызов вовремя".to_string())?
        });

        let events: EventFn = Arc::new(move |method, payload| {
            let _ = tx.send((method.to_owned(), payload));
        });

        Self { rpc, events }
    }

    #[cfg(test)]
    pub(crate) fn from_handlers(
        rpc: impl Fn(&str, Value) -> Result<Value, String> + Send + Sync + 'static,
        events: impl Fn(&str, Value) + Send + Sync + 'static,
    ) -> Self {
        Self {
            rpc: Arc::new(rpc),
            events: Arc::new(events),
        }
    }

    pub(crate) fn call_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        (self.rpc)(method, params)
    }

    pub(crate) fn emit_state(&self, state: Value) {
        (self.events)("music.state", state);
    }
}

fn is_unavailable(err: &str) -> bool {
    let low = err.to_lowercase();
    low.contains("недоступен")
        || low.contains("не инициализирован")
        || low.contains("unsupported")
        || low.contains("завершился")
}

/// Маршрутизатор PCM 48 кГц стерео через `music.pcm` ядра YaJarvis.
///
/// В одиночном режиме без Room EQ и мультирума опрашивает ядро раз в 350 мс,
/// чтобы подхватить включение эквалайзера, стереопары или Bluetooth на лету.
/// Если ядро старое (< 0.11.3) и отклоняет `music.pcm`, отключает зондирование
/// на время текущего трека и продолжает локальный вывод. При временном сбое
/// вывода (пересборка группы, сетевой обрыв, таймаут RPC) переключается на
/// локальный вывод и пробует вернуться в `music.pcm` через 350 мс со свежим `first: true`.
pub(crate) struct RoomOutput<'a> {
    bridge: Option<&'a HostBridge>,
    active: bool,
    paced: bool,
    probe: Option<Instant>,
    first: bool,
    device: Option<String>,
    transient_logged: bool,
}

impl<'a> RoomOutput<'a> {
    pub(crate) fn new(bridge: Option<&'a HostBridge>) -> Self {
        Self {
            probe: bridge.map(|_| Instant::now()),
            bridge,
            active: false,
            paced: true,
            first: true,
            device: None,
            transient_logged: false,
        }
    }

    pub(crate) fn active(&self) -> bool {
        self.active
    }

    pub(crate) fn paced(&self) -> bool {
        self.paced
    }

    pub(crate) fn device(&self) -> Option<&str> {
        self.device.as_deref()
    }

    /// Сбросить кешированное устройство после ошибки вывода (например, обрыва
    /// Bluetooth A2DP), чтобы не переоткрывать недоступное устройство до следующего зонда.
    pub(crate) fn clear_device(&mut self) {
        self.device = None;
        if self.probe.is_some() {
            self.probe = Some(Instant::now() + PROBE_INTERVAL);
        }
    }

    /// Пропустить блок 48 кГц stereo S16_LE через ядро.
    ///
    /// - `None`: ядро не обрабатывает поток (или недоступно) — выводить исходный `pcm` локально.
    /// - `Some(bytes)`: выводить возвращённый ядром `bytes` (может быть пустым во время буферизации пары).
    pub(crate) fn route(&mut self, pcm: &[u8]) -> Option<Vec<u8>> {
        self.route_at(pcm, Instant::now())
    }

    fn route_at(&mut self, pcm: &[u8], now: Instant) -> Option<Vec<u8>> {
        let bridge = self.bridge?;
        if !self.active && (pcm.is_empty() || self.probe.is_none_or(|t| t > now)) {
            return None;
        }
        let params = json!({
            "first": self.first,
            "pcm": b64_encode(pcm),
        });
        self.first = false;
        let reply = match bridge.call_rpc("music.pcm", params) {
            Ok(reply) => {
                self.transient_logged = false;
                reply
            }
            Err(err) => {
                self.active = false;
                self.paced = true;
                self.device = None;
                if is_unavailable(&err) {
                    self.probe = None;
                } else {
                    if !self.transient_logged {
                        eprintln!(
                            "vkpymusic: music.pcm временно недоступен ({err}), повторю через {} мс",
                            PROBE_INTERVAL.as_millis()
                        );
                        self.transient_logged = true;
                    }
                    // Сбрасываем first=true, чтобы при восстановлении ядро пересоздало
                    // PluginOutput вместо сломанного канала мультирума/EQ.
                    self.first = true;
                    self.probe = Some(now + PROBE_INTERVAL);
                }
                return None;
            }
        };
        self.device = reply["device"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.active = reply["active"].as_bool().unwrap_or(false);
        self.paced = reply["paced"].as_bool().unwrap_or(true);
        if !self.active {
            self.probe = Some(now + PROBE_INTERVAL);
        }
        let local = b64_decode(reply["pcm"].as_str()?).ok()?;
        (local.len() % 4 == 0).then_some(local)
    }
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn b64_encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64_TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub(crate) fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err("некорректная длина base64".into());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (idx, chunk) in bytes.chunks_exact(4).enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err("некорректное выравнивание base64".into());
            }
            out.push((a << 2) | (b >> 4));
        } else if chunk[3] == b'=' {
            if !is_last {
                return Err("некорректное выравнивание base64".into());
            }
            let c = b64_val(chunk[2])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
        } else {
            let c = b64_val(chunk[2])?;
            let d = b64_val(chunk[3])?;
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

#[inline]
fn b64_val(byte: u8) -> Result<u8, String> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err("некорректный символ base64".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn base64_roundtrip_matches_rfc4648_and_rejects_invalid() {
        for (raw, expected) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(b64_encode(raw), expected);
            assert_eq!(b64_decode(expected).unwrap(), raw);
        }
        let pcm: Vec<u8> = (0..8192).map(|i| (i * 31 % 256) as u8).collect();
        assert_eq!(b64_decode(&b64_encode(&pcm)).unwrap(), pcm);
        assert!(b64_decode("abc").is_err());
        assert!(b64_decode("ab=c").is_err());
        assert!(b64_decode("ab!d").is_err());
    }

    #[test]
    fn room_output_probes_switches_bluetooth_and_drains_multiroom_tail() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let bridge = HostBridge::from_handlers(
            move |method, req| {
                assert_eq!(method, "music.pcm");
                let idx = seen.fetch_add(1, Ordering::SeqCst);
                assert_eq!(req["first"], idx == 0);
                let block = b64_decode(req["pcm"].as_str().unwrap()).unwrap();
                Ok(match idx {
                    0 => json!({"active": false, "device": "bluealsa:DEV=11:22"}),
                    1 => {
                        assert_eq!(block, [12, 0, 20, 0]);
                        json!({"active": true, "paced": true, "pcm": ""})
                    }
                    2 => {
                        assert!(block.is_empty());
                        json!({"active": false, "paced": true, "pcm": b64_encode(&[12, 0, 12, 0])})
                    }
                    _ => panic!("unexpected call {idx}"),
                })
            },
            |_, _| {},
        );
        let mut out = RoomOutput::new(Some(&bridge));
        let t0 = Instant::now();
        let frame = [12u8, 0, 20, 0];

        // Первый зонд: solo + Bluetooth device, локально играем исходный кадр.
        assert_eq!(out.route_at(&frame, t0), None);
        assert!(!out.active());
        assert_eq!(out.device(), Some("bluealsa:DEV=11:22"));

        // До истечения 350 мс повторно ядро не дёргаем.
        assert_eq!(out.route_at(&frame, t0 + Duration::from_millis(100)), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // После 350 мс подхватываем включившийся мультирум (и сброс BT-device).
        assert_eq!(out.route_at(&frame, t0 + PROBE_INTERVAL), Some(vec![]));
        assert!(out.active());
        assert_eq!(out.device(), None);

        // На EOF дожимаем хвост из очереди мультирума.
        assert_eq!(out.route_at(&[], t0 + PROBE_INTERVAL), Some(vec![12, 0, 12, 0]));
        assert!(!out.active());
        assert_eq!(out.route_at(&[], t0 + PROBE_INTERVAL), None);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn room_output_falls_back_gracefully_when_core_rejects_music_pcm() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let bridge = HostBridge::from_handlers(
            move |_, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                Err("Метод «music.pcm» недоступен плагину".into())
            },
            |_, _| {},
        );
        let mut out = RoomOutput::new(Some(&bridge));
        let t0 = Instant::now();
        assert_eq!(out.route_at(&[1, 2, 3, 4], t0), None);
        assert!(!out.active());
        assert_eq!(out.device(), None);
        // После отказа старого ядра больше не зондируем на этом треке.
        assert_eq!(out.route_at(&[1, 2, 3, 4], t0 + Duration::from_secs(5)), None);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn room_output_recovers_after_transient_music_pcm_error_with_fresh_first_flag() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let bridge = HostBridge::from_handlers(
            move |method, req| {
                assert_eq!(method, "music.pcm");
                let idx = seen.fetch_add(1, Ordering::SeqCst);
                match idx {
                    0 => {
                        assert_eq!(req["first"], true);
                        Ok(json!({"active": true, "paced": true, "pcm": b64_encode(&[1, 2, 3, 4])}))
                    }
                    1 => {
                        assert_eq!(req["first"], false);
                        Err("broken pipe".into())
                    }
                    2 => {
                        assert_eq!(req["first"], true);
                        Ok(json!({"active": true, "paced": true, "pcm": b64_encode(&[5, 6, 7, 8])}))
                    }
                    _ => panic!("unexpected call {idx}"),
                }
            },
            |_, _| {},
        );
        let mut out = RoomOutput::new(Some(&bridge));
        let t0 = Instant::now();
        let frame = [1u8, 2, 3, 4];

        assert_eq!(out.route_at(&frame, t0), Some(vec![1, 2, 3, 4]));
        assert!(out.active());

        // Временный сбой мультирума возвращает локальный fallback, не отключая повторную попытку.
        assert_eq!(out.route_at(&frame, t0 + Duration::from_millis(40)), None);
        assert!(!out.active());

        // До истечения PROBE_INTERVAL не перегружаем ядро.
        assert_eq!(out.route_at(&frame, t0 + Duration::from_millis(200)), None);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Через PROBE_INTERVAL пробуем снова с first=true и возвращаемся в активный режим.
        assert_eq!(out.route_at(&frame, t0 + Duration::from_millis(40) + PROBE_INTERVAL), Some(vec![5, 6, 7, 8]));
        assert!(out.active());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
