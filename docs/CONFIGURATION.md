# Yapılandırma

Botgek iki katmanlı yapılandırma kullanır:

- **Ortam değişkenleri (`.env`)**: tokenlar, portlar ve gizli değerler.
- **`settings.json`**: panelden yönetilen modüller, rol filtreleri, AI personası ve motor ayarları.

Gerçek `.env` dosyasını ve gizli değerleri asla Git'e eklemeyin. Depodaki `.env.example` yalnızca
şablondur.

## Ortam değişkenleri

| Değişken | Varsayılan | Açıklama |
| --- | --- | --- |
| `DISCORD_TOKEN` | — (**zorunlu**) | Discord bot tokenı. |
| `ADMIN_TOKEN` | boş | Yönetim paneli sırrı. **32–512 karakter**, başında/sonunda boşluk olmadan. Boşsa panel açılmaz; bot çalışır. |
| `MCP_TOKEN` | boş | `/mcp` MCP sunucusu için Bearer token. **32–512 karakter**, `ADMIN_TOKEN`'dan farklı olmalı. Boş veya geçersizse endpoint kapalıdır (503); panel ve bot çalışır. |
| `WEB_PORT` | `3000` | Panel HTTP portu. Geçersiz değer uyarıyla `3000`'e döner. |
| `WEB_BIND` | `127.0.0.1` | Panelin bağlanacağı adres. Docker'da container içinde `0.0.0.0` kullanılır, port host tarafında yalnızca loopback'e yayınlanır. |
| `WEB_TRUSTED_PROXIES` | tanımsız | Virgülle ayrılmış ters proxy adresleri (ör. Docker'da `172.17.0.1`). Tanımlıysa giriş deneme sınırı `X-Forwarded-For`'u yalnızca bu adreslerden gelen bağlantılarda kullanır. Tanımsızken her yerel/özel bağlantının başlığına güvenilir; panel yerel ağa açıksa ağdaki bir istemci başlığı sahteleyip sınırı aşabilir. |
| `WEB_SECURE_COOKIE` | `false` | HTTPS ters proxy arkasında `true` yapın; oturum çerezine `Secure` ekler. |
| `GROQ_API_KEY` | boş | Metin sohbeti ve web araması (Groq). `GEMINI_API_KEY` ile birlikte boşsa AI kapalıdır; dolu her değer gerçek anahtar sayılır (yer tutucu metin 401 üretir). |
| `GEMINI_API_KEY` | boş | Görsel okuma ve Groq hata verdiğinde yedek (Gemini). Tek başına da AI'ı açar, ama web araması olmaz. |
| `DELETE_ORIGINAL` | `true` | Başarılı dönüşümden sonra orijinal mesajı siler; eki veya çıkartması olan mesaj silinmez. **Manage Messages** yetkisi gerekir. |
| `FXTUMBLR_DOMAIN` | `tpmblr.com` | fxtumblr uyumlu Tumblr render hizmeti. Boş bırakılırsa public OG fallback kullanılır. |
| `MINIFLUX_UTC_OFFSET` | `+03:00` | Miniflux hesabının saat dilimi (`+03:00`, `-05:30`, `3`). Paylaşım sayfasındaki zaman damgası saat dilimsiz geldiği için kart tarihi bu ofsetle UTC'ye çevrilir. Geçersiz değer uyarıyla varsayılana döner. |
| `INSTAGRAM_SESSIONID` | boş | Instagram oturum çerezi. Reels videolarının kart içinde oynaması için gerekir; gizlidir, `settings.json`'a ve panele yazılmaz. |
| `ZIPLINE` | `false` | Video barındırmayı açar. `false` iken Zipline'a hiç gidilmez, videolar Discord'a ek olarak yüklenir. `true` iken aşağıdaki üç değer gerekir; biri eksik ya da geçersizse uyarı yazılır ve barındırma kapalı kalır. |
| `ZIPLINE_URL` | boş | Zipline yükleme API'sinin adresi (yerel ağ olabilir, ör. `http://192.168.1.2:3050`). `ZIPLINE=true` iken botun indirip ürettiği videolar (Reddit, Spotify, Twitch) Discord'a ek olarak yüklenmek yerine Zipline'a yüklenir: kart çok daha hızlı gider ve Discord'un ek sınırı yerine 50 MB geçerlidir. Dosyalar 30 gün sonra silinir. Yükleme başarısızsa ek yoluna düşülür. |
| `ZIPLINE_TOKEN` | boş | Zipline API token'ı. Gizlidir; loglara ve panele yazılmaz. |
| `ZIPLINE_DOMAIN` | boş | Dosya adreslerinde kullanılacak, **internetten erişilen** alan adı (ör. `z.ornek.com`; şema ve port yazılmaz). Discord videoyu bu adresten çeker. |
| `COBALT_URL` | boş | cobalt API'si uyumlu indirme servisinin adresi (yerel ağ, ör. `http://192.168.1.2:9000/`). Önerilen servis depodaki `deploy/ytdlp` (yt-dlp); upstream cobalt'ın YouTube desteği güncel değil. Zipline açıkken 5 dakika ve altı YouTube videoları (`watch`, `shorts`, `youtu.be`) bu servisten 1080p sesli MP4 olarak çekilir, belleğe alınmadan Zipline'a aktarılır ve kartta oynar. Boşsa ya da video uzunsa orijinal mesaja dokunulmaz. Servis internete açılmamalıdır. |
| `DEV_GUILD_ID` | yok | Tanımlıysa slash komutları global yerine yalnızca bu sunucuya kaydedilir ve anında görünür. Global kayda dokunmaz; user install/DM bağlamları sunucu komutlarında yoktur. Yalnızca geliştirme botunda kullanın. |
| `OWNER_ID` | yok | Bot sahibinin Discord kullanıcı kimliği. Bu kullanıcı Apps → Yenile ile her kartı yenileyebilir; diğerleri yalnızca kendi paylaştığı kartı. |
| `REDDIT_CLIENT_ID` | gömülü public kimlik | Reddit `installed_client` OAuth kimliği. Sır değildir; normalde değiştirmek gerekmez. |
| `BOTGEK_DB_PATH` | `botgek.db` | Kart kayıtları için SQLite dosyası. Docker'da `/app/data/botgek.db`. |
| `BOTGEK_SETTINGS_PATH` | türetilir | Ayar dosyası. Boşsa `BOTGEK_DB_PATH` bir dizin içeriyorsa o dizindeki `settings.json`, aksi hâlde çalışma dizinindeki `settings.json` kullanılır. |
| `BOTGEK_SETTINGS_SEED` | boş | Yalnızca hedef ayar dosyası yoksa bir kez okunan ilk içe aktarma kaynağı. |
| `RUST_LOG` | `botgek=info,serenity=warn` | Log filtresi. Ayrıntılı gecikme logları için `botgek=debug,serenity=warn`. |
| `BOTGEK_DATA_VOLUME` | `botgek_botgek-data` | Yalnızca Docker Compose: kullanılacak kalıcı volume adı. |
| `BOTGEK_VERSION` / `BOTGEK_SHA` | boş | Kaynak imaj derlemesinde sürüm künyesini gömmek için build argümanları. |

> Proxy motoru kaldırıldı: eski `TIKTOK_DOMAIN`, `BLUESKY_DOMAIN` ve `SPOTIFY_DOMAIN` değişkenleri artık
> okunmaz; `settings.json`'daki eski `modes`, `domains` ve `fallback_to_proxy` alanları yok sayılır.

### Discord Developer Portal

- **Bot → Privileged Gateway Intents → Message Content Intent** açık olmalıdır.
- Gerekli izinler: **Send Messages**, **Embed Links**, **Read Message History**, **Add Reactions**.
- Orijinal mesaj silinecekse **Manage Messages**; kullanıcı adına gönderim (impersonation) kullanılacaksa
  **Manage Webhooks**.
- Slash ve mesaj komutları için davet bağlantısında `applications.commands` kapsamı bulunmalıdır.

## Ayar dosyası (`settings.json`)

Depodaki `settings.json` ilk açılışta tohum olarak kullanılabilir. Panel kayıtları aynı dizinde geçici
dosya, flush ve atomik replacement ile yazılır.

### Şema (sürüm 3)

```jsonc
{
  "schema_version": 3,
  "modules": { "twitter": true, "tiktok": true /* ... */ },
  "role_filters": {
    "twitter": { "mode": "disabled", "roles": [] }
  },
  "ai": {
    "model": "google/gemma-4-31b-it:free",
    "system_prompt": "…"
  },
  "engine": {
    "respond_to_bots": false,
    "sensitive_mode": "hide_always",
    "max_video_mb": 100,
    "show_metrics": true,
    "show_timestamp": true,
    "show_community_note": true,
    "show_quote": true,
    "auto_translate": true,
    "translation_target": "tr",
    "impersonate_user": true,
    "impersonate_skip_replies": true,
    "emojis": { "verified": "<:verified:…>", "…": "…" }
  },
  "guilds": {
    "<sunucu-id>": {
      "modules": { /* … */ },
      "role_filters": { /* … */ },
      "ai": { /* … */ },
      "engine": { /* … */ },
      "channels": {
        "<kanal-id>": { "modules": { /* … */ } }
      }
    }
  }
}
```

### Kapsam çözümleme

1. **Global** varsayılan her zaman geçerlidir.
2. **Sunucu** kaydı yalnızca kullanıcının o sunucuda bilerek değiştirdiği bölümleri saklar. Kayıt
   `sparse`'tır: `modules`, `role_filters`, `ai` ve `engine` bölümlerinden yalnızca dolu olanlar geneli
   ezer.
3. **Kanal** kaydı aynı bölümleri kanal düzeyinde ezer ve yalnızca o kanalda geçerlidir.
4. **Thread** yalnızca parent kanalın ayarını miras alır. Kategori kapsamı yoktur.

Granülarite **bölüm** düzeyindedir: bir bölüm override edildiğinde içindeki tüm anahtarlar sabitlenir,
alan düzeyinde kısmi miras yoktur. Bu nedenle override bloğu daima tam yazılır; eksik alt anahtarlar
genelin o anki değeriyle değil kod varsayılanıyla doldurulur.

Kanal kapsamları paneldeki kimliği doğrulanmış Discord kanal listesinden seçilir; elle kanal kimliği
yazmak gerekmez.

### Önemli alanlar

| Alan | Değerler / sınır | Davranış |
| --- | --- | --- |
| `modules.*` | `true` / `false` | Platform ve AI sohbeti modülleri. |
| `role_filters.*.mode` | `disabled`, `blacklist`, `allowlist` | Boş `allowlist` kimseye erişim vermez. Rol sorgusu başarısız olursa etkin filtre reddeder. |
| `role_filters.*.roles` | En fazla 200 Discord rol kimliği | Geçersiz kimlikler ayıklanır. |
| `engine.max_video_mb` | `1..=100` (varsayılan 100) | Kart için video boyutu sınırı. Sunucunun Discord sınırını (varsayılan 20, boost 2. seviye 50, 3. seviye 100 MiB) aşamaz. |
| `engine.sensitive_mode` | `hide_always`, `allow_in_nsfw` | Kaynak spoiler'ı ve elle işaretlenen içerik her durumda gizli kalır. |
| `engine.auto_translate` | `true` / `false` | X gönderilerini X'in kendi çevirisiyle hedef dile çevirir. |
| `engine.translation_target` | `tr`, `en`, `de` veya BCP-47 kodu | Otomatik çeviri hedef dili. |
| `engine.emojis.*` | `<:ad:id>` biçimi | Alan boş bırakılırsa Unicode varsayılan kullanılır; özel emoji seti olmayan kurulumlar da kart üretebilir. |
| `ai.model` | En fazla 128 karakter | Groq model adı (varsayılan `openai/gpt-oss-120b`). Eski OpenRouter adları (`…:free`, `openrouter/free`) varsayılana döner. Gemini modeli sabittir. |
| `ai.system_prompt` | En fazla 4.000 karakter | AI personası. |
| `engine.impersonate_user` | `true` / `false` | Kartı, paylaşan kullanıcının adı ve avatarıyla webhook üzerinden gönderir. **Manage Webhooks** gerekir. |

### Bozuk dosya ve göç

- Bozuk ayar dosyası **varsayılan erişim politikasıyla başlatılmaz**. Dosyayı düzeltmeniz veya sağlam
  yedeği geri koymanız gerekir.
- Şema göçü öncesi yedek alınamıyorsa göç durur.
- Sürüm 2 dosyaları okunurken eski "tam kopya" sunucu kayıtları bir kez sparse biçime taşınır ve sürüm
  damgalanır. Bu göç tekrar çalıştırılmaz; böylece bilerek sabitlenen bir bölüm sessizce mirasa dönmez.

## Yönetim paneli güvenliği

- `ADMIN_TOKEN` 32–512 karakter, yüksek entropili bir sır olmalıdır. Üretmek için:
  `openssl rand -hex 32`.
- Token yalnızca giriş isteğinde gönderilir; `localStorage`/`sessionStorage`'a yazılmaz ve API
  yanıtlarında/loglarda görünmez.
- Oturum **8 saat** sürer; rastgele 64 karakterlik kimlik, `HttpOnly`, `SameSite=Strict` çerez kullanılır.
  Bot yeniden başlatıldığında tüm oturumlar iptal edilir.
- Durum değiştiren istekler `X-Botgek-Request: 1` başlığı ister; CORS açılmamıştır.
- İstemci adresi başına 60 saniyede 20 başarısız girişten sonra giriş reddedilir; izlenen adres tablosu
  1.024 girdiyle sınırlıdır. Eşzamanlı oturum sayısı 64'tür.
- Tokenı döndürmek için `.env` değerini değiştirip botu yeniden başlatın.

Aynı adreste `/mcp` yolunda bir MCP endpoint'i de yayınlanır. Ayrı `MCP_TOKEN` ile korunur; token
tanımsız/geçersizse kapalıdır ve paneli etkilemez. Kurulum, araçlar ve sınırlar: [MCP.md](MCP.md).

Uygulama TLS sonlandırmaz. Uzak erişimde **HTTPS ters proxy** veya SSH tüneli kullanın ve
`WEB_SECURE_COOKIE=true` ayarlayın; botun HTTP portunu doğrudan internete açmayın.

## Kalıcılık ve yedekleme

- `settings.json` atomik yazılır; WebUI kayıtları seri işlenir ve disk işlemi async worker'ı bloklamaz.
- Atomik replacement için tek dosya bind-mount'u yerine **dizin veya volume** kullanın.
- Kart–paylaşan kaydı SQLite'ta, WAL modunda tutulur; işlemler sınırlı blocking worker üzerinden
  yürür. Kayıtlar 200.000 girdiyle sınırlıdır ve budanır.
- SQLite açılamazsa bellek içi fallback loglanır ve readiness başarısız olur; bunu kalıcı çalışma
  saymayın.
- Ayar yedeği: `./backup-settings.sh` önce `BOTGEK_SETTINGS_PATH` değerini kullanır.
- Docker'da dosya volume içindedir:
  `docker compose exec botgek cat /app/data/settings.json > settings.json.bak`.

Güncelleme, volume göçü ve yedekten geri dönme adımları: [OPERATIONS.md](OPERATIONS.md).
