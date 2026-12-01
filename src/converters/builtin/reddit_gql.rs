//! Reddit'in Android GraphQL `PostComments` işleminden yorum bağlamı.
//!
//! Reddit, anonim istemcilerde `/comments/` JSON yolunu `403` (HTML) ile engelliyor; kodlanmış
//! ayırıcı (`/comments%2F...`) da aynı engeli alıyor. Gönderi verisi
//! `oauth.reddit.com/by_id/t3_{id}.json` ile alınır (bkz. [`super::reddit`]); tek bir yorumun
//! metni ise Android uygulamasının `gql-fed.reddit.com` üzerindeki kalıcı `PostComments`
//! işleminden gelir. Yaklaşım redlib PR #603'te doğrulandı; buradaki istemci botgek'in ihtiyacı
//! olan yorumları okuyacak kadar dar tutuldu (gönderi dönüşümü ve RTJSON/HTML üretimi yok).

use tracing::debug;

use super::{Media, MediaKind, REQUEST_TIMEOUT, parse_timestamp, read_limited_text};

/// Reddit Android uygulamasının GraphQL ucu.
const GQL_URL: &str = "https://gql-fed.reddit.com/";
/// Android `PostComments` kalıcı işleminin özeti. Ham GraphQL sorguları reddediliyor; Reddit bu
/// işlemi döndürürse istek hata verir ve yorum bağlamı atlanır (kart yine kurulur).
const POST_COMMENTS_HASH: &str = "314f29c2494fd78c7844ef2c6b09acb4bef5b37ab50b4ddc01691d6d5c8433f8";
/// Tek istekte dönen yorum sayısı ve ağaç derinliği (Reddit üst sınırları).
const COMMENT_COUNT: u32 = 200;
const MAX_DEPTH: u32 = 10;

/// GraphQL yanıtından çıkarılan tek yorum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Comment {
    /// Yorum kimliği (`t1_` öneki atılmış).
    pub id: String,
    pub author: String,
    pub body: String,
    /// Yanıtlanan yorumun kimliği (`t1_` öneki atılmış); üst seviye yorumda `None`.
    pub parent_id: Option<String>,
    pub score: Option<i64>,
    pub permalink: Option<String>,
    /// Unix zamanı (`createdAt`).
    pub created_at: Option<i64>,
    /// Metne gömülü medya (`content.richtextMedia`): video ve görsel/GIF.
    pub media: Vec<Media>,
}

/// Gönderinin yorumlarını getirir; `focused` verilirse o yorumun dalı (kök yorumdan itibaren
/// ataları dahil) istenir.
///
/// Herhangi bir hata boş liste döner: yorum bağlamı kartın zorunlu parçası değildir.
pub(super) async fn comments(
    client: &reqwest::Client,
    token: &str,
    user_agent: &str,
    post_id: &str,
    focused: Option<&str>,
) -> Vec<Comment> {
    let response = client
        .post(GQL_URL)
        .header("authorization", format!("bearer {token}"))
        .header("user-agent", user_agent)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .timeout(REQUEST_TIMEOUT)
        .json(&query_body(post_id, focused))
        .send()
        .await;

    let response = match response {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            debug!(
                "Reddit GraphQL yorum isteği reddedildi: {}",
                response.status()
            );
            return Vec::new();
        }
        Err(err) => {
            debug!("Reddit GraphQL yorum isteği başarısız: {err}");
            return Vec::new();
        }
    };

    let text = match read_limited_text(response, GQL_URL).await {
        Ok(text) => text,
        Err(err) => {
            debug!("Reddit GraphQL yanıtı okunamadı: {err}");
            return Vec::new();
        }
    };
    let json: serde_json::Value = match serde_json::from_str(&text) {
        Ok(json) => json,
        Err(err) => {
            debug!("Reddit GraphQL yanıtı JSON değil: {err}");
            return Vec::new();
        }
    };

    parse_comments(&json)
}

/// Kalıcı `PostComments` isteğinin gövdesi.
///
/// `focused` verilirse Reddit yalnızca o yorumun bulunduğu dalı döndürür. `isFocusedThreadOnly`
/// kapalıdır: açıkken dal odaklı yorumdan başlar ve yanıtlanan üst yorum gelmez.
fn query_body(post_id: &str, focused: Option<&str>) -> serde_json::Value {
    let mut variables = serde_json::json!({
        "id": format!("t3_{post_id}"),
        "sortType": "CONFIDENCE",
        "count": COMMENT_COUNT,
        "maxDepth": MAX_DEPTH,
        "includeConsistencyToken": false,
        "includePremiumAvatarTreatment": false,
    });
    if let Some(comment_id) = focused {
        variables["focusedCommentContext"] = serde_json::json!({
            "commentId": format!("t1_{comment_id}"),
            "isFocusedThreadOnly": false,
        });
    }
    serde_json::json!({
        "operationName": "PostComments",
        "variables": variables,
        "extensions": {
            "persistedQuery": { "version": 1, "sha256Hash": POST_COMMENTS_HASH }
        }
    })
}

/// `commentForest.trees` düğümlerinden yorumları çıkarır.
///
/// Ağaç düğümleri düz bir listedir (`depth`/`parentId` taşır); botgek yalnızca yorum metnini ve
/// yazarını kullandığı için iç içe yapı kurulmaz. Silinmiş/kaldırılmış ve metinsiz düğümler atlanır.
fn parse_comments(json: &serde_json::Value) -> Vec<Comment> {
    let Some(trees) = json
        .pointer("/data/postInfoById/commentForest/trees")
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };

    trees
        .iter()
        .filter_map(|tree| {
            let node = tree.get("node")?;
            // `more` düğümlerinin `node` alanı yoktur; silinmiş yorumlar farklı türdedir.
            if node.get("__typename").and_then(serde_json::Value::as_str) != Some("Comment") {
                return None;
            }
            let id = node.get("id")?.as_str()?.strip_prefix("t1_")?.to_string();
            let author = node.pointer("/authorInfo/name")?.as_str()?.trim();
            let body = node.pointer("/content/markdown")?.as_str()?.trim();
            if body.is_empty() || body == "[removed]" || body == "[deleted]" {
                return None;
            }
            Some(Comment {
                id,
                author: author.to_string(),
                body: body.to_string(),
                parent_id: tree
                    .get("parentId")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|id| id.strip_prefix("t1_"))
                    .map(str::to_string),
                score: node.get("score").and_then(serde_json::Value::as_i64),
                permalink: node
                    .get("permalink")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                created_at: node
                    .get("createdAt")
                    .and_then(serde_json::Value::as_str)
                    .and_then(parse_timestamp),
                media: node
                    .pointer("/content/richtextMedia")
                    .and_then(serde_json::Value::as_array)
                    .map(|assets| assets.iter().filter_map(rich_media).collect())
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// `richtextMedia` öğesini karta konacak medyaya çevirir; tanınmayan tür atlanır.
///
/// Video (`VideoAsset`) yalnızca HLS/DASH listesi verir. Liste klasöründeki sessiz `CMAF_{h}.mp4`
/// kartta oynar; gönderimde [`super::reddit_video`] aynı klasörün listesinden sesli MP4 üretir.
fn rich_media(asset: &serde_json::Value) -> Option<Media> {
    let text = |key: &str| asset.get(key).and_then(serde_json::Value::as_str);
    let size = |key: &str| {
        asset
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
    };
    let (width, height) = (size("width"), size("height"));
    let (kind, url) = match text("__typename")? {
        "VideoAsset" => {
            let playlist = text("hlsUrl")?;
            let folder = &playlist[..playlist.find("/HLSPlaylist")? + 1];
            // Reddit varyantları kısa kenara göre adlandırır (720×786 → CMAF_720).
            // shortcut: kalite adı tahmin; yalnız birleştirme başarısızsa uzaktan oynar.
            // 404 görülürse adı HLS listesinden okuyun.
            let short = width?.min(height?);
            let rung = [1080, 720, 480, 360, 270, 220]
                .into_iter()
                .find(|rung| *rung <= short)
                .unwrap_or(220);
            (MediaKind::Video, format!("{folder}CMAF_{rung}.mp4"))
        }
        "ImageAsset" => (MediaKind::Image, text("url")?.to_string()),
        _ => return None,
    };
    url.starts_with("https://").then_some(Media {
        alt: None,
        kind,
        url,
        poster: None,
        width,
        height,
        duration: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_body_asks_for_the_focused_comment_branch() {
        let body = query_body("1xfsgvu", Some("abc123"));
        assert_eq!(body["operationName"], "PostComments");
        assert_eq!(body["variables"]["id"], "t3_1xfsgvu");
        assert_eq!(
            body["variables"]["focusedCommentContext"]["commentId"],
            "t1_abc123"
        );
        assert_eq!(
            body["variables"]["focusedCommentContext"]["isFocusedThreadOnly"],
            false
        );
        assert_eq!(
            body["extensions"]["persistedQuery"]["sha256Hash"],
            POST_COMMENTS_HASH
        );

        // Odak verilmezse bağlam değişkeni hiç gönderilmez (tüm ağaç istenir).
        let plain = query_body("1xfsgvu", None);
        assert!(plain["variables"].get("focusedCommentContext").is_none());
        assert_eq!(plain["variables"]["count"], COMMENT_COUNT);
        assert_eq!(plain["variables"]["maxDepth"], MAX_DEPTH);
    }

    #[test]
    fn parse_comments_keeps_only_renderable_comments() {
        let json = serde_json::json!({
            "data": { "postInfoById": { "commentForest": { "trees": [
                { "depth": 0, "node": {
                    "__typename": "Comment", "id": "t1_aaa",
                    "authorInfo": { "name": "yazar" }, "score": 5,
                    "permalink": "/r/x/comments/p/_/aaa/",
                    "createdAt": "2026-11-27T13:10:26.276000+0000",
                    "content": { "markdown": "  metin  ", "richtextMedia": [
                        { "__typename": "VideoAsset", "width": 720, "height": 786,
                          "hlsUrl": "https://v.redd.it/link/p/asset/v1/HLSPlaylist.m3u8?a=imza" },
                        { "__typename": "ImageAsset", "width": 200, "height": 200,
                          "url": "https://external-preview.redd.it/g.gif?s=1" },
                        { "__typename": "Bilinmeyen", "url": "https://x" }
                    ] } } },
                { "depth": 1, "parentId": "t1_aaa", "node": {
                    "__typename": "Comment", "id": "t1_ddd",
                    "authorInfo": { "name": "yanitci" },
                    "content": { "markdown": "yanıt" } } },
                { "depth": 1, "node": { "__typename": "MoreComments" } },
                { "depth": 1, "more": { "count": 3, "cursor": "abc" } },
                { "depth": 1, "node": {
                    "__typename": "Comment", "id": "t1_bbb",
                    "authorInfo": { "name": "silinmis" },
                    "content": { "markdown": "[removed]" } } },
                { "depth": 2, "node": { "__typename": "DeletedComment" } },
                { "depth": 2, "node": {
                    "__typename": "Comment", "id": "t1_ccc",
                    "authorInfo": { "name": "bos" },
                    "content": { "markdown": "   " } } }
            ] } } }
        });

        assert_eq!(
            parse_comments(&json),
            vec![
                Comment {
                    id: "aaa".to_string(),
                    author: "yazar".to_string(),
                    body: "metin".to_string(),
                    parent_id: None,
                    score: Some(5),
                    permalink: Some("/r/x/comments/p/_/aaa/".to_string()),
                    created_at: Some(1_795_785_026),
                    media: vec![
                        Media {
                            alt: None,
                            kind: MediaKind::Video,
                            url: "https://v.redd.it/link/p/asset/v1/CMAF_720.mp4".to_string(),
                            poster: None,
                            width: Some(720),
                            height: Some(786),
                            duration: None,
                        },
                        Media {
                            alt: None,
                            kind: MediaKind::Image,
                            url: "https://external-preview.redd.it/g.gif?s=1".to_string(),
                            poster: None,
                            width: Some(200),
                            height: Some(200),
                            duration: None,
                        },
                    ],
                },
                Comment {
                    id: "ddd".to_string(),
                    author: "yanitci".to_string(),
                    body: "yanıt".to_string(),
                    parent_id: Some("aaa".to_string()),
                    score: None,
                    permalink: None,
                    created_at: None,
                    media: Vec::new(),
                },
            ]
        );
    }

    #[test]
    fn parse_comments_tolerates_unexpected_shapes() {
        for json in [
            serde_json::json!({}),
            serde_json::json!({ "data": null }),
            serde_json::json!({ "errors": [{ "message": "boom" }] }),
            serde_json::json!({ "data": { "postInfoById": { "commentForest": { "trees": [] } } } }),
        ] {
            assert!(parse_comments(&json).is_empty(), "{json}");
        }
    }
}
