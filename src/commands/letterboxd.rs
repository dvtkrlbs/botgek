//! `/letterboxd takip|bırak|liste`: kanalın takip ettiği Letterboxd hesaplarını yönetir.
//! `/kimizledi film`: sunucuda takip edilen hesaplardan filmi kimlerin izlediğini ve puanlarını
//! o anda hesap hesap sorar (önbellek yok). Herkes kullanabilir.
//! Yeni günlük kayıtlarını kanala gönderen yoklama [`crate::letterboxd_feed`] içindedir.
//!
//! Komut yalnızca sunucu kanalında, botun üye olduğu sunucuda çalışır (kartı bot gönderir).
//! Varsayılan olarak Sunucuyu Yönet yetkisi ister; sunucu yöneticisi Discord'un entegrasyon
//! ayarından bunu değiştirebilir.

use serenity::all::{
    ChannelId, CommandDataOptionValue, CommandInteraction, CommandOptionType, CommandType, Context,
    CreateAllowedMentions, CreateCommand, CreateCommandOption, EditInteractionResponse, GuildId,
    InstallationContext, InteractionContext, Permissions,
};
use tracing::{debug, error, warn};

use super::{bot_is_in_channel, reply_ephemeral};
use crate::converters::builtin::letterboxd::{self, DiaryError, FilmRef, Viewing};
use crate::converters::builtin::render::escape_markdown;
use crate::converters::parser::letterboxd_profile_user;
use crate::store::{self, FollowOutcome};

pub const LETTERBOXD_COMMAND: &str = "letterboxd";
pub const WHO_WATCHED_COMMAND: &str = "kimizledi";
const FILM_OPTION: &str = "film";
/// Discord mesaj sınırının (2000) altında kalır; taşan satırlar "ve N kişi daha" olur.
const WHO_WATCHED_LIMIT: usize = 1_900;
/// Bot genelinde aynı anda tek sorgu: herkese açık komut Letterboxd'a istek patlaması
/// yaratıp ortak IP'yi (önizleme ve takip akışı dâhil) engelletmesin.
static WHO_WATCHED_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const FOLLOW: &str = "takip";
const UNFOLLOW: &str = "bırak";
const LIST: &str = "liste";
const USER_OPTION: &str = "kullanıcı";
/// Tek komutta virgülle verilebilecek en fazla hesap: takip her hesabın akışını çeker.
const MAX_USERS_PER_COMMAND: usize = 10;
/// Sunucu başına takip sınırı: yoklama turunun uzunluğunu sınırlar.
const MAX_FOLLOWS_PER_GUILD: i64 = 50;

pub fn definitions() -> Vec<CreateCommand> {
    let user = || {
        CreateCommandOption::new(
            CommandOptionType::String,
            USER_OPTION,
            "Letterboxd kullanıcı adı ya da profil bağlantısı; birden çoksa virgülle ayır",
        )
        .required(true)
        .max_length(200)
    };
    vec![
        CreateCommand::new(LETTERBOXD_COMMAND)
            .description("Letterboxd hesaplarının izlediklerini bu kanala gönderir.")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .add_integration_type(InstallationContext::Guild)
            .add_context(InteractionContext::Guild)
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    FOLLOW,
                    "Hesabın yeni izlediklerini bu kanala gönderir",
                )
                .add_sub_option(user()),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::SubCommand,
                    UNFOLLOW,
                    "Hesabın bu kanaldaki takibini bırakır",
                )
                .add_sub_option(user()),
            )
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                LIST,
                "Bu kanalda takip edilen hesapları listeler",
            )),
        CreateCommand::new(WHO_WATCHED_COMMAND)
            .description("Sunucuda takip edilen Letterboxd hesaplarından filmi kimler izledi?")
            .add_integration_type(InstallationContext::Guild)
            .add_context(InteractionContext::Guild)
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::String,
                    FILM_OPTION,
                    "Film adı ya da Letterboxd bağlantısı",
                )
                .required(true)
                .max_length(200),
            ),
    ]
}

pub fn is_letterboxd_command(command: &CommandInteraction) -> bool {
    command.data.kind == CommandType::ChatInput
        && matches!(
            command.data.name.as_str(),
            LETTERBOXD_COMMAND | WHO_WATCHED_COMMAND
        )
}

pub async fn handle(ctx: &Context, command: &CommandInteraction, http_client: &reqwest::Client) {
    let Some(guild_id) = command.guild_id.filter(|_| bot_is_in_channel(command)) else {
        reply_ephemeral(
            ctx,
            command,
            "Letterboxd takibi yalnızca botun ekli olduğu sunucu kanallarında çalışır.",
        )
        .await;
        return;
    };
    if command.data.name == WHO_WATCHED_COMMAND {
        return who_watched(ctx, command, http_client, guild_id).await;
    }
    let Some(sub) = command.data.options.first() else {
        return;
    };
    let raw_user = match &sub.value {
        CommandDataOptionValue::SubCommand(options) => options
            .iter()
            .find(|option| option.name == USER_OPTION)
            .and_then(|option| option.value.as_str()),
        _ => None,
    };
    // Takip, hesabı doğrulamak için akışı çeker: üç saniyelik pencere aşılabilir.
    if let Err(err) = command.defer_ephemeral(&ctx.http).await {
        warn!(interaction = %command.id, "Etkileşim ertelenemedi: {err:?}");
        return;
    }
    let channel_id = command.channel_id;

    let content = match (sub.name.as_str(), raw_user) {
        (LIST, _) => {
            let follows =
                store::blocking(move || store::letterboxd_follows(Some(channel_id))).await;
            if follows.is_empty() {
                "Bu kanal henüz bir Letterboxd hesabı takip etmiyor.".to_string()
            } else {
                let names: Vec<String> = follows
                    .iter()
                    .map(|f| format!("`{}`", f.username))
                    .collect();
                format!("Bu kanalda takip edilenler: {}", names.join(", "))
            }
        }
        (FOLLOW | UNFOLLOW, Some(raw)) => {
            let users = usernames(raw);
            if users.is_empty() {
                "Geçerli bir Letterboxd kullanıcı adı ya da profil bağlantısı ver.".to_string()
            } else if users.len() > MAX_USERS_PER_COMMAND {
                format!("Tek seferde en fazla {MAX_USERS_PER_COMMAND} hesap verebilirsin.")
            } else {
                let mut lines = Vec::with_capacity(users.len());
                for user in users {
                    lines.push(match user {
                        Err(raw) => format!("`{raw}` geçerli bir Letterboxd hesabı değil."),
                        Ok(user) if sub.name == FOLLOW => {
                            follow(http_client, guild_id, channel_id, user).await
                        }
                        Ok(user) => unfollow(channel_id, user).await,
                    });
                }
                lines.join("\n")
            }
        }
        _ => return,
    };

    if let Err(err) = command
        .edit_response(&ctx.http, EditInteractionResponse::new().content(content))
        .await
    {
        error!(interaction = %command.id, "Etkileşim yanıtı güncellenemedi: {err:?}");
    }
}

async fn who_watched(
    ctx: &Context,
    command: &CommandInteraction,
    http_client: &reqwest::Client,
    guild_id: GuildId,
) {
    let Some(query) = command
        .data
        .options
        .iter()
        .find(|option| option.name == FILM_OPTION)
        .and_then(|option| option.value.as_str())
        .map(str::to_string)
    else {
        return;
    };
    // Hesap başına bir istek gider: üç saniyelik pencere aşılır.
    if let Err(err) = command.defer(&ctx.http).await {
        warn!(interaction = %command.id, "Etkileşim ertelenemedi: {err:?}");
        return;
    }
    let users = store::blocking(move || store::letterboxd_guild_users(guild_id)).await;
    let content = if users.is_empty() {
        "Bu sunucu henüz bir Letterboxd hesabı takip etmiyor. Önce `/letterboxd takip` ile ekle."
            .to_string()
    } else {
        match letterboxd::find_film(http_client, &query).await {
            Ok(Some(film)) => {
                let mut watched = Vec::new();
                let mut failed = 0;
                let _turn = WHO_WATCHED_LOCK.lock().await;
                for (index, user) in users.iter().enumerate() {
                    match letterboxd::viewing(http_client, user, &film.slug).await {
                        Ok(Some(viewing)) => watched.push((user.clone(), viewing)),
                        Ok(None) => {}
                        // Hız sınırında kalanlar istenmez; okunamadı sayılır.
                        Err(DiaryError::Throttled) => {
                            warn!("Letterboxd hız sınırı: /kimizledi yarıda kesildi");
                            failed += users.len() - index;
                            break;
                        }
                        Err(err) => {
                            debug!(
                                "Letterboxd kaydı okunamadı ({user}, {}): {err:?}",
                                film.slug
                            );
                            failed += 1;
                        }
                    }
                }
                who_watched_text(&film, watched, users.len(), failed)
            }
            Ok(None) => format!(
                "`{}` için Letterboxd'da film bulunamadı.",
                query.replace('`', "")
            ),
            Err(err) => {
                debug!("Letterboxd filmi aranamadı ({query}): {err}");
                "Letterboxd şu an yanıt vermiyor, biraz sonra yeniden dene.".to_string()
            }
        }
    };
    let response = EditInteractionResponse::new()
        .content(content)
        .allowed_mentions(CreateAllowedMentions::new());
    if let Err(err) = command.edit_response(&ctx.http, response).await {
        error!(interaction = %command.id, "Etkileşim yanıtı güncellenemedi: {err:?}");
    }
}

/// Puanlılar yüksekten düşüğe, sonra puansızlar; eşitlikte ada göre.
fn who_watched_text(
    film: &FilmRef,
    mut watched: Vec<(String, Viewing)>,
    total: usize,
    failed: usize,
) -> String {
    watched.sort_by(|(a_name, a), (b_name, b)| {
        b.rating
            .unwrap_or(0.0)
            .total_cmp(&a.rating.unwrap_or(0.0))
            .then_with(|| a_name.cmp(b_name))
    });
    let ratings: Vec<f64> = watched.iter().filter_map(|(_, v)| v.rating).collect();
    let mut out = format!(
        "### [{}](<{}>)\n**{}**/{total} kişi izledi",
        escape_markdown(&film.title),
        film.url,
        watched.len()
    );
    if !ratings.is_empty() {
        let average = ratings.iter().sum::<f64>() / ratings.len() as f64;
        out.push_str(&format!(
            " · ortalama **{average:.1}**/5 ({} puan)",
            ratings.len()
        ));
    }
    if failed > 0 {
        out.push_str(&format!("\n-# {failed} hesap şu an okunamadı."));
    }
    for (index, (user, viewing)) in watched.iter().enumerate() {
        // Kullanıcı adı yalnızca harf, rakam ve `_` içerir; kod biçimi `_`'yi italiğe çevirmez.
        let mut line = format!("\n{}. `{user}`", index + 1);
        if let Some(rating) = viewing.rating {
            line.push(' ');
            // Düz yıldızlar: özel emoji etiketleri uzun listede mesaj sınırını aşar.
            line.push_str(&letterboxd::star_glyphs(rating, "★", "½"));
        }
        if viewing.liked {
            line.push_str(" ♥");
        }
        let rest = watched.len() - index;
        if out.len() + line.len() + 32 > WHO_WATCHED_LIMIT {
            out.push_str(&format!("\n… ve {rest} kişi daha"));
            break;
        }
        out.push_str(&line);
    }
    out
}

async fn follow(
    http_client: &reqwest::Client,
    guild_id: GuildId,
    channel_id: ChannelId,
    user: String,
) -> String {
    match letterboxd::diary(http_client, &user).await {
        Ok(entries) => {
            // Var olan kayıtlar gönderilmez; yalnızca bundan sonrakiler gelir.
            let last = entries.iter().map(|entry| entry.id).max().unwrap_or(0);
            let name = user.clone();
            let outcome = store::blocking(move || {
                store::follow_letterboxd(guild_id, channel_id, &name, last, MAX_FOLLOWS_PER_GUILD)
            })
            .await;
            match outcome {
                FollowOutcome::Added => {
                    format!("✅ `{user}` takip ediliyor. Yeni izledikleri bu kanala gelecek.")
                }
                FollowOutcome::Exists => format!("Bu kanal `{user}` hesabını zaten takip ediyor."),
                FollowOutcome::Full => format!(
                    "`{user}` eklenemedi: bu sunucu en fazla {MAX_FOLLOWS_PER_GUILD} Letterboxd hesabı takip edebilir."
                ),
                FollowOutcome::Failed => {
                    format!("`{user}` takibi kaydedilemedi, biraz sonra yeniden dene.")
                }
            }
        }
        Err(DiaryError::NotFound) => format!("`{user}` adlı bir Letterboxd hesabı bulunamadı."),
        Err(err) => {
            debug!("Letterboxd akışı doğrulanamadı ({user}): {err:?}");
            format!(
                "`{user}` doğrulanamadı: Letterboxd şu an yanıt vermiyor, biraz sonra yeniden dene."
            )
        }
    }
}

async fn unfollow(channel_id: ChannelId, user: String) -> String {
    let name = user.clone();
    if store::blocking(move || store::unfollow_letterboxd(channel_id, &name)).await {
        format!("`{user}` artık bu kanalda takip edilmiyor.")
    } else {
        format!("Bu kanal `{user}` hesabını takip etmiyor.")
    }
}

/// Virgülle ayrılmış girdi → sırası korunmuş, tekrarsız kullanıcı adları; geçersiz parça
/// `Err` olarak (kırpılmış hâliyle) döner. Boş parçalar atlanır.
fn usernames(raw: &str) -> Vec<Result<String, String>> {
    let mut out: Vec<Result<String, String>> = Vec::new();
    for part in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let user = username(part).ok_or_else(|| part.replace('`', ""));
        if !out.contains(&user) {
            out.push(user);
        }
    }
    out
}

/// Kullanıcı adı ya da profil bağlantısı → küçük harfli Letterboxd kullanıcı adı.
fn username(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_start_matches('@');
    let url = if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_string()
    } else if raw.contains("letterboxd.com/") {
        format!("https://{raw}")
    } else {
        format!("https://letterboxd.com/{raw}/")
    };
    letterboxd_profile_user(&url).map(|user| user.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn username_accepts_names_and_profile_links() {
        assert_eq!(
            username("  @DavidEhrlich ").as_deref(),
            Some("davidehrlich")
        );
        assert_eq!(
            username("https://letterboxd.com/davidehrlich/").as_deref(),
            Some("davidehrlich")
        );
        assert_eq!(username("letterboxd.com/ana_b").as_deref(), Some("ana_b"));
        assert_eq!(username("film/parasite"), None);
        assert_eq!(username("films"), None);
        assert_eq!(username("a b"), None);
    }

    #[test]
    fn comma_separated_users_are_deduplicated_in_order() {
        assert_eq!(
            usernames(" ana, @Bob ,, letterboxd.com/ana/, film/x "),
            vec![
                Ok("ana".to_string()),
                Ok("bob".to_string()),
                Err("film/x".to_string())
            ]
        );
        assert!(usernames(" , ").is_empty());
    }

    #[test]
    fn command_is_guild_only_with_three_subcommands() {
        let json = serde_json::to_value(&definitions()[0]).expect("komut JSON'a çevrilmeli");
        assert_eq!(json["contexts"], serde_json::json!([0]));
        assert_eq!(json["integration_types"], serde_json::json!([0]));
        assert_eq!(json["options"].as_array().map(Vec::len), Some(3));
        assert_eq!(json["options"][0]["options"][0]["name"], USER_OPTION);

        // Sorgu komutu herkese açıktır: yönetim yetkisi istemez.
        let who = serde_json::to_value(&definitions()[1]).expect("komut JSON'a çevrilmeli");
        assert_eq!(who["name"], WHO_WATCHED_COMMAND);
        assert!(who["default_member_permissions"].is_null());
        assert_eq!(who["contexts"], serde_json::json!([0]));
    }

    #[test]
    fn who_watched_lists_rated_first_with_average() {
        let film = FilmRef {
            slug: "parasite-2019".into(),
            title: "Parasite (2019)".into(),
            url: "https://letterboxd.com/film/parasite-2019/".into(),
        };
        let seen = |rating, liked| Viewing { rating, liked };
        let text = who_watched_text(
            &film,
            vec![
                ("cem".into(), seen(None, false)),
                ("ana_b".into(), seen(Some(3.0), false)),
                ("bob".into(), seen(Some(4.5), true)),
            ],
            5,
            1,
        );
        assert_eq!(
            text,
            "### [Parasite (2019)](<https://letterboxd.com/film/parasite-2019/>)\n\
             **3**/5 kişi izledi · ortalama **3.8**/5 (2 puan)\n\
             -# 1 hesap şu an okunamadı.\n\
             1. `bob` ★★★★½ ♥\n\
             2. `ana_b` ★★★\n\
             3. `cem`"
        );
    }

    #[test]
    fn who_watched_truncates_long_lists() {
        let film = FilmRef {
            slug: "x".into(),
            title: "X".into(),
            url: "https://letterboxd.com/film/x/".into(),
        };
        let watched = (0..200)
            .map(|i| {
                (
                    format!("kullanici_adi_{i:03}"),
                    Viewing {
                        rating: Some(5.0),
                        liked: true,
                    },
                )
            })
            .collect();
        let text = who_watched_text(&film, watched, 200, 0);
        assert!(text.len() <= 2_000);
        assert!(text.ends_with("kişi daha"));
    }
}
