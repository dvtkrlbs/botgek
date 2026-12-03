//! Bot içi (native) link dönüştürme motoru: botun tek dönüştürme yolu.
//!
//! Gönderi verisi doğrudan kaynaktan (X syndication/fxtwitter, Reddit JSON, Bluesky XRPC,
//! TikTok sayfası, Spotify, Pixiv, YouTube, Facebook ...) çekilir; başlık, metin, metrikler,
//! alıntı ve medya Components V2 kartı olarak gönderilir.

pub mod amazon;
pub mod bluesky;
pub mod cache;
mod coordination;
pub mod facebook;
pub mod hepsiburada;
pub mod instagram;
pub mod letterboxd;
pub mod media;
pub mod miniflux;
pub mod opengraph;
pub mod pager;
pub mod pixiv;
mod preview;
pub mod raw;
pub mod reddit;
mod reddit_gql;
pub mod reddit_video;
pub mod render;
mod safe_http;
pub mod shop;
pub mod spotify;
pub mod spotify_video;
pub mod tiktok;
pub mod translate;
mod transport;
pub mod trendyol;
pub mod tumblr;
pub mod twitch;
pub mod twitter;
pub mod v2;
pub mod xbox;
pub mod youtube;
pub mod zipline;

use std::collections::HashMap;
use std::time::Duration;

use serenity::all::{
    Channel, ChannelId, ChannelType, Context, Embed, Message, MessageId, UserId, WebhookId,
};
use std::sync::LazyLock;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use super::parser::{ParsedPost, Platform};
use crate::config::Config;
use crate::settings::{EmojiSettings, EngineSettings};
use crate::utils::mentions::build_selective_allowed_mentions;

/// Dış servis istekleri için zaman aşımı (ışık hızı: askıda kalan istek kartı bekletmez).
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
/// Kartın **kullanıcıya görünmesi** için hedeflenen üst sınır: dönüşüm başlangıcından
/// (veri çekimi + medya + gönderim) itibaren. Tek bir isteğin ağ gecikmesi bu bütçenin
/// dışında kalabilir; amaç, veri çekimini kaynağın en yavaş yanıtına **bağlı bırakmamaktır**.
pub const LATENCY_TARGET: Duration = Duration::from_millis(1_000);
/// Hiçbir kaynak ilk veriyi vermezse, kart büsbütün düşmesin diye beklenecek üst sınır.
///
/// Bu sınıra ancak **tüm** kaynaklar yavaş/hatalıysa gelinir (X'te yedek syndication da gecikmiş).
/// Tek istek zaten [`REQUEST_TIMEOUT`] ile sınırlıdır; bu bütçe, seri kalan zincirlerin
/// 6 saniyeye kadar uzamasını engeller. Süre dolarsa orijinal mesaj korunur.
pub const FETCH_FIRST_DATA_BUDGET: Duration = Duration::from_millis(3_000);
/// Taklit webhook'u için tanınan **en fazla** ek süre.
///
/// Gerçek bekleme [`webhook_wait`] ile kalan bütçeye göre kısaltılır: veri fazı bütçeyi
/// yediyse webhook hiç beklenmez (kart bot adına gider), veri hızlı bittiyse en fazla bu kadar.
const WEBHOOK_WARMUP_WAIT: Duration = Duration::from_millis(200);
/// Discord POST'u için bütçede ayrılan pay (sıcak HTTP/2 bağlantısında ~200-250 ms).
const SEND_RESERVE: Duration = Duration::from_millis(250);

/// Taklit webhook'u hazır değilse, **kalan bütçe kadar** beklenir.
///
/// Warmup veri çekimiyle paralel başladığı için normalde gönderim anında hazırdır; bu süre
/// yalnızca yavaş bir kanalda kartın 1 saniyelik hedefi aşmaması için bir üst sınırdır.
fn webhook_wait(prepare: Duration) -> Duration {
    LATENCY_TARGET
        .saturating_sub(prepare)
        .saturating_sub(SEND_RESERVE)
        .min(WEBHOOK_WARMUP_WAIT)
}

/// Video/görsel indirme için daha uzun zaman aşımı (tek isteğin üst sınırı).
///
/// **Etkin** sınır bu değil [`render::VIDEO_BUDGET`] gibi süre bütçeleridir: kart, medya
/// indirmesini beklemez; bütçe dolan indirme iptal edilir ve medya uzak bağlantıya düşer.
pub const MEDIA_TIMEOUT: Duration = Duration::from_secs(12);
/// Tek bir JSON/metin yanıtı için okunacak maksimum gövde boyutu (2 MB).
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Tanımlayıcı User-Agent: fxtwitter gibi servisler uygulamanın kendini tanıtmasını ister.
/// Sürüm bilgisi derleme zamanında gömülür (bkz. [`crate::version`]).
pub const USER_AGENT: &str = crate::version::USER_AGENT;
/// Discord REST API için resmi standartta User-Agent (Discord Developer Docs: `DiscordBot ($url, $versionNumber)`).
pub const DISCORD_USER_AGENT: &str = crate::version::DISCORD_USER_AGENT;

/// Platform anahtarı (`twitter`, `reddit` ...) — ayarlarda ve loglarda kullanılır.
pub fn platform_key(platform: Platform) -> &'static str {
    match platform {
        Platform::Twitter => "twitter",
        Platform::TikTok => "tiktok",
        Platform::Instagram => "instagram",
        Platform::Reddit => "reddit",
        Platform::Bluesky => "bluesky",
        Platform::Spotify => "spotify",
        Platform::Twitch => "twitch",
        Platform::Xbox => "xbox",
        Platform::Pixiv => "pixiv",
        Platform::Tumblr => "tumblr",
        Platform::Facebook => "facebook",
        Platform::YouTube => "youtube",
        Platform::Letterboxd => "letterboxd",
        Platform::Miniflux => "miniflux",
        Platform::Amazon => "amazon",
        Platform::Trendyol => "trendyol",
        Platform::Hepsiburada => "hepsiburada",
    }
}

mod model;
pub use model::{
    Author, BuiltinPost, CustomCard, LinkPreview, Media, MediaKind, Stats, Translation,
};

// =====================================================================================
// HTTP YARDIMCILARI
// =====================================================================================

/// JSON yanıtını doğrudan `T`'ye çözümler. Gövde boyutu `MAX_BODY_BYTES` ile sınırlıdır.
pub async fn get_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
) -> Result<T, String> {
    let body = get_text(client, url).await?;
    serde_json::from_str(&body).map_err(|e| format!("JSON çözümlenemedi ({url}): {e}"))
}

/// Botu engelleyen mağaza sayfalarını (Amazon, Trendyol, Hepsiburada) Markdown'a çeviren vekil.
const DATACAT: &str = "https://datacat.2g8nbyrb.workers.dev/";
/// Datacat sayfayı tarayıcıda çizerse ölçülen 6,5–10,6 sn sürer, [`REQUEST_TIMEOUT`]'u aşar.
const DATACAT_TIMEOUT: Duration = Duration::from_secs(20);

/// Sayfayı datacat vekilinden Markdown olarak çekip `read` ile okur: `GET {DATACAT}{url}`.
/// Önce `x-render: off` ister (sunucuda çizilen mağaza sayfası tarayıcısız ~0,5–2 sn gelir);
/// sayfa öyle okunamazsa tarayıcıda çizilmiş haliyle bir kez daha dener.
pub(super) async fn read_markdown<T>(
    client: &reqwest::Client,
    url: &str,
    read: impl Fn(&str) -> Result<T, String>,
) -> Result<T, String> {
    let proxied = format!("{DATACAT}{url}");
    let fast = get_text_with_timeout(client, &proxied, DATACAT_TIMEOUT, &[("x-render", "off")]);
    if let Ok(read) = fast.await.and_then(|markdown| read(&markdown)) {
        return Ok(read);
    }
    read(&get_text_with_timeout(client, &proxied, DATACAT_TIMEOUT, &[]).await?)
}

/// Metin yanıtını çeker. `Content-Length` veya akış `MAX_BODY_BYTES`'ı aşarsa hata verir.
pub async fn get_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    get_text_with_timeout(client, url, REQUEST_TIMEOUT, &[]).await
}

async fn get_text_with_timeout(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
    headers: &[(&str, &str)],
) -> Result<String, String> {
    use crate::telemetry::{HttpHost, InFlight};
    let host = HttpHost::classify(url);
    let request = InFlight::start(host);
    let mut builder = client
        .get(url)
        .header("user-agent", USER_AGENT)
        .header("accept", "application/json, text/html;q=0.8, */*;q=0.5")
        .timeout(timeout);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let response = match builder.send().await {
        Ok(response) => response,
        Err(error) => {
            request.error();
            return Err(format!("İstek başarısız ({url}): {error}"));
        }
    };

    if !response.status().is_success() {
        request.error();
        warn!(
            host = host.name(),
            status = response.status().as_u16(),
            "Upstream HTTP error"
        );
        return Err(format!(
            "Beklenmeyen durum kodu ({url}): {}",
            response.status()
        ));
    }
    let body = match read_limited_text(response, url).await {
        Ok(body) => body,
        Err(err) => {
            request.error();
            return Err(err);
        }
    };
    request.success(body.len());
    Ok(body)
}

/// Yanıt gövdesini [`MAX_BODY_BYTES`] sınırıyla okuyup UTF-8 metne çevirir.
pub(super) async fn read_limited_text(
    mut response: reqwest::Response,
    url: &str,
) -> Result<String, String> {
    if let Some(len) = response.content_length()
        && len > MAX_BODY_BYTES as u64
    {
        return Err(format!("Yanıt çok büyük ({url}): {len} bayt"));
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Yanıt gövdesi okunamadı ({url}): {e}"))?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(format!("Yanıt gövdesi sınırı aşıldı ({url})"));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| format!("Yanıt UTF-8 değil ({url})"))
}

// =====================================================================================
// VERİ ÇEKME
// =====================================================================================

fn post_cache_key(parsed: &ParsedPost, engine: &EngineSettings) -> String {
    // Elle seçilen yedek X kaynağı (vx) ana kaynaktan farklı veri döndürür: ayrı tutulur.
    format!(
        "post:{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        parsed.original_url,
        if engine.x_alternative_source {
            "vx"
        } else {
            "fx"
        },
        engine.auto_translate,
        engine.translate_english,
        engine.translation_target,
        engine.show_quote,
        engine.max_video_mb,
        parsed.is_spoiler,
        engine.show_community_note,
        engine.show_metrics,
    )
}

/// Paylaşılan gönderinin verisini, platforma uygun kaynaktan çeker.
/// Platforma göre gönderi verisini çeker. **Önbellek önce** denenir: aynı link kısa süre
/// içinde tekrar paylaşıldığında ağ isteği yapılmaz (dönüşüm anında tamamlanır).
pub async fn fetch(
    client: &reqwest::Client,
    parsed: &ParsedPost,
    engine: &EngineSettings,
    config: &Config,
) -> Result<std::sync::Arc<BuiltinPost>, String> {
    let key = post_cache_key(parsed, engine);

    let _single_flight = coordination::lock(key.clone()).await;

    if let Some(cached) = cache::get(&key).await {
        crate::telemetry::CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        debug!("Gönderi önbellekten alındı: {}", parsed.original_url);
        return Ok(cached);
    }
    if let Some(reason) = cache::recent_failure(&key).await {
        return Err(reason);
    }

    // X, eksik sonucu (çeviri gelmedi / yedek veri) önbelleğe yazdırmaz.
    let mut cacheable = true;
    let label = format!("{} {}", platform_key(parsed.platform), parsed.original_url);
    let post = crate::telemetry::trace(&label, async {
        match parsed.platform {
            Platform::Twitter => twitter::fetch(client, parsed, engine).await.map(|fetched| {
                cacheable = fetched.cacheable;
                fetched.post
            }),
            Platform::Bluesky => bluesky::fetch(client, parsed).await,
            Platform::Reddit => reddit::fetch(client, parsed, &config.reddit_client_id).await,
            Platform::TikTok => tiktok::fetch(client, parsed).await,
            Platform::Instagram => {
                instagram::fetch(client, parsed, config.instagram_sessionid.as_deref()).await
            }
            Platform::Spotify => spotify::fetch(client, parsed).await,
            Platform::Twitch => twitch::fetch(client, parsed).await,
            Platform::Xbox => xbox::fetch(client, parsed).await,
            Platform::Pixiv => pixiv::fetch(client, parsed).await,
            Platform::Tumblr => tumblr::fetch(client, parsed).await,
            Platform::Letterboxd => letterboxd::fetch(client, parsed).await,
            Platform::Miniflux => miniflux::fetch(parsed).await,
            Platform::Amazon => amazon::fetch(client, parsed).await,
            Platform::Trendyol => trendyol::fetch(client, parsed).await,
            Platform::Hepsiburada => hepsiburada::fetch(client, parsed).await,
            Platform::Facebook => facebook::fetch(client, parsed).await,
            Platform::YouTube => youtube::fetch(client, parsed, config.cobalt_url.as_ref()).await,
        }
    })
    .await;
    let post = match post {
        Ok(post) => post,
        Err(reason) => {
            cache::put_failure(key, reason.clone()).await;
            return Err(reason);
        }
    };

    let post = std::sync::Arc::new(post);
    if cacheable {
        cache::put(key, post.clone()).await;
    }
    Ok(post)
}

/// Kart gönderildikten sonra çözülen ek veri: iplik konumu (`🧵 2/4`), yanıtlanan X gönderisinin
/// metni ve Reddit dış bağlantısının başlığı. Bu istekler (~1 sn) kartın kritik yolunda değildir; eklenecek bir şey yoksa `None`.
pub async fn enrich(client: &reqwest::Client, post: &BuiltinPost) -> Option<BuiltinPost> {
    match post.platform {
        Platform::Twitter => twitter::enrich(client, post).await,
        Platform::Bluesky => bluesky::enrich(client, post).await,
        Platform::Reddit => reddit::enrich(post).await,
        _ => None,
    }
}

/// Gönderinin kart gönderildikten sonra tamamlanacak verisi var mı?
fn wants_enrichment(post: &BuiltinPost) -> bool {
    match post.platform {
        Platform::Twitter => twitter::needs_enrichment(post),
        Platform::Bluesky => post.thread_lookup,
        Platform::Reddit => reddit::needs_enrichment(post),
        _ => false,
    }
}

// =====================================================================================
// ORTAK METİN / ZAMAN YARDIMCILARI
// =====================================================================================

/// Gönderi metninin sonundaki medya kısa linklerini (`t.co` / `pic.x.com`) temizler.
/// Twitter, metnin sonuna görsel/video için kısa link ekler; bunlar embed'de gereksizdir.
pub fn strip_trailing_media_links(text: &str) -> String {
    let mut cleaned = text.trim().to_string();
    while let Some(last) = cleaned.split_whitespace().last() {
        let last = last.to_string();
        let is_media_link = last.starts_with("https://t.co/")
            || last.starts_with("http://t.co/")
            || last.starts_with("https://pic.x.com/")
            || last.starts_with("https://twitter.com/i/")
            || last.starts_with("https://x.com/i/");
        if !is_media_link {
            break;
        }
        let trimmed = cleaned.trim_end();
        let cut = trimmed.len().saturating_sub(last.len());
        cleaned.truncate(cut);
        cleaned = cleaned.trim_end().to_string();
    }
    cleaned
}

/// ISO 8601 (`2024-05-06T12:34:56Z`) veya Twitter biçimini
/// (`Wed Oct 10 20:19:24 +0000 2018`) unix zaman damgasına çevirir.
pub fn parse_timestamp(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    if raw.len() >= 19
        && raw.as_bytes().get(4) == Some(&b'-')
        && raw.as_bytes().get(10) == Some(&b'T')
    {
        let year: i64 = raw.get(0..4)?.parse().ok()?;
        let month: i64 = raw.get(5..7)?.parse().ok()?;
        let day: i64 = raw.get(8..10)?.parse().ok()?;
        let hour: i64 = raw.get(11..13)?.parse().ok()?;
        let minute: i64 = raw.get(14..16)?.parse().ok()?;
        let second: i64 = raw.get(17..19)?.parse().ok()?;
        // Kesirli saniye (`.123`) ofsetten önce gelir; atlanmazsa `+03:00` gibi ofsetler
        // okunamayıp UTC sayılıyordu (Bluesky `createdAt` istemciye göre ikisini birlikte taşır).
        let rest = raw[19..].strip_prefix('.').map_or(&raw[19..], |fraction| {
            fraction.trim_start_matches(|c: char| c.is_ascii_digit())
        });
        let offset = parse_offset(rest).unwrap_or(0);
        return Some(
            days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
                - offset,
        );
    }

    // "Wed Oct 10 20:19:24 +0000 2018"
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() >= 5 {
        let month = month_number(parts[1])?;
        let day: i64 = parts[2].parse().ok()?;
        let year: i64 = parts[parts.len() - 1].parse().ok()?;
        let mut time = parts[3].split(':');
        let hour: i64 = time.next()?.parse().ok()?;
        let minute: i64 = time.next()?.parse().ok()?;
        let second: i64 = time.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let offset = parse_offset(parts[4]).unwrap_or(0);
        return Some(
            days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second
                - offset,
        );
    }

    None
}

/// `+0300`, `+03:00` veya `Z` biçimindeki saat farkını saniyeye çevirir.
fn parse_offset(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    if bytes.len() < 3 {
        return None;
    }
    let sign: i64 = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits: String = raw[1..].chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 4 {
        return None;
    }
    let hours: i64 = digits[0..2].parse().ok()?;
    let minutes: i64 = digits[2..4].parse().ok()?;
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// İngilizce ay adını (kısaltma veya tam ad) numaraya çevirir.
pub(super) fn month_number(name: &str) -> Option<i64> {
    match name.get(0..3)?.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

/// Sivil tarihi (1970-01-01 = 0) gün sayısına çevirir (Howard Hinnant algoritması).
pub(super) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// `raw` kimlik bilgisi taşımayan bir `https` adresiyse ve alan adı `domains` köklerinden biri ya
/// da onun alt alanıysa ayrıştırılmış adresi döndürür.
///
/// Host, adresi gerçekten isteyecek URL ayrıştırıcısıyla okunur. Elle `://` ve `/` ile bölmek
/// `https://169.254.169.254\.cdn.example/a.mp4` gibi adreslerde `.cdn.example` görür, oysa istek
/// `169.254.169.254`'e gider (ayrıştırıcı `\` karakterini yol ayırıcısı sayar).
pub(super) fn https_url_on(raw: &str, domains: &[&str]) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    domains
        .iter()
        .any(|domain| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        })
        .then_some(url)
}

/// `975K`, `1.5M`, `60,279,326`, `16.7k` gibi kısaltmalı sayaçları tam sayıya çevirir.
///
/// Binlik ayırıcı olarak virgül ve her tür boşluk (normal/bölünmez) atılır; sonuç yuvarlanır
/// (`1.15K` kayan noktada 1149.999… olur, kesilseydi 1149 çıkardı).
pub(super) fn parse_compact_count(raw: &str) -> Option<u64> {
    let cleaned: String = raw
        .chars()
        .filter(|ch| *ch != ',' && !ch.is_whitespace())
        .collect();
    let (digits, multiplier) = match cleaned.chars().last()? {
        'K' | 'k' => (&cleaned[..cleaned.len() - 1], 1_000.0),
        'M' | 'm' => (&cleaned[..cleaned.len() - 1], 1_000_000.0),
        'B' | 'b' => (&cleaned[..cleaned.len() - 1], 1_000_000_000.0),
        _ => (cleaned.as_str(), 1.0),
    };
    let value: f64 = digits.parse().ok()?;
    (value.is_finite() && value >= 0.0).then(|| (value * multiplier).round() as u64)
}

/// HTML varlıklarını (`&amp;`, `&#39;`, `&quot;` ...) düz metne çevirir.
///
/// Tek geçişte soldan sağa çözülür: çözülen bir varlığın çıktısı yeniden taranmaz, böylece
/// `&amp;lt;` kaynakta olduğu gibi `&lt;` kalır (çift çözme yok).
pub fn unescape_html(text: &str) -> String {
    // En uzun desteklenen varlık `&#x10FFFF;` / `&#1114111;`; daha uzak `;` aranmaz.
    const MAX_ENTITY_LEN: usize = 10;

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 1..];
        let decoded = tail
            .char_indices()
            .take(MAX_ENTITY_LEN)
            .find(|&(_, ch)| ch == ';')
            .and_then(|(end, _)| decode_entity(&tail[..end]).map(|ch| (ch, end)));
        match decoded {
            Some((ch, end)) => {
                out.push(ch);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `&` ile `;` arasındaki varlık adını çözer; tanınmayan veya geçersiz kod noktası `None` döner.
fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "nbsp" => Some(' '),
        _ => {
            let digits = name.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) => {
                    u32::from_str_radix(hex, 16).ok()
                }
                Some(_) => None,
                None if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                    digits.parse::<u32>().ok()
                }
                None => None,
            }?;
            char::from_u32(code)
        }
    }
}

#[cfg(test)]
mod encoding_tests {
    use super::*;

    #[test]
    fn html_entities_are_decoded() {
        assert_eq!(unescape_html("a &amp; b"), "a & b");
        assert_eq!(unescape_html("O&#39;Brien"), "O'Brien");
        assert_eq!(unescape_html("B&#x27;lue"), "B'lue");
        assert_eq!(unescape_html("fiyat &#8378; 10"), "fiyat ₺ 10");
        assert_eq!(unescape_html("kapanmamış &#"), "kapanmamış &#");
    }

    #[test]
    fn html_entities_are_decoded_once_left_to_right() {
        assert_eq!(unescape_html("&amp;lt;b&amp;gt;"), "&lt;b&gt;");
        assert_eq!(unescape_html("&amp;#39;"), "&#39;");
        assert_eq!(
            unescape_html("&lt;a&gt; &quot;b&quot; &apos;c&#x27; d&nbsp;e"),
            "<a> \"b\" 'c' d e"
        );
        assert_eq!(unescape_html("&#X41;&#66;"), "AB");
        assert_eq!(
            unescape_html("AT&T &bilinmeyen; &#xZZ; &#55296; &#+65;"),
            "AT&T &bilinmeyen; &#xZZ; &#55296; &#+65;"
        );
        assert_eq!(unescape_html("çok &ğ; ünlü &amp"), "çok &ğ; ünlü &amp");
        assert_eq!(unescape_html("&&amp;;"), "&&;");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_media_links_are_removed() {
        assert_eq!(
            strip_trailing_media_links("Selam dünya https://t.co/abc123"),
            "Selam dünya"
        );
        assert_eq!(
            strip_trailing_media_links("Bir bak https://pic.x.com/abc123  "),
            "Bir bak"
        );
        // Aynı satırda gerçek bir link varsa korunur
        assert_eq!(
            strip_trailing_media_links("Şu habere bak https://example.com/haber"),
            "Şu habere bak https://example.com/haber"
        );
        assert_eq!(strip_trailing_media_links("   "), "");
    }

    #[test]
    fn timestamps_parse_in_both_formats() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_timestamp("2024-05-06T12:34:56Z"), Some(1714998896));
        assert_eq!(
            parse_timestamp("2024-05-06T15:34:56+03:00"),
            Some(1714998896)
        );
        assert_eq!(
            parse_timestamp("2024-05-06T15:34:56.789+03:00"),
            Some(1714998896)
        );
        assert_eq!(
            parse_timestamp("2024-05-06T07:34:56.1-05:00"),
            Some(1714998896)
        );
        assert_eq!(
            parse_timestamp("2024-05-06T12:34:56.000Z"),
            Some(1714998896)
        );
        assert_eq!(
            parse_timestamp("Wed Oct 10 20:19:24 +0000 2018"),
            Some(1539202764)
        );
        assert_eq!(
            parse_timestamp("Thu Mar 21 20:50:14 +0000 2019"),
            Some(1553201414)
        );
    }

    #[test]
    fn invalid_timestamps_are_rejected() {
        assert_eq!(parse_timestamp(""), None);
        assert_eq!(parse_timestamp("bugün"), None);
        assert!(
            parse_timestamp("2024-13-99T99:99:99Z").is_some(),
            "bozuk tarih panik yapmadan çözülmeli"
        );
    }

    /// Verilen UNIX-milisaniye anına denk gelen bir snowflake `MessageId` üretir
    /// (testte "taze"/"eski" mesaj kurmak için).
    fn snowflake_at(ms: i64) -> MessageId {
        MessageId::new(((ms - crate::utils::DISCORD_EPOCH_MS as i64) as u64) << 22)
    }

    #[test]
    fn delete_wait_only_delays_fresh_messages() {
        let now_ms = crate::utils::unix_millis() as i64;

        // Yeni gönderilmiş mesaj: hayalet penceresini doldurmak için pozitif, ama
        // DELETE_MIN_AGE'i aşmayan bir bekleme olmalı.
        let wait = delete_wait(snowflake_at(now_ms)).expect("taze mesaj ertelenmeli");
        assert!(
            wait > Duration::ZERO && wait <= DELETE_MIN_AGE,
            "bekleme {wait:?} beklenen aralık dışında"
        );

        // Yaşlı mesaj: ek gecikme olmamalı.
        assert!(delete_wait(snowflake_at(now_ms - 60_000)).is_none());
    }
}

// =====================================================================================
// MESAJ AKIŞI
// =====================================================================================

/// Taklit için kullanılan webhook adı (kanalda tek bir tane tutulup yeniden kullanılır).
const WEBHOOK_NAME: &str = "Botgek Native Embed";

/// Kanaldaki taklit webhook'u (kimlik + token).
#[derive(Debug, Clone, PartialEq, Eq)]
struct NamedWebhook {
    id: WebhookId,
    token: String,
}

/// Taklit webhook'unun hedefi.
///
/// Alt başlıklarda (`thread`, forum gönderileri) webhook **üst kanalda** tutulur: Discord bu
/// kanallarda webhook oluşturmayı desteklemez, bu yüzden webhook üst kanalda aranır/oluşturulur
/// ve mesaj `thread_id` ile alt başlığa gönderilir. Aksi hâlde taklit gönderimi reddedilir ve
/// kart bot adına gönderiliyordu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WebhookTarget {
    /// Webhook'un sahibi olan kanal (alt başlıklarda üst kanal: metin / duyuru / forum).
    channel_id: ChannelId,
    /// Mesajın gönderileceği alt başlık (forum gönderisi dâhil).
    thread_id: Option<ChannelId>,
}

/// Veri çekilirken başlatılan webhook çözümlemesinin sonucu.
///
/// Sonuç gönderim aşamasına taşınır; böylece soğuk thread/forum kanallarında hedef kanal
/// ikinci kez REST'ten çözülmez ve warmup ile gerçek gönderim arasında yarış oluşmaz.
type WebhookWarmup = tokio::task::JoinHandle<(WebhookTarget, Option<NamedWebhook>)>;

impl WebhookTarget {
    /// Kanal türü ve üst kanalına göre hedefi belirler.
    ///
    /// Üst kanalı bilinmeyen bir alt başlıkta eski davranışa düşülür (kanalın kendisi denenir).
    fn new(channel_id: ChannelId, kind: ChannelType, parent_id: Option<ChannelId>) -> Self {
        match (is_thread_kind(kind), parent_id) {
            (true, Some(parent)) => Self {
                channel_id: parent,
                thread_id: Some(channel_id),
            },
            _ => Self {
                channel_id,
                thread_id: None,
            },
        }
    }
}

/// Kanal türü bir alt başlık mı?
///
/// Forum gönderileri Discord'da `PublicThread` olarak gelir; duyuru alt başlıkları ve kapalı
/// alt başlıklar da aynı kuralla üst kanallarında webhook kullanır.
pub(crate) fn is_thread_kind(kind: ChannelType) -> bool {
    matches!(
        kind,
        ChannelType::NewsThread | ChannelType::PublicThread | ChannelType::PrivateThread
    )
}

/// Mesajın bulunduğu kanalın taklit hedefini çözer.
///
/// Önbellek çoğu durumda yeterli (kanallar ve üst kanal kimlikleri önbellekte durur); soğuk
/// önbellekte kanal REST'ten okunur.
async fn webhook_target(ctx: &Context, msg: &Message) -> WebhookTarget {
    let channel_id = msg.channel_id;
    let cached = msg
        .guild_id
        .and_then(|guild_id| ctx.cache.guild(guild_id))
        .and_then(|guild| {
            // Alt başlıklar Discord'dan `threads` listesinde, normal kanallar `channels`
            // haritasında gelir; ikisi de kontrol edilir.
            guild
                .channels
                .get(&channel_id)
                .or_else(|| guild.threads.iter().find(|thread| thread.id == channel_id))
                .map(|channel| (channel.kind, channel.parent_id))
        });
    if let Some((kind, parent_id)) = cached {
        return WebhookTarget::new(channel_id, kind, parent_id);
    }

    match ctx.http.get_channel(channel_id).await {
        Ok(Channel::Guild(channel)) => {
            WebhookTarget::new(channel_id, channel.kind, channel.parent_id)
        }
        Ok(_) => WebhookTarget {
            channel_id,
            thread_id: None,
        },
        Err(err) => {
            warn!(
                "Kanal bilgisi alınamadı ({}): {} — taklit webhook'u kanalın kendisinde denenecek",
                channel_id, err
            );
            WebhookTarget {
                channel_id,
                thread_id: None,
            }
        }
    }
}

/// Returns the effective NSFW flag for the message channel.
///
/// Thread channels inherit the flag from their parent. Cache data is preferred, with at most
/// one REST request for the channel and one for a missing parent. DM channels and channels that
/// cannot be verified as belonging to the message guild return `None` (fail closed).
async fn resolve_channel_nsfw(ctx: &Context, msg: &Message) -> Option<bool> {
    let guild_id = msg.guild_id?;
    let channel_id = msg.channel_id;

    let cached = ctx.cache.guild(guild_id).and_then(|guild| {
        guild
            .channels
            .get(&channel_id)
            .or_else(|| guild.threads.iter().find(|thread| thread.id == channel_id))
            .cloned()
            .filter(|channel| channel.guild_id == guild_id)
    });

    let channel = match cached {
        Some(channel) => channel,
        None => match ctx.http.get_channel(channel_id).await.ok()? {
            Channel::Guild(channel) if channel.guild_id == guild_id => channel,
            _ => return None,
        },
    };

    let Some(parent_id) = channel.parent_id.filter(|_| is_thread_kind(channel.kind)) else {
        return Some(channel.nsfw);
    };

    if let Some(parent) = ctx
        .cache
        .guild(guild_id)
        .and_then(|guild| guild.channels.get(&parent_id).cloned())
    {
        return Some(parent.nsfw);
    }

    match ctx.http.get_channel(parent_id).await.ok()? {
        Channel::Guild(parent) if parent.guild_id == guild_id => Some(parent.nsfw),
        _ => None,
    }
}

/// Kanal → webhook önbelleği. `None`: kanalda webhook kullanılamıyor (yetki yok veya DM);
/// her mesajda yeniden denenmez.
type WebhookCache = HashMap<ChannelId, (std::time::Instant, Option<NamedWebhook>)>;

/// Çözülmüş webhook'un önbellekte kalma süresi.
///
/// Webhook token'ı süresiz geçerlidir; webhook silinirse gönderim 401/404 alır ve
/// [`send_via_webhook`] önbelleği zorla yenileyip bir kez daha dener. Kısa bir süre doğruluk
/// kazandırmaz: dönüşümler seyrek olduğu için neredeyse her kart ~300 ms'lik bir webhook
/// listeleme çağrısı öder, veri hızlı geldiğinde de warmup beklenmeden kart bot adına gider.
const WEBHOOK_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Webhook kullanılamayan kanal (yetki yok/DM) kaydının süresi: izin verilince kısa sürede
/// yeniden denenir.
const WEBHOOK_NEGATIVE_TTL: Duration = Duration::from_secs(60);
static CHANNEL_WEBHOOKS: LazyLock<Mutex<WebhookCache>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Mesajı paylaşan kullanıcının görünen adı ve avatarı (webhook taklidi).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Impersonation {
    pub username: String,
    pub avatar_url: Option<String>,
}

impl Impersonation {
    /// Sunucu takma adı → global görünen ad → kullanıcı adı sırasıyla adı,
    /// sunucu avatarı → global avatar sırasıyla avatarı seçer.
    pub fn from_message(msg: &Message) -> Self {
        let author = &msg.author;
        let raw_name = msg
            .member
            .as_ref()
            .and_then(|member| member.nick.clone())
            .filter(|nick| !nick.trim().is_empty())
            .or_else(|| {
                author
                    .global_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
            })
            .unwrap_or_else(|| author.name.clone());

        let avatar = msg
            .guild_id
            .zip(msg.member.as_ref().and_then(|member| member.avatar.as_ref()))
            .map(|(guild_id, hash)| {
                let extension = if hash.is_animated() { "gif" } else { "png" };
                format!(
                    "https://cdn.discordapp.com/guilds/{guild_id}/users/{}/avatars/{hash}.{extension}",
                    author.id
                )
            })
            .or_else(|| author.avatar_url())
            // Discord webhook avatarlarında png/webp güvenilir: webp bağlantısını png'ye çevir.
            .map(|url| url.replace(".webp", ".png"));

        Self {
            username: sanitize_webhook_name(&raw_name),
            avatar_url: avatar,
        }
    }
}

/// Webhook adını Discord kurallarına uygun hâle getirir: `@` temizlenir, yasaklı
/// kelimeler nötrlenir, 80 karaktere kısaltılır.
pub fn sanitize_webhook_name(name: &str) -> String {
    let mut cleaned: String = name
        .chars()
        .filter(|&c| c != '@' && c != '#' && c != ':' && c != '`')
        .collect();
    let trimmed = cleaned.trim();

    let lower = trimmed.to_ascii_lowercase();
    if lower == "everyone" || lower == "here" || trimmed.is_empty() {
        return "Botgek".to_string();
    }

    cleaned = replace_case_insensitive(trimmed, "discord", "d!scord");
    cleaned = replace_case_insensitive(&cleaned, "clyde", "c!yde");

    let cleaned: String = cleaned.trim().chars().take(80).collect();
    if cleaned.trim().is_empty() {
        "Botgek".to_string()
    } else {
        cleaned
    }
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let needle_lower = needle.to_ascii_lowercase();
    let mut result = String::with_capacity(haystack.len());
    let mut last_end = 0;
    let haystack_lower = haystack.to_ascii_lowercase();

    for (start, _) in haystack_lower.match_indices(&needle_lower) {
        result.push_str(&haystack[last_end..start]);
        let matched = &haystack[start..start + needle.len()];
        if matched.chars().next().is_some_and(|c| c.is_uppercase()) {
            let mut rep_chars = replacement.chars();
            if let Some(first) = rep_chars.next() {
                result.extend(first.to_uppercase());
                result.extend(rep_chars);
            } else {
                result.push_str(replacement);
            }
        } else {
            result.push_str(replacement);
        }
        last_end = start + needle.len();
    }
    result.push_str(&haystack[last_end..]);
    result
}

/// Taklit edilen mesajın orijinal yazarını **kalıcı** olarak kaydeder (SQLite).
///
/// Bu kayıt Apps → Sil izni, "kartlara verilen yanıt AI'yı tetiklemesin" kuralı ve bayrak
/// emojisiyle çeviri ayrımı için kullanılır. Bot yeniden başlasa, çökse veya güncellense
/// de kayıt kaybolmaz (eskiden bellekteki bir `HashMap` içindeydi ve yeniden başlatmada
/// siliniyordu).
pub async fn remember_author(
    message_id: MessageId,
    channel_id: ChannelId,
    author: UserId,
    source_url: String,
) {
    crate::store::blocking(move || {
        crate::store::remember_card(message_id, channel_id, author, &source_url)
    })
    .await;
}

/// Kartı, üretildiği kaynak mesajla birlikte kaydeder: kaynak düzenlenir ya da silinirse kart
/// buradan bulunur (bkz. `converters::tracking`).
pub async fn remember_card_for_source(
    message_id: MessageId,
    channel_id: ChannelId,
    author: UserId,
    source_id: MessageId,
    source_url: String,
) {
    crate::store::blocking(move || {
        crate::store::remember_card_for_source(
            message_id,
            channel_id,
            author,
            source_id,
            &source_url,
        )
    })
    .await;
}

/// Kart kaydını siler (kart Discord'dan silindiğinde).
pub async fn forget_author(message_id: MessageId) {
    crate::store::blocking(move || crate::store::forget_card(message_id)).await;
}

/// Taklit edilen mesajın orijinal yazarı (Apps → Sil izni bu bilgiyle verilir).
pub async fn original_author(message_id: MessageId) -> Option<UserId> {
    crate::store::blocking(move || crate::store::card_author(message_id)).await
}

/// Bu mesaj Botgek'in dönüştürdüğü bir kart mı? (native embed → AI tetiklenmez)
pub async fn is_native_message(message_id: MessageId) -> bool {
    crate::store::blocking(move || crate::store::is_card(message_id)).await
}

/// Kayıttan bağımsız **yapısal kart imzası** (test edilebilir çekirdek).
///
/// Kartlar **yalnızca** Components V2 olarak gönderilir: `content` alanı boştur ve bileşenler
/// bu crate'te tip olarak yoktur. Bu düşük seviyeli yardımcı, çağıranın ayrıca Components V2
/// bayrağını doğrulamasına uygun olarak yalnızca Botgek kimliğiyle birleşen yapısal alanları
/// kontrol eder; webhook kimliği tek başına güvenilir bir marker değildir.
pub fn has_card_signature(
    author_id: UserId,
    from_webhook: bool,
    content: &str,
    embeds: &[Embed],
    bot_id: UserId,
) -> bool {
    // A webhook can be created by any integration, so an empty webhook message is not
    // evidence that Botgek sent a card. Webhook cards are recognized only through their
    // persistent message-id registry in `is_card_message` below.
    !from_webhook && author_id == bot_id && content.trim().is_empty() && embeds.is_empty()
}

/// Bu mesaj Botgek'in dönüştürme kartı mı?
///
/// Kartlara verilen yanıtlar AI sohbetini **tetiklememelidir**. Tanıma iki katmanlıdır;
/// ilki bellekteki kayıttan bağımsızdır, çünkü kart kimliği kaydı bot yeniden
/// başladığında boşalır ve o durumda eski kartlara gelen yanıtlar AI'yı tetikliyordu:
///
/// 1. Yapısal imza ([`has_card_signature`]) — içeriksiz, embedsiz kart mesajı.
/// 2. Bu oturumda gönderilen kartların kimlik kaydı (taklit webhook'unda yazar bot
///    olmadığı için kesin sonucu bu kayıt verir). Kayıt kalıcıdır (SQLite).
pub async fn is_card_message(msg: &Message, bot_id: UserId) -> bool {
    if msg.author.id != bot_id && msg.webhook_id.is_none() {
        return false;
    }
    if is_native_message(msg.id).await {
        return true;
    }

    // The Components V2 flag plus this bot's author identity is a reliable structural
    // marker. A webhook's identity is not reliable here (the message only exposes that it
    // came from *some* webhook), so unregistered webhook messages must stay unclassified.
    if let Some(flags) = msg.flags
        && (flags.bits() & v2::COMPONENTS_V2_FLAG != 0)
        && msg.author.id == bot_id
        && has_card_signature(msg.author.id, false, &msg.content, &msg.embeds, bot_id)
    {
        return true;
    }

    // No Components V2 flag and no persistent card record means there is no reliable card
    // marker. In particular, do not classify arbitrary empty bot/webhook messages.
    false
}

// -------------------------------------------------------------------------------------
// TAKLİT WEBHOOK'U
// -------------------------------------------------------------------------------------

/// Taklit webhook'unu döner: önbellekte yoksa botun kendi webhook'unu arar,
/// hiç yoksa oluşturur. `refresh` önbelleği zorla yeniler (eskimiş token için).
///
/// `channel_id` webhook'un **sahibi** olan kanaldır ([`WebhookTarget::channel_id`]): alt
/// başlıklarda webhook oluşturulamadığı için orada üst kanal verilir.
async fn channel_webhook(
    ctx: &Context,
    client: &reqwest::Client,
    config: &Config,
    channel_id: ChannelId,
    refresh: bool,
) -> Option<NamedWebhook> {
    let _single_flight = coordination::lock(format!("webhook:{channel_id}")).await;
    {
        let mut cache = CHANNEL_WEBHOOKS.lock().await;
        cache.retain(|_, (created, hook)| {
            let ttl = if hook.is_some() {
                WEBHOOK_TTL
            } else {
                WEBHOOK_NEGATIVE_TTL
            };
            let keep = created.elapsed() < ttl;
            if !keep {
                crate::telemetry::cache_expired(crate::telemetry::CacheKind::Webhook);
            }
            keep
        });
        if !refresh && let Some(entry) = cache.get(&channel_id) {
            if entry.1.is_some() {
                crate::telemetry::cache_hit(crate::telemetry::CacheKind::Webhook);
            } else {
                crate::telemetry::cache_negative_hit(crate::telemetry::CacheKind::Webhook);
            }
            return entry.1.clone();
        }
    }
    CHANNEL_WEBHOOKS.lock().await.remove(&channel_id);
    crate::telemetry::cache_miss(crate::telemetry::CacheKind::Webhook);

    let resolve_started = std::time::Instant::now();
    let resolved = resolve_webhook(ctx, client, config, channel_id).await;
    crate::telemetry::record_phase(
        crate::telemetry::Phase::WebhookResolve,
        resolve_started.elapsed(),
    );
    match resolved {
        Ok(Some(webhook)) => {
            crate::telemetry::cache_put(crate::telemetry::CacheKind::Webhook);
            cache_webhook(channel_id, Some(webhook.clone())).await;
            Some(webhook)
        }
        Ok(None) => {
            crate::telemetry::cache_put(crate::telemetry::CacheKind::Webhook);
            warn!(
                "Taklit webhook'u için token alınamadı ({}): mesaj bot adına gönderilecek",
                channel_id
            );
            cache_webhook(channel_id, None).await;
            None
        }
        Err(err) => {
            warn!(
                "Taklit webhook'u kullanılamıyor ({}): {} — mesaj bot adına gönderilecek",
                channel_id, err
            );
            // Kalıcı ret (yetki yok veya DM kanalı) önbelleğe yazılır; geçici ağ hatalarında
            // bir sonraki mesajda yeniden denenir.
            if matches!(err, raw::DiscordError::Rejected(_)) {
                crate::telemetry::cache_put(crate::telemetry::CacheKind::Webhook);
                cache_webhook(channel_id, None).await;
            }
            None
        }
    }
}

/// Kanaldaki bot webhook'unu bulur; yoksa `WEBHOOK_NAME` adıyla oluşturur.
async fn cache_webhook(channel: ChannelId, hook: Option<NamedWebhook>) {
    let mut cache = CHANNEL_WEBHOOKS.lock().await;
    if cache.len() >= 1024
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, value)| value.0)
            .map(|(id, _)| *id)
    {
        cache.remove(&oldest);
        crate::telemetry::cache_evict(crate::telemetry::CacheKind::Webhook);
    }
    cache.insert(channel, (std::time::Instant::now(), hook));
}

async fn resolve_webhook(
    ctx: &Context,
    client: &reqwest::Client,
    config: &Config,
    channel_id: ChannelId,
) -> Result<Option<NamedWebhook>, raw::DiscordError> {
    let hooks = raw::list_channel_webhooks(client, &config.discord_token, channel_id).await?;
    let bot_id = ctx.cache.current_user().id.get();

    // Yalnızca bu botun oluşturduğu, token'ı olan gelen (incoming) webhook'lar yeniden kullanılır.
    let existing = hooks.iter().find(|hook| {
        hook.get("type").and_then(|kind| kind.as_u64()) == Some(1)
            && hook
                .get("user")
                .and_then(|user| user.get("id"))
                .and_then(|id| id.as_str())
                == Some(bot_id.to_string().as_str())
    });

    let created;
    let value = match existing {
        Some(hook) => hook,
        None => {
            created = raw::create_channel_webhook(
                client,
                &config.discord_token,
                channel_id,
                WEBHOOK_NAME,
            )
            .await?;
            &created
        }
    };

    match raw::webhook_credentials(value) {
        Some((id, token)) => Ok(Some(NamedWebhook { id, token })),
        None => Err(raw::DiscordError::Unavailable),
    }
}

/// Webhook üzerinden ham gövde gönderir; token eskimişse bir kez yenileyip tekrar dener.
///
/// Mesajın bulunduğu kanal bir alt başlık veya forum gönderisiyse webhook **üst kanalda**
/// çözümlenir ve gönderim `thread_id` ile o alt başlığa yapılır (bkz. [`webhook_target`]).
#[allow(clippy::too_many_arguments)]
async fn send_via_webhook(
    ctx: &Context,
    client: &reqwest::Client,
    config: &Config,
    msg: &Message,
    payload: &serde_json::Value,
    files: &[serenity::all::CreateAttachment],
    warmup: Option<WebhookWarmup>,
    wait: Duration,
) -> Result<MessageId, raw::DiscordError> {
    let _webhook_send = crate::telemetry::PhaseTimer::new(crate::telemetry::Phase::WebhookSend);
    let mut last_error = raw::DiscordError::Unavailable;
    let (target, mut warmed) = match warmup {
        Some(warmup) => {
            let wait_started = std::time::Instant::now();
            let result = tokio::time::timeout(wait, warmup).await;
            crate::telemetry::record_phase(
                crate::telemetry::Phase::WebhookWait,
                wait_started.elapsed(),
            );
            match result {
                Ok(Ok(result)) => result,
                Ok(Err(err)) => {
                    warn!(
                        "Webhook warmup görevi başarısız oldu: {err}; gönderim sırasında yeniden çözümlenecek"
                    );
                    let target = webhook_target(ctx, msg).await;
                    let webhook =
                        channel_webhook(ctx, client, config, target.channel_id, false).await;
                    (target, webhook)
                }
                Err(_) => {
                    // Veri hazır ama webhook hâlâ çözümleniyor: kartı bekletmek yerine bot adına
                    // gönder. Warmup görevi arka planda sürer ve sonucu önbelleğe yazar, böylece
                    // sonraki kart yeniden çözümleme maliyeti ödemez.
                    info!(
                        "Taklit webhook'u {} ms içinde hazır olmadı; kart bot adına gönderilecek ({})",
                        wait.as_millis(),
                        msg.id
                    );
                    return Err(raw::DiscordError::Unavailable);
                }
            }
        }
        None => {
            let target = webhook_target(ctx, msg).await;
            let webhook = channel_webhook(ctx, client, config, target.channel_id, false).await;
            (target, webhook)
        }
    };

    for attempt in 0..2 {
        let webhook = if attempt == 0 {
            // Warmup başarısızsa (ör. geçici ağ hatası) mevcut davranışı koru ve gönderim
            // anında bir kez daha çözümle; kalıcı negatif önbellek varsa bu yalnızca ucuz bir
            // cache hit olur.
            match warmed.take() {
                Some(webhook) => Some(webhook),
                None => channel_webhook(ctx, client, config, target.channel_id, false).await,
            }
        } else {
            channel_webhook(ctx, client, config, target.channel_id, true).await
        };
        let Some(webhook) = webhook else {
            return Err(last_error);
        };

        match raw::execute_webhook(
            client,
            webhook.id,
            &webhook.token,
            target.thread_id,
            payload,
            files,
        )
        .await
        {
            Ok(Some(message_id)) => return Ok(message_id),
            Ok(None) => return Err(raw::DiscordError::Ambiguous),
            Err(err) if err.expired_webhook() => last_error = err,
            Err(err) => return Err(err),
        }
    }

    // İki denemede de başarısız: önbelleği bırak, sonraki mesajda yeniden çözümlenir.
    CHANNEL_WEBHOOKS.lock().await.remove(&target.channel_id);
    Err(last_error)
}

// -------------------------------------------------------------------------------------
// GÖNDERİM
// -------------------------------------------------------------------------------------

/// Taklit (webhook) kullanılmalı mı?
///
/// Discord webhook mesajları **yanıt olamaz**; kullanıcı linki yanıt olarak attıysa ve
/// `impersonate_skip_replies` açıksa mesaj bot adına gönderilir ki yanıt bağlantısı korunsun.
fn should_impersonate(engine: &EngineSettings, is_reply: bool) -> bool {
    engine.impersonate_user && !(is_reply && engine.impersonate_skip_replies)
}

/// Yanıt bağlantısı: bot, kullanıcının yanıt verdiği **aynı mesaja** yanıt verir.
/// `fail_if_not_exists: false` sayesinde referans mesaj
/// silinmişse de mesaj gönderilir.
fn reply_reference(msg: &Message) -> Option<serde_json::Value> {
    let reference = msg.message_reference.as_ref()?;
    let message_id = reference.message_id?;

    let mut value = serde_json::json!({
        "message_id": message_id.to_string(),
        "channel_id": reference.channel_id.to_string(),
        "fail_if_not_exists": false,
    });
    if let Some(guild_id) = reference.guild_id {
        value["guild_id"] = serde_json::json!(guild_id.to_string());
    }

    Some(value)
}

/// Gönderenin istemcisi bir mesajı gönderirken onu yerelde (`nonce` ile) hemen çizer ve
/// sunucudaki kopyayla eşleştirince "onaylar". Mesaj bu eşleştirme penceresi içinde
/// silinirse, silme olayı istemcide bir kopyayla eşleşmez ve mesaj yalnızca gönderenin
/// ekranında "hayalet" (ghost) olarak kalır (bilinen Discord istemci davranışı —
/// discord-api-docs #850). Silme bu yüzden mesaj en az bu yaşa gelene kadar ertelenir.
const DELETE_MIN_AGE: Duration = Duration::from_millis(1200);

/// Orijinal mesajı siler; silinemezse (ör. Mesajları Yönet izni yok) `false` döner.
///
/// Silmeden **önce** mesajın en az [`DELETE_MIN_AGE`] yaşında olması beklenir; bu,
/// gönderenin istemcisinin optimistic (nonce'lu) mesajını sunucu kopyasıyla
/// eşleştirmesine zaman tanır ve "hayalet mesaj" oluşumunu engeller. Dönüşüm bu süreyi
/// zaten aştıysa ek gecikme olmaz.
async fn delete_user_message(ctx: &Context, msg: &Message) -> bool {
    if let Some(wait) = delete_wait(msg.id) {
        tokio::time::sleep(wait).await;
    }
    match msg.delete(&ctx.http).await {
        Ok(()) => true,
        Err(err) => {
            debug!("Orijinal mesaj silinemedi (zaten silinmiş olabilir): {err:?}");
            false
        }
    }
}

/// "Hayalet penceresi"ni güvenle aşmak için beklenecek kalan süre; mesaj zaten
/// yeterince yaşlıysa `None` (ek gecikme yok). Yaş, mesaj kimliğinin (snowflake)
/// içerdiği oluşturulma anından ölçülür; böylece `Timestamp`'in chrono/time arka
/// ucundan bağımsız ve milisaniye hassasiyetinde kalır.
fn delete_wait(id: MessageId) -> Option<Duration> {
    let now_ms = crate::utils::unix_millis() as i64;
    let created_ms = (id.get() >> 22) as i64 + crate::utils::DISCORD_EPOCH_MS as i64;
    let age_ms = now_ms - created_ms;
    if age_ms < DELETE_MIN_AGE.as_millis() as i64 {
        Some(Duration::from_millis(
            (DELETE_MIN_AGE.as_millis() as i64 - age_ms) as u64,
        ))
    } else {
        None
    }
}

/// Taklit webhook'unu **veri çekmeyle paralel** önceden çözer (önbelleğe yazar).
///
/// Soğuk kanalda webhook çözümlemesi 1-2 REST çağrısıdır (listele + gerekirse oluştur) ve
/// eskiden gönderim anında bekleniyordu; artık dönüşümün kritik yolundan çıkar: kart
/// gönderilirken webhook hazır olur. Başarısızlık önbelleğe yazılır ([`channel_webhook`]),
/// bu yüzden gönderim yine tek denemede bot mesajına düşer.
fn spawn_webhook_warmup(
    ctx: &Context,
    client: &reqwest::Client,
    config: &Config,
    msg: &Message,
) -> WebhookWarmup {
    let ctx = ctx.clone();
    let client = client.clone();
    let config = config.clone();
    let msg = msg.clone();
    tokio::spawn(async move {
        let target = webhook_target(&ctx, &msg).await;
        let webhook = channel_webhook(&ctx, &client, &config, target.channel_id, false).await;
        (target, webhook)
    })
}

/// Etkileşim yanıtı üzerinden kart teslimi.
///
/// DM/grup DM'de bot kanal üyesi olmadığı için normal kanal mesajı gönderemez; user-install
/// etkileşimleri yalnızca interaction token'ı üzerinden yanıtlayabilir.
#[derive(Debug, Clone)]
pub struct InteractionDelivery {
    pub application_id: u64,
    pub token: String,
    /// Discord'un bu etkileşim için bildirdiği dosya sınırı (`attachment_size_limit`).
    pub file_limit: u64,
}

/// Kartın dosya başına sınırı. Sunucu önbellekte yoksa varsayılan kullanılır: fazla iyimser
/// tahmin Discord'un eki, dolayısıyla kartın tamamını reddetmesine yol açardı.
fn upload_limit(ctx: &Context, msg: &Message, delivery: Option<&InteractionDelivery>) -> u64 {
    if let Some(delivery) = delivery {
        return delivery.file_limit;
    }
    msg.guild_id
        .and_then(|guild| ctx.cache.guild(guild))
        .map_or(media::DISCORD_FILE_LIMIT, |guild| {
            media::guild_file_limit(guild.premium_tier)
        })
}

/// Native dönüşümün sonucu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandleResult {
    /// Kart gönderildi.
    Sent,
    /// Kaynak çözümlenemedi veya Discord isteği kesin olarak reddedildi; özgün mesaj kalır.
    Failed,
    /// Native iş kapasitesi dolu; bu istek için kart üretilmedi.
    Busy,
    /// Gönderim sonucu belirsiz (ağ hatası / yanıtsız POST). Yeniden denemek mükerrer mesaj
    /// oluşturabileceği için tekrar denenmez.
    Ambiguous,
}

/// Native kart akışı. `Failed` dönerse özgün mesaj olduğu gibi bırakılır.
pub async fn handle(
    ctx: &Context,
    msg: &Message,
    client: &reqwest::Client,
    parsed: &ParsedPost,
    config: &Config,
    engine: &EngineSettings,
    delivery: Option<&InteractionDelivery>,
) -> HandleResult {
    // Süre ölçümü: dönüşüm gecikmesi veri / medya / gönderim olarak log'lanır.
    static SLOTS: LazyLock<tokio::sync::Semaphore> =
        LazyLock::new(|| tokio::sync::Semaphore::new(16));
    let Ok(_slot) = SLOTS.try_acquire() else {
        crate::telemetry::OVERLOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        warn!("Native conversion capacity reached; original message preserved");
        return HandleResult::Busy;
    };
    let started = std::time::Instant::now();
    // Erken dönüşlerde de toplam süreyi kaydeder (guard, kapsam sonunda düşer).
    let _total = crate::telemetry::PhaseTimer::new(crate::telemetry::Phase::Total);

    // Taklit (webhook) kimliğinin çözümlenmesi **veri çekmeyle paralel** yürür: ikisi de REST
    // çağrısıdır ve eskiden dönüşümün kritik yolunda sırayla bekleniyordu.
    let identity = (!msg.author.bot && should_impersonate(engine, msg.message_reference.is_some()))
        .then(|| Impersonation::from_message(msg));
    let webhook_warmup = identity
        .as_ref()
        .map(|_| spawn_webhook_warmup(ctx, client, config, msg));

    // Orijinal mesaj burada **silinmez**: silme, kart gönderildikten sonra `finish()` içinde
    // yapılır. Erken silmek, gönderenin istemcisi
    // optimistic (nonce'lu) mesajını sunucu kopyasıyla eşleştirmeden "hayalet mesaj"
    // bıraktığı için artık kullanılmaz (bkz. [`delete_user_message`]).
    let fetch_started = std::time::Instant::now();
    // Kanalın NSFW durumu (soğuk önbellekte 1-2 REST çağrısı) veri çekimiyle paralel çözülür;
    // eskiden veri geldikten sonra sırayla bekleniyordu.
    let (post, channel_nsfw) = tokio::join!(
        fetch(client, parsed, engine, config),
        resolve_channel_nsfw(ctx, msg)
    );
    let source = match post {
        Ok(post) => post,
        Err(err) => {
            crate::telemetry::record_phase(crate::telemetry::Phase::Fetch, fetch_started.elapsed());
            warn!(
                "Native embed verisi alınamadı ({}): {}",
                parsed.original_url, err
            );
            crate::telemetry::record(platform_key(parsed.platform), false, started.elapsed());
            return HandleResult::Failed;
        }
    };
    crate::telemetry::record_phase(crate::telemetry::Phase::Fetch, fetch_started.elapsed());
    let fetched = started.elapsed();

    // Source/channel visibility is resolved per send. Never modify the cached Arc: the same
    // source post may be rendered in both NSFW and non-NSFW channels.
    let render_started = std::time::Instant::now();
    let post = render::apply_visibility(
        &source,
        parsed.is_spoiler,
        engine.sensitive_mode,
        channel_nsfw,
    );

    let platform = platform_key(parsed.platform);
    let mut options = render::RenderOptions::from_engine(engine, platform);
    options.file_limit = upload_limit(ctx, msg, delivery);
    debug!(
        "Kart: V2 (tek mod: doğrudan; video indirme: {}) — {}",
        options.video_requires_download, parsed.original_url
    );
    let plan = render::plan_media(&post, &options);
    crate::telemetry::record_phase(crate::telemetry::Phase::Render, render_started.elapsed());
    let media_started = std::time::Instant::now();
    let resolved = render::resolve_media(client, &post, &plan, &options).await;
    crate::telemetry::record_phase(crate::telemetry::Phase::Media, media_started.elapsed());
    let media_done = started.elapsed();

    debug!(
        "Hazırlık: veri {} ms, medya {} ms ({})",
        fetched.as_millis(),
        (media_done - fetched).as_millis(),
        parsed.original_url
    );

    // Hedefe uymak için veri fazı, gönderime ayrılan payı yememeli. Yiyorsa nedeni
    // log'da görünsün: kaynak yavaş mı, yoksa medya mı bekledi?
    if media_done > LATENCY_TARGET - SEND_RESERVE {
        warn!(
            "Veri fazı {} ms sürdü (veri {} ms, medya {} ms; gönderime kalan pay {} ms): {}",
            media_done.as_millis(),
            fetched.as_millis(),
            (media_done - fetched).as_millis(),
            LATENCY_TARGET.saturating_sub(media_done).as_millis(),
            parsed.original_url
        );
    }

    // Webhook çözümlemesi veri çekimiyle paralel başladı; hâlâ sürüyorsa **kalan bütçe**
    // kadar beklenir, gerisi kartı geciktirmemek için bot adına gönderilir.
    let webhook_wait = webhook_wait(media_done);

    // Kart **yalnızca** Components V2 olarak gönderilir (klasik embed yedeği yoktur).
    match send_components_v2(
        ctx,
        msg,
        client,
        config,
        parsed,
        &post,
        &options,
        &resolved,
        &engine.emojis,
        identity.as_ref(),
        webhook_warmup,
        webhook_wait,
        delivery,
    )
    .await
    {
        Ok((message_id, impersonated)) => {
            // Ek veri (iplik konumu, yanıtlanan gönderi) kartı geciktirmeden sonradan eklenir. Dosya
            // ekli kartlar düzenlenmez: düzenleme ekleri yeniden yüklemek zorunda kalırdı.
            if wants_enrichment(&source) && resolved.attachments.is_empty() {
                spawn_enrichment(Enrichment {
                    ctx: ctx.clone(),
                    client: client.clone(),
                    config: config.clone(),
                    msg: msg.clone(),
                    parsed: parsed.clone(),
                    cache_key: post_cache_key(parsed, engine),
                    source: source.clone(),
                    sensitive_mode: engine.sensitive_mode,
                    channel_nsfw,
                    options: options.clone(),
                    resolved: resolved.clone(),
                    emojis: engine.emojis.clone(),
                    message_id,
                    via: match (delivery, impersonated) {
                        (Some(delivery), _) => SentVia::Interaction {
                            application_id: delivery.application_id,
                            token: delivery.token.clone(),
                        },
                        (None, true) => SentVia::Webhook,
                        (None, false) => SentVia::Channel,
                    },
                });
            }
            let total = started.elapsed();
            crate::telemetry::record(platform_key(parsed.platform), true, total);
            info!(
                "Mesaj Components V2 kart olarak dönüştürüldü ({:?}, taklit: {}, veri {} ms, medya {} ms, gönderim {} ms, toplam {} ms{}): {}",
                parsed.platform,
                impersonated,
                fetched.as_millis(),
                (media_done - fetched).as_millis(),
                (total - media_done).as_millis(),
                total.as_millis(),
                if total > LATENCY_TARGET {
                    " — hedef 1 sn aşıldı"
                } else {
                    ""
                },
                parsed.original_url
            );
            if delivery.is_some() {
                // Etkileşim yanıtı kartın kendisidir: kanal üyeliği olmadığı için reaksiyon
                // eklenemez, ama kart sonraki mesajlarda tanınabilsin diye kaydedilir.
                remember_author(
                    message_id,
                    msg.channel_id,
                    msg.author.id,
                    parsed.original_url.clone(),
                )
                .await;
            } else {
                finish(ctx, msg, config, message_id, &parsed.original_url).await;
            }
            HandleResult::Sent
        }
        Err(err) => {
            error!("Components V2 kartı gönderilemedi: {err}");
            crate::telemetry::record(platform_key(parsed.platform), false, started.elapsed());
            // A lost POST response may already have created a message. Do not resend.
            if err.safe_fallback() {
                HandleResult::Failed
            } else {
                HandleResult::Ambiguous
            }
        }
    }
}

/// Var olan kartın JSON'undan yeniden üretim girdisi: gönderi bağlantısı, kartın üstündeki
/// kullanıcı notu ve kartın gizli (spoiler) olup olmadığı.
///
/// Bağlantı önce kayıttan (`stored`) alınır: özel kartlar (Spotify, Twitch, Letterboxd,
/// Miniflux) `[Link](...)` satırı taşımaz. Bağlantısı kaydedilmemiş eski kartlarda alt
/// bilgideki `[Link](...)` okunur.
fn card_source(card: &serde_json::Value, stored: Option<&str>) -> Option<ParsedPost> {
    // Klasik embed'li kart (mağaza): bileşenlerde yalnız buton satırı var, kart embed'de.
    if let Some(embeds) = card
        .get("embeds")
        .and_then(serde_json::Value::as_array)
        .filter(|embeds| !embeds.is_empty())
    {
        return embed_card_source(card, embeds, stored);
    }
    fn texts<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>, hidden: &mut bool) {
        match value {
            serde_json::Value::Object(map) => {
                if map.get("spoiler") == Some(&serde_json::Value::Bool(true)) {
                    *hidden = true;
                }
                if let Some(content) = map.get("content").and_then(serde_json::Value::as_str) {
                    out.push(content);
                }
                map.values().for_each(|child| texts(child, out, hidden));
            }
            serde_json::Value::Array(items) => {
                items.iter().for_each(|child| texts(child, out, hidden));
            }
            _ => {}
        }
    }

    let components = card.get("components")?.as_array()?;
    let (container, top) = components.split_last()?;
    let mut contents = Vec::new();
    let mut hidden = false;
    texts(container, &mut contents, &mut hidden);
    // `spoiler_wrap` metnin tamamını `||` içine alır; alt bilgi (`-# `) hiç gizlenmez.
    hidden |= contents.iter().any(|text| text.starts_with("||"));
    let url = stored.filter(|url| !url.is_empty()).or_else(|| {
        contents.iter().rev().find_map(|text| {
            let start = text.rfind("[Link](")? + "[Link](".len();
            let end = start + text[start..].find(')')?;
            Some(&text[start..end])
        })
    })?;

    let mut parsed = super::parser::parse_message(url)?;
    parsed.is_spoiler = hidden;
    parsed.user_comment = top
        .iter()
        .filter_map(|component| component.get("content")?.as_str())
        .next()
        .map(str::to_string);
    Some(parsed)
}

/// Embed kartının kaynağı: kart son embed'dir (spoiler'da açıklaması `||` ile başlar). Not mesaj
/// metnidir; 2000 karakteri aşan not kartın üstündeki ilk embed'in açıklamasıdır. Kayıt yoksa
/// link butonun adresidir.
fn embed_card_source(
    card: &serde_json::Value,
    embeds: &[serde_json::Value],
    stored: Option<&str>,
) -> Option<ParsedPost> {
    fn description(embed: &serde_json::Value) -> Option<&str> {
        embed.get("description")?.as_str()
    }
    let button = card
        .get("components")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|row| row.get("components").and_then(serde_json::Value::as_array))
        .flatten()
        .find_map(|component| component.get("url")?.as_str());
    let url = stored.filter(|url| !url.is_empty()).or(button)?;

    let mut parsed = super::parser::parse_message(url)?;
    parsed.is_spoiler = embeds
        .last()
        .and_then(description)
        .is_some_and(|text| text.starts_with("||"));
    parsed.user_comment = card
        .get("content")
        .and_then(serde_json::Value::as_str)
        .filter(|content| !content.trim().is_empty())
        .or_else(|| {
            (embeds.len() > 1)
                .then(|| description(&embeds[0]))
                .flatten()
        })
        .map(str::to_string);
    Some(parsed)
}

/// Gönderilen kartın düzenleneceği yol.
enum SentVia {
    /// `/dönüştür` ya da mesaj komutu: etkileşim yanıtı (`@original`).
    Interaction { application_id: u64, token: String },
    /// Taklit webhook'u ile gönderildi.
    Webhook,
    /// Bot adına kanal mesajı.
    Channel,
}

/// Kart gönderildikten sonra çalışan zenginleştirmenin girdileri (gönderimdeki kararların aynısı).
struct Enrichment {
    ctx: Context,
    client: reqwest::Client,
    config: Config,
    msg: Message,
    parsed: ParsedPost,
    cache_key: String,
    source: std::sync::Arc<BuiltinPost>,
    sensitive_mode: crate::settings::SensitiveMode,
    channel_nsfw: Option<bool>,
    options: render::RenderOptions,
    resolved: render::ResolvedMedia,
    emojis: EmojiSettings,
    message_id: MessageId,
    via: SentVia,
}

/// Ek veriyi arka planda çözer, önbelleği günceller ve kartı yerinde düzenler. Başarısızlık kartı
/// bozmaz: kart ilk gönderildiği hâliyle kalır.
fn spawn_enrichment(job: Enrichment) {
    tokio::spawn(async move {
        let Some(enriched) = enrich(&job.client, &job.source).await else {
            return;
        };
        let changed = card_changed(&job.source, &enriched);
        let enriched = std::sync::Arc::new(enriched);
        // Önbellekte hâlâ aynı gönderi duruyorsa tamamlanmış hâliyle değiştirilir: sonraki paylaşım
        // kartı ilk seferde eksiksiz gönderir. Eksik (önbelleğe alınmamış) sonuç önbelleğe girmez.
        if cache::get(&job.cache_key)
            .await
            .is_some_and(|cached| std::sync::Arc::ptr_eq(&cached, &job.source))
        {
            cache::put(job.cache_key.clone(), enriched.clone()).await;
        }
        if !changed {
            return;
        }
        let post = render::apply_visibility(
            &enriched,
            job.parsed.is_spoiler,
            job.sensitive_mode,
            job.channel_nsfw,
        );
        let sender = match job.via {
            SentVia::Webhook => None,
            _ => Some(job.msg.author.id),
        };
        let mut payload = v2_payload(
            &job.msg,
            &job.parsed,
            &post,
            &job.options,
            &job.resolved,
            &job.emojis,
            None,
            sender,
        );
        // Düzenleme kimseyi yeniden etiketlemez; yine de ping olasılığı tamamen kapatılır.
        payload["allowed_mentions"] = serde_json::json!({ "parse": [] });
        let _card = coordination::lock(format!("refresh:{}", job.message_id)).await;
        match edit_sent_card(&job, &payload).await {
            Ok(()) => debug!(message = %job.message_id, "Kart ek veriyle güncellendi"),
            Err(err) => debug!(message = %job.message_id, "Kart ek veriyle güncellenemedi: {err}"),
        }
    });
}

/// Zenginleştirme kartta görünen bir şeyi değiştirdi mi? Değiştirmediyse kart düzenlenmez (mesajda
/// boş yere "(düzenlendi)" izi kalmasın). Yalnızca `enrich`'in doldurduğu alanlar karşılaştırılır.
fn card_changed(before: &BuiltinPost, after: &BuiltinPost) -> bool {
    after.reply_to != before.reply_to
        || after.thread_position != before.thread_position
        || after.link_preview != before.link_preview
}

/// Gönderilmiş kartı geldiği yoldan yerinde düzenler.
async fn edit_sent_card(
    job: &Enrichment,
    payload: &serde_json::Value,
) -> Result<(), raw::DiscordError> {
    match &job.via {
        SentVia::Interaction {
            application_id,
            token,
        } => raw::edit_interaction_response(&job.client, *application_id, token, payload, &[])
            .await
            .map(|_| ()),
        SentVia::Webhook => {
            let target = webhook_target(&job.ctx, &job.msg).await;
            let hook =
                channel_webhook(&job.ctx, &job.client, &job.config, target.channel_id, false)
                    .await
                    .ok_or(raw::DiscordError::Rejected(404))?;
            raw::edit_message(
                &job.client,
                &webhook_message_url(&hook, job.message_id, target.thread_id),
                None,
                format!("hook_exec:{}", hook.id),
                payload,
                &[],
            )
            .await
            .map(|_| ())
        }
        SentVia::Channel => raw::edit_message(
            &job.client,
            &channel_message_url(job.msg.channel_id, job.message_id),
            Some(&job.config.discord_token),
            format!("channel:{}", job.msg.channel_id),
            payload,
            &[],
        )
        .await
        .map(|_| ()),
    }
}

/// Bot adına gönderilmiş kanal mesajının düzenleme adresi.
fn channel_message_url(channel_id: ChannelId, message_id: MessageId) -> String {
    format!(
        "{}/channels/{}/messages/{}",
        raw::API_BASE,
        channel_id.get(),
        message_id.get()
    )
}

/// Webhook mesajının düzenleme adresi (alt başlıkta `thread_id` ile).
fn webhook_message_url(
    hook: &NamedWebhook,
    message_id: MessageId,
    thread: Option<ChannelId>,
) -> String {
    let mut url = format!(
        "{}/webhooks/{}/{}/messages/{}?with_components=true",
        raw::API_BASE,
        hook.id.get(),
        hook.token,
        message_id.get()
    );
    if let Some(thread) = thread {
        url.push_str(&format!("&thread_id={}", thread.get()));
    }
    url
}

/// Var olan bir kartı güncel veriyle **yerinde** yeniden üretir (Apps → Yenile).
///
/// Mesaj kimliği değişmez: gönderen (taklit adı/avatarı ya da `Gönderen:` etiketi) ve
/// silme yetkisi kaydı olduğu gibi kalır. Önbellek atlanır ki veri tazelensin.
/// Taklit kartının webhook'u artık yoksa kart aynı kimlikle yeniden gönderilir ve eskisi silinir
/// (dönüşteki `bool`). `card` mesajın ham JSON'udur; hata metni yalnızca bot sahibine gösterilir.
pub async fn regenerate(
    ctx: &Context,
    client: &reqwest::Client,
    config: &Config,
    engine: &EngineSettings,
    guild_id: Option<serenity::all::GuildId>,
    card: &serde_json::Value,
) -> Result<(Platform, bool), String> {
    let id_of = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|id| *id != 0)
    };
    let message_id = MessageId::new(id_of(card.get("id")).ok_or("mesaj kimliği okunamadı")?);
    let channel_id =
        ChannelId::new(id_of(card.get("channel_id")).ok_or("kanal kimliği okunamadı")?);
    let webhook_id = id_of(card.get("webhook_id")).map(WebhookId::new);
    let author_id = id_of(card.get("author").and_then(|author| author.get("id")));

    // Aynı kartın iki yenilemesi sırayla yürür: ikisi birden yeniden gönderirse iki kart kalırdı.
    // Sonraki tıklama, kart yeni mesaja taşındıysa aşağıdaki kayıt denetiminde durur.
    let _card = coordination::lock(format!("refresh:{message_id}")).await;
    let bot_id = ctx.cache.current_user().id;
    if !is_native_message(message_id).await
        || (webhook_id.is_none() && author_id != Some(bot_id.get()))
    {
        return Err("Bu mesaj Botgek kartı değil.".into());
    }
    let stored = crate::store::blocking(move || crate::store::card_source_url(message_id)).await;
    let parsed = card_source(card, stored.as_deref())
        .ok_or("Kartta yeniden üretilecek bağlantı bulunamadı.")?;

    cache::forget(&post_cache_key(&parsed, engine)).await;
    let mut msg = Message::default();
    msg.id = message_id;
    msg.channel_id = channel_id;
    msg.guild_id = guild_id;

    let (post, channel_nsfw) = tokio::join!(
        fetch(client, &parsed, engine, config),
        resolve_channel_nsfw(ctx, &msg)
    );
    let post = post.map_err(|err| format!("Gönderi verisi alınamadı: {err}"))?;
    // Yenileme beklenerek yapılır: ek veri (iplik konumu, yanıtlanan gönderi) doğrudan karta girer.
    let post = match enrich(client, &post).await {
        Some(enriched) => std::sync::Arc::new(enriched),
        None => post,
    };
    let post = render::apply_visibility(
        &post,
        parsed.is_spoiler,
        engine.sensitive_mode,
        channel_nsfw,
    );
    let mut options = render::RenderOptions::from_engine(engine, platform_key(parsed.platform));
    options.file_limit = upload_limit(ctx, &msg, None);
    let plan = render::plan_media(&post, &options);
    let resolved = render::resolve_media(client, &post, &plan, &options).await;

    // Taklit kartında ad/avatar mesajda kalır (düzenlemeyle değişmez); bot kartında etiket yeniden yazılır.
    let sender = match webhook_id {
        Some(_) => None,
        None => original_author(message_id).await,
    };
    let payload = v2::build_payload(&v2::V2Card {
        post: &post,
        options: &options,
        resolved: &resolved,
        emojis: &engine.emojis,
        spoiler: parsed.is_spoiler,
        sender,
        user_comment: parsed.user_comment.as_deref(),
        impersonation: None,
        // Düzenleme kimseyi yeniden etiketlemez; yine de ping olasılığı tamamen kapatılır.
        allowed_mentions: Some(serde_json::json!({ "parse": [] })),
    });

    let resent = match webhook_id {
        Some(webhook_id) => {
            let target = webhook_target(ctx, &msg).await;
            let hook = channel_webhook(ctx, client, config, target.channel_id, false)
                .await
                .filter(|hook| hook.id == webhook_id);
            let edited = match hook {
                Some(hook) => {
                    let url = webhook_message_url(&hook, message_id, target.thread_id);
                    raw::edit_message(
                        client,
                        &url,
                        None,
                        format!("hook_exec:{webhook_id}"),
                        &payload,
                        &resolved.attachments,
                    )
                    .await
                }
                // Kartı gönderen webhook silinmiş ya da yenilenmiş: o mesajı artık kimse düzenleyemez.
                None => Err(raw::DiscordError::Rejected(404)),
            };
            match edited {
                Ok(_) => false,
                Err(err) if err.expired_webhook() => {
                    let mut payload = payload;
                    impersonate_like(&mut payload, card, webhook_id);
                    resend_card(ctx, client, config, target, message_id, &payload, &resolved)
                        .await?;
                    true
                }
                Err(err) => return Err(format!("Kart düzenlenemedi: {err}")),
            }
        }
        None => {
            raw::edit_message(
                client,
                &channel_message_url(channel_id, message_id),
                Some(&config.discord_token),
                format!("channel:{channel_id}"),
                &payload,
                &resolved.attachments,
            )
            .await
            .map_err(|err| format!("Kart düzenlenemedi: {err}"))?;
            false
        }
    };
    info!(message = %message_id, resent, "Kart yeniden üretildi: {}", parsed.original_url);
    Ok((parsed.platform, resent))
}

/// Eski webhook kartının görünen adını ve avatarını yeni gönderime taşır. Webhook mesajında
/// `author` taklit edilen kimliktir; avatar CDN'de webhook kimliği altında durur.
fn impersonate_like(
    payload: &mut serde_json::Value,
    card: &serde_json::Value,
    webhook_id: WebhookId,
) {
    let author = &card["author"];
    if let Some(name) = author["username"].as_str() {
        payload["username"] = serde_json::json!(name);
    }
    if let Some(hash) = author["avatar"].as_str() {
        payload["avatar_url"] = serde_json::json!(format!(
            "https://cdn.discordapp.com/avatars/{}/{hash}.png",
            webhook_id.get()
        ));
    }
}

/// Düzenlenemeyen webhook kartını kanalın güncel webhook'uyla aynı kimlikte yeniden gönderir:
/// kayıt (paylaşan, kaynak) yeni mesaja taşınır ve eski kart silinir.
async fn resend_card(
    ctx: &Context,
    client: &reqwest::Client,
    config: &Config,
    target: WebhookTarget,
    old_id: MessageId,
    payload: &serde_json::Value,
    resolved: &render::ResolvedMedia,
) -> Result<(), String> {
    let hook = channel_webhook(ctx, client, config, target.channel_id, true)
        .await
        .ok_or("Kanalda webhook kullanılamıyor (Webhookları Yönet izni gerekir).")?;
    let new_id = raw::execute_webhook(
        client,
        hook.id,
        &hook.token,
        target.thread_id,
        payload,
        &resolved.attachments,
    )
    .await
    .map_err(|err| format!("Kart yeniden gönderilemedi: {err}"))?
    .ok_or("Kart yeniden gönderildi ama kimliği okunamadı.")?;
    crate::store::blocking(move || crate::store::move_card(old_id, new_id)).await;

    target
        .thread_id
        .unwrap_or(target.channel_id)
        .delete_message(&ctx.http, old_id)
        .await
        .map_err(|err| format!("Yeni kart gönderildi ama eskisi silinemedi: {err}"))
}

/// V2 kartı için `allowed_mentions` gövdesi.
///
/// Kart bot adına gönderildiğinde (`tag_sender`) paylaşanın etiketi kartın üstünde `<@id>`
/// olarak durur; **ping atmaması** için izinli kullanıcı listesinden çıkarılır (Discord
/// böylece etiketi düz `@kullanıcı` metni olarak gösterir).
fn card_allowed_mentions(msg: &Message, tag_sender: bool) -> Option<serde_json::Value> {
    let mut value = serde_json::to_value(build_selective_allowed_mentions(msg)).ok()?;
    if !tag_sender {
        return Some(value);
    }

    let author = msg.author.id.to_string();
    if let Some(users) = value
        .get_mut("users")
        .and_then(serde_json::Value::as_array_mut)
    {
        users.retain(|entry| entry.as_str() != Some(author.as_str()));
    }

    Some(value)
}

/// V2 kart gövdesini üretir (yanıt bağlantısı dahil).
///
/// `sender` verilirse kartın üstünde paylaşanın etiketi durur ve [`card_allowed_mentions`]
/// sayesinde ping atmaz; `impersonation` verilirse mesaj kullanıcının adıyla gider (taklit).
#[allow(clippy::too_many_arguments)]
fn v2_payload(
    msg: &Message,
    parsed: &ParsedPost,
    post: &BuiltinPost,
    options: &render::RenderOptions,
    resolved: &render::ResolvedMedia,
    emojis: &EmojiSettings,
    impersonation: Option<&Impersonation>,
    sender: Option<UserId>,
) -> serde_json::Value {
    let mut payload = v2::build_payload(&v2::V2Card {
        post,
        options,
        resolved,
        emojis,
        spoiler: parsed.is_spoiler,
        sender,
        user_comment: parsed.user_comment.as_deref(),
        impersonation,
        allowed_mentions: card_allowed_mentions(msg, sender.is_some()),
    });

    // Yanıt bağlantısı: kullanıcı bir mesaja yanıt verdiyse bot da aynı mesaja yanıt verir.
    if let Some(reference) = reply_reference(msg) {
        payload["message_reference"] = reference;
    }

    payload
}

/// Components V2 kartını gönderir. Taklit istenmişse önce webhook denenir, olmazsa
/// mesaj bot adına gönderilir (kart yine tek parça kalır).
#[allow(clippy::too_many_arguments)]
async fn send_components_v2(
    ctx: &Context,
    msg: &Message,
    client: &reqwest::Client,
    config: &Config,
    parsed: &ParsedPost,
    post: &BuiltinPost,
    options: &render::RenderOptions,
    resolved: &render::ResolvedMedia,
    emojis: &EmojiSettings,
    identity: Option<&Impersonation>,
    warmup: Option<WebhookWarmup>,
    webhook_wait: Duration,
    delivery: Option<&InteractionDelivery>,
) -> Result<(MessageId, bool), raw::DiscordError> {
    let _send = crate::telemetry::PhaseTimer::new(crate::telemetry::Phase::Send);
    // DM/grup DM: bot kanal üyesi olmadığı için kart yalnızca etkileşim yanıtı olarak
    // düzenlenebilir; taklit/webhook yolu kullanılmaz.
    if let Some(delivery) = delivery {
        let payload = v2_payload(
            msg,
            parsed,
            post,
            options,
            resolved,
            emojis,
            None,
            Some(msg.author.id),
        );
        let message_id = raw::edit_interaction_response(
            client,
            delivery.application_id,
            &delivery.token,
            &payload,
            &resolved.attachments,
        )
        .await?;
        return Ok((message_id, false));
    }

    if let Some(identity) = identity {
        // Webhook mesajları Discord'da yanıt olamaz (dokümante edilmemiş alan yok sayılır):
        // bu yüzden webhook denenir; başarısız olursa mesaj bot adına (yanıtla) gönderilir.
        let payload = v2_payload(
            msg,
            parsed,
            post,
            options,
            resolved,
            emojis,
            Some(identity),
            None,
        );
        match send_via_webhook(
            ctx,
            client,
            config,
            msg,
            &payload,
            &resolved.attachments,
            warmup,
            webhook_wait,
        )
        .await
        {
            Ok(message_id) => return Ok((message_id, true)),
            Err(err) if err.safe_fallback() => warn!(
                "Components V2 taklit gönderimi başarısız ({}): {}",
                msg.id, err
            ),
            Err(err) => return Err(err),
        }
    }

    // Kart bot adına gider (taklit kapalı ya da webhook yok): paylaşanın etiketi kartın üstüne
    // konur, böylece linki kimin attığı görünür.
    let payload = v2_payload(
        msg,
        parsed,
        post,
        options,
        resolved,
        emojis,
        None,
        Some(msg.author.id),
    );
    let message_id = raw::send_channel_message(
        client,
        &config.discord_token,
        msg.channel_id,
        &payload,
        &resolved.attachments,
    )
    .await?;
    Ok((message_id, false))
}
/// Mesajda kartın taşımadığı dosya (ek, çıkartma) var mı? Varsa silmek onları geri dönüşsüz yok eder.
fn carries_files(msg: &Message) -> bool {
    !msg.attachments.is_empty() || !msg.sticker_items.is_empty()
}

/// Apps → Sil izni ve "AI tetiklenmesin" kuralı mesaj metninden bağımsız çalışır.
///
/// Silme **arka planda** yapılır: kart kullanıcıya çoktan görünmüştür, bu REST çağrısı dönüşüm
/// süresine eklenmez (ve mesaj işleme döngüsü serbest kalır). Silme,
/// kart gönderildikten **sonra** ve [`DELETE_MIN_AGE`] kadar gecikmeyle yapılır (hayalet
/// mesaj önlemi).
async fn finish(
    ctx: &Context,
    msg: &Message,
    config: &Config,
    message_id: MessageId,
    source_url: &str,
) {
    let delete_original = config.delete_original && !carries_files(msg);
    if delete_original {
        // Kaynak bilerek silinecek: eşleme tutulsaydı silme olayı kartı da götürürdü.
        remember_author(
            message_id,
            msg.channel_id,
            msg.author.id,
            source_url.to_string(),
        )
        .await;
    } else {
        remember_card_for_source(
            message_id,
            msg.channel_id,
            msg.author.id,
            msg.id,
            source_url.to_string(),
        )
        .await;
    }

    if !delete_original {
        return;
    }
    // Kart gönderildi; orijinal mesaj arka planda silinir. Silme yine en az DELETE_MIN_AGE
    // yaşına gelene kadar bekler: gönderenin istemcisi optimistic mesajını eşleştirebilsin.
    let ctx = ctx.clone();
    let msg = msg.clone();
    let source_url = source_url.to_string();
    tokio::spawn(async move {
        let delete_started = std::time::Instant::now();
        let deleted = delete_user_message(&ctx, &msg).await;
        crate::telemetry::record_phase(crate::telemetry::Phase::Delete, delete_started.elapsed());
        // Orijinal kaldı: kart ona bağlanır, yoksa düzenleme ikinci kart üretir, silme kartı bırakır.
        if !deleted {
            remember_card_for_source(
                message_id,
                msg.channel_id,
                msg.author.id,
                msg.id,
                source_url,
            )
            .await;
        }
    });
}

#[cfg(test)]
mod message_tests {
    use super::*;

    #[test]
    fn impersonation_prefers_guild_avatar() {
        let mut msg = Message::default();
        msg.guild_id = Some(serenity::all::GuildId::new(42));
        msg.author.id = UserId::new(7);
        msg.author.avatar = Some("11111111111111111111111111111111".parse().unwrap());

        for (hash, extension) in [
            ("22222222222222222222222222222222", "png"),
            ("a_22222222222222222222222222222222", "gif"),
        ] {
            msg.member = Some(
                serde_json::from_value(serde_json::json!({
                    "nick": "Sunucu adı",
                    "roles": [],
                    "avatar": hash
                }))
                .unwrap(),
            );
            let identity = Impersonation::from_message(&msg);
            assert_eq!(identity.username, "Sunucu adı");
            assert_eq!(
                identity.avatar_url,
                Some(format!(
                    "https://cdn.discordapp.com/guilds/42/users/7/avatars/{hash}.{extension}"
                ))
            );
        }
    }

    #[test]
    fn impersonation_falls_back_to_global_avatar() {
        let mut msg = Message::default();
        msg.guild_id = Some(serenity::all::GuildId::new(42));
        msg.author.id = UserId::new(7);
        msg.author.avatar = Some("11111111111111111111111111111111".parse().unwrap());
        let expected = Some(
            "https://cdn.discordapp.com/avatars/7/11111111111111111111111111111111.png?size=1024"
                .to_string(),
        );
        assert_eq!(Impersonation::from_message(&msg).avatar_url, expected);

        msg.member =
            Some(serde_json::from_value(serde_json::json!({"roles": [], "avatar": null})).unwrap());
        assert_eq!(Impersonation::from_message(&msg).avatar_url, expected);

        msg.member.as_mut().unwrap().avatar =
            Some("22222222222222222222222222222222".parse().unwrap());
        msg.guild_id = None;
        assert_eq!(Impersonation::from_message(&msg).avatar_url, expected);

        msg.author.avatar = None;
        assert_eq!(Impersonation::from_message(&msg).avatar_url, None);
    }

    #[test]
    fn card_is_edited_only_when_enrichment_shows_something_new() {
        let post = BuiltinPost::new(
            Platform::Twitter,
            "https://x.com/a/status/2",
            Author::new("A", "a"),
        );
        let mut after = post.clone();
        // Yalnızca işaret kapandı (ör. iplik tek gönderi): kart düzenlenmez.
        after.thread_lookup = true;
        assert!(!card_changed(&post, &after));

        after.thread_position = Some((2, 4));
        assert!(card_changed(&post, &after));

        let mut after = post.clone();
        let mut parent = BuiltinPost::new(
            Platform::Twitter,
            "https://x.com/b/status/1",
            Author::new("b", "b"),
        );
        let before = {
            let mut before = post.clone();
            before.reply_to = Some(Box::new(parent.clone()));
            before
        };
        parent.text = "üst gönderinin metni".into();
        after.reply_to = Some(Box::new(parent));
        assert!(card_changed(&before, &after));
        assert!(!card_changed(&before, &before));
    }

    #[test]
    fn embed_card_source_keeps_spoiler_and_long_note() {
        let button = serde_json::json!([{"type": 1, "components": [
            {"type": 2, "style": 5, "label": "Amazon'da aç", "url": "https://www.amazon.com.tr/dp/B0HHDWB1JY"}
        ]}]);
        // Uzun not ilk embed'de, gizli kart son embed'de; kayıtlı link yok: buton adresi kullanılır.
        let long = "n".repeat(2500);
        let hidden = serde_json::json!({
            "content": "",
            "embeds": [{"description": long}, {"description": "||**Koltuk**\n3.599,00 TL||"}],
            "components": button,
        });
        let parsed = card_source(&hidden, None).expect("kart çözülmeli");
        assert_eq!(parsed.platform, Platform::Amazon);
        assert!(parsed.original_url.contains("B0HHDWB1JY"));
        assert!(parsed.is_spoiler);
        assert_eq!(parsed.user_comment.as_deref(), Some(long.as_str()));

        // Kısa not mesaj metninde; açık kart.
        let open = serde_json::json!({
            "content": "bak buna",
            "embeds": [{"title": "Koltuk", "description": "# 3.599,00 TL"}],
            "components": button,
        });
        let parsed = card_source(&open, Some("https://www.trendyol.com/a/b-p-1")).unwrap();
        assert_eq!(
            parsed.platform,
            Platform::Trendyol,
            "kayıtlı link önce gelir"
        );
        assert!(!parsed.is_spoiler);
        assert_eq!(parsed.user_comment.as_deref(), Some("bak buna"));
    }

    #[test]
    fn card_source_recovers_link_comment_and_spoiler() {
        let card = serde_json::json!({"components": [
            {"type": 10, "content": "şuna bak"},
            {"type": 17, "components": [
                {"type": 10, "content": "||gizli metin||"},
                {"type": 12, "items": [{"media": {"url": "https://a/b.png"}, "spoiler": true}]},
                {"type": 10, "content": "-# X • [Link](https://x.com/u/status/123) • Gönderen: <@5>"}
            ]}
        ]});
        let parsed = card_source(&card, None).expect("kart çözülmeli");
        assert_eq!(parsed.platform, Platform::Twitter);
        assert!(parsed.original_url.contains("/status/123"));
        assert_eq!(parsed.user_comment.as_deref(), Some("şuna bak"));
        assert!(parsed.is_spoiler);

        let plain = serde_json::json!({"components": [{"type": 17, "components": [
            {"type": 10, "content": "metin"},
            {"type": 10, "content": "-# X • [Link](https://x.com/u/status/123)"}
        ]}]});
        let parsed = card_source(&plain, None).expect("kart çözülmeli");
        assert_eq!(parsed.user_comment, None);
        assert!(!parsed.is_spoiler);
    }

    /// Özel kartlarda `[Link](...)` yok: bağlantı kayıttan gelir. Miniflux başlığı makalenin
    /// kendisine (burada bir Reddit gönderisi) gider; kart yine Miniflux kartı olarak yenilenir.
    #[test]
    fn card_source_prefers_the_stored_link_for_custom_cards() {
        let share = format!("https://miniflux.example.com/share/{}", "a".repeat(40));
        let card = serde_json::json!({"components": [{"type": 17, "components": [
            {"type": 10, "content": "### [Başlık](https://www.reddit.com/r/rust/comments/abc/x/)\n-# Akış"},
            {"type": 1, "components": [{"type": 2, "style": 5, "label": "Makaleyi aç", "url": share}]}
        ]}]});
        assert!(
            card_source(&card, None).is_none(),
            "özel kartta [Link] satırı yok"
        );
        let parsed = card_source(&card, Some(&share)).expect("kayıtlı bağlantı kullanılmalı");
        assert_eq!(parsed.platform, Platform::Miniflux);

        let spotify = serde_json::json!({"components": [{"type": 17, "components": [
            {"type": 10, "content": "### [Şarkı](https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC)"}
        ]}]});
        let parsed = card_source(
            &spotify,
            Some("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"),
        )
        .expect("kayıtlı bağlantı kullanılmalı");
        assert_eq!(parsed.platform, Platform::Spotify);
    }

    /// DELETE_ORIGINAL açıkken bile dosyalı mesaj silinmemeli: kart dosyayı taşımaz.
    #[test]
    fn messages_with_files_are_never_deleted() {
        let mut msg = Message::default();
        assert!(!carries_files(&msg));
        msg.attachments = vec![
            serde_json::from_value(serde_json::json!({
                "id": "1", "filename": "foto.png", "size": 1, "url": "u", "proxy_url": "p"
            }))
            .unwrap(),
        ];
        assert!(carries_files(&msg));
        msg.attachments.clear();
        msg.sticker_items = vec![
            serde_json::from_value(serde_json::json!({
                "id": "1", "name": "s", "format_type": 1
            }))
            .unwrap(),
        ];
        assert!(carries_files(&msg));
    }

    /// Webhook beklemesi 1 saniyelik hedefi **kendi içinde** tutmalı: veri fazı hedefin
    /// içinde bittiyse webhook beklemesi + Discord POST payı kalan bütçeyi aşamaz.
    #[test]
    fn latency_budgets_fit_inside_the_one_second_target() {
        assert!(SEND_RESERVE < LATENCY_TARGET);
        for ms in [0, 300, 650, 750, 1_000, 2_000] {
            let data = Duration::from_millis(ms);
            assert!(webhook_wait(data) <= WEBHOOK_WARMUP_WAIT);
            if data + SEND_RESERVE <= LATENCY_TARGET {
                let full = data + webhook_wait(data) + SEND_RESERVE;
                assert!(
                    full <= LATENCY_TARGET,
                    "veri {ms} ms + webhook + gönderim hedefi aşıyor: {} ms",
                    full.as_millis()
                );
            }
        }
    }

    /// Webhook beklemesi kalan bütçeye göre kısalır; geç kalan veri fazı hiç beklemez.
    #[test]
    fn webhook_wait_shrinks_with_the_remaining_budget() {
        let data = Duration::from_millis(650);
        assert_eq!(webhook_wait(Duration::ZERO), WEBHOOK_WARMUP_WAIT);
        assert!(webhook_wait(data) <= WEBHOOK_WARMUP_WAIT);
        assert!(
            webhook_wait(data) < webhook_wait(data / 2),
            "veri fazı uzadıkça bekleme kısalmalı"
        );
        assert_eq!(webhook_wait(LATENCY_TARGET), Duration::ZERO);
        assert_eq!(webhook_wait(LATENCY_TARGET * 2), Duration::ZERO);
    }

    #[test]
    fn content_requirements_are_isolated_in_the_whole_post_cache_key() {
        let parsed = ParsedPost {
            platform: Platform::Twitter,
            original_url: "https://x.com/test/status/1".to_string(),
            is_spoiler: false,
            user_comment: None,
        };
        let full = EngineSettings::default();
        let mut minimal = full.clone();
        minimal.show_community_note = false;
        minimal.show_metrics = false;
        assert_ne!(
            post_cache_key(&parsed, &full),
            post_cache_key(&parsed, &minimal)
        );
        let minimal_key = post_cache_key(&parsed, &minimal);
        minimal.show_community_note = true;
        assert_ne!(minimal_key, post_cache_key(&parsed, &minimal));
        minimal.show_community_note = false;
        minimal.show_metrics = true;
        assert_ne!(minimal_key, post_cache_key(&parsed, &minimal));

        // Elle seçilen yedek kaynak (vx) ana kaynağın önbelleğini paylaşmaz.
        let alternative = EngineSettings {
            x_alternative_source: true,
            ..EngineSettings::default()
        };
        assert_ne!(
            post_cache_key(&parsed, &full),
            post_cache_key(&parsed, &alternative)
        );
    }

    #[test]
    fn card_signature_recognises_modern_cards() {
        let bot_id = UserId::new(1);
        let user_id = UserId::new(2);

        // Modern kart (Components V2): bot kimliğiyle ve içerik/embed yokluğuyla tanınır.
        assert!(
            has_card_signature(bot_id, false, "", &[], bot_id),
            "botun gönderdiği içeriksiz modern kart tanınmalı"
        );
        assert!(
            !has_card_signature(user_id, true, "", &[], bot_id),
            "rastgele webhook'un içeriksiz mesajı kart sayılmamalı"
        );
        assert!(
            !has_card_signature(bot_id, true, "", &[], bot_id),
            "webhook işaretli mesaj bot kimliğiyle de kart sayılmamalı"
        );

        // Kart olmayanlar: bunlara verilen yanıtlar AI'yı tetikleyebilmeli.
        assert!(
            !has_card_signature(bot_id, false, "Sen ne dedin öyle?", &[], bot_id),
            "botun AI yanıtı kart değildir"
        );
        assert!(!has_card_signature(user_id, false, "merhaba", &[], bot_id));
        assert!(
            !has_card_signature(user_id, true, "duyuru", &[], bot_id),
            "başka bir botun içerikli webhook mesajı kart değildir"
        );
    }

    #[tokio::test]
    async fn card_messages_are_recognised_without_any_registry_entry() {
        let bot_id = UserId::new(1);
        let user_id = UserId::new(2);
        let webhook_id = WebhookId::new(77);

        // Components V2 bayrağı olan bot kartı, kart kaydı hiç olmasa bile tanınmalı
        // (AI tetiklenmemesi bu sayede garanti).
        let card_id = MessageId::new(9_001);
        let card = components_v2_message_fixture(card_id, bot_id, "", vec![], None);
        assert!(
            !is_native_message(card_id).await,
            "bu kimlik için kayıt yok"
        );
        assert!(
            is_card_message(&card, bot_id).await,
            "içeriksiz modern kart tanınmalı"
        );

        // İçeriksiz bot mesajı Components V2 bayrağı taşımıyorsa kart değildir.
        let empty_bot = message_fixture(MessageId::new(9_007), bot_id, "", vec![], None);
        assert!(!is_card_message(&empty_bot, bot_id).await);

        // Kayıtsız bir webhook'un içeriksiz Components V2 mesajı kart sayılamaz; başka
        // entegrasyonların boş mesajları AI yanıtlarını susturmamalıdır.
        let impersonated = components_v2_message_fixture(
            MessageId::new(9_002),
            user_id,
            "",
            vec![],
            Some(webhook_id),
        );
        assert!(!is_card_message(&impersonated, bot_id).await);

        // Bayraksız boş webhook mesajı da kart değildir.
        let empty_webhook =
            message_fixture(MessageId::new(9_003), user_id, "", vec![], Some(webhook_id));
        assert!(!is_card_message(&empty_webhook, bot_id).await);

        // Kalıcı kayıt da tanımayı sağlar (kart kaydı kalıcıdır, yeniden başlatmada kaybolmaz).
        let recorded_id = MessageId::new(9_004);
        let recorded =
            message_fixture(recorded_id, user_id, "eski biçim", vec![], Some(webhook_id));
        assert!(!is_card_message(&recorded, bot_id).await);
        remember_author(recorded_id, ChannelId::new(5), user_id, String::new()).await;
        assert!(is_card_message(&recorded, bot_id).await);

        // Botun AI yanıtı ve kullanıcı mesajı kart değildir (AI tetiklenebilmeli).
        let ai_reply = message_fixture(
            MessageId::new(9_005),
            bot_id,
            "Evet, haklısın.",
            vec![],
            None,
        );
        assert!(!is_card_message(&ai_reply, bot_id).await);
        let user_message = message_fixture(MessageId::new(9_006), user_id, "merhaba", vec![], None);
        assert!(!is_card_message(&user_message, bot_id).await);
    }

    /// Alt başlıklarda (thread) ve forum gönderilerinde taklit webhook'u **üst kanalda**
    /// tutulur; mesaj `thread_id` ile alt başlığa gönderilir. Discord alt başlıklarda webhook
    /// oluşturmayı desteklemediği için (forum gönderileri de birer alt başlıktır) hedefin üst
    /// kanal olması gerekir; aksi hâlde taklit gönderimi reddedilip kart bot adına gidiyordu.
    #[test]
    fn webhook_target_moves_threads_to_the_parent_channel() {
        let parent = ChannelId::new(100);
        let thread = ChannelId::new(200);

        for kind in [
            ChannelType::NewsThread,
            ChannelType::PublicThread,
            ChannelType::PrivateThread,
        ] {
            assert_eq!(
                WebhookTarget::new(thread, kind, Some(parent)),
                WebhookTarget {
                    channel_id: parent,
                    thread_id: Some(thread)
                },
                "alt başlıkta webhook üst kanalda olmalı ({kind:?})"
            );
        }

        // Forum gönderileri `PublicThread` olarak gelir: webhook forum kanalında, mesaj gönderide.
        let forum = ChannelId::new(300);
        assert_eq!(
            WebhookTarget::new(thread, ChannelType::PublicThread, Some(forum)),
            WebhookTarget {
                channel_id: forum,
                thread_id: Some(thread)
            }
        );

        // Normal kanallar (metin, duyuru, kategori, forum, ses): hedef kanalın kendisi.
        for kind in [
            ChannelType::Text,
            ChannelType::News,
            ChannelType::Category,
            ChannelType::Forum,
            ChannelType::Voice,
        ] {
            assert_eq!(
                WebhookTarget::new(parent, kind, Some(ChannelId::new(1))),
                WebhookTarget {
                    channel_id: parent,
                    thread_id: None
                },
                "normal kanalda hedef kanalın kendisi olmalı ({kind:?})"
            );
        }

        // Üst kanalı bilinmeyen alt başlıkta eski davranış korunur (kanalın kendisi denenir).
        assert_eq!(
            WebhookTarget::new(thread, ChannelType::PublicThread, None),
            WebhookTarget {
                channel_id: thread,
                thread_id: None
            }
        );
    }

    /// Discord gateway gövdesini taklit eden test mesajı.
    fn message_fixture(
        id: MessageId,
        author_id: UserId,
        content: &str,
        embeds: Vec<Embed>,
        webhook_id: Option<WebhookId>,
    ) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": id.get().to_string(),
            "channel_id": "5",
            "author": {
                "id": author_id.get().to_string(),
                "username": "Botgek",
                "discriminator": "0001",
                "avatar": null,
                "bot": true
            },
            "webhook_id": webhook_id.map(|id| id.get().to_string()),
            "content": content,
            "timestamp": "2026-09-27T12:00:00.000000+00:00",
            "edited_timestamp": null,
            "tts": false,
            "mention_everyone": false,
            "mentions": [],
            "mention_roles": [],
            "attachments": [],
            "embeds": embeds,
            "pinned": false,
            "type": 0
        }))
        .expect("mesaj çözümlenmeli")
    }

    /// Components V2 bayrağı taşıyan test mesajı.
    fn components_v2_message_fixture(
        id: MessageId,
        author_id: UserId,
        content: &str,
        embeds: Vec<Embed>,
        webhook_id: Option<WebhookId>,
    ) -> Message {
        let mut message = message_fixture(id, author_id, content, embeds, webhook_id);
        message.flags = Some(serenity::all::MessageFlags::from_bits_retain(
            v2::COMPONENTS_V2_FLAG,
        ));
        message
    }

    #[test]
    fn webhook_names_are_sanitized_for_discord_rules() {
        assert_eq!(sanitize_webhook_name("  Eray  "), "Eray");
        assert_eq!(sanitize_webhook_name("@eray"), "eray");
        assert_eq!(sanitize_webhook_name(""), "Botgek");
        assert_eq!(sanitize_webhook_name("   "), "Botgek");
        assert_eq!(sanitize_webhook_name("Discord Clyde"), "D!scord C!yde");
        assert_eq!(sanitize_webhook_name("DISCORD CLYDE"), "D!scord C!yde");
        assert_eq!(sanitize_webhook_name("everyone"), "Botgek");
        assert_eq!(sanitize_webhook_name("@here"), "Botgek");
        assert_eq!(sanitize_webhook_name("User#1234:dev`"), "User1234dev");
        assert_eq!(sanitize_webhook_name(&"a".repeat(120)).chars().count(), 80);
    }

    #[test]
    fn bot_cards_do_not_ping_the_sender() {
        let mut message = message_fixture(MessageId::new(1), UserId::new(42), "link", vec![], None);
        // Discord kullanıcının kendini etiketlediği mesajlarda yazar `mentions` içinde gelir.
        message.mentions = vec![
            serde_json::from_value(serde_json::json!({
                "id": "42",
                "username": "eray",
                "discriminator": "0001",
                "avatar": null
            }))
            .expect("kullanıcı çözümlenmeli"),
        ];

        // Kart bot adına gidiyorsa etiket ping atmaz (yalnızca düz `@kullanıcı` görünür).
        let tagged = card_allowed_mentions(&message, true).unwrap();
        assert_eq!(
            tagged["users"],
            serde_json::json!([]),
            "paylaşan pinglenmemeli"
        );

        // Taklit (webhook) akışında kartın üstünde etiket yok → liste değişmez.
        let plain = card_allowed_mentions(&message, false).unwrap();
        assert_eq!(plain["users"], serde_json::json!(["42"]));
    }

    #[tokio::test]
    async fn remembered_authors_can_be_queried() {
        let message_id = MessageId::new(777);
        assert_eq!(original_author(message_id).await, None);
        remember_author(
            message_id,
            ChannelId::new(5),
            UserId::new(42),
            String::new(),
        )
        .await;
        assert_eq!(original_author(message_id).await, Some(UserId::new(42)));
        assert!(is_native_message(message_id).await);

        // Kayıt silinince kart tanıma da düşer (Apps → Sil ile kart silindiğinde kullanılır).
        forget_author(message_id).await;
        assert_eq!(original_author(message_id).await, None);
        assert!(!is_native_message(message_id).await);
    }

    #[test]
    fn replies_keep_the_reply_context_instead_of_impersonating() {
        let mut engine = EngineSettings::default();

        assert!(
            should_impersonate(&engine, false),
            "yanıt değilse taklit kullanılır"
        );
        assert!(
            !should_impersonate(&engine, true),
            "yanıt olarak atılan link bot adına gönderilir (webhook yanıt veremez)"
        );

        // Ayar kapatılırsa yanıtlarda da taklit kullanılır (yanıt bağlantısı kaybolur).
        engine.impersonate_skip_replies = false;
        assert!(should_impersonate(&engine, true));

        // Taklit tamamen kapalıysa her durumda bot mesajı gider.
        engine.impersonate_user = false;
        assert!(!should_impersonate(&engine, false));
        assert!(!should_impersonate(&engine, true));
    }

    #[test]
    fn translation_cache_keys_separate_english_override() {
        let parsed = super::super::parser::parse_message("https://x.com/kullanici/status/1")
            .expect("X bağlantısı çözümlenmeli");

        let mut engine = EngineSettings::default();
        let normal = post_cache_key(&parsed, &engine);
        engine.translate_english = true;
        let interaction = post_cache_key(&parsed, &engine);

        assert_ne!(
            normal, interaction,
            "İngilizce çeviri istisnası ayrı önbellek anahtarı kullanmalı"
        );
    }
}
