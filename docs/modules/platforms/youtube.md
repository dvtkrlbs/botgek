# YouTube

## Görev

YouTube **topluluk gönderilerini** karta çevirir: kanal, metin, beğeni sayısı, görseller, paylaşılan video ve
anket. **5 dakika ve altı videoları** (`watch?v=`, `shorts/`, `youtu.be/`) cobalt API'si uyumlu indirme servisi (`deploy/ytdlp`) ve Zipline üzerinden kartta
oynatır.

## Dosyalar

`builtin/youtube.rs`; aktarım `builtin/zipline.rs` (`upload_stream`).

## Girdi ve çıktı

`youtube::fetch(client, &ParsedPost, cobalt: Option<&Url>) -> Result<BuiltinPost, String>`. Ayrıştırıcı
videoları `https://www.youtube.com/watch?v={id}` biçimine indirir.

## Nasıl çalışır

- Gönderi sayfası `hl=en` ile istenir. Sunucu tarafında gömülü `ytInitialData` nesnesinden
  `backstagePostRenderer` bulunur (`initial_data`, `find`). Oturum gerekmez.
- Kanal adı ve kullanıcı adı, bağlantıları korunmuş metin (`content_markdown`), tam beğeni sayısı
  (`like_count`), görsel ya da çoklu görsel (en fazla 10, genişlik 2048), paylaşılan video ve anket
  seçenekleri karta taşınır (`attachment`).
- YouTube yalnızca göreli tarih verir (`4 days ago`). Kartın zamanı bundan türetilir ve yaklaşıktır
  (`relative_time`).
- Gönderi okunamazsa (üyelere özel, kaldırılmış) genel önizlemeye düşülür (`preview::fetch`).

### Video

- İzleme sayfasındaki `ytInitialPlayerResponse`'tan başlık, süre, kanal, izlenme ve tarih; `ytInitialData`'dan
  kanal avatarı ve beğeni okunur (`video_from_html`). Oynatılamayan, canlı (süre 0) ya da 300 sn'yi aşan
  videolar hata döner.
- `COBALT_URL`'e `{url, videoQuality}` gönderilir, dönen adres `zipline::upload_stream` ile belleğe alınmadan
  Zipline'a aktarılır (`host_video`). Boş yanıt yüklenmez (cobalt akışı alamayınca 200 ile boş gövde verir).
- Aynı video 29 gün yeniden indirilmez: `hosted_videos` tablosu (`youtube:{id}` → Zipline adresi) önce
  okunur. Zipline dosyayı 30 günde siler; bir gün pay bırakılır. Sayfa yine okunur (başlık, süre, sayılar).
- Servis: `deploy/ytdlp` (yt-dlp + ffmpeg + deno, aynı anda tek indirme, dosyayı bir kez verip siler).
  Upstream cobalt (11.7, Nisan 2026) yeni yüklenen videolarda iOS istemcisinden boş dosya, oturumla
  `WEB_EMBEDDED` istemcisinden `video.unavailable` döndürdü; bu yüzden yt-dlp'ye geçildi. YouTube
  değişince `docker compose restart` yt-dlp'yi günceller. Zipline'ın dosya sınırını aşan video hata döner. Kartın videosu
  Zipline adresidir; render onu indirmeden oynatır, botun video boyutu ayarları devreye girmez.
- Hata dönünce dönüştürme atlanır: orijinal mesaj kalır, Discord kendi YouTube oynatıcısını gösterir.

## Değişmezler

- Metin ve bağlantılar kaçışlanır (`escape_run`).
- Topluluk gönderisinde zaman yaklaşık kabul edilir, kesin tarih varsayılmaz.
- İndirme servisi internete açılmaz; bot ona yerel ağdan, yalnızca `COBALT_URL` üzerinden gider.

## Değiştirirken

YouTube sayfa yapısı değişirse `initial_data` ve `find` yolları ile fixture'ı güncelleyin.

## Testler

`cargo test --locked youtube`. Beğeni ve göreli zaman geri dönüşleri için testler vardır.
