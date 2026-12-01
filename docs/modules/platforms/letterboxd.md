# Letterboxd

## Görev

Letterboxd film, kullanıcı incelemesi ve kullanıcı profili bağlantılarını Components V2 kartlarına çevirir.
Üç kart türü, üç vurgu rengi vardır.

## Dosyalar

`builtin/letterboxd.rs`.

## Girdi ve çıktı

`letterboxd::fetch(client, &ParsedPost) -> Result<BuiltinPost, String>`: `custom_card` doludur.

## Nasıl çalışır

Veri anahtar gerektirmeyen herkese açık sayfalardan okunur:

| Kart | Sayfa | Kaynak | Renk |
| --- | --- | --- | --- |
| Film | `/film/{slug}/` | JSON-LD `Movie` (başlık, poster, yönetmen, oyuncular, tür, ülke, süre, açıklama, `aggregateRating`). HTML'den slogan, özgün ad, yıl, fragman, IMDb ve TMDB bağlantıları. | Yeşil `0x00E054` |
| İnceleme | `/{kullanıcı}/film/{slug}/` | JSON-LD `Review` (yazar, puan, metin, tarih). HTML'den beğeni sayısı, kalp, yeniden izleme, izleme tarihi, spoiler uyarısı. | Turuncu `0xFF8000` |
| Profil | `/{kullanıcı}/` | JSON-LD yok. HTML'den görünen ad, avatar, rozet (Pro/Patron/HQ), bio, istatistikler, konum, harici bağlantılar, favori filmler, son etkinlik. | Mavi `0x40BCF4` |

- Spoiler uyarılı incelemelerde metin `||...||` arkasındadır; tek paragrafa toplanır ve `SPOILER_LIMIT` (280)
  karakterde kesilip "Devamını oku" bağlantısı alır.
- İnceleme/günlük kartı tek bölümdür (Filmlinkd düzeni): `**Ad** izledi|inceledi`, bağlantılı film adı (`###`),
  kayda bağlı gün (bu yılsa yılsız) + yıldız + yeniden izleme + kalp; yanında poster. Metin ayraçla altta.
  Adın yanında rozet logosu (Patron tacı `lb_patron`, Pro `lb_pro`; profil kartında da). "İncelemeyi/Kaydı aç" ve "Filmi aç" butonları kartın dışında,
  hemen altında (`CustomCard::buttons`).
- Kullanıcının seçtiği özel poster (`preferredAlternativePosterId`) kayıt sayfasından çözülür. Takip akışında RSS
  yalnızca varsayılan posteri verdiği için `DiaryEntry::message` gönderilecek kaydın sayfasını ayrıca okur.
- Film kartında künye tek blokta: özgün ad, yönetmen, oyuncular (`MAX_CAST` = 3), ardından tür/süre/ülke satırı.
- Açıklama (`SYNOPSIS_LIMIT`) 600 karakterle sınırlıdır.
- `boxd.it` kısa bağlantıları hedefe çözülür. Yanıt engellenmiş olsa bile varılan adres hedefi belirler.
- Cloudflare, profil ve numaralı inceleme sayfalarını sıradan User-Agent'lara 403 ile kapatır. Discord'un
  bağlantı botu tanıtıcısı bu kuraldan muaftır, bot da aynı tanıtıcıyı kullanır ve sonuna kendi adını ekler
  (`LETTERBOXD_USER_AGENT`).
- İnceleme sayfası yine okunamazsa kart, incelemenin kime ait olduğunu bağlantısıyla belirten film kartına
  düşer.
- Kart emojileri `Emoji` sabitleridir (yıldız, yarım yıldız, kalp, yeniden izleme, vb.).

## Takip akışı

`/letterboxd takip` ile bir kanal bir hesabı takip eder (`takip`/`bırak` virgülle ayrılmış en fazla 10 hesap alır, sonuç hesap başına bir satır); yeni günlük kayıtları kanala klasik (v1) embed olarak
gelir (`review_embed_message`): yazar satırında `Ad izledi|inceledi` + profil görseli, bağlantılı film başlığı,
açıklamada gün + yıldız + işaretler ve metin, sağda poster `thumbnail` olarak kendi (uzun) oranında. V2
kartının kare aksesuarı posteri kırptığı için akış V2 kullanmaz. Buton yoktur: gün kayda, başlık filme bağlıdır. Dosyalar: `src/letterboxd_feed.rs` (yoklama), `src/commands/letterboxd.rs` (komut), `store.rs`
(`letterboxd_follows`).

- Kaynak `/{kullanıcı}/rss/` akışıdır (`diary`). Öğeler `letterboxd-review-{id}` ve `letterboxd-watch-{id}`
  guid'leriyle ayrılır; liste paylaşımları atlanır. Akış film adı, yıl, puan, beğeni, yeniden izleme, izleme
  günü, poster ve inceleme metnini taşır. Avatar ve özel poster için gönderilecek kaydın sayfası ayrıca okunur
  (`DiaryEntry::message`); okunamazsa embed avatarsız, RSS posteriyle gider. Metinsiz (yalnızca izleme)
  kayıtta "izledi" yazar. Embed yazar adında emoji gösteremediği için rozet yoktur.
- Yeni kayıt: kimliği kanalın `last_entry` değerinden büyük olan. Tur başına kanal başına en fazla 5 kayıt
  eskiden yeniye gönderilir.
- Hız: istekler tek tek, aralarında en az 1 sn; her hesap en sık 30 sn'de bir yoklanır. RSS `no-store`'dur ve
  hız sınırı başlığı yoktur; ölçümde ~2,3 istek/sn'de 429 görülmedi. 429/403/503'te aralık ikiye katlanır
  (en fazla 60 sn), başarıda yarıya iner.
- Gönderim: Discord reddederse (kanal silinmiş, yetki yok) bekleyen kayıtlar atlanır, kanal
  silinmişse (404) takip de kaldırılır; geçici hatada kalanlar
  sonraki turda denenir; belirsiz sonuç yeniden gönderilmez. Kart `allowed_mentions: {parse: []}` ile gider.

## Kim izledi

`/kimizledi film:<ad ya da bağlantı>` (herkese açık, yalnızca sunucuda): sunucuda herhangi bir kanalın
takip ettiği hesaplardan (`store::letterboxd_guild_users`) filmi kimlerin izlediğini, puanlarını, kalplerini
ve ortalamayı tek mesajda yazar. Önbellek yoktur; her sorguda hesap başına bir istek gider (50 hesapta
yaklaşık 20-30 sn).

- Film: bağlantı önizleme ayrıştırıcısıyla (`parse_message`) kanonik biçime getirilir (sondaki `/`, `www`,
  alt sayfa); `boxd.it` çözülür. Bağlantı değilse `/s/search/films/{ad}/` ilk sonucu alınır (`find_film`).
  Başka alan adına istek gitmez.
- Bot genelinde aynı anda tek sorgu çalışır (`WHO_WATCHED_LOCK`); 403/429/503'te sorgu kesilir, kalan
  hesaplar okunamadı sayılır. Ortak IP engellenirse önizleme ve takip akışı da durur.
- İzleme: `/{kullanıcı}/film/{slug}/` 404 ise izlemedi. Bu sayfa birden çok kayıtta en eskisini gösterir;
  bu yüzden izleyenler için `/{kullanıcı}/film/{slug}/diary/` da okunur (yeniden eskiye sıralı): puan
  puanlı en yeni satırdan (puansız yeniden izleme puanı silmez), kalp en yeni satırdan gelir
  (`latest_diary_viewing`). Günlük 403/429/503 dönerse hesap okunamadı sayılır, eski kayda düşülmez. Günlük boşsa ana sayfadaki kayıt (`parse_review`) kullanılır;
  kayıtsız izlemede ikisi boş kalır. İzleyen başına iki, izlemeyen başına bir istek gider. Okunamayan hesaplar sayılıp ayrıca belirtilir.
- Yanıt Components V2 kartıdır (`who_watched_card`, yeşil vurgu): başlık + yıl ve
  yıldızlı sunucu ortalaması posterle yan yana; ayraçtan sonra kayda bağlı kullanıcı adları, kart yıldızları
  ve kalp. Ertelenen yanıt V2 kartla düzenlenir. Metin toplamı 3800 karakteri aşacaksa liste
  "… ve N kişi daha" ile kesilir (V2 sınırı 4000). Altbilgi (`-#`): "Takip edilen M hesaptan N kişi izledi",
  okunamayan hesaplar aynı satırda. Hata ve "bulunamadı" yanıtları düz metindir.

## Değişmezler

- Kullanıcı User-Agent'ı ve bot adı birlikte gönderilir. Tanıtıcıyı değiştirirken 403 riskini göz önüne alın.
- Metinler kaçışlanır, spoiler gizlemesi korunur.
- Karta özgü emoji sabitleri değişirse Discord'da emojinin gerçekten var olduğunu doğrulayın.

## Değiştirirken

HTML ayrıştırması kırılgandır. Yeni alan eklerken gerçek sayfa fixture'larıyla test edin. Üç kart türü
farklı dallardır, birini değiştirirken diğerlerinin testlerini çalıştırın.

## Testler

`cargo test --locked letterboxd`. Dosya büyüktür (yaklaşık 2200 satır), testlerin çoğu aynı dosyadadır.
