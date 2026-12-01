//! Kalıcı kayıt deposu (SQLite).
//!
//! Bot, dönüştürdüğü her kart için **hangi mesajı hangi kullanıcının paylaştığını** saklar.
//! Bu kayıt iki yerde kullanılır:
//!
//! - 🗑️ **Apps → Sil izni:** kartı paylaşan kullanıcı (taklit webhook'unda mesajın
//!   yazarı bot/kullanıcı olmadığı için) bu kayıtla bulunur.
//! - 🛡️ **AI koruması:** kartlara verilen yanıtlarda AI sohbeti tetiklenmez.
//!
//! Kayıtlar **dosyada** tutulur; bot yeniden başladığında, çöktüğünde veya güncellendiğinde
//! hiçbir kayıt kaybolmaz (eskiden bu bilgi bellekteki bir `HashMap` içindeydi ve yeniden
//! başlatmada siliniyordu).
//!
//! Dosya yolu `BOTGEK_DB_PATH` ortam değişkeniyle verilir; tanımlı değilse çalışma
//! dizinindeki `botgek.db` kullanılır (Docker: `BOTGEK_DB_PATH=/app/data/botgek.db` — kalıcı `botgek-data` volume'u).
//! Testler bellek içi veritabanında (`:memory:`) çalışır, gerçek dosyaya dokunmaz.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, OptionalExtension, params};
use serenity::all::{ChannelId, GuildId, MessageId, UserId};
use std::sync::LazyLock;
use tracing::{error, info, warn};

/// Kayıt dosyasının varsayılan adı (çalışma dizinine göre).
pub const DEFAULT_DB_FILE: &str = "botgek.db";
/// Bu sayıdan fazla kayıt birikirse **en eski** kayıtlar budanır: mesaj kimlikleri zaman
/// sıralı Snowflake olduğu için en büyük kimlikler en yeni kartlardır. Böylece dosya
/// sınırsız büyümez, ama pratikte hiçbir kayıt unutulmaz.
pub const MAX_RECORDS: i64 = 200_000;
/// Budama kontrolü her bu kadar kayıtta bir yapılır (her yazmada sorgu çalıştırmamak için).
const PRUNE_EVERY: u64 = 512;
/// Teşhis sorgusunun (MCP `db_query`) en uzun süresi. Sorgu kart yazımlarıyla aynı tek bağlantıyı
/// tutar; süre sınırı olmadan sonsuz bir `WITH RECURSIVE` sorgusu kayıtları süresiz kilitlerdi.
const QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Tek paylaşılan veritabanı bağlantısı.
///
/// Açılış **hata döndürebilir** ve bu hata `LazyLock` içinde panikletilmez: bir panik, startup
/// tanılamasını (ve `exit(1)`'i) atlardı. Hata saklanır; [`init`] onu startup'a **aynen** iletir, kayıt
/// gerektiren akışlar ise paniklemeden çalışmaya devam eder.
static DB: LazyLock<Result<Db, String>> = LazyLock::new(|| {
    Db::open(&default_path()).inspect_err(|err| {
        error!("Kalıcı kayıt veritabanı açılamadı: {err}");
    })
});
/// Son budamadan bu yana yapılan yazma sayısı.
static WRITES: AtomicU64 = AtomicU64::new(0);
static DB_SLOT: LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(1)));

/// Serialize blocking SQLite work off the Tokio workers; cancellation cannot release
/// the permit while the native operation is still running.
pub async fn blocking<T: Send + Default + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    let Ok(permit) = DB_SLOT.clone().acquire_owned().await else {
        return T::default();
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await
    {
        Ok(result) => result,
        Err(error) => {
            warn!("SQLite worker failed: {error}");
            T::default()
        }
    }
}

/// Açılabilmiş veritabanı; açılış başarısızsa `None` (hata ilk erişimde bir kez log'lanır).
fn database() -> Option<&'static Db> {
    DB.as_ref().ok()
}

/// Salt okunur teşhis sorgusunun sonucu (MCP `db_query` aracı).
///
/// Sütun adları korunur; değerler JSON'a çevrilir. BLOB'lar içerik sızdırmamak için
/// yalnızca boyutlarıyla temsil edilir. `truncated`, `limit` nedeniyle satır atlandığını
/// söyler (sorgu yine de salt okunurdur, veri değişmez).
#[derive(Debug, Clone, serde::Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub returned: usize,
    pub truncated: bool,
}

/// Kayıt veritabanında **salt okunur** bir sorgu çalıştırır.
///
/// Yalnızca tek bir `SELECT`/`WITH` ifadesi kabul edilir; `rusqlite` ifadenin
/// salt okunur olduğunu ayrıca doğrular (`Statement::readonly`). Yazma denemeleri
/// `InvalidQuery` ile reddedilir. Sonuç satırı `limit` ile sınırlıdır (en fazla 200).
pub fn query_readonly(sql: &str, limit: usize) -> Result<QueryResult, String> {
    let trimmed = sql.trim();
    let without_trailing = trimmed.trim_end_matches(';').trim();
    let lowered = without_trailing.to_ascii_lowercase();
    if without_trailing.is_empty()
        || !(lowered.starts_with("select") || lowered.starts_with("with"))
    {
        return Err("yalnızca tek bir SELECT/WITH sorgusu kabul edilir".to_string());
    }
    if without_trailing.contains(';') {
        return Err(
            "tek sorgu gönderin: noktalı virgülle ayrılmış ikinci ifade reddedildi".to_string(),
        );
    }

    let db = database().ok_or_else(|| "kayıt veritabanı açık değil".to_string())?;
    let limit = limit.clamp(1, 200);
    db.query_readonly(without_trailing, limit)
}

/// Veritabanı dosyalarının bayt cinsinden boyutları (`main`/`wal`/`shm`).
///
/// SQLite WAL modunda yeni satırlar önce `-wal` dosyasına gider; yalnızca ana dosyaya
/// bakmak disk kullanımını olduğundan küçük gösterir. `None`: bellek içi veya kapalı.
pub fn file_sizes() -> Option<serde_json::Value> {
    let path = database()?.path();
    if path == ":memory:" {
        return None;
    }
    let size = |candidate: &str| {
        std::fs::metadata(candidate)
            .ok()
            .map(|metadata| metadata.len())
    };
    Some(serde_json::json!({
        "main": size(path),
        "wal": size(&format!("{path}-wal")),
        "shm": size(&format!("{path}-shm"))
    }))
}

/// Veritabanı dosyasının bayt cinsinden boyutu (`:memory:` ise `None`).
pub fn file_bytes() -> Option<u64> {
    let path = database()?.path();
    if path == ":memory:" {
        return None;
    }
    std::fs::metadata(path).ok().map(|metadata| metadata.len())
}

/// Salt okunur teşhis sorgusunu blocking worker'da çalıştırır (MCP `db_query`).
///
/// Aynı veritabanı slotunu kullanır: teşhis sorgusu devam eden kart yazımını kilitlemez,
/// ancak SQLite bağlantısına paralel erişmez.
pub async fn query_readonly_blocking(sql: String, limit: usize) -> Result<QueryResult, String> {
    let Ok(permit) = DB_SLOT.clone().acquire_owned().await else {
        return Err("SQLite worker kullanılamıyor".to_string());
    };
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        query_readonly(&sql, limit)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(format!("SQLite worker failed: {error}")),
    }
}

/// Kayıt veritabanı yolu (`:memory:` olabilir; açık değilse `None`).
pub fn path() -> Option<String> {
    database().map(|db| db.path().to_string())
}

/// Kayıtlı kart sayısı (veritabanı açık değilse `None`).
pub fn record_count() -> Option<i64> {
    database().map(Db::count)
}

pub fn healthy() -> bool {
    DB.as_ref().is_ok_and(|db| {
        db.path() != ":memory:"
            && db
                .with_connection(crate::telemetry::DbOp::Healthy, |connection| {
                    connection.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                })
                .is_ok()
    })
}

/// Bir kaynak mesajdan üretilmiş kart (bkz. [`Db::card_for_source`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCard {
    pub card_id: MessageId,
    pub channel_id: ChannelId,
    /// Kartın üretildiği bağlantı; eski kayıtlarda boştur.
    pub source_url: String,
}

/// Bir kanalın takip ettiği Letterboxd hesabı ve kanala gönderilen son günlük kaydı.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LetterboxdFollow {
    pub channel_id: ChannelId,
    pub username: String,
    pub last_entry: u64,
}

/// Takip ekleme sonucu.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum FollowOutcome {
    Added,
    Exists,
    /// Sunucunun takip sınırı dolu.
    Full,
    #[default]
    Failed,
}

/// SQLite veritabanı sarmalayıcısı. Sorgular tek satır (birincil anahtar) üzerinde
/// çalıştığı için çağrılar mikrosaniye düzeyindedir; bu yüzden API senkron tutulur.
pub struct Db {
    connection: Mutex<Connection>,
    path: String,
}

impl Db {
    /// Veritabanını açar, şemayı kurar ve performans pragmalarını uygular. Bellek içi yedeğe
    /// düşmez: kalıcı olmayan kayıtla başlamak yerine hata döner.
    pub fn open(path: &str) -> Result<Self, String> {
        let connection = Self::connect(path)
            .map_err(|err| format!("kalıcı SQLite veritabanı açılamadı ({path}): {err}"))?;
        Ok(Self {
            connection: Mutex::new(connection),
            path: path.to_string(),
        })
    }

    fn connect(path: &str) -> Result<Connection, rusqlite::Error> {
        let connection = Connection::open(path)?;
        // WAL: okuma/yazma paralel çalışır ve ani kapanmada veri kaybolmaz.
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS cards (
                 message_id INTEGER PRIMARY KEY,
                 channel_id INTEGER NOT NULL,
                 author_id  INTEGER NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS letterboxd_follows (
                 channel_id INTEGER NOT NULL,
                 username   TEXT    NOT NULL,
                 guild_id   INTEGER NOT NULL,
                 last_entry INTEGER NOT NULL,
                 PRIMARY KEY (channel_id, username)
             );
             CREATE TABLE IF NOT EXISTS hosted_videos (
                 source     TEXT    PRIMARY KEY,
                 url        TEXT    NOT NULL,
                 created_at INTEGER NOT NULL
             );",
        )?;
        Self::migrate_source_columns(&connection)?;
        Ok(connection)
    }

    /// Eski şemaya kaynak mesaj sütunlarını ekler (kart → kaynak mesaj eşlemesi).
    ///
    /// `source_id` kullanıcının linki attığı mesajdır; düzenleme/silme olayları bu sütunla karta
    /// ulaşır. `source_url` kartın üretildiği bağlantıdır, düzenlemede bağlantının değişip
    /// değişmediğini anlamak için tutulur. Sütunlar yoksa eklenir; eski kayıtlar `NULL` kalır.
    fn migrate_source_columns(connection: &Connection) -> Result<(), rusqlite::Error> {
        let has_column = connection
            .prepare("SELECT 1 FROM pragma_table_info('cards') WHERE name = 'source_id'")?
            .exists([])?;
        if !has_column {
            connection.execute_batch(
                "ALTER TABLE cards ADD COLUMN source_id INTEGER;
                 ALTER TABLE cards ADD COLUMN source_url TEXT;",
            )?;
        }
        connection.execute_batch(
            "CREATE INDEX IF NOT EXISTS cards_source_id ON cards(source_id)
                 WHERE source_id IS NOT NULL;",
        )
    }

    /// Kayıt dosyasının yolu (`:memory:` ise bellek içi).
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Kaynaksız kart kaydı yazar (yalnızca testler; üretim yolu bağlantıyı da yazar).
    #[cfg(test)]
    pub fn remember(&self, message_id: MessageId, channel_id: ChannelId, author_id: UserId) {
        self.remember_with_source(message_id, channel_id, author_id, None, None);
    }

    /// Kart kaydını, varsa kaynak mesajı ve bağlantısıyla birlikte yazar. Verilmeyen kaynak
    /// bilgisi korunur. Bağlantı kaynak mesajı olmadan da yazılır (Apps → Yenile onu okur).
    pub fn remember_with_source(
        &self,
        message_id: MessageId,
        channel_id: ChannelId,
        author_id: UserId,
        source_id: Option<MessageId>,
        source_url: Option<&str>,
    ) {
        let created_at = now_unix();
        let source_id = source_id.map(|id| id.get() as i64);
        let result = self.with_connection(crate::telemetry::DbOp::Remember, |connection| {
            connection
                .execute(
                    "INSERT INTO cards (message_id, channel_id, author_id, created_at, source_id, source_url)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(message_id) DO UPDATE SET
                     channel_id = excluded.channel_id,
                     author_id  = excluded.author_id,
                     source_id  = COALESCE(excluded.source_id, source_id),
                     source_url = COALESCE(excluded.source_url, source_url)",
                    params![
                        message_id.get() as i64,
                        channel_id.get() as i64,
                        author_id.get() as i64,
                        created_at,
                        source_id,
                        source_url
                    ],
                )
                .map(|_| ())
        });

        if let Err(err) = result {
            warn!("Kart kaydı yazılamadı ({}): {}", message_id, err);
        }
    }

    /// Kaynak mesajdan üretilmiş kartı bulur (kaynak düzenlendiğinde/silindiğinde kullanılır).
    pub fn card_for_source(&self, source_id: MessageId) -> Option<SourceCard> {
        let result = self.with_connection(crate::telemetry::DbOp::Contains, |connection| {
            connection
                .query_row(
                    "SELECT message_id, channel_id, source_url FROM cards WHERE source_id = ?1",
                    params![source_id.get() as i64],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()
        });
        match result {
            Ok(Some((card, channel, url))) => Some(SourceCard {
                card_id: MessageId::new(u64::try_from(card).ok()?),
                channel_id: ChannelId::new(u64::try_from(channel).ok()?),
                source_url: url.unwrap_or_default(),
            }),
            Ok(None) => None,
            Err(err) => {
                warn!("Kaynak mesajın kartı okunamadı ({}): {}", source_id, err);
                None
            }
        }
    }

    /// Kaydı siler (kart Discord'dan silindiğinde).
    pub fn forget(&self, message_id: MessageId) {
        let result = self.with_connection(crate::telemetry::DbOp::Forget, |connection| {
            connection
                .execute(
                    "DELETE FROM cards WHERE message_id = ?1",
                    params![message_id.get() as i64],
                )
                .map(|_| ())
        });

        if let Err(err) = result {
            warn!("Kart kaydı silinemedi ({}): {}", message_id, err);
        }
    }

    /// Kaydı yeni mesaj kimliğine taşır (kart yeniden gönderildiğinde; paylaşan ve kaynak korunur).
    pub fn move_card(&self, from: MessageId, to: MessageId) {
        let result = self.with_connection(crate::telemetry::DbOp::Remember, |connection| {
            connection
                .execute(
                    "UPDATE cards SET message_id = ?2 WHERE message_id = ?1",
                    params![from.get() as i64, to.get() as i64],
                )
                .map(|_| ())
        });
        if let Err(err) = result {
            warn!("Kart kaydı taşınamadı ({} → {}): {}", from, to, err);
        }
    }

    /// Kartı paylaşan kullanıcı (kayıt yoksa `None`).
    pub fn author(&self, message_id: MessageId) -> Option<UserId> {
        self.query_one(
            crate::telemetry::DbOp::Author,
            "SELECT author_id FROM cards WHERE message_id = ?1",
            message_id,
        )
        .and_then(|value| u64::try_from(value).ok())
        .map(UserId::new)
    }

    /// Kartın üretildiği bağlantı (eski kayıtlarda ya da kayıt yoksa `None`).
    pub fn source_url(&self, message_id: MessageId) -> Option<String> {
        self.with_connection(crate::telemetry::DbOp::Author, |connection| {
            connection
                .query_row(
                    "SELECT source_url FROM cards WHERE message_id = ?1",
                    params![message_id.get() as i64],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()
        })
        .ok()
        .flatten()
        .flatten()
    }

    /// Bu mesaj için kayıt var mı? (kart tanıma)
    pub fn contains(&self, message_id: MessageId) -> bool {
        self.query_one(
            crate::telemetry::DbOp::Contains,
            "SELECT 1 FROM cards WHERE message_id = ?1",
            message_id,
        )
        .is_some()
    }

    /// Toplam kayıt sayısı (log/teşhis).
    pub fn count(&self) -> i64 {
        self.with_connection(crate::telemetry::DbOp::Count, |connection| {
            connection.query_row("SELECT COUNT(*) FROM cards", [], |row| row.get::<_, i64>(0))
        })
        .unwrap_or(0)
    }

    /// Salt okunur sorguyu çalıştırır; yazma ifadeleri `InvalidQuery` ile reddedilir.
    fn query_readonly(&self, sql: &str, limit: usize) -> Result<QueryResult, String> {
        self.with_connection(crate::telemetry::DbOp::Query, |connection| {
            // Bekçi iş parçacığı süre dolunca çalışan ifadeyi keser (`SQLITE_INTERRUPT`). Sorgu
            // bitmişse `interrupt` etkisizdir; bekçi bağlantı bırakılmadan önce birleştirilir.
            let interrupt = connection.get_interrupt_handle();
            let (finished, done) = std::sync::mpsc::channel::<()>();
            let watchdog = std::thread::spawn(move || {
                if done.recv_timeout(QUERY_TIMEOUT)
                    == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                {
                    interrupt.interrupt();
                }
            });
            let result = run_readonly(connection, sql, limit);
            let _ = finished.send(());
            let _ = watchdog.join();
            result
        })
    }

    /// En yeni `keep` kaydı bırakır, daha eskilerini siler. Kayıt sayısı `keep`'ten azsa
    /// hiçbir şey silinmez. Silinen kayıt sayısını döner.
    pub fn prune(&self, keep: i64) -> usize {
        self.with_connection(crate::telemetry::DbOp::Prune, |connection| {
            connection.execute(
                "DELETE FROM cards
                  WHERE message_id < (SELECT message_id FROM cards ORDER BY message_id DESC LIMIT 1 OFFSET ?1)",
                params![keep - 1],
            )
        })
        .unwrap_or(0)
    }

    fn query_one(
        &self,
        op: crate::telemetry::DbOp,
        sql: &str,
        message_id: MessageId,
    ) -> Option<i64> {
        let result = self.with_connection(op, |connection| {
            connection
                .query_row(sql, params![message_id.get() as i64], |row| {
                    row.get::<_, i64>(0)
                })
                .optional()
        });

        match result {
            Ok(value) => value,
            Err(err) => {
                warn!("Kart kaydı okunamadı ({}): {}", message_id, err);
                None
            }
        }
    }

    /// Kanala Letterboxd takibi ekler. `last_entry`: şu ana kadarki en yeni kayıt (eskiler
    /// gönderilmez). Sunucudaki takip sayısı `limit`e ulaştıysa eklenmez.
    pub fn follow_letterboxd(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        username: &str,
        last_entry: u64,
        limit: i64,
    ) -> FollowOutcome {
        let channel = channel_id.get() as i64;
        let guild = guild_id.get() as i64;
        let result = self.with_connection(crate::telemetry::DbOp::Follow, |connection| {
            let exists = connection
                .prepare(
                    "SELECT 1 FROM letterboxd_follows WHERE channel_id = ?1 AND username = ?2",
                )?
                .exists(params![channel, username])?;
            if exists {
                return Ok(FollowOutcome::Exists);
            }
            let count: i64 = connection.query_row(
                "SELECT COUNT(*) FROM letterboxd_follows WHERE guild_id = ?1",
                params![guild],
                |row| row.get(0),
            )?;
            if count >= limit {
                return Ok(FollowOutcome::Full);
            }
            connection.execute(
                "INSERT INTO letterboxd_follows (channel_id, username, guild_id, last_entry)
                 VALUES (?1, ?2, ?3, ?4)",
                params![channel, username, guild, last_entry as i64],
            )?;
            Ok(FollowOutcome::Added)
        });
        result.unwrap_or_else(|err| {
            warn!("Letterboxd takibi yazılamadı ({channel_id}, {username}): {err}");
            FollowOutcome::Failed
        })
    }

    /// Takibi kaldırır; kayıt yoksa `false`.
    pub fn unfollow_letterboxd(&self, channel_id: ChannelId, username: &str) -> bool {
        self.with_connection(crate::telemetry::DbOp::Follow, |connection| {
            connection.execute(
                "DELETE FROM letterboxd_follows WHERE channel_id = ?1 AND username = ?2",
                params![channel_id.get() as i64, username],
            )
        })
        .inspect_err(|err| warn!("Letterboxd takibi silinemedi ({channel_id}, {username}): {err}"))
        .is_ok_and(|removed| removed > 0)
    }

    /// Tüm takipler (`channel_id` boşsa) ya da yalnızca bir kanalınkiler, kullanıcı adına göre.
    pub fn letterboxd_follows(&self, channel_id: Option<ChannelId>) -> Vec<LetterboxdFollow> {
        let channel = channel_id.map(|id| id.get() as i64);
        self.with_connection(crate::telemetry::DbOp::Follow, |connection| {
            connection
                .prepare(
                    "SELECT channel_id, username, last_entry FROM letterboxd_follows
                     WHERE ?1 IS NULL OR channel_id = ?1 ORDER BY username, channel_id",
                )?
                .query_map(params![channel], |row| {
                    Ok(LetterboxdFollow {
                        channel_id: ChannelId::new(row.get::<_, i64>(0)? as u64),
                        username: row.get(1)?,
                        last_entry: row.get::<_, i64>(2)? as u64,
                    })
                })?
                .collect()
        })
        .unwrap_or_else(|err| {
            warn!("Letterboxd takipleri okunamadı: {err}");
            Vec::new()
        })
    }

    /// Sunucuda en az bir kanalın takip ettiği hesaplar, tekrarsız ve ada göre sıralı.
    pub fn letterboxd_guild_users(&self, guild_id: GuildId) -> Vec<String> {
        self.with_connection(crate::telemetry::DbOp::Follow, |connection| {
            connection
                .prepare(
                    "SELECT DISTINCT username FROM letterboxd_follows
                     WHERE guild_id = ?1 ORDER BY username",
                )?
                .query_map(params![guild_id.get() as i64], |row| row.get(0))?
                .collect()
        })
        .unwrap_or_else(|err| {
            warn!("Sunucunun Letterboxd hesapları okunamadı: {err}");
            Vec::new()
        })
    }

    /// Kanala gönderilen son kaydı ilerletir (geri almaz; takip bu arada silindiyse etkisiz).
    pub fn set_letterboxd_last_entry(&self, channel_id: ChannelId, username: &str, entry: u64) {
        let result = self.with_connection(crate::telemetry::DbOp::Follow, |connection| {
            connection.execute(
                "UPDATE letterboxd_follows SET last_entry = ?3
                 WHERE channel_id = ?1 AND username = ?2 AND last_entry < ?3",
                params![channel_id.get() as i64, username, entry as i64],
            )
        });
        if let Err(err) = result {
            warn!("Letterboxd son kaydı yazılamadı ({channel_id}, {username}): {err}");
        }
    }

    /// `created_at`'i `since`'ten yeni olan barındırılmış video adresi.
    pub fn hosted_video(&self, source: &str, since: i64) -> Option<String> {
        self.with_connection(crate::telemetry::DbOp::Video, |connection| {
            connection
                .query_row(
                    "SELECT url FROM hosted_videos WHERE source = ?1 AND created_at >= ?2",
                    params![source, since],
                    |row| row.get(0),
                )
                .optional()
        })
        .unwrap_or_else(|err| {
            warn!("Barındırılan video okunamadı ({source}): {err}");
            None
        })
    }

    /// Barındırılan videoyu kaydeder; `expired`'dan eski kayıtları siler (Zipline o dosyaları
    /// zaten silmiştir, tablo büyümez).
    pub fn remember_hosted_video(&self, source: &str, url: &str, now: i64, expired: i64) {
        let result = self.with_connection(crate::telemetry::DbOp::Video, |connection| {
            connection.execute(
                "INSERT OR REPLACE INTO hosted_videos (source, url, created_at) VALUES (?1, ?2, ?3)",
                params![source, url, now],
            )?;
            connection.execute(
                "DELETE FROM hosted_videos WHERE created_at < ?1",
                params![expired],
            )
        });
        if let Err(err) = result {
            warn!("Barındırılan video yazılamadı ({source}): {err}");
        }
    }

    /// Kilitli bağlantı üzerinde tek bir sorgu çalıştırır.
    fn with_connection<T>(
        &self,
        op: crate::telemetry::DbOp,
        query: impl FnOnce(&Connection) -> Result<T, rusqlite::Error>,
    ) -> Result<T, String> {
        let started = std::time::Instant::now();
        // Zehirlenmiş kilit kurtarılır: SQLite bağlantısı bir sorgunun ortasında panik olsa
        // bile tutarlıdır; aksi hâlde tek bir panik depoyu yeniden başlatmaya dek kapatırdı.
        let connection = self
            .connection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = query(&connection).map_err(|err| err.to_string());
        crate::telemetry::db_op(op, started.elapsed(), result.is_ok());
        result
    }
}

/// Kart kaydı (mesaj → paylaşan kullanıcı) yazar. Her yazmada hafif bir sayaç artar;
/// sayaç eşiğe gelince en eski kayıtlar budanır.
/// Hazırlanan ifadenin salt okunur olduğunu doğrular ve en fazla `limit` satırı JSON'a çevirir.
fn run_readonly(
    connection: &Connection,
    sql: &str,
    limit: usize,
) -> Result<QueryResult, rusqlite::Error> {
    let mut statement = connection.prepare(sql)?;
    if !statement.readonly() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let columns = statement
        .column_names()
        .map(str::to_string)
        .collect::<Vec<_>>();
    let mut rows = statement.query([])?;
    let mut values = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows.next()? {
        if values.len() >= limit {
            truncated = true;
            break;
        }
        values.push(
            (0..columns.len())
                .map(|index| value_to_json(row.get_ref(index)?))
                .collect::<Result<Vec<_>, rusqlite::Error>>()?,
        );
    }
    let returned = values.len();
    Ok(QueryResult {
        columns,
        rows: values,
        returned,
        truncated,
    })
}

pub fn remember_card(
    message_id: MessageId,
    channel_id: ChannelId,
    author_id: UserId,
    source_url: &str,
) {
    let Some(db) = database() else {
        return;
    };
    db.remember_with_source(message_id, channel_id, author_id, None, Some(source_url));

    if WRITES.fetch_add(1, Ordering::Relaxed) + 1 >= PRUNE_EVERY {
        WRITES.store(0, Ordering::Relaxed);
        prune_db(db);
    }
}

/// Kartı, üretildiği kaynak mesajla birlikte kaydeder (düzenleme/silme takibi için).
pub fn remember_card_for_source(
    message_id: MessageId,
    channel_id: ChannelId,
    author_id: UserId,
    source_id: MessageId,
    source_url: &str,
) {
    let Some(db) = database() else {
        return;
    };
    db.remember_with_source(
        message_id,
        channel_id,
        author_id,
        Some(source_id),
        Some(source_url),
    );

    if WRITES.fetch_add(1, Ordering::Relaxed) + 1 >= PRUNE_EVERY {
        WRITES.store(0, Ordering::Relaxed);
        prune_db(db);
    }
}

/// Bu kaynak mesajdan üretilmiş kart (yoksa `None`).
pub fn card_for_source(source_id: MessageId) -> Option<SourceCard> {
    database().and_then(|db| db.card_for_source(source_id))
}

/// Kaydı siler (mesaj Discord'dan silindiğinde).
pub fn forget_card(message_id: MessageId) {
    if let Some(db) = database() {
        db.forget(message_id);
    }
}

/// Kart kaydını yeni mesaj kimliğine taşır.
pub fn move_card(from: MessageId, to: MessageId) {
    if let Some(db) = database() {
        db.move_card(from, to);
    }
}

/// Kartı paylaşan kullanıcı.
pub fn follow_letterboxd(
    guild_id: GuildId,
    channel_id: ChannelId,
    username: &str,
    last_entry: u64,
    limit: i64,
) -> FollowOutcome {
    database().map_or(FollowOutcome::Failed, |db| {
        db.follow_letterboxd(guild_id, channel_id, username, last_entry, limit)
    })
}

pub fn unfollow_letterboxd(channel_id: ChannelId, username: &str) -> bool {
    database().is_some_and(|db| db.unfollow_letterboxd(channel_id, username))
}

pub fn letterboxd_guild_users(guild_id: GuildId) -> Vec<String> {
    database().map_or_else(Vec::new, |db| db.letterboxd_guild_users(guild_id))
}

pub fn letterboxd_follows(channel_id: Option<ChannelId>) -> Vec<LetterboxdFollow> {
    database().map_or_else(Vec::new, |db| db.letterboxd_follows(channel_id))
}

pub fn set_letterboxd_last_entry(channel_id: ChannelId, username: &str, entry: u64) {
    if let Some(db) = database() {
        db.set_letterboxd_last_entry(channel_id, username, entry);
    }
}

pub fn card_author(message_id: MessageId) -> Option<UserId> {
    database().and_then(|db| db.author(message_id))
}

/// Daha önce barındırılmış video adresi (bkz. [`Db::hosted_video`]).
pub fn hosted_video(source: &str, since: i64) -> Option<String> {
    database().and_then(|db| db.hosted_video(source, since))
}

pub fn remember_hosted_video(source: &str, url: &str, now: i64, expired: i64) {
    if let Some(db) = database() {
        db.remember_hosted_video(source, url, now, expired);
    }
}

/// Kartın üretildiği bağlantı.
pub fn card_source_url(message_id: MessageId) -> Option<String> {
    database().and_then(|db| db.source_url(message_id))
}

/// Bu mesaj için kayıt var mı?
pub fn is_card(message_id: MessageId) -> bool {
    database().is_some_and(|db| db.contains(message_id))
}

/// Kayıt veritabanını hazırlar (şema + budama) ve özet bilgiyi log'lar.
///
/// Açılış başarısızsa **hata döner**; çağıran startup'ı durdurmalıdır (panik/abort yoktur).
pub fn init() -> Result<(), String> {
    init_with(DB.as_ref())
}

/// [`init`]'in karar çekirdeği: saf ve test edilebilir (açılış hatası startup'a aynen iletilir).
fn init_with(database: Result<&Db, &String>) -> Result<(), String> {
    let db = database.map_err(Clone::clone)?;
    if db.path() == ":memory:" && !cfg!(test) {
        return Err(
            "kalıcı SQLite açılamadı; ephemeral bellek deposuyla başlatma reddedildi".to_string(),
        );
    }
    info!(
        "Kayıt veritabanı hazır: {} ({} kart kaydı)",
        db.path(),
        db.count()
    );
    prune_db(db);
    Ok(())
}

/// En eski kayıtları budar (kayıt sayısı sınırı aşılmadıysa hiçbir şey silinmez).
fn prune_db(db: &Db) {
    let removed = db.prune(MAX_RECORDS);
    if removed > 0 {
        info!(
            "Kayıt veritabanı budandı: {} eski kart kaydı silindi",
            removed
        );
    }
}

/// Veritabanı yolu: `BOTGEK_DB_PATH` → çalışma dizinindeki `botgek.db`.
/// Testler bellek içi veritabanı kullanır (gerçek dosya kirlenmez, kayıt testler arası sızmaz).
fn default_path() -> String {
    if cfg!(test) {
        return ":memory:".to_string();
    }

    std::env::var("BOTGEK_DB_PATH")
        .map(|path| path.trim().to_string())
        .ok()
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| DEFAULT_DB_FILE.to_string())
}

/// SQLite değerini JSON'a çevirir. BLOB içeriği bilinçli olarak yalnızca boyutla temsil
/// edilir: teşhis sorguları ikili veri dökmemeli.
fn value_to_json(
    value: rusqlite::types::ValueRef<'_>,
) -> Result<serde_json::Value, rusqlite::Error> {
    use rusqlite::types::ValueRef;
    Ok(match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(number) => serde_json::Value::from(number),
        ValueRef::Real(number) => serde_json::Number::from_f64(number)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ValueRef::Text(text) => {
            serde_json::Value::String(String::from_utf8_lossy(text).into_owned())
        }
        ValueRef::Blob(blob) => serde_json::Value::String(format!("<blob {} bytes>", blob.len())),
    })
}

fn now_unix() -> i64 {
    i64::try_from(crate::utils::unix_secs()).unwrap_or(i64::MAX)
}

/// Geçici test dosyası yolu (testler bitince `cleanup` ile silinir).
#[cfg(test)]
fn test_db_path(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("botgek-store-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("geçici dizin");
    dir.join(format!("{name}.db"))
}

#[cfg(test)]
fn cleanup(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm"] {
        let candidate = std::path::PathBuf::from(format!("{}{suffix}", path.display()));
        if candidate.exists() {
            let _ = std::fs::remove_file(candidate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_test(path: &str) -> Db {
        Db::open(path).expect("test database")
    }

    #[test]
    fn hosted_videos_are_reused_until_they_expire() {
        let db = open_test(":memory:");
        db.remember_hosted_video("youtube:a", "https://z/u/a.mp4", 1_000, 0);
        assert_eq!(
            db.hosted_video("youtube:a", 1_000).as_deref(),
            Some("https://z/u/a.mp4")
        );
        assert_eq!(db.hosted_video("youtube:a", 1_001), None);
        assert_eq!(db.hosted_video("youtube:b", 0), None);
        // Yeni kayıt eskisinin yerine geçer ve süresi dolanları siler.
        db.remember_hosted_video("youtube:b", "https://z/u/b.mp4", 5_000, 2_000);
        assert_eq!(db.hosted_video("youtube:a", 0), None);
        assert!(db.hosted_video("youtube:b", 0).is_some());
    }

    /// Sonsuz sorgu kesilir ve bağlantı sonraki işler için kullanılabilir kalır.
    #[test]
    fn runaway_diagnostic_query_is_interrupted() {
        let db = open_test(":memory:");
        let started = std::time::Instant::now();
        let result = db.query_readonly(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
             SELECT count(*) FROM c",
            10,
        );
        assert!(result.is_err());
        assert!(started.elapsed() < QUERY_TIMEOUT * 3);
        let ok = db
            .query_readonly("SELECT 1", 10)
            .expect("bağlantı kullanılabilir");
        assert_eq!(ok.rows, vec![vec![serde_json::json!(1)]]);
    }

    #[test]
    fn letterboxd_follow_lifecycle_and_guild_limit() {
        let db = open_test(":memory:");
        let (guild, channel) = (GuildId::new(1), ChannelId::new(10));
        assert_eq!(
            db.follow_letterboxd(guild, channel, "ana", 5, 2),
            FollowOutcome::Added
        );
        assert_eq!(
            db.follow_letterboxd(guild, channel, "ana", 9, 2),
            FollowOutcome::Exists
        );
        db.follow_letterboxd(guild, ChannelId::new(11), "ana", 0, 2);
        assert_eq!(
            db.follow_letterboxd(guild, channel, "bob", 0, 2),
            FollowOutcome::Full
        );

        db.set_letterboxd_last_entry(channel, "ana", 7);
        db.set_letterboxd_last_entry(channel, "ana", 6); // geri gitmez
        let follows = db.letterboxd_follows(Some(channel));
        assert_eq!(follows.len(), 1);
        assert_eq!(follows[0].last_entry, 7);
        assert_eq!(db.letterboxd_follows(None).len(), 2);
        assert_eq!(db.letterboxd_guild_users(guild), vec!["ana".to_string()]);
        assert!(db.letterboxd_guild_users(GuildId::new(2)).is_empty());

        assert!(db.unfollow_letterboxd(channel, "ana"));
        assert!(!db.unfollow_letterboxd(channel, "ana"));
        assert!(db.letterboxd_follows(Some(channel)).is_empty());
    }

    #[test]
    fn moved_card_keeps_author_and_source() {
        let db = open_test(":memory:");
        db.remember_with_source(
            MessageId::new(1),
            ChannelId::new(9),
            UserId::new(42),
            Some(MessageId::new(7)),
            Some("https://x.com/u/status/1"),
        );
        db.move_card(MessageId::new(1), MessageId::new(2));

        assert!(!db.contains(MessageId::new(1)));
        assert_eq!(db.author(MessageId::new(2)), Some(UserId::new(42)));
        let card = db
            .card_for_source(MessageId::new(7))
            .expect("kaynak korunmalı");
        assert_eq!(card.card_id, MessageId::new(2));
        assert_eq!(card.source_url, "https://x.com/u/status/1");
        assert_eq!(
            db.source_url(MessageId::new(2)).as_deref(),
            Some("https://x.com/u/status/1")
        );

        // Kaynak mesajı olmayan kart da bağlantısını taşır; eski kayıtta bağlantı yoktur.
        db.remember_with_source(
            MessageId::new(3),
            ChannelId::new(9),
            UserId::new(42),
            None,
            Some("https://open.spotify.com/track/abc"),
        );
        assert_eq!(
            db.source_url(MessageId::new(3)).as_deref(),
            Some("https://open.spotify.com/track/abc")
        );
        assert!(db.card_for_source(MessageId::new(3)).is_none());
        db.remember(MessageId::new(4), ChannelId::new(9), UserId::new(42));
        assert_eq!(db.source_url(MessageId::new(4)), None);
    }

    #[test]
    fn records_survive_reopening_the_file() {
        let path = test_db_path("persistence");
        cleanup(&path);
        let path_str = path.display().to_string();

        {
            let db = open_test(&path_str);
            db.remember(MessageId::new(1_000), ChannelId::new(9), UserId::new(42));
            assert_eq!(db.count(), 1);
        }

        // Bot yeniden başlatıldı: yeni bağlantı aynı kaydı görmeli.
        let reopened = open_test(&path_str);
        assert_eq!(
            reopened.author(MessageId::new(1_000)),
            Some(UserId::new(42))
        );
        assert!(reopened.contains(MessageId::new(1_000)));
        assert_eq!(reopened.author(MessageId::new(2_000)), None);
        assert!(!reopened.contains(MessageId::new(2_000)));

        cleanup(&path);
    }

    /// Orijinal silinemeyince kaynaksız yazılmış karta kaynak sonradan bağlanır.
    #[test]
    fn source_can_be_attached_to_an_existing_card() {
        let db = open_test(":memory:");
        let url = "https://x.com/u/status/1";
        db.remember_with_source(
            MessageId::new(20),
            ChannelId::new(1),
            UserId::new(2),
            None,
            Some(url),
        );
        assert_eq!(db.card_for_source(MessageId::new(10)), None);
        db.remember_with_source(
            MessageId::new(20),
            ChannelId::new(1),
            UserId::new(2),
            Some(MessageId::new(10)),
            Some(url),
        );
        let card = db
            .card_for_source(MessageId::new(10))
            .expect("kart bulunmalı");
        assert_eq!(
            (card.card_id, card.source_url.as_str()),
            (MessageId::new(20), url)
        );
        assert_eq!(db.author(MessageId::new(20)), Some(UserId::new(2)));
    }

    #[test]
    fn card_is_found_by_its_source_message() {
        let db = open_test(":memory:");
        db.remember_with_source(
            MessageId::new(20),
            ChannelId::new(1),
            UserId::new(2),
            Some(MessageId::new(10)),
            Some("https://x.com/u/status/1"),
        );
        // Kaynaksız yeniden yazım var olan eşlemeyi silmemeli.
        db.remember(MessageId::new(20), ChannelId::new(1), UserId::new(2));

        let card = db
            .card_for_source(MessageId::new(10))
            .expect("kart bulunmalı");
        assert_eq!(card.card_id, MessageId::new(20));
        assert_eq!(card.source_url, "https://x.com/u/status/1");
        assert_eq!(db.card_for_source(MessageId::new(11)), None);

        db.forget(MessageId::new(20));
        assert_eq!(db.card_for_source(MessageId::new(10)), None);
    }

    #[test]
    fn old_schema_gains_source_columns() {
        let path = test_db_path("migrate_source");
        cleanup(&path);
        {
            let connection = Connection::open(&path).expect("eski veritabanı");
            connection
                .execute_batch(
                    "CREATE TABLE cards (
                         message_id INTEGER PRIMARY KEY,
                         channel_id INTEGER NOT NULL,
                         author_id  INTEGER NOT NULL,
                         created_at INTEGER NOT NULL
                     );
                     INSERT INTO cards VALUES (5, 1, 2, 0);",
                )
                .expect("eski şema");
        }
        let db = open_test(&path.display().to_string());
        assert!(db.contains(MessageId::new(5)), "eski kayıt korunmalı");
        db.remember_with_source(
            MessageId::new(6),
            ChannelId::new(1),
            UserId::new(2),
            Some(MessageId::new(7)),
            Some("u"),
        );
        assert!(db.card_for_source(MessageId::new(7)).is_some());
        cleanup(&path);
    }

    #[test]
    fn forgetting_a_card_removes_only_that_record() {
        let path = test_db_path("forget");
        cleanup(&path);
        let db = open_test(&path.display().to_string());

        db.remember(MessageId::new(11), ChannelId::new(1), UserId::new(2));
        db.remember(MessageId::new(12), ChannelId::new(1), UserId::new(3));
        db.forget(MessageId::new(11));

        assert!(!db.contains(MessageId::new(11)));
        assert_eq!(db.author(MessageId::new(12)), Some(UserId::new(3)));
        assert_eq!(db.count(), 1);

        cleanup(&path);
    }

    #[test]
    fn pruning_keeps_the_newest_records() {
        let path = test_db_path("prune");
        cleanup(&path);
        let db = open_test(&path.display().to_string());

        for id in 1..=5u64 {
            db.remember(MessageId::new(id), ChannelId::new(1), UserId::new(7));
        }
        assert_eq!(db.prune(3), 2, "en eski iki kayıt silinmeli");

        assert!(!db.contains(MessageId::new(1)));
        assert!(!db.contains(MessageId::new(2)));
        for id in 3..=5u64 {
            assert!(db.contains(MessageId::new(id)), "{id} kalmalı");
        }
        // Sınırdan az kayıt varsa hiçbir şey silinmez.
        assert_eq!(db.prune(10), 0);

        cleanup(&path);
    }

    #[test]
    fn opening_an_unreachable_path_fails_instead_of_going_ephemeral() {
        let path = std::env::temp_dir()
            .join(format!("botgek-store-missing-{}", std::process::id()))
            .join("database.db");
        assert!(Db::open(&path.display().to_string()).is_err());
    }

    #[test]
    fn startup_returns_open_failures_instead_of_aborting() {
        // Açılış hatası `init` tarafından startup'a **aynen**
        // iletmek zorundadır (panik/abort startup tanılamasını gizlerdi).
        let failure =
            "kalıcı SQLite veritabanı açılamadı (/olmayan-dizin/x.db): unable to open".to_string();
        assert_eq!(init_with(Err(&failure)), Err(failure));
    }

    #[test]
    fn startup_accepts_the_memory_store_used_by_tests() {
        let db = open_test(":memory:");
        assert!(init_with(Ok(&db)).is_ok());
    }

    #[test]
    fn readonly_query_returns_columns_and_rejects_writes() {
        let db = open_test(":memory:");
        db.remember(MessageId::new(11), ChannelId::new(1), UserId::new(2));

        let result = db
            .query_readonly(
                "SELECT message_id, author_id FROM cards ORDER BY message_id",
                10,
            )
            .expect("salt okunur sorgu çalışmalı");
        assert_eq!(result.columns, vec!["message_id", "author_id"]);
        assert_eq!(result.returned, 1);
        assert!(!result.truncated);
        assert_eq!(result.rows[0][1], serde_json::json!(2));

        assert!(
            db.query_readonly("DELETE FROM cards", 10).is_err(),
            "yazma ifadesi reddedilmeli"
        );
        assert!(
            db.query_readonly("SELECT 1; DROP TABLE cards", 10).is_err(),
            "çok ifadeli girdi reddedilmeli"
        );
    }

    #[test]
    fn readonly_query_truncates_at_the_requested_limit() {
        let db = open_test(":memory:");
        for id in 1..=5u64 {
            db.remember(MessageId::new(id), ChannelId::new(1), UserId::new(7));
        }
        let result = db
            .query_readonly("SELECT message_id FROM cards ORDER BY message_id", 2)
            .expect("sorgu çalışmalı");
        assert_eq!(result.returned, 2);
        assert!(result.truncated);
    }
}
