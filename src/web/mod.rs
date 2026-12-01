mod auth;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderValue, StatusCode, header},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::config::Config;
use crate::settings::AppSettings;

pub type SharedSettings = Arc<RwLock<AppSettings>>;
type RolesCache = Arc<tokio::sync::Mutex<Option<(std::time::Instant, Vec<DiscordGuildRolesDto>)>>>;
type ChannelsCache =
    Arc<tokio::sync::Mutex<Option<(std::time::Instant, Vec<DiscordGuildChannelsDto>)>>>;

/// WebUI'ın kendini tanıtması için gereken bilgiler: sürüm, port ve `.env` kaynaklı
/// yedek alan adları (WebUI'daki alan boş bırakıldığında geçerli olan değerler).
///
/// Panel bu bilgileri `/api/info`'dan alır: başlıkta sabit "PORT: 3000" yazmak yerine
/// gerçek port/sürüm gösterilir, alan adı kutularının ipucu da gerçek `.env` değerini yazar.
#[derive(Debug, Clone, serde::Serialize)]
pub struct WebInfo {
    /// Semver taban sürüm (ör. `0.2.0`) — **geriye dönük uyumlu** alan.
    pub version: String,
    /// `v` önekli tam sürüm (ör. `v0.2.0+5.g8fc2692`) — panel bunu gösterir.
    pub full_version: String,
    /// `v` öneksiz tam sürüm (ör. `0.2.0+5.g8fc2692`) — araçlar karşılaştırabilsin.
    pub display_version: String,
    /// Tam etiket isabeti + temiz ağaç (yayın sürümü) mı?
    pub is_release: bool,
    /// Derleme sırasında çalışma ağacı kirli miydi?
    pub is_dirty: bool,
    /// Kısaltılmış commit kimliği (`unknown` olabilir).
    pub git_sha: String,
    /// En yakın etiket (etiket yoksa `null`).
    pub git_tag: Option<String>,
    /// Etiketten bu yana commit sayısı (etiket yoksa `null`).
    pub commits_since_tag: Option<u32>,
    /// Derleme zamanı (UTC, ISO-8601; `SOURCE_DATE_EPOCH` ile tekrarlanabilir).
    pub build_date: String,
    /// Derlenen hedef üçlü (ör. `aarch64-unknown-linux-gnu`).
    pub target: String,
    pub port: u16,
}

impl WebInfo {
    pub fn from_config(config: &Config) -> Self {
        use crate::version;

        Self {
            version: version::SEMVER.to_string(),
            full_version: version::FULL.to_string(),
            display_version: version::DISPLAY.to_string(),
            is_release: version::IS_RELEASE,
            is_dirty: version::IS_DIRTY,
            git_sha: version::GIT_SHA.to_string(),
            git_tag: version::tag().map(str::to_string),
            commits_since_tag: version::commits_since_tag(),
            build_date: version::BUILD_DATE.to_string(),
            target: version::TARGET.to_string(),
            port: config.web_port,
        }
    }
}

#[derive(Clone)]
pub struct WebState {
    pub settings: SharedSettings,
    pub http: Arc<serenity::all::Http>,
    pub cache: Arc<serenity::all::Cache>,
    pub info: WebInfo,
    pub auth: Arc<auth::Auth>,
    pub save_lock: Arc<tokio::sync::Mutex<()>>,
    pub settings_path: Arc<std::path::PathBuf>,
    pub roles_cache: RolesCache,
    pub channels_cache: ChannelsCache,
    /// Çözümlenmiş `.env` yapılandırması (MCP `convert_preview` ve durum özeti için).
    pub config: Arc<Config>,
    /// Dönüştürme önizlemesinde kullanılan paylaşılan HTTP istemcisi.
    pub client: reqwest::Client,
    /// MCP Bearer kimlik doğrulaması; `MCP_TOKEN` yoksa endpoint kapalıdır.
    pub mcp: Option<Arc<crate::mcp::Auth>>,
    /// Süreç/WebUI başlangıcı (MCP `bot_status` uptime).
    pub started: std::time::Instant,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscordRoleDto {
    pub id: String,
    pub name: String,
    pub color: String,
    pub position: u16,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscordGuildRolesDto {
    pub guild_id: String,
    pub guild_name: String,
    pub roles: Vec<DiscordRoleDto>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscordChannelDto {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub parent_id: Option<String>,
    pub nsfw: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscordGuildChannelsDto {
    pub guild_id: String,
    pub guild_name: String,
    pub channels: Vec<DiscordChannelDto>,
}

/// `WEB_TRUSTED_PROXIES=172.17.0.1, ::1` → adres listesi. Geçersiz girdi uyarıyla atlanır; liste
/// boş kalırsa hiçbir proxy'ye güvenilmez (başlık yok sayılır).
fn parse_trusted_proxies(raw: &str) -> Vec<std::net::IpAddr> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            entry
                .parse()
                .inspect_err(|_| {
                    warn!("WEB_TRUSTED_PROXIES içinde geçersiz adres atlandı: {entry:?}")
                })
                .ok()
        })
        .collect()
}

pub async fn start_web_server(
    settings: SharedSettings,
    config: &Config,
    http: Arc<serenity::all::Http>,
    cache: Arc<serenity::all::Cache>,
    client: reqwest::Client,
) {
    let port = config.web_port;
    let secure = crate::config::env_bool("WEB_SECURE_COOKIE", false);
    let trusted_proxies = std::env::var("WEB_TRUSTED_PROXIES")
        .ok()
        .map(|raw| parse_trusted_proxies(&raw));
    let auth = match auth::Auth::new(
        std::env::var("ADMIN_TOKEN").unwrap_or_default(),
        secure,
        trusted_proxies,
    ) {
        Ok(auth) => auth,
        Err(reason) => {
            error!("WebUI disabled: {reason}");
            return;
        }
    };
    let mcp = crate::mcp::auth_from_env();
    if mcp.is_some() {
        info!("MCP endpoint etkin: http://localhost:{port}/mcp (Bearer MCP_TOKEN)");
    } else {
        info!("MCP endpoint kapalı: MCP_TOKEN tanımlı değil");
    }
    let bind = match std::env::var("WEB_BIND")
        .unwrap_or_else(|_| "127.0.0.1".into())
        .parse::<std::net::IpAddr>()
    {
        Ok(bind) => bind,
        Err(_) => {
            error!("WebUI disabled: invalid WEB_BIND");
            return;
        }
    };
    let state = WebState {
        settings,
        http,
        cache,
        info: WebInfo::from_config(config),
        auth,
        save_lock: Arc::new(tokio::sync::Mutex::new(())),
        settings_path: Arc::new(crate::settings::resolve_settings_path()),
        roles_cache: Arc::new(tokio::sync::Mutex::new(None)),
        channels_cache: Arc::new(tokio::sync::Mutex::new(None)),
        config: Arc::new(config.clone()),
        client,
        mcp,
        started: std::time::Instant::now(),
    };

    let app = build_router(state);

    let addr = SocketAddr::from((bind, port));
    info!("WebUI başlatılıyor: http://localhost:{}", port);

    match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => {
            // Peer addresses key the login failure limiter (`auth::login`).
            let service = app.into_make_service_with_connect_info::<SocketAddr>();
            if let Err(e) = axum::serve(listener, service).await {
                error!("WebUI sunucusunda hata oluştu: {:?}", e);
            }
        }
        Err(e) => {
            error!("WebUI {} portuna bağlanamadı: {:?}", port, e);
        }
    }
}

const SETTINGS_BODY_LIMIT: usize = 1024 * 1024;

/// Panelin rotalarını kurar (sunucu ve testler aynı yapıyı kullanır).
///
/// `/mcp` panel router'ının **dışında** tutulur: oturum çerezine değil Bearer tokena
/// dayanır ve CSRF başlığı istemez. Ortak güvenlik başlıkları ve gövde sınırı iki
/// router'a da uygulanır.
fn build_router(state: WebState) -> Router {
    let panel = Router::new()
        .route("/", get(index_handler))
        .route("/app.js", get(app_js_handler))
        // Panel ayarların tamamını gönderir: çok sunuculu kurulum genel 64 KB sınırını aşabilir.
        .route(
            "/api/settings",
            get(get_settings)
                .post(save_settings)
                .layer(DefaultBodyLimit::max(SETTINGS_BODY_LIMIT)),
        )
        .route("/api/info", get(get_info))
        .route("/api/discord/roles", get(get_discord_roles))
        .route("/api/discord/channels", get(get_discord_channels))
        .route("/api/auth/logout", post(auth::logout))
        .route("/api/ready", get(readiness))
        .route("/api/metrics", get(metrics))
        .route_layer(from_fn_with_state(state.auth.clone(), auth::require_login))
        .route("/login", get(auth::page))
        .route("/login.js", get(auth::script))
        .route("/app.css", get(app_css_handler))
        .route("/api/auth/login", post(auth::login))
        .route("/api/health", get(health_check))
        .layer(from_fn(auth::csrf))
        .with_state(state.clone());

    Router::new()
        .merge(panel)
        .route(
            "/mcp",
            post(crate::mcp::handle)
                .get(crate::mcp::method_not_allowed)
                .delete(crate::mcp::method_not_allowed),
        )
        .layer(from_fn(add_security_headers))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

/// Gömülü statik varlığın içerik özetinden türetilen ETag'i (yalnızca bu yollar için).
fn asset_etag(path: &str) -> Option<&'static str> {
    use std::hash::{Hash, Hasher};
    use std::sync::LazyLock;
    fn tag(content: &str) -> String {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        content.hash(&mut hasher);
        format!("\"{:016x}\"", hasher.finish())
    }
    static CSS: LazyLock<String> = LazyLock::new(|| tag(APP_CSS));
    static JS: LazyLock<String> = LazyLock::new(|| tag(APP_JS));
    static LOGIN_JS: LazyLock<String> = LazyLock::new(|| tag(auth::LOGIN_JS));
    match path {
        "/app.css" => Some(CSS.as_str()),
        "/app.js" => Some(JS.as_str()),
        "/login.js" => Some(LOGIN_JS.as_str()),
        _ => None,
    }
}

async fn add_security_headers(req: Request, next: Next) -> Response {
    let etag = asset_etag(req.uri().path());
    let revalidated = etag.is_some_and(|etag| {
        req.headers()
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.split(',').any(|candidate| candidate.trim() == etag))
    });
    let mut response = next.run(req).await;
    // Kimlik doğrulama (ör. `/app.js`) önce çalışır; yalnızca başarılı yanıt 304'e çevrilir.
    if revalidated && response.status() == StatusCode::OK {
        response = StatusCode::NOT_MODIFIED.into_response();
    }
    let headers = response.headers_mut();
    headers.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("X-Frame-Options", HeaderValue::from_static("DENY"));
    headers.insert(
        "Referrer-Policy",
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(
        "Permissions-Policy",
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    // Yönetim paneli (rol ID'leri, sistem istemi) önbelleğe alınmamalı
    // Statik varlıklar (gizli veri taşımaz) ETag ile yeniden doğrulanır: her açılışta ~170 KB tekrar indirilmez, sürüm değişince ETag de değişir.
    match etag {
        Some(etag) => {
            headers.insert("Cache-Control", HeaderValue::from_static("no-cache"));
            if let Ok(value) = HeaderValue::from_str(etag) {
                headers.insert(header::ETAG, value);
            }
        }
        None => {
            headers.insert("Cache-Control", HeaderValue::from_static("no-store"));
        }
    }
    // Panel kendi varlıklarını (/app.css, /app.js) servis eder ve **satır içi olay
    // yöneticisi kullanmaz**: bu yüzden script-src yalnızca 'self' olabilir, enjekte
    // edilen bir metin çalıştırılamaz. style-src'teki 'unsafe-inline' yalnızca
    // CSSOM ile yapılan dinamik stil atamaları ve Google Fonts için bırakıldı.
    headers.insert(
        "Content-Security-Policy",
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
             font-src 'self' https://fonts.gstatic.com; img-src 'self' data:; connect-src 'self'; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    response
}

async fn health_check() -> impl IntoResponse {
    (StatusCode::OK, "OK")
}

async fn readiness() -> impl IntoResponse {
    let discord = crate::telemetry::DISCORD_READY.load(std::sync::atomic::Ordering::Relaxed);
    let database = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        crate::store::blocking(crate::store::healthy),
    )
    .await
    .unwrap_or(false);
    (
        if discord && database {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(serde_json::json!({"discord": discord, "persistent_database": database})),
    )
}

async fn metrics() -> impl IntoResponse {
    Json(crate::telemetry::snapshot())
}

/// Ayarların içerik revizyonu (`ETag` biçiminde, tırnaklı).
///
/// Panel kaydederken bunu `If-Match` ile geri gönderir; arada başka bir sekme kaydettiyse revizyon değişmiştir ve eski görünümden yapılan kayıt reddedilir.
/// İçerikten türetildiği için bot yeniden başlasa da aynı ayarlar aynı revizyonu verir.
pub(crate) fn settings_revision(settings: &AppSettings) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_vec(settings)
        .unwrap_or_default()
        .hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

fn revision_header(revision: &str) -> [(header::HeaderName, HeaderValue); 1] {
    [(
        header::ETAG,
        HeaderValue::from_str(revision).unwrap_or(HeaderValue::from_static("\"\"")),
    )]
}

async fn get_settings(State(state): State<WebState>) -> impl IntoResponse {
    let s = state.settings.read().await;
    (revision_header(&settings_revision(&s)), Json((*s).clone()))
}

/// Panelin başlık bilgileri: sürüm, gerçek WebUI portu ve `.env` kaynaklı alan adları.
async fn get_info(State(state): State<WebState>) -> impl IntoResponse {
    Json(state.info.clone())
}

async fn get_discord_roles(State(state): State<WebState>) -> impl IntoResponse {
    // One refresh at a time; concurrent panels reuse the same short-lived snapshot.
    let mut cached = state.roles_cache.lock().await;
    if let Some((created, roles)) = cached.as_ref()
        && created.elapsed() < std::time::Duration::from_secs(30)
    {
        return Json(roles.clone());
    }
    let mut result: Vec<DiscordGuildRolesDto> = Vec::new();
    let mut uncached_guild_ids = Vec::new();

    // 1. Önce cache'deki sunucuları ve rollerini topla (CacheRef senkron blokta düşürülür)
    {
        let guild_ids = state.cache.guilds();
        for guild_id in guild_ids {
            match state.cache.guild(guild_id) {
                Some(guild) => {
                    let mut roles_list: Vec<DiscordRoleDto> = guild
                        .roles
                        .values()
                        .filter(|r| r.name != "@everyone")
                        .map(role_dto)
                        .collect();

                    roles_list.sort_by_key(|a| std::cmp::Reverse(a.position));

                    result.push(DiscordGuildRolesDto {
                        guild_id: guild.id.to_string(),
                        guild_name: guild.name.clone(),
                        roles: roles_list,
                    });
                }
                _ => {
                    uncached_guild_ids.push(guild_id);
                }
            }
        }
    }

    // At most four cache misses at once; a slow guild cannot wait indefinitely.
    for chunk in uncached_guild_ids.chunks(4) {
        let mut jobs = tokio::task::JoinSet::new();
        for &guild_id in chunk {
            let http = state.http.clone();
            jobs.spawn(async move {
                let roles = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    http.get_guild_roles(guild_id),
                )
                .await
                .ok()?
                .ok()?;
                let mut roles: Vec<_> = roles
                    .iter()
                    .filter(|r| r.name != "@everyone")
                    .map(role_dto)
                    .collect();
                roles.sort_by_key(|r| std::cmp::Reverse(r.position));
                Some(DiscordGuildRolesDto {
                    guild_id: guild_id.to_string(),
                    guild_name: format!("Sunucu {guild_id}"),
                    roles,
                })
            });
        }
        while let Some(result_item) = jobs.join_next().await {
            if let Ok(Some(guild)) = result_item {
                result.push(guild);
            }
        }
    }
    result.sort_by(|a, b| a.guild_id.cmp(&b.guild_id));
    *cached = Some((std::time::Instant::now(), result.clone()));
    Json(result)
}

fn supported_channel_kind(kind: serenity::all::ChannelType) -> bool {
    matches!(
        kind,
        serenity::all::ChannelType::Text
            | serenity::all::ChannelType::News
            | serenity::all::ChannelType::Forum
            | serenity::all::ChannelType::NewsThread
            | serenity::all::ChannelType::PublicThread
            | serenity::all::ChannelType::PrivateThread
    )
}

fn channel_dto(channel: &serenity::all::GuildChannel) -> Option<DiscordChannelDto> {
    if !supported_channel_kind(channel.kind) {
        return None;
    }
    let kind = match channel.kind {
        serenity::all::ChannelType::Text => "text",
        serenity::all::ChannelType::News => "news",
        serenity::all::ChannelType::Forum => "forum",
        serenity::all::ChannelType::NewsThread => "news_thread",
        serenity::all::ChannelType::PublicThread => "public_thread",
        serenity::all::ChannelType::PrivateThread => "private_thread",
        _ => return None,
    };
    Some(DiscordChannelDto {
        id: channel.id.to_string(),
        name: channel.name.clone(),
        kind: kind.to_string(),
        parent_id: channel.parent_id.map(|id| id.to_string()),
        nsfw: channel.nsfw,
    })
}

async fn get_discord_channels(State(state): State<WebState>) -> impl IntoResponse {
    let mut cached = state.channels_cache.lock().await;
    if let Some((created, channels)) = cached.as_ref()
        && created.elapsed() < std::time::Duration::from_secs(30)
    {
        return Json(channels.clone());
    }
    let mut result = Vec::new();
    for guild_id in state.cache.guilds() {
        let Some(guild) = state.cache.guild(guild_id) else {
            continue;
        };
        let mut channels: Vec<_> = guild.channels.values().filter_map(channel_dto).collect();
        channels.extend(guild.threads.iter().filter_map(channel_dto));
        channels.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        result.push(DiscordGuildChannelsDto {
            guild_id: guild.id.to_string(),
            guild_name: guild.name.clone(),
            channels,
        });
    }
    result.sort_by(|a, b| a.guild_id.cmp(&b.guild_id));
    *cached = Some((std::time::Instant::now(), result.clone()));
    Json(result)
}

fn role_dto(role: &serenity::all::Role) -> DiscordRoleDto {
    DiscordRoleDto {
        id: role.id.to_string(),
        name: role.name.clone(),
        color: if role.colour.0 == 0 {
            "#94a3b8".into()
        } else {
            format!("#{:06x}", role.colour.0)
        },
        position: role.position,
    }
}

/// Kayıt işleminin başarısızlık nedeni.
#[derive(Debug)]
pub(crate) enum SaveFailure {
    /// Beklenen revizyon güncel revizyonla uyuşmuyor: ayarlar bu görünüm yüklendikten sonra değişti.
    Conflict,
    /// Yeni ayar gövdesi kurulamadı (ör. MCP yaması şemaya uymuyor).
    Invalid(String),
    Write(String),
}

/// Panelin ve MCP'nin tek ayar kayıt yolu. Kilit altında revizyonu karşılaştırır (iki sekme aynı
/// anda kaydetse de yalnızca ilki geçer), `build` ile güncel ayardan yenisini kurar, normalize
/// eder, diske yazar ve bellekte yayınlar.
///
/// Şema sürümü dışarıdan gelmez; sunucudaki değer **korunur**. Aksi hâlde sürüm 0'a düşer ve
/// sunucu ayarları göçü her açılışta yeniden çalışarak bilerek sabitlenen bölümleri sessizce
/// mirasa döndürebilirdi. İş sahiplenilmiş görevde yürür: çağıran bağlantıyı kesse de disk ve
/// bellek ayrışmaz.
pub(crate) async fn commit_settings(
    state: WebState,
    expected_revision: Option<String>,
    build: impl FnOnce(&AppSettings) -> Result<AppSettings, String> + Send + 'static,
) -> Result<AppSettings, SaveFailure> {
    tokio::spawn(async move {
        let _writer = state.save_lock.lock_owned().await;
        let mut next = {
            let current = state.settings.read().await;
            if expected_revision.as_deref().is_some_and(|expected| {
                expected.trim().trim_matches('"') != settings_revision(&current).trim_matches('"')
            }) {
                return Err(SaveFailure::Conflict);
            }
            let mut next = build(&current).map_err(SaveFailure::Invalid)?;
            next.schema_version = current.schema_version;
            next
        };
        // Filtreler, motor aralıkları, kanal/sunucu kimlikleri ve AI metin sınırları tek yerde.
        next.sanitize_for_save();
        let persisted = next.clone();
        let settings_path = state.settings_path.clone();
        tokio::task::spawn_blocking(move || persisted.save_to(&settings_path))
            .await
            .map_err(|e| SaveFailure::Write(e.to_string()))?
            .map_err(|e| SaveFailure::Write(e.to_string()))?;
        *state.settings.write().await = next.clone();
        Ok(next)
    })
    .await
    .unwrap_or_else(|e| Err(SaveFailure::Write(e.to_string())))
}

async fn save_settings(
    State(state): State<WebState>,
    headers: axum::http::HeaderMap,
    Json(new_settings): Json<AppSettings>,
) -> Response {
    let expected_revision = headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let update = commit_settings(state, expected_revision, move |_| Ok(new_settings)).await;
    match update {
        Ok(settings) => (
            StatusCode::OK,
            revision_header(&settings_revision(&settings)),
            Json(serde_json::json!({"success": true, "settings": settings})),
        )
            .into_response(),
        Err(SaveFailure::Conflict) => (
            StatusCode::PRECONDITION_FAILED,
            Json(serde_json::json!({
                "success": false,
                "conflict": true,
                "error": "Ayarlar başka bir sekmede değiştirildi"
            })),
        )
            .into_response(),
        Err(failure) => {
            error!("Settings transaction failed: {failure:?}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(
                    serde_json::json!({"success": false, "error": "Ayarlar kaydedilemedi; sunucu logunu kontrol edin"}),
                ),
            )
                .into_response()
        }
    }
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

/// Panelin gömülü varlıkları. Derleme sırasında ikiliye gömülür: çalışma anında
/// `src/web/ui` dizinine ihtiyaç yoktur (systemd/Docker dağıtımı değişmez), görünüm
/// katmanı ise Rust metni yerine gerçek HTML/CSS/JS dosyalarında yaşar.
const INDEX_HTML: &str = include_str!("ui/index.html");
const APP_CSS: &str = include_str!("ui/app.css");
const APP_JS: &str = include_str!("ui/app.js");

/// Panelin stil dosyası (gömülü). Önbellek başlığı ve ETag ara katmandan gelir.
async fn app_css_handler() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS)
}

/// Panelin istemci mantığı (gömülü). Panelde satır içi olay yöneticisi
/// kullanılmadığı için CSP `script-src 'self'` ile sıkı tutulabilir.
async fn app_js_handler() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        APP_JS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            discord_token: "test-token".to_string(),
            delete_original: true,
            groq_api_key: None,
            gemini_api_key: None,
            reddit_client_id: "test-id".to_string(),
            instagram_sessionid: None,
            web_port: 8123,
            dev_guild_id: None,
            owner_id: None,
            zipline: None,
            cobalt_url: None,
        }
    }

    /// Panelin başlık bilgileri gerçek yapılandırmadan üretilir: sabit "PORT: 3000" yok.
    #[test]
    fn info_payload_carries_version_and_port() {
        let info = WebInfo::from_config(&config());

        assert_eq!(info.port, 8123);
        assert_eq!(info.version, crate::version::SEMVER);
        // Sürüm alanları derleme zamanında gömülen değerlerle tutarlı olmalı: panel ve
        // `/api/info` hangi ikilinin çalıştığını kesin olarak gösterebilsin.
        assert_eq!(info.full_version, crate::version::FULL);
        assert_eq!(info.display_version, crate::version::DISPLAY);
        assert_eq!(info.is_release, crate::version::IS_RELEASE);
        assert_eq!(info.git_sha, crate::version::GIT_SHA);
        assert_eq!(info.git_tag.as_deref(), crate::version::tag());
        assert_eq!(info.commits_since_tag, crate::version::commits_since_tag());
        assert_eq!(info.build_date, crate::version::BUILD_DATE);
        assert_eq!(info.target, crate::version::TARGET);
        assert!(
            info.full_version.starts_with('v'),
            "panel biçimi: {}",
            info.full_version
        );
    }

    /// **Varlık sözleşmesi:** görünüm katmanı ayrı dosyalara taşındığı için
    /// (`ui/index.html` / `ui/app.css` / `ui/app.js`) panel ile ayar modeli arasındaki bağ
    /// artık derleyicinin göremediği bir sözleşmedir. Bu test kopuk bağları yakalar:
    /// HTML'de bulunmayan bir kimliğe erişen istemci, stilini kaybetmiş bir sınıf, panelde
    /// anahtarı olmayan bir ayar alanı ya da sunucuda rotası olmayan bir API isteği.
    #[test]
    fn panel_assets_agree_on_ids_classes_controls_and_routes() {
        use std::collections::BTreeSet;

        /// Desenin birinci grubunu küme olarak toplar (yinelenenler tekilleşir).
        fn capture(haystack: &str, pattern: &str) -> BTreeSet<String> {
            regex::Regex::new(pattern)
                .expect("desen geçerli olmalı")
                .captures_iter(haystack)
                .map(|captures| captures[1].to_string())
                .collect()
        }

        let page_ids = capture(INDEX_HTML, r#"id="([^"]+)""#);
        assert!(page_ids.len() > 50, "panel alanları eksik görünüyor");

        // 1) İstemci yalnızca sayfada var olan kimliklere erişir.
        let looked_up = capture(APP_JS, r#"\$\('([^']+)'\)"#);
        assert!(!looked_up.is_empty(), "istemci mantığı alanları bulmalı");
        let missing_ids: Vec<&String> = looked_up.difference(&page_ids).collect();
        assert!(
            missing_ids.is_empty(),
            "panelde bulunmayan kimlikler: {missing_ids:?}"
        );

        // 2) İstemcinin değiştirdiği her sınıfın stili vardır (bölme sırasında stil kaybı
        //    sessizce bozuk görünüme yol açıyordu).
        let toggled = capture(APP_JS, r#"classList\.(?:add|remove|toggle)\(\s*'([\w-]+)'"#);
        let styled = capture(APP_CSS, r#"\.([A-Za-z][\w-]*)"#);
        let unstyled: Vec<&String> = toggled.difference(&styled).collect();
        assert!(unstyled.is_empty(), "stili olmayan sınıflar: {unstyled:?}");

        // 3) Panel anahtarları gerçek ayar şemasıyla **iki yönlü** örtüşür: eksik anahtar
        //    düzenlenemeyen bir ayar, fazla anahtar sessizce kaybolan bir değer demektir.
        let engine = serde_json::to_value(crate::settings::EngineSettings::default())
            .expect("motor ayarları serileştirilmeli");
        let engine = engine.as_object().expect("motor ayarları nesne olmalı");

        let booleans = |value: &serde_json::Value| value.is_boolean();
        let expected_switches: BTreeSet<String> = engine
            .iter()
            .filter(|(_, value)| booleans(value))
            .map(|(key, _)| key.clone())
            .collect();
        assert_eq!(
            capture(INDEX_HTML, r#"data-engine-switch="([a-z_]+)""#),
            expected_switches,
            "her mantıksal motor ayarının panelde bir anahtarı olmalı"
        );

        let expected_ranges: BTreeSet<String> = engine
            .iter()
            .filter(|(_, value)| value.is_number())
            .map(|(key, _)| key.clone())
            .collect();
        assert_eq!(
            capture(INDEX_HTML, r#"data-engine-range="([a-z_]+)""#),
            expected_ranges,
            "sayısal motor ayarlarının panelde kaydırıcısı olmalı"
        );

        let expected_emojis: BTreeSet<String> = engine["emojis"]
            .as_object()
            .expect("emoji seti nesne olmalı")
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            capture(INDEX_HTML, r#"data-emoji-key="([a-z_]+)""#),
            expected_emojis,
            "emoji setindeki her alanın kutusu olmalı"
        );

        let modules = serde_json::to_value(crate::settings::AppSettings::default().modules)
            .expect("modüller serileştirilmeli");
        let module_keys: BTreeSet<String> = modules
            .as_object()
            .expect("modüller nesne olmalı")
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            capture(INDEX_HTML, r#"data-module-key="([a-z_]+)""#),
            module_keys,
            "her modülün panelde bir anahtarı olmalı"
        );

        // 4) İstemci yalnızca sunucuda tanımlı API yollarını çağırır (bkz. `build_router`).
        let routed: BTreeSet<String> = [
            "/api/settings",
            "/api/info",
            "/api/discord/roles",
            "/api/discord/channels",
            "/api/health",
            "/api/auth/logout",
            "/api/ready",
            "/api/metrics",
        ]
        .iter()
        .map(|path| (*path).to_string())
        .collect();
        let called = capture(APP_JS, r#"'(/api/[a-z/]*[a-z])'"#);
        assert!(!called.is_empty(), "panel API uçlarını çağırmalı");
        let unrouted: Vec<&String> = called.difference(&routed).collect();

        // 5) **Tek çözümleme kaynağı:** panel, sunucu ayarını bölüm bazlı sparse çözümlemeli
        //    (Rust `resolve_settings` ile aynı semantik) ve sunucuya yalnızca sabitlenen
        //    bölümleri göndermelidir. Aksi hâlde sunucu kaydı yeniden tam kopyaya dönerdi.
        for marker in [
            "function resolveSettings",
            "function buildGuildsPayload",
            "function resetBlockToGlobal",
        ] {
            assert!(
                APP_JS.contains(marker),
                "panelde bölüm bazlı sparse çözümleme izi bulunamadı: {marker}"
            );
        }
        assert!(
            unrouted.is_empty(),
            "rotası olmayan API yolları: {unrouted:?}"
        );
    }

    /// Panel HTML'i **dengeli** ve **beklenen şekilde iç içe** olmalıdır.
    ///
    /// Kapanmayan tek bir `<div>`, tarayıcının hata düzeltmesiyle izleyen TÜM bölümü yanlış bir
    /// kapsayıcıya hapseder: "medya" bölümündeki dağılma tam buydu — kaldırılan "medya yöntemi"
    /// seçiminden artakalan `<div class="tile tile--static">` + `<div class="tile-body">`
    /// sarmalayıcıları kapanmadan kalmış, ızgaranın geri kalanı ve emoji alanları
    /// `tile--static`in (satır yönlü) çocuğu olarak dar sütunlara sıkışmıştı.
    #[test]
    fn panel_markup_is_balanced_and_nested_as_expected() {
        // Yorumlar ayıklanır: içlerindeki `<...>` dizileri etiket sanılmasın.
        let mut html = INDEX_HTML.to_string();
        while let (Some(start), Some(end)) = (html.find("<!--"), html.find("-->")) {
            if end < start {
                break;
            }
            html.replace_range(start..end + 3, "");
        }

        const VOID: [&str; 14] = [
            "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
            "source", "track", "wbr",
        ];
        let tag =
            regex::Regex::new(r"<(/?)([a-zA-Z][a-zA-Z0-9-]*)([^>]*)>").expect("desen geçerli");

        // (etiket adı, ham açılış etiketi) yığını: ham etiket, sınıf denetimi için tutulur.
        let mut stack: Vec<(String, String)> = Vec::new();
        // Izgaraların ataları: bir `tile` içine hapsolurlarsa alanlar dar sütunlara sıkışır.
        let mut gridd_ancestors: Vec<(String, Vec<String>)> = Vec::new();
        const GRIDS: [&str; 3] = ["tile-grid", "range-grid", "emoji-grid"];

        for captures in tag.captures_iter(&html) {
            let closing = &captures[1] == "/";
            let name = captures[2].to_lowercase();
            let raw = captures[0].to_string();
            let rest = captures[3].trim();

            for grid in GRIDS {
                if raw.contains(&format!("class=\"{grid}\"")) {
                    gridd_ancestors.push((
                        grid.to_string(),
                        stack.iter().map(|(_, raw)| raw.clone()).collect(),
                    ));
                }
            }

            // Boşluk (void) elemanlar ve kendini kapatan etiketler yığına girmez.
            if VOID.contains(&name.as_str()) || rest.ends_with('/') {
                continue;
            }

            if closing {
                let (opened, _) = stack
                    .pop()
                    .unwrap_or_else(|| panic!("fazladan kapanış etiketi: </{name}>"));
                assert_eq!(
                    opened, name,
                    "yanlış kapanış: <{opened}> beklenirken </{name}>"
                );
            } else {
                stack.push((name, raw));
            }
        }

        assert!(stack.is_empty(), "kapanmayan etiketler: {stack:?}");
        assert!(
            !html.contains("tile--static"),
            "kaldırılan sarmalayıcı sınıfı geri gelmemeli: dengesizlik kaynağıydı"
        );

        // Izgaralar başka bir `tile`ın çocuğu olmamalı: ekran görüntüsündeki sıkışma tam
        // olarak buydu (ızgara içeriği bir `tile--static`in satır yönlü flex'ine düşmüştü).
        for grid in GRIDS {
            assert!(
                gridd_ancestors.iter().any(|(name, _)| name == grid),
                "panelde `{grid}` bulunamadı"
            );
        }
        for (grid, ancestors) in &gridd_ancestors {
            assert!(
                !ancestors.iter().any(|tag| tag.contains("tile")),
                "`{grid}` bir `tile` içine hapsolmuş: {ancestors:?}"
            );
        }
    }

    /// CSP `script-src 'self'` ile sıkı tutulduğu için panelde **satır içi** kod ve olay
    /// yöneticisi bulunmamalıdır; aksi hâlde sertleştirme paneli sessizce kırardı.
    #[test]
    fn panel_has_no_inline_scripts_or_handlers() {
        assert_eq!(
            INDEX_HTML.matches("<script").count(),
            1,
            "istemci mantığı yalnızca bir dış dosyadan yüklenmeli"
        );
        assert!(
            INDEX_HTML.contains(r#"<script src="/app.js""#),
            "script etiketi dış dosyayı göstermeli"
        );

        for attribute in [
            "onclick=",
            "onchange=",
            "oninput=",
            "onsubmit=",
            "onkeyup=",
            "onkeydown=",
            "onblur=",
            "onfocus=",
            "onload=",
            "onerror=",
            "onmouseover=",
            "ondragstart=",
        ] {
            assert!(
                !INDEX_HTML.contains(attribute),
                "satır içi olay yöneticisi CSP ile uyumlu değil: {attribute}"
            );
        }
        assert!(
            !INDEX_HTML.contains("style=\""),
            "satır içi stil kullanılmamalı (CSSOM ile atama serbest)"
        );
        assert!(
            !APP_JS.contains("new Function(") && !APP_JS.contains("eval("),
            "CSP eval/Function kullanımını engeller"
        );
    }

    /// Panel, gömülü varlıkları ve API uçları gerçek HTTP isteğiyle doğrulanır.
    #[tokio::test]
    async fn web_api_serves_the_panel_and_info_payload() {
        let settings_path = std::env::temp_dir().join(format!(
            "botgek-web-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let state = WebState {
            settings: Arc::new(RwLock::new(AppSettings::default())),
            http: Arc::new(serenity::all::Http::new("test-token")),
            cache: Arc::new(serenity::all::Cache::new()),
            info: WebInfo::from_config(&config()),
            auth: auth::Auth::new("test-administrator-token-32-characters".into(), false, None)
                .unwrap(),
            save_lock: Arc::new(tokio::sync::Mutex::new(())),
            settings_path: Arc::new(settings_path.clone()),
            roles_cache: Arc::new(tokio::sync::Mutex::new(None)),
            channels_cache: Arc::new(tokio::sync::Mutex::new(None)),
            config: Arc::new(config()),
            client: reqwest::Client::new(),
            mcp: Some(crate::mcp::Auth::new("test-mcp-token-32-characters-long".into()).unwrap()),
            started: std::time::Instant::now(),
        };

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test dinleyicisi");
        let addr = listener.local_addr().expect("adres");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        let base = format!("http://{addr}");
        let anonymous = reqwest::Client::new();
        assert_eq!(
            anonymous
                .get(format!("{base}/api/settings"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            anonymous
                .post(format!("{base}/api/auth/login"))
                .json(&serde_json::json!({"token":"incorrect"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            anonymous
                .post(format!("{base}/api/auth/login"))
                .header("x-botgek-request", "1")
                .json(&serde_json::json!({"token":"incorrect"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let login = reqwest::Client::new()
            .post(format!("{base}/api/auth/login"))
            .header("x-botgek-request", "1")
            .json(&serde_json::json!({"token": "test-administrator-token-32-characters"}))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::NO_CONTENT);
        let cookie = login.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::COOKIE, cookie.parse().unwrap());
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .unwrap();

        // 1) Panel (HTML) servis edilir: dinamik alanlar ve gömülü varlık bağlantıları.
        let page = client
            .get(format!("{base}/"))
            .send()
            .await
            .expect("panel isteği")
            .text()
            .await
            .expect("panel gövdesi");
        assert!(
            page.contains("id=\"app-version\""),
            "sürüm alanı panelde olmalı"
        );
        assert!(
            page.contains("id=\"system-status\""),
            "durum alanı panelde olmalı"
        );
        assert!(page.contains("/app.css"), "panel stil dosyasını istemeli");
        assert!(page.contains("/app.js"), "panel istemci mantığını istemeli");
        assert!(
            !page.contains("server-inheritance-notice"),
            "kaldırılan ölü öğe panelde olmamalı"
        );
        // Panelde satır içi olay yöneticisi ve satır içi stil yoktur: yanıt sonrası
        // sertleştirilen CSP (script-src 'self') bu yüzden yeterlidir.
        assert!(
            !page.contains("onclick="),
            "satır içi olay yöneticisi CSP ile uyumlu değil"
        );
        assert!(!page.contains("style=\""), "satır içi stil kullanılmamalı");

        // 2) Stil dosyası: doğru içerik türü + katman sırası sözleşmesi.
        let css_response = client
            .get(format!("{base}/app.css"))
            .send()
            .await
            .expect("css isteği");
        assert_eq!(css_response.status(), reqwest::StatusCode::OK);
        assert!(
            css_response.headers()[reqwest::header::CONTENT_TYPE]
                .to_str()
                .expect("css içerik türü")
                .starts_with("text/css"),
            "css doğru içerik türüyle servis edilmeli"
        );
        let css = css_response.text().await.expect("css gövdesi");
        // Katman hatası (menünün sonraki panelin arkasında kalması) tekrar etmesin:
        // panellerde stacking context yaratan backdrop-filter bulunmamalı ve açılır menü
        // katmanı komut çubuğundan yüksek olmalı.
        assert!(
            !css.contains("backdrop-filter:"),
            "backdrop-filter açılır menüyü sonraki panelin arkasında bırakıyordu"
        );
        assert!(
            css.contains("--z-dropdown: 200"),
            "açılır menü katmanı tanımlı olmalı"
        );
        assert!(
            css.contains("z-index: var(--z-dropdown)"),
            "açılır menü komut çubuğunun üzerinde olmalı"
        );

        // 3) İstemci mantığı servis edilir: /api/info çağrısı ve dinamik alan yazımı.
        let js_response = client
            .get(format!("{base}/app.js"))
            .send()
            .await
            .expect("js isteği");
        assert_eq!(js_response.status(), reqwest::StatusCode::OK);
        let js = js_response.text().await.expect("js gövdesi");
        assert!(js.contains("fetchInfo()"), "panel /api/info'yu çağırmalı");
        assert!(js.contains("'app-version'"), "sürüm alanı doldurulmalı");
        assert!(js.contains("'system-status'"), "durum alanı doldurulmalı");

        // 4) /api/info gerçek sürüm ve portu döner.
        let info: serde_json::Value = client
            .get(format!("{base}/api/info"))
            .send()
            .await
            .expect("info isteği")
            .json()
            .await
            .expect("info gövdesi");
        assert_eq!(info["port"], 8123);
        assert_eq!(info["version"], crate::version::SEMVER);
        assert_eq!(info["full_version"], crate::version::FULL);
        assert_eq!(info["is_release"], crate::version::IS_RELEASE);
        assert_eq!(info["git_sha"], crate::version::GIT_SHA);
        assert_eq!(info["build_date"], crate::version::BUILD_DATE);
        assert_eq!(info["target"], crate::version::TARGET);

        // 5) /api/settings eski `role_filter` alanını döndürmez (tek gerçek: role_filters).
        let settings: serde_json::Value = client
            .get(format!("{base}/api/settings"))
            .send()
            .await
            .expect("ayar isteği")
            .json()
            .await
            .expect("ayar gövdesi");
        assert!(
            settings.get("role_filter").is_none(),
            "eski çift alan API'de görünmemeli"
        );
        assert_eq!(settings["modules"]["ai_chat"], true);

        // 6) Güvenlik başlıkları varlıklarda da geçerli; sertleştirilmiş CSP satır içi
        //    script'e izin vermez (panel bu yüzden /app.js'ten yüklenir).
        let health = client
            .get(format!("{base}/api/health"))
            .send()
            .await
            .expect("sağlık isteği");
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        assert_eq!(health.text().await.expect("sağlık gövdesi"), "OK");

        for (path, content_type) in [
            ("/", "text/html"),
            ("/app.css", "text/css"),
            ("/app.js", "text/javascript"),
        ] {
            let response = client
                .get(format!("{base}{path}"))
                .send()
                .await
                .expect("varlık isteği");
            assert_eq!(response.status(), reqwest::StatusCode::OK, "{path}");
            let headers = response.headers().clone();

            let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
            assert!(
                header("content-type").is_some_and(|value| value.starts_with(content_type)),
                "{path} içerik türü: {:?}",
                header("content-type")
            );
            if path == "/" {
                assert_eq!(
                    header("cache-control"),
                    Some("no-store"),
                    "{path} önbelleğe alınmamalı"
                );
            } else {
                // Statik varlık: yeniden doğrulanır, aynı ETag ile 304 döner.
                assert_eq!(header("cache-control"), Some("no-cache"), "{path}");
                let etag = header("etag").expect("ETag olmalı").to_string();
                let again = client
                    .get(format!("{base}{path}"))
                    .header("if-none-match", &etag)
                    .send()
                    .await
                    .expect("yeniden doğrulama");
                assert_eq!(again.status(), reqwest::StatusCode::NOT_MODIFIED, "{path}");
            }
            assert_eq!(header("x-content-type-options"), Some("nosniff"), "{path}");
            assert_eq!(header("x-frame-options"), Some("DENY"), "{path}");
            assert_eq!(
                header("referrer-policy"),
                Some("strict-origin-when-cross-origin"),
                "{path}"
            );

            let csp = header("content-security-policy").expect("CSP başlığı olmalı");
            assert!(csp.contains("script-src 'self'"), "{path} CSP: {csp}");
            assert!(
                !csp.contains("script-src 'unsafe-inline'"),
                "{path} satır içi script izni verilmemeli: {csp}"
            );
        }

        assert_eq!(
            client
                .post(format!("{base}/api/settings"))
                .json(&serde_json::json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        // Genel 64 KB sınırını aşan ayar gövdesi kabul edilir; ayar sınırını aşan reddedilir.
        for (padding, status) in [
            (100 * 1024, StatusCode::OK),
            (SETTINGS_BODY_LIMIT, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let response = client
                .post(format!("{base}/api/settings"))
                .header("x-botgek-request", "1")
                .header("content-type", "application/json")
                .body(format!("{{}}{}", " ".repeat(padding)))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), status);
        }
        let saved = client.post(format!("{base}/api/settings"))
            .header("x-botgek-request", "1")
            .json(&serde_json::json!({"schema_version":999,"role_filters":{"spotify":{"mode":"allowlist","roles":[" 42 ", "bad", "42"]}}}))
            .send().await.unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let saved: serde_json::Value = saved.json().await.unwrap();
        assert_eq!(
            saved["settings"]["schema_version"],
            crate::settings::SETTINGS_SCHEMA_VERSION
        );
        assert_eq!(
            saved["settings"]["role_filters"]["spotify"]["roles"],
            serde_json::json!(["42"])
        );
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(disk, saved["settings"]);
        assert_eq!(
            client
                .get(format!("{base}/api/settings"))
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap(),
            disk
        );
        assert_eq!(
            client
                .get(format!("{base}/api/ready"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            client
                .get(format!("{base}/api/metrics"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        let first = client
            .post(format!("{base}/api/settings"))
            .header("x-botgek-request", "1")
            .json(&serde_json::json!({"modules":{"twitter":false}}));
        let second = client
            .post(format!("{base}/api/settings"))
            .header("x-botgek-request", "1")
            .json(&serde_json::json!({"modules":{"twitter":true}}));
        let (first, second) = tokio::join!(first.send(), second.send());
        assert_eq!(first.unwrap().status(), StatusCode::OK);
        assert_eq!(second.unwrap().status(), StatusCode::OK);
        let published: serde_json::Value = client
            .get(format!("{base}/api/settings"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            published, persisted,
            "concurrent writes publish the same state to memory and disk"
        );

        // İki sekme aynı revizyonu yükler; ilk kayıt geçer, eski görünümden yapılan ikinci kayıt 412 ile reddedilir ve ilkini ezmez.
        let loaded = client
            .get(format!("{base}/api/settings"))
            .send()
            .await
            .unwrap();
        let revision = loaded
            .headers()
            .get("etag")
            .expect("ayarlar revizyon taşımalı")
            .to_str()
            .unwrap()
            .to_string();
        let tab_a = client
            .post(format!("{base}/api/settings"))
            .header("x-botgek-request", "1")
            .header("if-match", &revision)
            .json(&serde_json::json!({"modules":{"reddit":false}}))
            .send()
            .await
            .unwrap();
        assert_eq!(tab_a.status(), StatusCode::OK);
        let new_revision = tab_a
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert_ne!(new_revision, revision, "kayıt revizyonu değiştirmeli");
        let tab_b = client
            .post(format!("{base}/api/settings"))
            .header("x-botgek-request", "1")
            .header("if-match", &revision)
            .json(&serde_json::json!({"modules":{"tiktok":false}}))
            .send()
            .await
            .unwrap();
        assert_eq!(tab_b.status(), StatusCode::PRECONDITION_FAILED);
        let current: serde_json::Value = client
            .get(format!("{base}/api/settings"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            current["modules"]["reddit"], false,
            "ilk sekmenin kaydı korunmalı"
        );
        assert_eq!(
            current["modules"]["tiktok"], true,
            "eski sekmenin kaydı uygulanmamalı"
        );
        let published = current;
        std::fs::remove_file(&settings_path).unwrap();
        std::fs::create_dir(&settings_path).unwrap();
        let failed = client
            .post(format!("{base}/api/settings"))
            .header("x-botgek-request", "1")
            .json(&serde_json::json!({"ai":{"model":"must-not-publish"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            client
                .get(format!("{base}/api/settings"))
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap(),
            published
        );
        std::fs::remove_dir(&settings_path).unwrap();
        assert_eq!(
            client
                .post(format!("{base}/api/auth/logout"))
                .header("x-botgek-request", "1")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            client
                .get(format!("{base}/api/settings"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        server.abort();
    }

    /// `/mcp`, panel oturumundan bağımsızdır: Bearer token ister ve hem 2026-07-28
    /// (`server/discover`/`tools/*`) hem eski `initialize` akışını yanıtlar.
    #[tokio::test]
    async fn mcp_endpoint_authenticates_and_serves_tools() {
        const TOKEN: &str = "test-mcp-token-32-characters-long";
        let settings_path = std::env::temp_dir().join(format!(
            "botgek-mcp-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path_for_disk = settings_path.clone();
        let state = WebState {
            settings: Arc::new(RwLock::new(AppSettings::default())),
            http: Arc::new(serenity::all::Http::new("test-token")),
            cache: Arc::new(serenity::all::Cache::new()),
            info: WebInfo::from_config(&config()),
            auth: auth::Auth::new("test-administrator-token-32-characters".into(), false, None)
                .unwrap(),
            save_lock: Arc::new(tokio::sync::Mutex::new(())),
            settings_path: Arc::new(settings_path),
            roles_cache: Arc::new(tokio::sync::Mutex::new(None)),
            channels_cache: Arc::new(tokio::sync::Mutex::new(None)),
            config: Arc::new(config()),
            client: reqwest::Client::new(),
            mcp: Some(crate::mcp::Auth::new(TOKEN.into()).unwrap()),
            started: std::time::Instant::now(),
        };

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("test dinleyicisi");
        let addr = listener.local_addr().expect("adres");
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });
        let base = format!("http://{addr}");
        let http = reqwest::Client::new();

        let unauthorized = http
            .post(format!("{base}/mcp"))
            .json(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
            .send()
            .await
            .expect("yetkisiz istek");
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

        let listed = http
            .post(format!("{base}/mcp"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header("mcp-protocol-version", "2026-07-28")
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}
            }))
            .send()
            .await
            .expect("araç listesi");
        assert_eq!(listed.status(), StatusCode::OK);
        let listed: serde_json::Value = listed.json().await.expect("JSON gövde");
        assert_eq!(listed["result"]["resultType"], "complete");
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .expect("tools dizisi")
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"convert_preview"), "{names:?}");
        assert!(names.contains(&"settings_patch"), "{names:?}");

        let status = http
            .post(format!("{base}/mcp"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {"name": "bot_status", "arguments": {}}
            }))
            .send()
            .await
            .expect("araç çağrısı");
        assert_eq!(status.status(), StatusCode::OK);
        let status: serde_json::Value = status.json().await.expect("JSON gövde");
        assert_eq!(status["result"]["isError"], false);
        let text = status["result"]["content"][0]["text"]
            .as_str()
            .expect("metin içeriği");
        assert!(text.contains("\"semver\""), "{text}");
        assert!(text.contains(crate::version::SEMVER), "{text}");

        // `logging/setLevel` bir istektir: boş gövdeli 202 değil, JSON-RPC sonucu alır.
        let set_level = http
            .post(format!("{base}/mcp"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "logging/setLevel",
                "params": {"level": "debug"}
            }))
            .send()
            .await
            .expect("log seviyesi");
        assert_eq!(set_level.status(), StatusCode::OK);
        let set_level: serde_json::Value = set_level.json().await.expect("JSON gövde");
        assert_eq!(set_level["id"], 5);
        assert!(set_level["result"].is_object(), "{set_level}");

        // Bilinmeyen araç, araç sonucu değil protokol hatasıdır (-32602).
        let unknown = http
            .post(format!("{base}/mcp"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {"name": "olmayan_arac", "arguments": {}}
            }))
            .send()
            .await
            .expect("bilinmeyen araç");
        let unknown: serde_json::Value = unknown.json().await.expect("JSON gövde");
        assert_eq!(unknown["error"]["code"], -32602, "{unknown}");

        // Ayarlar MCP üzerinden değiştirilebilir: aynı normalizasyon ve diske yazma.
        let patched = http
            .post(format!("{base}/mcp"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "settings_patch",
                    "arguments": {"patch": {"modules": {"tiktok": false}}}
                }
            }))
            .send()
            .await
            .expect("ayar yaması");
        let patched: serde_json::Value = patched.json().await.expect("JSON gövde");
        assert_eq!(patched["result"]["isError"], false, "{patched}");
        let disk = std::fs::read_to_string(&path_for_disk).expect("ayar dosyası yazılmalı");
        let disk: serde_json::Value = serde_json::from_str(&disk).expect("geçerli JSON");
        assert_eq!(disk["modules"]["tiktok"], false);
        let _ = std::fs::remove_file(&path_for_disk);

        let legacy = http
            .post(format!("{base}/mcp"))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"}
            }))
            .send()
            .await
            .expect("eski el sıkışma");
        let legacy: serde_json::Value = legacy.json().await.expect("JSON gövde");
        assert_eq!(legacy["result"]["protocolVersion"], "2024-11-05");

        server.abort();
    }
}
