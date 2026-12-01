//! Reddit (v.redd.it) videolarını **sesli tek MP4**'e birleştirir.
//!
//! Reddit video ve sesi ayrı akışlarda tutar: `CMAF_{h}.m3u8/mp4` **video-only**, `CMAF_AUDIO_*`
//! **ses-only**. Projede **ffmpeg yok**; bu yüzden birleştirme, saf Rust **`hls-transmux`** ile
//! **yeniden kodlama yapılmadan** (örnekler opak kalır, yalnızca konteyner yeniden yazılır)
//! yapılır: master playlist çözülür, video ve ses medya playlist'leri **iki ayrı girdi** olarak
//! (`MultiTrackInputs::with_audio`) tek oturuma verilir ve çıktı tek MP4 olur.
//!
//! Kaynaklar (master playlist + parçalar) v.redd.it CDN'inden **kimliksiz** erişilebilir; ek
//! proxy gerekmez. HTTP, kendi `reqwest` istemcimizle sağlanır (`Source` uygulaması): böylece
//! crate'in opsiyonel `default-source` özelliği kapalı kalır ve ikinci bir `reqwest` sürümü
//! indirilmez.
//!
//! Birleştirme **yalnızca video ek olarak gönderilecekken** çağrılır (`attach_videos`); sığmazsa
//! ya da hata olursa çağıran taraf sessiz kart videosuna düşer.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use hls_transmux::crypto::key::{
    KeyClock, KeyFuture, KeyProvider, KeyRequest, KeyResolution, KeySession, KeySessionOptions,
};
use hls_transmux::playlist::{InputId, PlaylistContext, parse_playlist_snapshot};
use hls_transmux::{
    ByteRange, ContinuousError, ContinuousInput, ContinuousLimits, ContinuousOptions,
    ContinuousWait, EmbeddedAudio, Error as HlsError, MultiTrackInputs, MultiTrackSession,
    OutputFormat, Source, SourceLocation, TextResource, TrackMetadata,
};
use tracing::{debug, warn};
use url::Url;

use super::media::MediaFile;
use super::{REQUEST_TIMEOUT, USER_AGENT};

/// Tek bir parça (segment) okuması için üst sınır: 16 MB.
///
/// HLS parçaları genelde birkaç yüz KB'dir; BYTERANGE kullanılmayan listelerde parça tek dosyanın
/// tamamı olabilir — bu yüzden kart medya sınırından (`MAX_BODY_BYTES` = 2 MB) geniş tutulur.
const MAX_PART_BYTES: usize = 16 * 1024 * 1024;
/// Oturum kuyruğundaki en fazla parça (video + ses); boyut ve süre bütçesi asıl sınırı koyar.
const MAX_QUEUED_SEGMENTS: usize = 2048;
/// En küçük varyant dışındakilerin payı: iki üst kaliteden sonra en küçüğe bütçenin üçte biri kalır.
const UPPER_VARIANT_BUDGET: Duration = Duration::from_millis(1_666);
const MERGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Birleştirmeler arasında v.redd.it bağlantısının havuzda tutulduğu süre.
const MERGE_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
static MERGE_SLOTS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(2)));

/// `v.redd.it/{id}/...` bağlantısından video kimliğini çıkarır (`4ilyyn689buh1` gibi). Yorumlara
/// gömülü videolar `v.redd.it/link/{gönderi}/asset/{id}/...` altında durur; kimlik o zaman bu
/// yolun tamamıdır, master playlist de aynı klasörde bulunur.
fn video_id_from_url(url: &str) -> Option<String> {
    let rest = url.split("v.redd.it/").nth(1)?;
    let path = rest.split(['?', '#']).next()?;
    let segments: Vec<&str> = path.split('/').collect();
    let id_len = match segments.as_slice() {
        ["link", _, "asset", _, ..] => 4,
        _ => 1,
    };
    let id = segments.get(..id_len)?;
    id.iter()
        .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| id.join("/"))
}

/// Video kimliğinden HLS master playlist bağlantısını üretir.
fn master_playlist_url(video_id: &str) -> String {
    format!("https://v.redd.it/{video_id}/HLSPlaylist.m3u8")
}

/// Master playlist'ten seçilebilir bir varyant.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Variant {
    /// Bildirilen bant genişliği (bps) — yüksekten düşüğe sıralama için kullanılır.
    bandwidth: u64,
    /// Video medya playlist adresi (master'a göre göreli olabilir).
    video: String,
    /// Bu varyantın `AUDIO="grup"` eşleşmesinden bulunan ses medya playlist adresi.
    audio: Option<String>,
}

/// `KEY=VALUE,KEY="VALUE"` biçimindeki HLS özniteliklerini çözer.
fn parse_attributes(input: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut key = String::new();
    let mut value = String::new();
    let mut in_quotes = false;
    let mut reading_key = true;

    for ch in input.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                if !key.trim().is_empty() {
                    map.insert(key.trim().to_string(), value.trim().to_string());
                }
                key.clear();
                value.clear();
                reading_key = true;
            }
            '=' if reading_key && !in_quotes => reading_key = false,
            _ if reading_key => key.push(ch),
            _ => value.push(ch),
        }
    }
    if !key.trim().is_empty() {
        map.insert(key.trim().to_string(), value.trim().to_string());
    }

    map
}

/// HLS **master** playlist'ini çözümler.
///
/// Reddit sesi ayrı rendition olarak verir (`#EXT-X-MEDIA:TYPE=AUDIO`); bu yüzden
/// `EXT-X-STREAM-INF` satırındaki `AUDIO="grup"` değeri ilgili ses playlist'ine eşlenir.
fn parse_master_playlist(text: &str) -> Vec<Variant> {
    let mut audio_groups: HashMap<String, String> = HashMap::new();
    let mut variants: Vec<Variant> = Vec::new();
    let mut pending: Option<(u64, Option<String>)> = None;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(attributes) = line.strip_prefix("#EXT-X-MEDIA:") {
            let parsed = parse_attributes(attributes);
            if parsed.get("TYPE").map(String::as_str) == Some("AUDIO")
                && let (Some(group), Some(uri)) = (parsed.get("GROUP-ID"), parsed.get("URI"))
            {
                audio_groups.insert(group.clone(), uri.clone());
            }
            continue;
        }

        if let Some(attributes) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let parsed = parse_attributes(attributes);
            let bandwidth = parsed
                .get("BANDWIDTH")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            pending = Some((bandwidth, parsed.get("AUDIO").cloned()));
            continue;
        }

        if line.starts_with('#') {
            continue;
        }

        // Varyant URI'si `EXT-X-STREAM-INF` satırından sonraki ilk yorum olmayan satırdır.
        if let Some((bandwidth, audio_group)) = pending.take() {
            let audio = audio_group.and_then(|group| audio_groups.get(&group).cloned());
            variants.push(Variant {
                bandwidth,
                video: line.to_string(),
                audio,
            });
        }
    }

    variants
}

/// Denenecek varyant sırası: en yüksek, orta ve en düşük kalite (yinelenen adresler atılır).
///
/// Böylece yüksek kalite Discord ek limitini aşarsa doğrudan en düşüğe düşmek yerine ara
/// çözünürlük denenir. Son basamak **toplam** bant genişliği en düşük eşleşmedir: Reddit aynı
/// videoyu iki ses kalitesiyle listeler ve en düşük video 128 kbps sesle sınırı aşabilir
/// (ölçülen: 5,5 dk'lık videoda 220p + 128k = 10,2 MB, 220p + 64k = 7,45 MB).
fn variant_ladder(variants: &[Variant]) -> Vec<&Variant> {
    let mut sorted: Vec<&Variant> = variants.iter().collect();
    sorted.sort_by_key(|a| std::cmp::Reverse(a.bandwidth));
    let Some(&lowest) = sorted.last() else {
        return sorted;
    };
    sorted.dedup_by(|a, b| a.video == b.video);

    let mut ladder: Vec<&Variant> = Vec::new();
    for candidate in [sorted[0], sorted[sorted.len() / 2], lowest] {
        if !ladder
            .iter()
            .any(|existing| existing.video == candidate.video && existing.audio == candidate.audio)
        {
            ladder.push(candidate);
        }
    }
    ladder
}

/// Medya playlist'indeki `#EXTINF` sürelerinin toplamı (saniye).
fn playlist_duration_secs(text: &str) -> f64 {
    text.lines()
        .filter_map(|line| line.trim().strip_prefix("#EXTINF:"))
        .filter_map(|rest| rest.split(',').next()?.trim().parse::<f64>().ok())
        .filter(|secs| secs.is_finite() && *secs > 0.0)
        .sum()
}

/// Playlist'in `BYTERANGE` uzunluklarının toplamı (init parçası dahil): indirilecek gerçek bayt.
/// Parçalar ayrı dosyaysa (`BYTERANGE` yoksa) `None`.
fn playlist_bytes(text: &str) -> Option<u64> {
    let lengths: Vec<u64> = text
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            let range = match line.strip_prefix("#EXT-X-BYTERANGE:") {
                Some(range) => range,
                None => {
                    let map = line.strip_prefix("#EXT-X-MAP:")?;
                    let (_, rest) = map.split_once("BYTERANGE=\"")?;
                    rest.split('"').next()?
                }
            };
            range.split('@').next()?.trim().parse().ok()
        })
        .collect();
    (!lengths.is_empty()).then(|| lengths.iter().sum())
}

/// `BANDWIDTH` (bps) ve süreden tahmini çıktı boyutu (bayt).
fn estimated_bytes(bandwidth_bps: u64, duration_secs: f64) -> u64 {
    (bandwidth_bps as f64 / 8.0 * duration_secs) as u64
}

/// Konumdan URL üretir (yerel dosya konumları desteklenmez).
fn location_url(location: &SourceLocation) -> Result<Url, HlsError> {
    match location {
        SourceLocation::Url(url)
            if url.scheme() == "https"
                && url.host_str() == Some("v.redd.it")
                && url.username().is_empty()
                && url.password().is_none()
                && url.port_or_known_default() == Some(443) =>
        {
            Ok(url.clone())
        }
        SourceLocation::Url(_) => Err(HlsError::InvalidInput(
            "Reddit media must stay on v.redd.it".into(),
        )),
        SourceLocation::File(path) => Err(HlsError::InvalidInput(format!(
            "yerel dosya konumu desteklenmiyor: {}",
            path.display()
        ))),
    }
}

/// Bayt aralıklı playlist'te dosyanın bir kez bütün indirileceği en büyük boyut. Parçalar tek
/// dosyanın ardışık aralıklarıdır; her biri ayrı istekle alınınca 83+83 parçalı 5,5 dk'lık video
/// 5 sn'lik birleştirme bütçesini aşıyordu. Daha büyük dosya parça parça istenir (bellekte dosya
/// ve çıktı birlikte durur). Hedef boyutun en büyüğü (Zipline sınırı) kadardır: seçilen kalite
/// her zaman tek seferde iner.
const WHOLE_FILE_MAX_BYTES: usize = super::zipline::MAX_BYTES as usize;

/// Bir dosyanın tek seferlik bütün indirmesi; `None` = indirilemedi ya da çok büyük.
type WholeFile = Arc<tokio::sync::OnceCell<Option<Arc<Vec<u8>>>>>;

/// Botun kendi `reqwest` istemcisini kullanan `Source` uygulaması. Bir birleştirme işi boyunca
/// yaşar; bütün indirilen dosyalar işle birlikte bırakılır.
#[derive(Debug)]
struct ReqwestSource {
    client: reqwest::Client,
    files: std::sync::Mutex<HashMap<Url, WholeFile>>,
}

impl ReqwestSource {
    fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            files: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Dosyayı bir kez bütün indirir; eşzamanlı parça istekleri aynı indirmeyi bekler.
    async fn whole_file(&self, url: &Url) -> Option<Arc<Vec<u8>>> {
        let cell = self
            .files
            .lock()
            .ok()?
            .entry(url.clone())
            .or_default()
            .clone();
        cell.get_or_init(|| async {
            let response = self
                .client
                .get(url.clone())
                .header("user-agent", USER_AGENT)
                .header("accept", "*/*")
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await
                .ok()
                .filter(|response| response.status().is_success())?;
            read_limited(response, WHOLE_FILE_MAX_BYTES)
                .await
                .ok()
                .map(Arc::new)
        })
        .await
        .clone()
    }
}

impl fmt::Display for ReqwestSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("reqwest")
    }
}

impl Source for ReqwestSource {
    fn read_text<'a>(
        &'a self,
        location: &'a SourceLocation,
    ) -> Pin<Box<dyn Future<Output = Result<TextResource, HlsError>> + Send + 'a>> {
        Box::pin(async move {
            let url = location_url(location)?;
            let content = super::get_text(&self.client, url.as_str())
                .await
                .map_err(HlsError::Http)?;
            Ok(TextResource {
                content,
                location: SourceLocation::Url(url),
            })
        })
    }

    fn read_bytes<'a>(
        &'a self,
        location: &'a SourceLocation,
        range: Option<&'a ByteRange>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, HlsError>> + Send + 'a>> {
        Box::pin(async move {
            let url = location_url(location)?;
            if let Some(range) = range
                && let Some(file) = self.whole_file(&url).await
            {
                let slice = usize::try_from(range.offset)
                    .ok()
                    .zip(usize::try_from(range.length).ok())
                    .and_then(|(start, length)| file.get(start..start.checked_add(length)?));
                if let Some(slice) = slice {
                    let bytes = slice.to_vec();
                    return Ok(neutralize_sample_group_boxes(&bytes).unwrap_or(bytes));
                }
            }
            let mut request = self
                .client
                .get(url.clone())
                .header("user-agent", USER_AGENT)
                .header("accept", "*/*")
                .timeout(REQUEST_TIMEOUT);
            if let Some(range) = range {
                request = request.header(
                    "range",
                    format!(
                        "bytes={}-{}",
                        range.offset,
                        range.offset + range.length.saturating_sub(1)
                    ),
                );
            }

            let response = request
                .send()
                .await
                .map_err(|err| HlsError::Http(format!("{url}: {err}")))?;
            if !response.status().is_success() {
                return Err(HlsError::Http(format!("{url}: {}", response.status())));
            }

            let bytes = read_limited(response, MAX_PART_BYTES).await?;
            // Reddit'in AAC parçalarındaki `sbgp`(roll) kutuları motorun "resource-only" profiline
            // takılır; kutu **silinmez**, aynı boyutta `free` kutusuna çevrilir (bkz.
            // `neutralize_sample_group_boxes`): dönen bayt sayısı istenen aralıkla birebir aynı kalmalı.
            Ok(neutralize_sample_group_boxes(&bytes).unwrap_or(bytes))
        })
    }
}

/// fMP4 kutusu başlığını okur: (boyut, tip). Geçersiz/taşan kutuda `None`.
fn read_box(data: &[u8], offset: usize) -> Option<(usize, [u8; 4])> {
    let header = data.get(offset..offset.checked_add(8)?)?;
    let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if size < 8 || offset.checked_add(size)? > data.len() {
        return None;
    }
    Some((size, [header[4], header[5], header[6], header[7]]))
}

/// `sbgp`/`sgpd` (örnek grubu) kutularını **bayt sayısını değiştirmeden** `free` kutusuna çevirir.
///
/// `hls-transmux` "resource-only" profilinde örnek grubu kutularını kabul etmez; Reddit'in **AAC**
/// parçaları `sbgp`(**roll**) taşır (video parçalarında yoktur), bu yüzden parça doğrulamada
/// reddedilir. Roll grubu yalnızca kodek primerleme ipucudur: kutu etkisizleştirilirken örnek
/// verisi hiç değişmez.
///
/// Kutu **silinemez**, yalnızca türü değiştirilebilir:
/// - Reddit video ve sesi artık tek dosyada `#EXT-X-BYTERANGE` ile sunuyor; motor, istenen
///   aralığın **tam olarak** aynı sayıda baytla dönmesini şart koşuyor. Silme kısa yanıt üretir
///   ve motor birleştirmeyi `InvalidRange` ile düşürür (sahada görülen hata).
/// - Silme ayrıca `moof`/`traf` boyutlarını ve `trun.data_offset` alanlarını kaydırır; tüm
///   offset'lerin yeniden hesaplanması gerekirdi.
///
/// ISO-BMFF'te `free` kutusu yok sayılır: yalnızca 4 baytlık kutu türü değişir; kutu boyutları,
/// örnek verisi ve tüm offset'ler aynı kalır. Değişiklik gerekmiyorsa ya da yapı beklenmedikse
/// `None` döner (çağıran özgün baytları kullanır).
fn neutralize_sample_group_boxes(data: &[u8]) -> Option<Vec<u8>> {
    // Önce yalnızca taranır: video parçaları (en büyük trafik) hiç kopyalanmaz, çünkü onlarda
    // örnek grubu kutusu yoktur.
    let mut groups: Vec<usize> = Vec::new();
    let mut cursor = 0;
    while cursor < data.len() {
        let (size, kind) = read_box(data, cursor)?;
        if &kind == b"moof" {
            let moof_end = cursor + size;
            let mut pos = cursor + 8;
            while pos < moof_end {
                let (child_size, child_kind) = read_box(data, pos)?;
                if pos + child_size > moof_end {
                    return None;
                }
                if &child_kind == b"traf" {
                    let traf_end = pos + child_size;
                    let mut inner = pos + 8;
                    while inner < traf_end {
                        let (inner_size, inner_kind) = read_box(data, inner)?;
                        if inner + inner_size > traf_end {
                            return None;
                        }
                        if &inner_kind == b"sbgp" || &inner_kind == b"sgpd" {
                            groups.push(inner);
                        }
                        inner += inner_size;
                    }
                } else if &child_kind == b"sbgp" || &child_kind == b"sgpd" {
                    groups.push(pos);
                }
                pos += child_size;
            }
        }
        cursor += size;
    }

    if groups.is_empty() {
        return None;
    }
    let mut output = data.to_vec();
    for offset in groups {
        output
            .get_mut(offset + 4..offset + 8)?
            .copy_from_slice(b"free");
    }
    Some(output)
}

/// Yanıt gövdesini sınırlı okuyup ham baytları döner.
async fn read_limited(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>, HlsError> {
    if let Some(len) = response.content_length()
        && len > max as u64
    {
        return Err(HlsError::InvalidInput(format!(
            "yanıt çok büyük: {len} bayt"
        )));
    }
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| HlsError::Http(err.to_string()))?
    {
        if body.len() + chunk.len() > max {
            return Err(HlsError::InvalidInput("parça boyutu sınırı aşıldı".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Crate hatalarını tek biçime indirger (yalnızca loglanır; akışı bozmaz).
fn hls_err<E: fmt::Debug>(err: E) -> HlsError {
    HlsError::InvalidInput(format!("{err:?}"))
}

/// Motor hatalarını, tanılamayı **kaybetmeden** çevirir.
///
/// `ContinuousError`'ın `Debug` çıktısı bilinçli olarak yalnızca tür ve parça yuvasını yazar;
/// asıl neden `resource_error()` içindedir (kaynak türü, parça adresi, HTTP/doğrulama hatası).
/// Bu ayrıntı loglanmazsa saha teşhisi "continuous session Resource" satırından öteye geçmez.
fn engine_err(err: ContinuousError) -> HlsError {
    let mut detail = format!("{err:?}");
    if let Some(resource) = err.resource_error() {
        detail.push_str(&format!(" | kaynak türü: {:?}", resource.kind()));
        if let Some(resource) = resource.resource() {
            detail.push_str(&format!(" | konum: {}", resource.location().diagnostic()));
        }
        if let Some(cause) = resource.raw_cause() {
            detail.push_str(&format!(" | neden: {cause}"));
        }
    }
    if let Some(cause) = err.raw_cause() {
        detail.push_str(&format!(" | neden: {cause}"));
    }
    HlsError::InvalidInput(detail)
}

/// Şifreleme yok: Reddit akışları şifresizdir, anahtar hiçbir zaman sağlanmaz.
struct NoKeys;

impl KeyProvider for NoKeys {
    fn resolve(&self, _request: KeyRequest) -> KeyFuture<KeyResolution> {
        Box::pin(async { KeyResolution::Unavailable })
    }
}

/// Anahtar ömrü hesabı için saat (şifresiz içerikte kullanılmaz).
struct Clock;

impl KeyClock for Clock {
    fn now(&self) -> u64 {
        0
    }
}

/// Motorun beklemeleri için basit uyutucu (çok-izli oturumda **zorunludur**, aksi halde motor
/// `InvalidOptions` döner).
struct Waiter;

impl ContinuousWait for Waiter {
    fn wait(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(duration))
    }
}

/// Birleştirme oturumunun seçenekleri.
///
/// Kuyruk sınırı video ve ses parçalarının **toplamına** uygulanır. Varsayılan 128 parça, 4 sn'lik
/// parçalarla ~4 dakikadan uzun videoda ses izini `WouldBlock` ile reddettirip videoyu sessiz bırakıyordu.
fn session_options() -> ContinuousOptions {
    let limits = ContinuousLimits::default().with_queue(MAX_QUEUED_SEGMENTS, 4 * 1024 * 1024);
    // Çok-izli oturumda `waiter` zorunludur (aksi halde motor `InvalidOptions` döner).
    ContinuousOptions::default()
        .with_limits(limits)
        .with_waiter(Arc::new(Waiter), Duration::from_secs(30))
}

/// Reddit videosunu **sesli** tek MP4'e birleştirir.
///
/// `hls-transmux`'ın future'ları `Send` **değildir**; bu yüzden birleştirme, kendi current-thread
/// Tokio runtime'ına sahip kalıcı iş parçacığında ([`MERGE_WORKER`]) yürütülür ve sonuç kanalla
/// geri taşınır — böylece çağıran taraf (serenity olay döngüsü) `Send` kalır.
///
/// Master playlist çözülür; en yüksek → orta → en düşük kalite sırasıyla denenir ve Discord ek
/// limitine (`max_bytes`) sığan ilk sonuç döner. Herhangi bir hata `None` döner: çağıran taraf
/// sessiz kart videosuna (Reddit'in video-only mp4'ü) düşer, akış bozulmaz.
pub async fn merge(client: &reqwest::Client, video_url: &str, max_bytes: u64) -> Option<MediaFile> {
    let video_id = video_id_from_url(video_url)?;
    // Çağıranın istemcisi kullanılmaz: birleştirme kendi runtime'ında yürür (bağlantı havuzu
    // runtime'a bağlıdır), ayrıca burada yalnızca v.redd.it'e izin veren yönlendirme kuralı gerekir.
    let _ = client;
    // Reject overload rather than creating an unbounded queue of merge jobs.
    let permit = MERGE_SLOTS.clone().try_acquire_owned().ok()?;

    let (reply, receiver) = tokio::sync::oneshot::channel();
    let (cancel, cancelled) = tokio::sync::oneshot::channel::<()>();
    let _cancel_on_drop = cancel;
    MERGE_WORKER
        .as_ref()?
        .send(MergeJob {
            video_id,
            max_bytes,
            permit,
            cancelled,
            reply,
        })
        .ok()?;

    receiver.await.ok().flatten()
}

/// Kalıcı birleştirme iş parçacığına gönderilen iş.
struct MergeJob {
    video_id: String,
    max_bytes: u64,
    /// İş bitene kadar [`MERGE_SLOTS`] yuvasını tutar.
    permit: tokio::sync::OwnedSemaphorePermit,
    /// Çağıran vazgeçerse (kart bütçesi doldu) kapanır ve iş iptal edilir.
    cancelled: tokio::sync::oneshot::Receiver<()>,
    reply: tokio::sync::oneshot::Sender<Option<MediaFile>>,
}

/// Birleştirmeleri yürüten **tek, kalıcı** iş parçacığı.
///
/// `hls-transmux`'ın future'ları `Send` olmadığından birleştirmeler kendi current-thread
/// runtime'ında `spawn_local` ile yürür. Runtime ve istemci kalıcı olduğu için v.redd.it
/// bağlantısı birleştirmeler arasında havuzda kalır: her videoda iş parçacığı + runtime +
/// istemci kurup soğuk TLS el sıkışması ödenmez. İş parçacığı kurulamazsa `None` döner ve
/// [`merge`] sessiz videoya düşer.
static MERGE_WORKER: LazyLock<Option<tokio::sync::mpsc::UnboundedSender<MergeJob>>> =
    LazyLock::new(spawn_merge_worker);

/// v.redd.it'ten başka hosta yönlendirmeyi izlemeyen birleştirme istemcisi.
fn merge_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .tls_backend_rustls()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 3
                || attempt.url().host_str() != Some("v.redd.it")
                || attempt.url().scheme() != "https"
            {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        // Yanıt vermeyen bir CDN düğümü 5 sn'lik birleştirme bütçesinin tamamını bağlantı kurmaya harcamasın.
        .connect_timeout(MERGE_CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .pool_idle_timeout(MERGE_POOL_IDLE_TIMEOUT)
        .tcp_nodelay(true)
        .build()
        .ok()
}

fn spawn_merge_worker() -> Option<tokio::sync::mpsc::UnboundedSender<MergeJob>> {
    let (sender, mut jobs) = tokio::sync::mpsc::unbounded_channel::<MergeJob>();
    std::thread::Builder::new()
        .name("reddit-merge".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                warn!("Reddit birleştirme runtime'ı kurulamadı; videolar sessiz gönderilecek");
                return;
            };
            let Some(client) = runtime.block_on(async { merge_client() }) else {
                warn!("Reddit birleştirme istemcisi kurulamadı; videolar sessiz gönderilecek");
                return;
            };
            let local = tokio::task::LocalSet::new();
            local.block_on(&runtime, async move {
                while let Some(job) = jobs.recv().await {
                    let client = client.clone();
                    tokio::task::spawn_local(async move {
                        let MergeJob {
                            video_id,
                            max_bytes,
                            permit,
                            cancelled,
                            reply,
                        } = job;
                        let _permit = permit;
                        let merged = cancellable_merge(
                            cancelled,
                            super::render::VIDEO_MERGE_BUDGET,
                            merge_inner(&client, &video_id, max_bytes),
                        )
                        .await;
                        let _ = reply.send(merged);
                    });
                }
            });
        })
        .ok()?;
    Some(sender)
}

async fn cancellable_merge(
    cancelled: tokio::sync::oneshot::Receiver<()>,
    budget: Duration,
    work: impl Future<Output = Option<MediaFile>>,
) -> Option<MediaFile> {
    tokio::select! {
        _ = cancelled => None,
        result = tokio::time::timeout(budget, work) => result.ok().flatten(),
    }
}

/// Birleştirmenin asıl akışı (ayrı iş parçacığında, current-thread runtime üzerinde çalışır).
async fn merge_inner(
    client: &reqwest::Client,
    video_id: &str,
    max_bytes: u64,
) -> Option<MediaFile> {
    let master_url = Url::parse(&master_playlist_url(video_id)).ok()?;
    let master_text = super::get_text(client, master_url.as_str()).await.ok()?;

    let variants = parse_master_playlist(&master_text);
    let ladder = variant_ladder(&variants);
    if ladder.is_empty() {
        debug!("Reddit master playlist'inde varyant bulunamadı: {video_id}");
        return None;
    }

    let source = Arc::new(ReqwestSource::new(client.clone()));

    let last = ladder.len() - 1;
    for (index, variant) in ladder.into_iter().enumerate() {
        let video_uri = variant.video.clone();
        let audio_uri = variant.audio.clone();
        // `BANDWIDTH` tepe değerdir ve boyutu abartabilir; bu yüzden son (en küçük) varyant tahmine bakılmadan yine de denenir.
        let size_guard = (index < last && variant.bandwidth > 0).then_some(variant.bandwidth);
        let render = render_variant(
            &master_url,
            &video_uri,
            audio_uri.as_deref(),
            source.clone(),
            max_bytes,
            size_guard,
        );
        // Üst kalite bütçeyi tüketirse hiç ses kalmaz: en küçük varyanta süre bırakılır.
        let rendered = if index < last {
            match tokio::time::timeout(UPPER_VARIANT_BUDGET, render).await {
                Ok(rendered) => rendered,
                Err(_) => {
                    debug!("Reddit varyantı süresine sığmadı, küçüğü deneniyor: {video_uri}");
                    continue;
                }
            }
        } else {
            render.await
        };
        match rendered {
            Ok(None) => {}
            Ok(Some(bytes)) if bytes.len() as u64 <= max_bytes => {
                debug!(
                    "Reddit videosu sesli MP4 olarak birleştirildi ({} bayt): {video_id}",
                    bytes.len()
                );
                return Some(MediaFile {
                    bytes,
                    filename: format!("{video_id}.mp4"),
                    mime: "video/mp4".to_string(),
                });
            }
            Ok(Some(bytes)) => debug!(
                "Reddit videosu ek limitini aşıyor ({} bayt > {max_bytes}), daha küçük varyant deneniyor: {video_id}",
                bytes.len()
            ),
            Err(err) => warn!("Reddit videosu birleştirilemedi ({video_id}): {err:?}"),
        }
    }

    None
}

/// Tek bir varyantı (video medya playlist'i + varsa ses medya playlist'i) tek MP4'e birleştirir.
///
/// `size_guard` (bps) verilmişse ve tahmini boyut `max_bytes`'ı aşıyorsa parçalar indirilmeden `Ok(None)` döner: 5 sn'lik bütçe sığmayacak bir varyanta harcanmaz, küçük varyant sıra bulur.
async fn render_variant(
    master_url: &Url,
    video_uri: &str,
    audio_uri: Option<&str>,
    source: Arc<ReqwestSource>,
    max_bytes: u64,
    size_guard: Option<u64>,
) -> Result<Option<Vec<u8>>, HlsError> {
    let video_url = master_url.join(video_uri).map_err(hls_err)?;
    let audio_url = audio_uri
        .map(|uri| master_url.join(uri))
        .transpose()
        .map_err(hls_err)?;
    // Video ve ses listeleri **aynı anda** istenir: sıralı istemek 5 sn'lik birleştirme
    // bütçesinden her varyantta bir gidiş-dönüş daha yiyordu. Boyut tahmini varyantı elerse
    // ses listesi boşa gitmiş olur; bu küçük bir metin isteğidir.
    let video_location = SourceLocation::Url(video_url.clone());
    let audio_location = audio_url.clone().map(SourceLocation::Url);
    let (video_text, audio_text) = tokio::join!(source.read_text(&video_location), async {
        match &audio_location {
            Some(location) => Some(source.read_text(location).await),
            None => None,
        }
    });
    let video_text = video_text?.content;
    let audio_text = audio_text.transpose()?.map(|text| text.content);

    // Gerçek boyut biliniyorsa her basamakta (sonuncu dahil) ona bakılır: sığmayacak video
    // indirilmeden atlanır. Bilinmiyorsa son basamak dışında bant genişliği tahminine düşülür.
    let exact = playlist_bytes(&video_text).and_then(|video| match &audio_text {
        Some(audio) => playlist_bytes(audio).map(|audio| video + audio),
        None => Some(video),
    });
    let estimate = exact.or_else(|| {
        size_guard.map(|bandwidth| estimated_bytes(bandwidth, playlist_duration_secs(&video_text)))
    });
    if let Some(estimate) = estimate
        && estimate > max_bytes
    {
        debug!(
            "Reddit varyantı ek limitini aşıyor ({estimate} bayt > {max_bytes}), atlanıyor: {video_uri}"
        );
        return Ok(None);
    }

    let video_id_input = InputId::new("video").map_err(hls_err)?;
    let video_snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url(video_url),
            content: video_text,
        },
        PlaylistContext::new(video_id_input.clone(), 0),
    )
    .map_err(hls_err)?;

    let mut inputs = MultiTrackInputs::new(
        ContinuousInput::new(video_id_input.clone(), source.clone()),
        // Video akışı ses içermez; ses ayrı bir girdi olarak eklenir.
        EmbeddedAudio::Exclude,
    );
    let mut audio_track = None;

    if let (Some(audio_url), Some(audio_text)) = (audio_url, audio_text) {
        let audio_id_input = InputId::new("audio").map_err(hls_err)?;
        let audio_snapshot = parse_playlist_snapshot(
            &TextResource {
                location: SourceLocation::Url(audio_url),
                content: audio_text,
            },
            PlaylistContext::new(audio_id_input.clone(), 0),
        )
        .map_err(hls_err)?;
        inputs = inputs.with_audio(
            ContinuousInput::new(audio_id_input.clone(), source.clone()),
            TrackMetadata::new("und", "audio"),
        );
        audio_track = Some((audio_id_input, audio_snapshot));
    }

    let keys = KeySession::new(
        "botgek",
        "reddit",
        Arc::new(NoKeys),
        Arc::new(Clock),
        KeySessionOptions::default(),
    )
    .map_err(hls_err)?;
    let session = MultiTrackSession::new(inputs, keys, session_options()).map_err(engine_err)?;

    session
        .handle()
        .accept_snapshot(&video_id_input, &video_snapshot)
        .map_err(engine_err)?;
    // Sonlu (VOD) girdi: snapshot kabul edildikten sonra EOF bildirilir; aksi halde oturum
    // hiçbir zaman tamamlanmaz ve çıktı üretilmez.
    session
        .handle()
        .end_input(&video_id_input)
        .map_err(engine_err)?;

    if let Some((audio_id_input, audio_snapshot)) = &audio_track {
        session
            .handle()
            .accept_snapshot(audio_id_input, audio_snapshot)
            .map_err(engine_err)?;
        session
            .handle()
            .end_input(audio_id_input)
            .map_err(engine_err)?;
    }

    let (bytes, report) = session
        .into_bytes(max_bytes as usize, OutputFormat::FragmentedMp4)
        .await
        .map_err(engine_err)?;
    debug!(
        "Reddit birleştirme raporu: {} bayt, {} iz",
        bytes.len(),
        report.tracks().len()
    );

    Ok(Some(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut bytes = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn sample_group_boxes_are_neutralized_without_changing_byte_count() {
        let mut trun = 1u32.to_be_bytes().to_vec(); // data-offset-present
        trun.extend_from_slice(&7u32.to_be_bytes()); // sample_count must remain unchanged
        trun.extend_from_slice(&200i32.to_be_bytes()); // data_offset must remain unchanged
        let trun = mp4_box(b"trun", &trun);
        let group = mp4_box(b"sbgp", &[0; 4]);
        let track = mp4_box(b"traf", &[trun.clone(), group.clone()].concat());
        let other = mp4_box(b"traf", &trun);
        let moof = mp4_box(b"moof", &[track, other].concat());
        let data = [moof.clone(), mp4_box(b"mdat", &[42; 8])].concat();

        let result = neutralize_sample_group_boxes(&data).unwrap();

        // Motor, `#EXT-X-BYTERANGE` ile istenen aralığın **aynı bayt sayısıyla** dönmesini şart
        // koşar; kutu silinseydi yanıt kısalır ve birleştirme `InvalidRange` ile düşerdi.
        assert_eq!(result.len(), data.len(), "bayt sayısı korunmalı");
        assert_eq!(
            read_box(&result, 0).unwrap().0,
            moof.len(),
            "moof boyutu sabit"
        );
        assert!(
            !result.windows(4).any(|s| s == b"sbgp"),
            "sbgp türü kalmamalı"
        );
        assert!(
            result.windows(4).any(|s| s == b"free"),
            "kutu `free` olarak etkisizleştirilmeli"
        );
        // `mfhd`/`traf`/`trun` yerleşimi ve `trun.data_offset` hiç kaymamalı.
        assert_eq!(read_box(&result, 8).unwrap(), (40, *b"traf"));
        assert_eq!(read_box(&result, 48).unwrap(), (28, *b"traf"));
        for pos in [8, 48] {
            assert_eq!(&result[pos + 20..pos + 24], &7u32.to_be_bytes());
            assert_eq!(&result[pos + 24..pos + 28], &200i32.to_be_bytes());
        }
        assert_eq!(
            &result[result.len() - 8..],
            &[42; 8],
            "örnek verisi değişmemeli"
        );
    }

    #[test]
    fn malformed_boxes_and_absent_sample_groups_are_safe() {
        assert!(neutralize_sample_group_boxes(&[0; 7]).is_none());
        assert!(read_box(&[0; 8], usize::MAX).is_none());
        // Örnek grubu yoksa yeniden yazım gerekmez: çağıran özgün baytları kullanır.
        let plain = [
            mp4_box(b"moof", &mp4_box(b"traf", &mp4_box(b"trun", &[0; 8]))),
            mp4_box(b"mdat", &[1; 4]),
        ]
        .concat();
        assert!(neutralize_sample_group_boxes(&plain).is_none());
        // Bozuk iç kutu boyutu güvenle reddedilir (panik yok).
        let mut broken = mp4_box(b"moof", &[0, 0, 0, 99, b't', b'r', b'a', b'f']);
        broken.truncate(16);
        assert!(neutralize_sample_group_boxes(&broken).is_none());
    }

    #[tokio::test]
    async fn cancelling_caller_drops_work_and_overload_does_not_start_downloads() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Dropped(Arc<AtomicBool>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Dropped(dropped.clone());
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let (started, running) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(cancellable_merge(
            cancelled,
            Duration::from_secs(10),
            async move {
                let _guard = guard;
                let _ = started.send(());
                std::future::pending::<Option<MediaFile>>().await
            },
        ));
        running.await.unwrap();
        drop(cancel);
        assert!(
            tokio::time::timeout(Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert!(dropped.load(Ordering::SeqCst));
        let _full = MERGE_SLOTS.clone().acquire_many_owned(2).await.unwrap();
        assert!(
            merge(
                &reqwest::Client::new(),
                "https://v.redd.it/test/CMAF_720.mp4",
                1024
            )
            .await
            .is_none()
        );
    }

    /// Reddit'in gerçek master playlist'i (kısaltılmış): iki ses rendition'ı (`GROUP-ID` 5/6) ve
    /// bu gruplara `AUDIO=` ile bağlanan video varyantları.
    const MASTER: &str = r#"#EXTM3U
#EXT-X-VERSION:4
#EXT-X-MEDIA:URI="CMAF_AUDIO_64.m3u8",TYPE=AUDIO,GROUP-ID="5",NAME="audio 0",DEFAULT=YES,AUTOSELECT=YES
#EXT-X-MEDIA:URI="CMAF_AUDIO_128.m3u8",TYPE=AUDIO,GROUP-ID="6",NAME="audio 0",DEFAULT=YES,AUTOSELECT=YES
#EXT-X-STREAM-INF:PROGRAM-ID=0,CLOSED-CAPTIONS=NONE,BANDWIDTH=1401379,RESOLUTION=480x854,CODECS="avc1.4d401f,mp4a.40.2",AUDIO="6"
CMAF_480.m3u8
#EXT-X-STREAM-INF:PROGRAM-ID=0,CLOSED-CAPTIONS=NONE,BANDWIDTH=550641,RESOLUTION=270x480,CODECS="avc1.4d401e,mp4a.40.2",AUDIO="5"
CMAF_270.m3u8
#EXT-X-STREAM-INF:PROGRAM-ID=0,CLOSED-CAPTIONS=NONE,BANDWIDTH=2387007,RESOLUTION=720x1280,CODECS="avc1.4d401f,mp4a.40.2",AUDIO="5"
CMAF_720.m3u8"#;

    #[test]
    fn video_id_is_extracted_from_url() {
        assert_eq!(
            video_id_from_url("https://v.redd.it/4ilyyn689buh1/CMAF_720.mp4?source=fallback")
                .as_deref(),
            Some("4ilyyn689buh1")
        );
        assert_eq!(
            video_id_from_url("https://v.redd.it/abc123/DASH_480.mp4").as_deref(),
            Some("abc123")
        );
        assert_eq!(
            video_id_from_url("https://v.redd.it/link/1y6quwt/asset/hnvft7osm54i1/CMAF_720.mp4")
                .as_deref(),
            Some("link/1y6quwt/asset/hnvft7osm54i1"),
            "yorum videosu"
        );
        assert_eq!(video_id_from_url("https://example.com/x/y.mp4"), None);
        assert_eq!(video_id_from_url("https://v.redd.it/"), None);
        assert_eq!(
            video_id_from_url("https://v.redd.it/kötü-id/x.mp4"),
            None,
            "alfabe dışı karakter reddedilir"
        );
    }

    #[test]
    fn master_playlist_url_is_built() {
        assert_eq!(
            master_playlist_url("4ilyyn689buh1"),
            "https://v.redd.it/4ilyyn689buh1/HLSPlaylist.m3u8"
        );
    }

    #[test]
    fn master_playlist_parses_variants_and_audio_groups() {
        let variants = parse_master_playlist(MASTER);
        assert_eq!(variants.len(), 3, "üç video varyantı olmalı");

        let v480 = variants
            .iter()
            .find(|v| v.video == "CMAF_480.m3u8")
            .unwrap();
        assert_eq!(v480.bandwidth, 1_401_379);
        assert_eq!(
            v480.audio.as_deref(),
            Some("CMAF_AUDIO_128.m3u8"),
            "AUDIO=6 grubu 128k ses rendition'ına eşlenmeli"
        );

        let v720 = variants
            .iter()
            .find(|v| v.video == "CMAF_720.m3u8")
            .unwrap();
        assert_eq!(v720.bandwidth, 2_387_007);
        assert_eq!(v720.audio.as_deref(), Some("CMAF_AUDIO_64.m3u8"));

        // Öznitelikler tırnaklı değerlerle birlikte doğru çözülür.
        let attributes = parse_attributes(r#"A=1,B="x,y",C="z""#);
        assert_eq!(attributes.get("A").map(String::as_str), Some("1"));
        assert_eq!(attributes.get("B").map(String::as_str), Some("x,y"));
        assert_eq!(attributes.get("C").map(String::as_str), Some("z"));
    }

    #[test]
    fn variant_ladder_is_high_to_low_without_duplicates() {
        let variants = parse_master_playlist(MASTER);
        let ladder = variant_ladder(&variants);
        let uris: Vec<&str> = ladder.iter().map(|v| v.video.as_str()).collect();
        assert_eq!(
            uris,
            vec!["CMAF_720.m3u8", "CMAF_480.m3u8", "CMAF_270.m3u8"]
        );
    }

    #[test]
    fn playlist_bytes_sums_byteranges_including_the_init_segment() {
        let playlist = "#EXTM3U\n#EXT-X-MAP:URI=\"CMAF_220.mp4\",BYTERANGE=\"915@0\"\n#EXTINF:4,\n#EXT-X-BYTERANGE:81286@1943\nCMAF_220.mp4\n#EXTINF:4,\n#EXT-X-BYTERANGE:68800\nCMAF_220.mp4\n";
        assert_eq!(playlist_bytes(playlist), Some(915 + 81_286 + 68_800));
        assert_eq!(playlist_bytes("#EXTM3U\n#EXTINF:4,\nseg0.ts\n"), None);
    }

    /// En düşük basamak, aynı videonun en düşük sesli eşleşmesidir.
    #[test]
    fn lowest_rung_uses_the_lowest_audio_for_the_smallest_video() {
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:URI=\"CMAF_AUDIO_64.m3u8\",TYPE=AUDIO,GROUP-ID=\"5\"\n\
#EXT-X-MEDIA:URI=\"CMAF_AUDIO_128.m3u8\",TYPE=AUDIO,GROUP-ID=\"6\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1620788,AUDIO=\"6\"\nCMAF_720.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=302676,AUDIO=\"6\"\nCMAF_220.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=230509,AUDIO=\"5\"\nCMAF_220.m3u8\n";
        let variants = parse_master_playlist(master);
        let ladder = variant_ladder(&variants);
        let last = ladder.last().unwrap();
        assert_eq!(last.video, "CMAF_220.m3u8");
        assert_eq!(last.audio.as_deref(), Some("CMAF_AUDIO_64.m3u8"));
    }

    #[test]
    fn playlist_duration_and_size_estimate() {
        let playlist = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.000,\nCMAF_720_0.m4s\n#EXTINF:2.5,\nCMAF_720_1.m4s\n#EXTINF:bozuk,\nx.m4s\n#EXT-X-ENDLIST";
        assert_eq!(playlist_duration_secs(playlist), 6.5);
        assert_eq!(playlist_duration_secs("#EXTM3U"), 0.0);
        // 2 Mbps × 6,5 sn = 1,625 MB.
        assert_eq!(estimated_bytes(2_000_000, 6.5), 1_625_000);
        assert_eq!(estimated_bytes(0, 6.5), 0);
    }

    /// 67 video + 67 ses parçalı (~4,5 dk) video: ses izi kuyruğa sığmazsa kart sessiz kalır.
    #[test]
    fn long_video_fits_both_tracks_in_the_session_queue() {
        let snapshot = |name: &str, input: &InputId| {
            let segments = format!("#EXTINF:4,\n#EXT-X-BYTERANGE:10@0\n{name}.mp4\n").repeat(67);
            parse_playlist_snapshot(
                &TextResource {
                    location: SourceLocation::Url(
                        Url::parse(&format!("https://v.redd.it/x/{name}.m3u8")).unwrap(),
                    ),
                    content: format!(
                        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:5\n#EXT-X-PLAYLIST-TYPE:VOD\n\
                         #EXT-X-MAP:URI=\"{name}.mp4\",BYTERANGE=\"10@0\"\n{segments}#EXT-X-ENDLIST\n"
                    ),
                },
                PlaylistContext::new(input.clone(), 0),
            )
            .unwrap()
        };
        let source = Arc::new(ReqwestSource::new(reqwest::Client::new()));
        let (video, audio) = (
            InputId::new("video").unwrap(),
            InputId::new("audio").unwrap(),
        );
        let inputs = MultiTrackInputs::new(
            ContinuousInput::new(video.clone(), source.clone()),
            EmbeddedAudio::Exclude,
        )
        .with_audio(
            ContinuousInput::new(audio.clone(), source),
            TrackMetadata::new("und", "audio"),
        );
        let keys = KeySession::new(
            "botgek",
            "reddit",
            Arc::new(NoKeys),
            Arc::new(Clock),
            KeySessionOptions::default(),
        )
        .unwrap();
        let session = MultiTrackSession::new(inputs, keys, session_options()).unwrap();

        session
            .handle()
            .accept_snapshot(&video, &snapshot("v", &video))
            .unwrap();
        session
            .handle()
            .accept_snapshot(&audio, &snapshot("a", &audio))
            .expect("ses izi kuyruğa sığmalı");
    }

    /// Canlı liste üzerinden video gönderisi bulup kimliğini döner (yoksa `None`).
    async fn live_video_id(client: &reqwest::Client) -> Option<String> {
        let token =
            super::super::reddit::oauth_token(client, super::super::reddit::DEFAULT_CLIENT_ID)
                .await?;
        let listing: serde_json::Value = super::super::reddit::get_json_with_bearer(
            client,
            "https://oauth.reddit.com/r/nextfuckinglevel/hot?limit=25&raw_json=1",
            &token,
        )
        .await
        .ok()?;
        listing["data"]["children"]
            .as_array()?
            .iter()
            .find_map(|child| {
                let url = child["data"]["media"]["reddit_video"]["fallback_url"].as_str()?;
                video_id_from_url(url)
            })
    }

    /// Canlı test: Reddit videosu **ses izi içeren** tek MP4 olarak birleştirilmeli.
    ///
    /// Ağ/upstream erişilemezse (ör. kısıtlı CI) test sessizce atlanır.
    #[tokio::test]
    #[ignore = "requires live Reddit video access; run explicitly"]
    async fn live_reddit_video_is_merged_with_audio() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap();

        let video_id = live_video_id(&client)
            .await
            .expect("live Reddit video lookup failed");

        let video_url = format!("https://v.redd.it/{video_id}/CMAF_720.mp4");
        let merged = merge(&client, &video_url, 10 * 1024 * 1024)
            .await
            .expect("live video merge failed");
        println!(
            "{video_id}: sesli MP4 birleştirildi — {} bayt",
            merged.bytes.len()
        );

        assert_eq!(merged.mime, "video/mp4");
        assert_eq!(merged.filename, format!("{video_id}.mp4"));
        assert!(merged.bytes.len() > 64 * 1024, "makul boyutta MP4 beklenir");
        assert_eq!(&merged.bytes[4..8], b"ftyp", "MP4 konteyneri (ftyp) olmalı");

        // Ses gerçekten eklenmiş mi? AAC kodek kutusu (`mp4a`) ve ses izi işleyicisi (`soun`).
        let has = |needle: &[u8]| {
            merged
                .bytes
                .windows(needle.len())
                .any(|window| window == needle)
        };
        assert!(
            has(b"mp4a"),
            "AAC ses kodek kutusu bulunmalı (ses birleştirildi)"
        );
        assert!(has(b"soun"), "ses izi işleyicisi (soun) bulunmalı");
    }
}
