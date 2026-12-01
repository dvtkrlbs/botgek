//! YouTube topluluk gönderisi: gönderi sayfasının sunucu tarafında gömdüğü `ytInitialData`
//! içindeki `backstagePostRenderer` okunur (oturum gerektirmez). Kanal adı/kullanıcı adı,
//! bağlantıları korunmuş metin, beğeni sayısı, görsel/çoklu görsel, paylaşılan video ve anket
//! seçenekleri karta taşınır.
//!
//! Sayfa `hl=en` ile istenir: beğeni ve tarih metinleri İngilizce biçimde okunur. YouTube yalnızca
//! göreli tarih verir (`4 days ago`); kartın göreli zamanı bundan türetilir. Gönderi okunamazsa
//! (üyelere özel, kaldırılmış) sayfanın genel önizlemesine düşülür.
//!
//! **Video** (`watch?v=`, `shorts/`, `youtu.be/`): 5 dakika ve altıysa kendi barındırdığımız
//! cobalt'tan sesli MP4 olarak çekilir, belleğe alınmadan Zipline'a aktarılır ve kart Zipline
//! adresinden oynar (Reddit videoları gibi). Uzun videolar, canlı yayınlar ya da cobalt/Zipline
//! tanımlı değilse hata dönülür: orijinal mesaja dokunulmaz, Discord kendi oynatıcısını gösterir.

use std::time::Duration;

use serde_json::{Value, json};
use tracing::debug;

use super::render::escape_markdown;
use super::{Author, BuiltinPost, Media, MediaKind, preview};
use crate::converters::parser::{ParsedPost, Platform};

const YOUTUBE: &str = "https://www.youtube.com";
/// Kartta en fazla gösterilecek görsel (Discord medya galerisi sınırı).
const MAX_IMAGES: usize = 10;
/// Kartta gösterilecek en geniş görsel sürümü (piksel).
const MAX_IMAGE_WIDTH: u64 = 2048;
/// Bu süreyi (saniye) aşan videolar dönüştürülmez.
const MAX_VIDEO_SECS: u64 = 300;
/// İndirme adresinin gelmesi. cobalt hemen verir; yt-dlp servisi (`deploy/ytdlp`) videoyu önce
/// indirir (ölçülen 1080p: 8–13 sn) ve indirmeleri sıraya koyar.
const COBALT_TIMEOUT: Duration = Duration::from_secs(120);
/// cobalt → Zipline aktarımı. Ölçülen: 1080p 3,5 dk (93 MB) yerel ağda ~7 sn.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);
/// Zipline'daki video bu süre yeniden kullanılır; dosya 30 günde silinir
/// ([`super::zipline::RETENTION`]), son gün eski kartlar bozulmasın diye bir gün pay bırakılır.
const REUSE_SECS: i64 = 29 * 86_400;

/// Topluluk gönderisini ya da kısa videoyu çeker ve karta dönüştürür.
pub async fn fetch(
    client: &reqwest::Client,
    parsed: &ParsedPost,
    cobalt: Option<&url::Url>,
) -> Result<BuiltinPost, String> {
    if let Some(id) = video_id(&parsed.original_url) {
        return fetch_video(client, &id, cobalt).await;
    }
    let Some(id) = post_id(&parsed.original_url) else {
        return preview::fetch(parsed, Platform::YouTube).await;
    };
    let page = format!("{YOUTUBE}/post/{id}?hl=en&gl=US");
    let result = super::get_text(client, &page)
        .await
        .and_then(|html| post_from_html(&id, &html, crate::utils::unix_secs() as i64));
    match result {
        Ok(post) => Ok(post),
        Err(reason) => {
            debug!("YouTube topluluk gönderisi okunamadı, genel önizlemeye düşülüyor: {reason}");
            preview::fetch(parsed, Platform::YouTube).await
        }
    }
}

/// `https://www.youtube.com/post/{id}` (ayrıştırıcının kanonik biçimi) → id.
fn post_id(url: &str) -> Option<String> {
    let id = url.strip_prefix(YOUTUBE)?.strip_prefix("/post/")?;
    let valid = (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then(|| id.to_string())
}

/// `https://www.youtube.com/watch?v={id}` (ayrıştırıcının video biçimi) → 11 karakterlik id.
fn video_id(url: &str) -> Option<String> {
    let id = url.strip_prefix(YOUTUBE)?.strip_prefix("/watch?v=")?;
    let valid = id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    valid.then(|| id.to_string())
}

async fn fetch_video(
    client: &reqwest::Client,
    id: &str,
    cobalt: Option<&url::Url>,
) -> Result<BuiltinPost, String> {
    let cobalt = cobalt.ok_or("COBALT_URL tanımlı değil")?;
    if super::zipline::domain().is_none() {
        return Err("YouTube videosu için Zipline gerekli".into());
    }
    let html = super::get_text(client, &format!("{YOUTUBE}/watch?v={id}&hl=en&gl=US")).await?;
    let (mut post, duration) = video_from_html(id, &html)?;
    let source = format!("youtube:{id}");
    let now = crate::utils::unix_secs() as i64;
    let key = source.clone();
    let reused =
        crate::store::blocking(move || crate::store::hosted_video(&key, now - REUSE_SECS)).await;
    let url = match reused {
        Some(url) => url,
        None => {
            // Zipline'ın dosya sınırını (200 MB) aşan nadir videoda hata döner; Discord'un oynatıcısı kalır.
            let url = host_video(client, cobalt, id).await?;
            let stored = url.clone();
            crate::store::blocking(move || {
                crate::store::remember_hosted_video(&source, &stored, now, now - REUSE_SECS)
            })
            .await;
            url
        }
    };
    post.media.push(Media {
        alt: None,
        kind: MediaKind::Video,
        url,
        poster: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
        width: None,
        height: None,
        duration: Some(duration),
    });
    Ok(post)
}

/// cobalt'tan videonun indirme adresini alır ve dosyayı Zipline'a aktarır.
async fn host_video(
    client: &reqwest::Client,
    cobalt: &url::Url,
    id: &str,
) -> Result<String, String> {
    let reply: Value = client
        .post(cobalt.clone())
        .header("accept", "application/json")
        .json(&json!({ "url": format!("{YOUTUBE}/watch?v={id}"), "videoQuality": "1080" }))
        .timeout(COBALT_TIMEOUT)
        .send()
        .await
        .map_err(|err| format!("cobalt isteği başarısız: {err}"))?
        .json()
        .await
        .map_err(|err| format!("cobalt yanıtı çözülemedi: {err}"))?;
    let download = match reply.get("status").and_then(Value::as_str) {
        Some("tunnel" | "redirect") => reply.get("url").and_then(Value::as_str),
        _ => None,
    }
    .ok_or_else(|| {
        let code = str_at(&reply, &["error", "code"]).unwrap_or("bilinmeyen yanıt");
        format!("cobalt videoyu vermedi: {code}")
    })?;
    let source = client
        .get(download)
        .timeout(TRANSFER_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|err| format!("cobalt indirmesi başarısız: {err}"))?;
    super::zipline::upload_stream(
        client,
        source,
        &format!("{id}.mp4"),
        "video/mp4",
        TRANSFER_TIMEOUT,
    )
    .await
}

/// İzleme sayfasındaki `ytInitialPlayerResponse` (başlık, süre, kanal, izlenme, tarih) ve
/// `ytInitialData` (kanal avatarı, beğeni) → video medyası henüz eklenmemiş kart ve süre.
fn video_from_html(id: &str, html: &str) -> Result<(BuiltinPost, u64), String> {
    let player = embedded_json(html, "var ytInitialPlayerResponse = ")
        .ok_or("ytInitialPlayerResponse bulunamadı")?;
    let status = str_at(&player, &["playabilityStatus", "status"]).unwrap_or_default();
    if status != "OK" {
        return Err(format!("video oynatılamıyor: {status}"));
    }
    let details = player.get("videoDetails").ok_or("videoDetails yok")?;
    let duration: u64 = str_at(details, &["lengthSeconds"])
        .and_then(|secs| secs.parse().ok())
        .unwrap_or(0);
    // Süresi 0 olan canlı yayındır.
    if !(1..=MAX_VIDEO_SECS).contains(&duration) {
        return Err(format!(
            "video {duration} sn; yalnızca {MAX_VIDEO_SECS} sn ve altı dönüştürülür"
        ));
    }

    let micro = player.pointer("/microformat/playerMicroformatRenderer");
    let handle = micro
        .and_then(|m| str_at(m, &["ownerProfileUrl"]))
        .and_then(|url| url.split_once("/@"))
        .map(|(_, handle)| urlencoding::decode(handle).unwrap_or_default().into_owned())
        .unwrap_or_default();
    let name = str_at(details, &["author"]).unwrap_or_default();
    let mut author = Author::new(name.trim(), handle.as_str());
    let channel_id = str_at(details, &["channelId"]).filter(|channel| {
        channel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    author.profile_url = if !handle.is_empty() {
        url::Url::parse(&format!("{YOUTUBE}/@{handle}"))
            .ok()
            .map(String::from)
    } else {
        channel_id.map(|channel| format!("{YOUTUBE}/channel/{channel}"))
    };
    let data = initial_data(html);
    author.avatar = data
        .as_ref()
        .and_then(|data| find(data, "videoOwnerRenderer"))
        .and_then(|owner| best_thumbnail(owner.get("thumbnail")));

    let mut post = BuiltinPost::new(Platform::YouTube, format!("{YOUTUBE}/watch?v={id}"), author);
    post.title = str_at(details, &["title"])
        .map(clean)
        .filter(|title| !title.trim().is_empty());
    post.created_at = micro
        .and_then(|m| str_at(m, &["publishDate"]))
        .and_then(super::parse_timestamp);
    post.stats.views = str_at(details, &["viewCount"]).and_then(|views| views.parse().ok());
    post.stats.likes = data
        .as_ref()
        .and_then(|data| find(data, "likeButtonViewModel"))
        .and_then(|like| find(like, "buttonViewModel"))
        .and_then(|button| button.get("title").and_then(Value::as_str))
        .and_then(super::parse_compact_count)
        .unwrap_or(0);
    Ok((post, duration))
}

/// Sayfadaki `var ytInitialData = {...};` nesnesini okur.
fn initial_data(html: &str) -> Option<Value> {
    embedded_json(html, "var ytInitialData = ")
}

/// Sayfada `marker` ardından gelen JSON nesnesi. Nesnenin sonu JSON çözücüyle bulunur: metin
/// içinde geçen `;</script>` değeri erken kesmez.
fn embedded_json(html: &str, marker: &str) -> Option<Value> {
    let start = html.find(marker)? + marker.len();
    serde_json::Deserializer::from_str(&html[start..])
        .into_iter::<Value>()
        .next()?
        .ok()
}

/// Ağaçtaki ilk `key` değerini derinlik öncelikli arar.
fn find<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|child| find(child, key))),
        Value::Array(items) => items.iter().find_map(|child| find(child, key)),
        _ => None,
    }
}

fn str_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(value, |node, key| node.get(key))?
        .as_str()
}

/// `{runs: [{text}]}` ya da `{simpleText}` biçimindeki düz metin.
fn plain(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(text) = value.get("simpleText").and_then(Value::as_str) {
        return text.to_string();
    }
    value
        .get("runs")
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter_map(|run| run.get("text").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default()
}

/// Yönlendirme/bahsetme işaretleri (`\u{202a}@kanal\u{202c}`) kartta görünmez karakter bırakır.
fn clean(text: &str) -> String {
    text.chars()
        .filter(|ch| !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{200e}' | '\u{200f}'))
        .collect()
}

/// Metin parçasının hedef bağlantısı: dış bağlantılar YouTube'un `redirect?q=` sarmalayıcısından
/// çıkarılır, iç bağlantılar (kanal, hashtag, video) tam adrese çevrilir.
fn run_link(run: &Value) -> Option<String> {
    let endpoint = run.get("navigationEndpoint")?;
    if let Some(url) = str_at(endpoint, &["urlEndpoint", "url"]) {
        let target = url::Url::parse(url)
            .ok()
            .filter(|u| u.host_str() == Some("www.youtube.com") && u.path() == "/redirect")
            .and_then(|u| {
                u.query_pairs()
                    .find(|(key, _)| key == "q")
                    .map(|(_, v)| v.into_owned())
            })
            .unwrap_or_else(|| url.to_string());
        return (target.starts_with("https://") || target.starts_with("http://")).then_some(target);
    }
    let path = str_at(endpoint, &["commandMetadata", "webCommandMetadata", "url"])?;
    (path.starts_with('/') && !path.starts_with("//")).then(|| format!("{YOUTUBE}{path}"))
}

/// Gönderi metni: bağlantılı parçalar Markdown bağlantısı, kalanlar kaçırılmış düz metindir.
fn content_markdown(content: Option<&Value>) -> String {
    let Some(runs) = content
        .and_then(|c| c.get("runs"))
        .and_then(Value::as_array)
    else {
        return preview::escape_preview_markdown(&plain(content));
    };
    let mut out = String::new();
    for run in runs {
        let text = clean(run.get("text").and_then(Value::as_str).unwrap_or_default());
        // Adres Markdown'a kaçışsız girer; `link_url` parantez ve köşeli ayraçları kodlar.
        let link = run_link(run).and_then(|url| url::Url::parse(&url).ok());
        match link {
            // Adresin kendisi yazılıysa Discord onu zaten bağlantı yapar.
            Some(url) if text.trim().starts_with("http") => out.push_str(&preview::link_url(&url)),
            Some(url) if !text.trim().is_empty() => out.push_str(&format!(
                "[{}]({})",
                escape_markdown(text.trim()),
                preview::link_url(&url)
            )),
            _ => out.push_str(&escape_run(&text)),
        }
    }
    out.trim().to_string()
}

/// Metin parçasını kaçırır. `escape_preview_markdown` kenar boşluklarını kırptığı için
/// kullanılmaz: parçalar arasındaki boşluklar (`watch ` + `@kanal`) korunmalıdır.
fn escape_run(text: &str) -> String {
    let text: String = text
        .chars()
        .filter(|ch| !ch.is_control() || *ch == '\n')
        .collect();
    escape_markdown(
        &text
            .replace('@', "@\u{200b}")
            .replace('<', "‹")
            .replace('>', "›"),
    )
}

/// Küçük resim listesindeki (küçükten büyüğe sıralı) en büyük görsel; liste 4500 px'e kadar
/// çıktığı için 2048 px'i aşmayan sonuncu seçilir. Protokolsüz adresler `https:` ile tamamlanır.
fn best_thumbnail(value: Option<&Value>) -> Option<String> {
    let thumbs: Vec<(u64, &str)> = value?
        .get("thumbnails")?
        .as_array()?
        .iter()
        .filter_map(|thumb| {
            let url = thumb.get("url").and_then(Value::as_str)?;
            Some((thumb.get("width").and_then(Value::as_u64).unwrap_or(0), url))
        })
        .collect();
    let url = thumbs
        .iter()
        .rev()
        .find(|(width, _)| *width <= MAX_IMAGE_WIDTH)
        .or(thumbs.last())?
        .1;
    let url = if url.starts_with("//") {
        format!("https:{url}")
    } else {
        url.to_string()
    };
    let host = url::Url::parse(&url).ok()?.host_str()?.to_string();
    let trusted = url.starts_with("https://")
        && ["ggpht.com", "googleusercontent.com", "ytimg.com"]
            .iter()
            .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    trusted.then_some(url)
}

fn image(url: String) -> Media {
    Media {
        alt: None,
        kind: MediaKind::Image,
        url,
        poster: None,
        width: None,
        height: None,
        duration: None,
    }
}

/// `4 days ago`, `1 month ago (edited)` → yaklaşık unix zamanı.
fn relative_time(text: &str, now: i64) -> Option<i64> {
    let mut words = text.split_whitespace();
    let amount: i64 = words.next()?.parse().ok()?;
    let unit = words.next()?.trim_end_matches('s');
    let seconds = match unit {
        "second" => 1,
        "minute" => 60,
        "hour" => 3_600,
        "day" => 86_400,
        "week" => 7 * 86_400,
        "month" => 30 * 86_400,
        "year" => 365 * 86_400,
        _ => return None,
    };
    (words.next() == Some("ago")).then(|| now - amount * seconds)
}

/// Beğeni düğmesinin erişilebilirlik metni tam sayıyı taşır
/// (`Like this post along with 4,347 other people`); yoksa kısaltılmış `4.3K` okunur.
fn like_count(post: &Value) -> u64 {
    let label = str_at(
        post,
        &[
            "actionButtons",
            "commentActionButtonsRenderer",
            "likeButton",
            "toggleButtonRenderer",
            "accessibilityData",
            "accessibilityData",
            "label",
        ],
    )
    .unwrap_or_default();
    let digits: String = label.chars().filter(char::is_ascii_digit).collect();
    digits
        .parse()
        .ok()
        .or_else(|| super::parse_compact_count(&plain(post.get("voteCount"))))
        .unwrap_or(0)
}

/// Ekler: görsel(ler) galeriye girer; paylaşılan video ve anket metne eklenir.
fn attachment(post: &Value, media: &mut Vec<Media>, blocks: &mut Vec<String>) {
    let Some(attachment) = post.get("backstageAttachment") else {
        return;
    };
    if let Some(images) = attachment
        .get("postMultiImageRenderer")
        .and_then(|r| r.get("images"))
        .and_then(Value::as_array)
    {
        media.extend(
            images
                .iter()
                .filter_map(|img| best_thumbnail(find(img, "image")))
                .take(MAX_IMAGES)
                .map(image),
        );
    } else if let Some(single) = attachment.get("backstageImageRenderer") {
        media.extend(best_thumbnail(single.get("image")).map(image));
    } else if let Some(video) = attachment.get("videoRenderer") {
        let id = video
            .get("videoId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            let title = clean(&plain(video.get("title")));
            let title = if title.trim().is_empty() {
                "Video".to_string()
            } else {
                escape_markdown(title.trim())
            };
            let mut line = format!("▶️ [{title}]({YOUTUBE}/watch?v={id})");
            let length = plain(video.get("lengthText"));
            if !length.is_empty() {
                line.push_str(&format!(" `{}`", length.replace('`', "")));
            }
            blocks.push(line);
            media.extend(best_thumbnail(video.get("thumbnail")).map(image));
        }
    } else if let Some(poll) = attachment.get("pollRenderer") {
        let choices: Vec<String> = poll
            .get("choices")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|choice| clean(&plain(choice.get("text"))))
            .filter(|text| !text.trim().is_empty())
            .map(|text| format!("▫️ {}", escape_markdown(text.trim())))
            .collect();
        if !choices.is_empty() {
            let mut block = choices.join("\n");
            let votes = plain(poll.get("totalVotes"));
            if !votes.is_empty() {
                block.push_str(&format!("\n-# 📊 {}", escape_markdown(&votes)));
            }
            blocks.push(block);
        }
    }
}

fn post_from_html(id: &str, html: &str, now: i64) -> Result<BuiltinPost, String> {
    let data = initial_data(html).ok_or("ytInitialData bulunamadı")?;
    let post = find(&data, "backstagePostRenderer").ok_or("topluluk gönderisi bulunamadı")?;

    let name = clean(&plain(post.get("authorText")));
    let channel_path = str_at(
        post,
        &["authorEndpoint", "browseEndpoint", "canonicalBaseUrl"],
    )
    .filter(|path| path.starts_with('/') && !path.starts_with("//"));
    let handle = channel_path
        .and_then(|path| path.strip_prefix("/@"))
        .unwrap_or_default();
    let mut author = Author::new(name.trim(), urlencoding::decode(handle).unwrap_or_default());
    author.avatar = best_thumbnail(post.get("authorThumbnail"));
    author.profile_url = channel_path.map(|path| format!("{YOUTUBE}{path}"));

    let mut built = BuiltinPost::new(Platform::YouTube, format!("{YOUTUBE}/post/{id}"), author);
    let mut blocks = Vec::new();
    let text = content_markdown(post.get("contentText"));
    if !text.is_empty() {
        blocks.push(text);
    }
    attachment(post, &mut built.media, &mut blocks);
    if blocks.is_empty() && built.media.is_empty() {
        return Err("topluluk gönderisi boş".into());
    }
    built.text = blocks.join("\n\n");
    built.created_at = relative_time(&plain(post.get("publishedTimeText")), now);
    built.stats.likes = like_count(post);
    built.extra_label = Some("Community".into());
    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_793_000_000;

    /// Canlı sayfadan kısaltılmış `backstagePostRenderer` (çoklu görsel + bahsetme + bağlantı).
    const PAGE: &str = r#"<script>var ytInitialData = {"contents":{"x":[{"backstagePostThreadRenderer":{"post":{"backstagePostRenderer":{
        "postId":"UgkxYyo1fnjWfHtrybG1kENO14IS9HH8eJvP",
        "authorText":{"runs":[{"text":"YouTube"}]},
        "authorThumbnail":{"thumbnails":[{"url":"//yt3.googleusercontent.com/a=s32"},{"url":"//yt3.googleusercontent.com/a=s76"}]},
        "authorEndpoint":{"browseEndpoint":{"browseId":"UCBR8-60-B28hp2BmDPdntcQ","canonicalBaseUrl":"/@YouTube"}},
        "contentText":{"runs":[
            {"text":"creators on *Jeopardy!* \n\nwatch "},
            {"text":"[LRE]@MichelleKhare[PDF]","navigationEndpoint":{"commandMetadata":{"webCommandMetadata":{"url":"/channel/UCGGZ_POGmIWG1pQXTDzQv-g"}}}},
            {"text":" at "},
            {"text":"https://jeopardy.com/yt","navigationEndpoint":{"urlEndpoint":{"url":"https://www.youtube.com/redirect?event=backstage&q=https%3A%2F%2Fjeopardy.com%2Fyt"}}},
            {"text":" ;</script> stays text"}]},
        "backstageAttachment":{"postMultiImageRenderer":{"images":[
            {"backstageImageRenderer":{"image":{"thumbnails":[{"url":"https://yt3.ggpht.com/one=s288"},{"url":"https://yt3.ggpht.com/one=s2048"}]}}},
            {"backstageImageRenderer":{"image":{"thumbnails":[{"url":"https://yt3.ggpht.com/two=s2048"}]}}},
            {"backstageImageRenderer":{"image":{"thumbnails":[{"url":"https://evil.example/three.jpg"}]}}}]}},
        "publishedTimeText":{"runs":[{"text":"9 days ago"}]},
        "voteCount":{"simpleText":"2.3K"},
        "actionButtons":{"commentActionButtonsRenderer":{"likeButton":{"toggleButtonRenderer":{
            "accessibilityData":{"accessibilityData":{"label":"Like this post along with 2,389 other people"}}}}}}
    }}}}]}};</script>"#;

    /// Canlı izleme sayfasından kısaltılmış `ytInitialPlayerResponse` + `ytInitialData`.
    const WATCH: &str = r#"<script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"OK"},
        "videoDetails":{"videoId":"dQw4w9WgXcQ","title":"Rick Astley - Never Gonna Give You Up","lengthSeconds":"213",
            "channelId":"UCuAXFkgsw1L7xaCfnd5JJOw","author":"Rick Astley","viewCount":"1842781866","isLiveContent":false},
        "microformat":{"playerMicroformatRenderer":{"publishDate":"2009-10-24T23:57:33-07:00",
            "ownerProfileUrl":"http://www.youtube.com/@RickAstleyYT"}}};</script>
        <script>var ytInitialData = {"contents":{"x":[{"videoOwnerRenderer":{"thumbnail":{"thumbnails":[
            {"url":"https://yt3.ggpht.com/av=s88","width":88},{"url":"https://yt3.ggpht.com/av=s176","width":176}]}}},
            {"likeButtonViewModel":{"toggleButtonViewModel":{"toggleButtonViewModel":{"defaultButtonViewModel":
            {"buttonViewModel":{"iconName":"LIKE","title":"19M"}}}}}}]}};</script>"#;

    #[test]
    fn video_id_comes_from_the_canonical_watch_url() {
        assert_eq!(
            video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(video_id("https://www.youtube.com/watch?v=short"), None);
        assert_eq!(video_id("https://www.youtube.com/post/Ugkx_a-1"), None);
    }

    #[test]
    fn short_video_page_becomes_a_card_without_media_yet() {
        let (post, duration) = video_from_html("dQw4w9WgXcQ", WATCH).unwrap();
        assert_eq!(duration, 213);
        assert_eq!(post.url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(
            post.title.as_deref(),
            Some("Rick Astley - Never Gonna Give You Up")
        );
        assert_eq!(post.author.name, "Rick Astley");
        assert_eq!(post.author.handle, "RickAstleyYT");
        assert_eq!(
            post.author.profile_url.as_deref(),
            Some("https://www.youtube.com/@RickAstleyYT")
        );
        assert_eq!(
            post.author.avatar.as_deref(),
            Some("https://yt3.ggpht.com/av=s176")
        );
        assert_eq!(post.created_at, Some(1_256_453_853));
        assert_eq!(post.stats.views, Some(1_842_781_866));
        assert_eq!(post.stats.likes, 19_000_000);
        assert!(post.media.is_empty());
    }

    #[test]
    fn long_live_and_unplayable_videos_are_refused() {
        for (from, to) in [
            (r#""lengthSeconds":"213""#, r#""lengthSeconds":"301""#),
            (r#""lengthSeconds":"213""#, r#""lengthSeconds":"0""#),
            (r#""status":"OK""#, r#""status":"LOGIN_REQUIRED""#),
        ] {
            assert!(
                video_from_html("dQw4w9WgXcQ", &WATCH.replace(from, to)).is_err(),
                "{to}"
            );
        }
        let edge = WATCH.replace(r#""lengthSeconds":"213""#, r#""lengthSeconds":"300""#);
        assert!(video_from_html("dQw4w9WgXcQ", &edge).is_ok());
    }

    #[test]
    fn post_id_comes_from_the_canonical_url() {
        assert_eq!(
            post_id("https://www.youtube.com/post/Ugkx_a-1").as_deref(),
            Some("Ugkx_a-1")
        );
        assert_eq!(post_id("https://www.youtube.com/post/a%2Fb"), None);
        assert_eq!(post_id("https://www.youtube.com/watch?v=abc"), None);
    }

    #[test]
    fn community_post_becomes_a_full_card() {
        // Bahsetmeyi saran yön işaretleri kaynakta görünmez karakter olarak bırakılmaz.
        let page = PAGE
            .replace("[LRE]", "\u{202a}")
            .replace("[PDF]", "\u{202c}");
        let post = post_from_html("UgkxYyo1fnjWfHtrybG1kENO14IS9HH8eJvP", &page, NOW).unwrap();
        assert_eq!(
            post.url,
            "https://www.youtube.com/post/UgkxYyo1fnjWfHtrybG1kENO14IS9HH8eJvP"
        );
        assert_eq!(post.author.name, "YouTube");
        assert_eq!(post.author.handle, "YouTube");
        assert_eq!(
            post.author.profile_url.as_deref(),
            Some("https://www.youtube.com/@YouTube")
        );
        assert_eq!(
            post.author.avatar.as_deref(),
            Some("https://yt3.googleusercontent.com/a=s76")
        );
        assert_eq!(
            post.text,
            "creators on \\*Jeopardy!\\* \n\nwatch \
             [@MichelleKhare](https://www.youtube.com/channel/UCGGZ_POGmIWG1pQXTDzQv-g) at \
             https://jeopardy.com/yt ;‹/script› stays text"
        );
        assert_eq!(post.stats.likes, 2389);
        assert_eq!(post.created_at, Some(NOW - 9 * 86_400));
        let urls: Vec<_> = post.media.iter().map(|m| m.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://yt3.ggpht.com/one=s2048",
                "https://yt3.ggpht.com/two=s2048"
            ],
            "güvenilmeyen ana bilgisayar atlanır"
        );
    }

    #[test]
    fn video_and_poll_attachments_are_rendered_as_text() {
        let video = serde_json::json!({"backstageAttachment":{"videoRenderer":{
            "videoId":"dQw4w9WgXcQ","title":{"runs":[{"text":"Never [Gonna]"}]},
            "lengthText":{"simpleText":"3:33"},
            "thumbnail":{"thumbnails":[{"url":"https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"}]}}}});
        let (mut media, mut blocks) = (Vec::new(), Vec::new());
        attachment(&video, &mut media, &mut blocks);
        assert_eq!(
            blocks,
            ["▶️ [Never \\[Gonna\\]](https://www.youtube.com/watch?v=dQw4w9WgXcQ) `3:33`"]
        );
        assert_eq!(media.len(), 1);

        let poll = serde_json::json!({"backstageAttachment":{"pollRenderer":{
            "choices":[{"text":{"runs":[{"text":"Yes"}]}},{"text":{"runs":[{"text":"No"}]}}],
            "totalVotes":{"simpleText":"12K votes"}}}});
        let (mut media, mut blocks) = (Vec::new(), Vec::new());
        attachment(&poll, &mut media, &mut blocks);
        assert_eq!(blocks, ["▫️ Yes\n▫️ No\n-# 📊 12K votes"]);
        assert!(media.is_empty());
    }

    #[test]
    fn relative_time_and_like_fallbacks() {
        assert_eq!(relative_time("1 hour ago", NOW), Some(NOW - 3_600));
        assert_eq!(
            relative_time("2 weeks ago (edited)", NOW),
            Some(NOW - 14 * 86_400)
        );
        assert_eq!(relative_time("4 gün önce", NOW), None);
        let post = serde_json::json!({"voteCount":{"simpleText":"4.3K"}});
        assert_eq!(like_count(&post), 4_300);
    }

    #[test]
    fn pages_without_a_post_are_errors() {
        assert!(post_from_html("x", "<html></html>", NOW).is_err());
        assert!(post_from_html("x", "var ytInitialData = {\"a\":1};", NOW).is_err());
    }

    #[tokio::test]
    #[ignore = "requires live YouTube access; run explicitly"]
    async fn live_community_post() {
        let url = "https://www.youtube.com/post/UgkxYyo1fnjWfHtrybG1kENO14IS9HH8eJvP".to_string();
        let parsed = ParsedPost {
            platform: Platform::YouTube,
            is_spoiler: false,
            user_comment: None,
            original_url: url,
        };
        let post = fetch(&reqwest::Client::new(), &parsed, None)
            .await
            .expect("gönderi okunmalı");
        println!("{post:#?}");
        assert_eq!(post.author.handle, "YouTube");
        assert!(post.stats.likes > 0);
        assert!(!post.media.is_empty());
    }
}
