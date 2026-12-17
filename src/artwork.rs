//! Запасная обложка для кольца: один фоновый загрузчик и одна миниатюра в памяти.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::codecs::jpeg::JpegEncoder;
use std::{
    io::{Cursor, Read},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use ureq::{
    config::Config,
    http::Uri,
    tls::TlsConfig,
    unversioned::{
        resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver},
        transport::{DefaultConnector, NextTimeout},
    },
};

const MAX_DOWNLOAD: usize = 2 * 1024 * 1024;
const MAX_EDGE: u32 = 1600;
const THUMB_EDGE: u32 = 256;
const MAX_URL: usize = 8192;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ArtworkKey {
    id: String,
    url: String,
}

impl ArtworkKey {
    pub(crate) fn for_track(id: &str, cover: &str, ring_cover: &str) -> Option<Self> {
        if !ring_cover.is_empty() || checked_uri(cover).is_none() {
            return None;
        }
        Some(Self {
            id: id.into(),
            url: cover.into(),
        })
    }
}

#[derive(Default)]
struct State {
    serial: u64,
    key: Option<ArtworkKey>,
    pending: bool,
    running: bool,
    thumbnail: Option<String>,
}

#[derive(Default)]
pub(crate) struct RingArtwork(Arc<Mutex<State>>);

impl RingArtwork {
    pub(crate) fn select(&self, key: Option<ArtworkKey>) {
        self.select_with(key, load_thumbnail);
    }

    fn select_with(
        &self,
        key: Option<ArtworkKey>,
        load: impl Fn(&str) -> Option<String> + Send + 'static,
    ) {
        let mut state = self.0.lock().unwrap();
        if state.key == key {
            return;
        }
        state.serial = state.serial.wrapping_add(1);
        state.key = key;
        state.thumbnail = None;
        state.pending = state.key.is_some();
        if state.running || !state.pending {
            return;
        }

        // При быстрых переключениях в работе остаётся не более одной загрузки,
        // после неё берём только самый свежий трек. Файлов на диске нет.
        state.running = true;
        let shared = self.0.clone();
        if std::thread::Builder::new()
            .name("vk-ring-art".into())
            .spawn(move || {
                loop {
                    let (serial, url) = {
                        let mut state = shared.lock().unwrap();
                        if !state.pending {
                            state.running = false;
                            break;
                        }
                        state.pending = false;
                        (state.serial, state.key.as_ref().unwrap().url.clone())
                    };
                    let thumbnail = load(&url);
                    let mut state = shared.lock().unwrap();
                    // Даже A → B → A: результат первой загрузки A уже устарел.
                    if state.serial == serial {
                        state.thumbnail = thumbnail;
                    }
                }
            })
            .is_err()
        {
            state.running = false;
            state.pending = false;
        }
    }

    pub(crate) fn current(&self, id: &str, cover: &str) -> Option<String> {
        let state = self.0.lock().unwrap();
        let key = state.key.as_ref()?;
        if key.id != id || key.url != cover {
            return None;
        }
        state.thumbnail.clone()
    }
}

fn approved_cdn(uri: &Uri) -> bool {
    let Some(authority) = uri.authority() else {
        return false;
    };
    let host = authority.host().to_ascii_lowercase();
    uri.scheme_str() == Some("https")
        && authority.port().is_none()
        && !authority.as_str().contains('@')
        && ["userapi.com", "vkuserphoto.ru", "vk-cdn.net"]
            .iter()
            .any(|suffix| {
                host.strip_suffix(suffix)
                    .is_some_and(|label| label.ends_with('.'))
            })
}

fn checked_uri(raw: &str) -> Option<Uri> {
    if raw.len() > MAX_URL {
        return None;
    }
    let uri: Uri = raw.parse().ok()?;
    approved_cdn(&uri).then_some(uri)
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (18..=19).contains(&b))
                && !(a == 192 && b == 0)
                && !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (0x2000..0x4000).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && (b < 0x200 || b == 0xdb8))
                && a != 0x3fff
        }
    }
}

#[derive(Debug)]
struct PublicCdnResolver;

impl Resolver for PublicCdnResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        if !approved_cdn(uri) {
            return Err(ureq::Error::HostNotFound);
        }
        let addresses = DefaultResolver::default().resolve(uri, config, timeout)?;
        let mut public = self.empty();
        for addr in addresses.iter().filter(|addr| public_ip(addr.ip())) {
            public.push(*addr);
        }
        if public.is_empty() {
            Err(ureq::Error::HostNotFound)
        } else {
            Ok(public)
        }
    }
}

fn load_thumbnail(url: &str) -> Option<String> {
    let uri = checked_uri(url)?;
    let config = Config::builder()
        .https_only(true)
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(8)))
        .tls_config(
            TlsConfig::builder()
                .unversioned_rustls_crypto_provider(Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .build(),
        )
        .build();
    let agent = ureq::Agent::with_parts(config, DefaultConnector::default(), PublicCdnResolver);
    let mut res = agent
        .get(uri)
        .header("Accept", "image/jpeg,image/png,image/webp")
        .call()
        .ok()?;
    if !res.status().is_success()
        || res
            .body()
            .content_length()
            .is_some_and(|n| n > MAX_DOWNLOAD as u64)
    {
        return None;
    }
    let mut data = Vec::new();
    res.body_mut()
        .as_reader()
        .take(MAX_DOWNLOAD as u64 + 1)
        .read_to_end(&mut data)
        .ok()?;
    encode_thumbnail(&data)
}

fn encode_thumbnail(bytes: &[u8]) -> Option<String> {
    if bytes.len() > MAX_DOWNLOAD {
        return None;
    }
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_EDGE);
    limits.max_image_height = Some(MAX_EDGE);
    limits.max_alloc = Some(12 * 1024 * 1024);
    reader.limits(limits);
    let image = reader
        .decode()
        .ok()?
        .thumbnail(THUMB_EDGE, THUMB_EDGE)
        .to_rgb8();
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 82)
        .encode_image(&image)
        .ok()?;
    Some(format!("data:image/jpeg;base64,{}", STANDARD.encode(jpeg)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn key(id: &str) -> ArtworkKey {
        ArtworkKey::for_track(id, &format!("https://sun9-39.vkuserphoto.ru/{id}.jpg"), "").unwrap()
    }

    #[test]
    fn only_approved_public_https_cdn_is_used() {
        for url in [
            "http://sun9-39.vkuserphoto.ru/c.jpg",
            "https://sun9-39.vkuserphoto.ru:443/c.jpg",
            "https://user@sun9-39.vkuserphoto.ru/c.jpg",
            "https://sun9-39.vkuserphoto.ru.example.org/c.jpg",
            "https://notvkuserphoto.ru/c.jpg",
            "https://127.0.0.1/c.jpg",
            "https://[::1]/c.jpg",
        ] {
            assert!(checked_uri(url).is_none(), "{url}");
        }
        assert!(checked_uri(&key("a").url).is_some());
        assert!(ArtworkKey::for_track("a", &key("a").url, "existing thumbnail").is_none());
        for ip in [
            "127.0.0.1",
            "169.254.169.254",
            "192.168.1.1",
            "100.64.1.1",
            "fc00::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn encodes_a_bounded_thumbnail_and_rejects_oversized_images() {
        let make = |size| {
            let original = image::RgbImage::from_pixel(size, size, image::Rgb([153, 74, 35]));
            let mut jpeg = Vec::new();
            JpegEncoder::new(&mut jpeg).encode_image(&original).unwrap();
            jpeg
        };
        let uri = encode_thumbnail(&make(1200)).unwrap();
        let jpeg = STANDARD
            .decode(uri.strip_prefix("data:image/jpeg;base64,").unwrap())
            .unwrap();
        assert_eq!(
            (
                image::load_from_memory(&jpeg).unwrap().width(),
                image::load_from_memory(&jpeg).unwrap().height()
            ),
            (256, 256)
        );
        assert!(encode_thumbnail(&make(MAX_EDGE + 1)).is_none());
        assert!(encode_thumbnail(b"<html>not an image</html>").is_none());
    }

    #[test]
    fn switching_discards_old_result_and_stop_releases_thumbnail() {
        let artwork = RingArtwork::default();
        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let first = key("first");
        let skipped = key("skipped");
        let second = key("second");
        artwork.select_with(Some(first.clone()), move |url| {
            started_tx.send(url.to_owned()).unwrap();
            finish_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Some(url.to_owned())
        });
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            first.url
        );
        artwork.select_with(Some(skipped), |_| panic!("concurrent worker"));
        artwork.select_with(Some(second.clone()), |_| panic!("concurrent worker"));
        finish_tx.send(()).unwrap();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            second.url
        );
        assert!(artwork.current(&first.id, &first.url).is_none());
        assert!(artwork.current(&second.id, &second.url).is_none());
        finish_tx.send(()).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(3);
        while artwork.current(&second.id, &second.url).is_none() {
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(Duration::from_millis(1));
        }
        artwork.select(None);
        assert!(artwork.0.lock().unwrap().thumbnail.is_none());
    }

    #[test]
    #[ignore = "optional network smoke test with public artwork URL"]
    fn public_cdn_smoke() {
        let input = std::env::var("VK_ART_SMOKE_URL").unwrap();
        assert!(load_thumbnail(&input).is_some());
    }

    #[test]
    #[ignore = "optional smoke test with an actual image file"]
    fn real_jpeg_smoke() {
        let input = std::fs::read(std::env::var_os("VK_ART_SMOKE_FILE").unwrap()).unwrap();
        let uri = encode_thumbnail(&input).unwrap();
        assert!(uri.len() < 150_000);
    }
}
