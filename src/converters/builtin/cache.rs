//! Kısa ömürlü gönderi önbelleği.
//!
//! Aynı link kısa süre içinde tekrar paylaşıldığında (veya aynı gönderi başka bir kanalda
//! tekrar yazıldığında) ağ isteği hiç yapılmaz: dönüşüm anında tamamlanır. Önbellek
//! `Instant` tabanlı TTL ile temizlenir ve boyutu sınırlıdır.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use std::sync::LazyLock;
use tokio::sync::Mutex;

use super::BuiltinPost;

/// Gönderi verisinin önbellekte kalma süresi (metrikler bu süre içinde güncellenmez).
const TTL: Duration = Duration::from_secs(600);
/// Neredeyse hiç değişmeyen ve medyası süreli imza taşımayan platformlar (film/parça sayfası)
/// daha uzun tutulur: tekrar paylaşılan bağlantıda veri fazı 0 ms olur.
const STABLE_TTL: Duration = Duration::from_secs(3600);

/// Girdinin önbellekte kalma süresi.
fn ttl_for(post: &BuiltinPost) -> Duration {
    use crate::converters::parser::Platform;
    match post.platform {
        // YouTube: her yeniden çekim videoyu Zipline'a tekrar yükler.
        Platform::Letterboxd | Platform::Spotify | Platform::YouTube => STABLE_TTL,
        _ => TTL,
    }
}
/// Önbellekte tutulacak en fazla gönderi sayısı.
const MAX_ENTRIES: usize = 512;

/// Önbellek girdisi: gönderi + eklenme zamanı.
type CacheMap = Mutex<HashMap<String, (Instant, Arc<BuiltinPost>)>>;
static CACHE: LazyLock<CacheMap> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Önbellekten gönderiyi döndürür (süresi dolmuşsa siler).
pub async fn get(key: &str) -> Option<Arc<BuiltinPost>> {
    let mut cache = CACHE.lock().await;
    match cache.get(key) {
        Some((stored_at, post)) if stored_at.elapsed() < ttl_for(post) => {
            crate::telemetry::cache_hit(crate::telemetry::CacheKind::Post);
            Some(post.clone())
        }
        Some(_) => {
            cache.remove(key);
            crate::telemetry::cache_expired(crate::telemetry::CacheKind::Post);
            None
        }
        None => {
            crate::telemetry::cache_miss(crate::telemetry::CacheKind::Post);
            None
        }
    }
}

/// Gönderiyi önbelleğe yazar; sınır aşılırsa süresi dolanlar ve en eski girdiler atılır.
pub async fn put(key: String, post: Arc<BuiltinPost>) {
    let mut cache = CACHE.lock().await;

    if cache.len() >= MAX_ENTRIES {
        cache.retain(|_, (stored_at, post)| stored_at.elapsed() < ttl_for(post));
    }
    if cache.len() >= MAX_ENTRIES {
        // Hâlâ doluysa en eski girdi çıkarılır (tek giriş).
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, (stored_at, _))| *stored_at)
            .map(|(key, _)| key.clone())
        {
            cache.remove(&oldest);
            crate::telemetry::cache_evict(crate::telemetry::CacheKind::Post);
        }
    }

    crate::telemetry::cache_put(crate::telemetry::CacheKind::Post);
    cache.insert(key, (Instant::now(), post));
}

/// Başarısız çekimin hatırlanma süresi. Ölü/yavaş bir link aynı anda birçok kez paylaşıldığında bekleyen her görev kilidi sırayla alıp tam çekimi (zaman aşımıyla) yeniden yapıyordu.
const FAILURE_TTL: Duration = Duration::from_secs(30);

type FailureMap = Mutex<HashMap<String, (Instant, String)>>;
static FAILURES: LazyLock<FailureMap> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Yakın zamanda başarısız olmuş anahtarın hata metnini döndürür.
pub async fn recent_failure(key: &str) -> Option<String> {
    let mut failures = FAILURES.lock().await;
    match failures.get(key) {
        Some((at, reason)) if at.elapsed() < FAILURE_TTL => {
            crate::telemetry::cache_negative_hit(crate::telemetry::CacheKind::Post);
            Some(reason.clone())
        }
        Some(_) => {
            failures.remove(key);
            None
        }
        None => None,
    }
}

/// Başarısız çekimi kısa süre için kaydeder (boyut sınırlı).
pub async fn put_failure(key: String, reason: String) {
    let mut failures = FAILURES.lock().await;
    if failures.len() >= MAX_ENTRIES {
        failures.retain(|_, (at, _)| at.elapsed() < FAILURE_TTL);
    }
    if failures.len() < MAX_ENTRIES {
        failures.insert(key, (Instant::now(), reason));
    }
}

/// Anahtarın başarılı ve başarısız kaydını siler: Apps → Yenile güncel veriyle yeniden çeksin.
pub async fn forget(key: &str) {
    CACHE.lock().await.remove(key);
    FAILURES.lock().await.remove(key);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::converters::builtin::Author;
    use crate::converters::parser::Platform;

    fn post() -> BuiltinPost {
        BuiltinPost::new(
            Platform::Twitter,
            "https://x.com/kullanici/status/1",
            Author::new("Ad", "kullanici"),
        )
    }

    #[tokio::test]
    async fn cached_posts_are_returned_until_they_expire() {
        let key = "test-key-webui".to_string();
        assert!(get(&key).await.is_none());

        put(key.clone(), Arc::new(post())).await;
        assert!(get(&key).await.is_some());

        // Farklı anahtar etkilenmez
        assert!(get("baska-anahtar").await.is_none());

        // Aynı anahtar tazelenebilir
        put(key.clone(), Arc::new(post())).await;
        assert!(get(&key).await.is_some());
    }
}
