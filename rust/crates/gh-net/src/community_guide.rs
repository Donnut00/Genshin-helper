//! Community guides for third-party map pins (AppSample).
//!
//! The first page of the site's comments cache supplies an ordered list of comments.
//! Each card contains its own localized or English text and/or a screenshot. The site
//! summary and official item image are a fallback outside that list.
//!
//! Text follows the HoYoLAB guide rules (`pin_guide::fetch_sync_inner`): the player's language,
//! then English, and never CJK-only text in the English HUD.

use serde_json::Value;

/// Comments cache endpoint the AppSample page itself calls when a pin popup opens.
pub const APPSAMPLE_COMMENTS_BASE: &str = "https://cache-v2.lemonapi.com/comments/v2";
/// Host that serves AppSample comment screenshots (`/gim/comments/<type>/<id>/<file>`).
pub const APPSAMPLE_MEDIA_BASE: &str = "https://game-cdn.appsample.com";
/// Smallest screenshot accepted, in pixels.
pub const MIN_SCREENSHOT_W: u32 = 200;
pub const MIN_SCREENSHOT_H: u32 = 200;
/// Accepted width / height range, including cropped and stacked guides.
pub const MIN_SCREENSHOT_ASPECT: f64 = 0.5;
pub const MAX_SCREENSHOT_ASPECT: f64 = 3.5;

/// Where a pin's community thread lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommunitySource {
    pub collection: String,
    pub doc_id: String,
}

fn is_safe_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl CommunitySource {
    /// Builds the source for AppSample marker `doc_id` of type `collection` (e.g. `o17`).
    /// Returns `None` for anything that is not a short `[A-Za-z0-9_-]` key.
    pub fn appsample(collection: &str, doc_id: &str) -> Option<Self> {
        let collection = collection.trim();
        let doc_id = doc_id.trim();
        (is_safe_key(collection) && is_safe_key(doc_id)).then(|| Self {
            collection: collection.to_owned(),
            doc_id: doc_id.to_owned(),
        })
    }

    /// The exact URL the AppSample page requests, so the request hits the same CDN cache entry
    /// (`ttl=1800`) instead of the site's backend.
    pub fn comments_url(&self) -> String {
        format!(
            "{APPSAMPLE_COMMENTS_BASE}?app=gim&ttl=1800&collection={}&docId={}&sort=&page=1&pageSize=100",
            self.collection, self.doc_id
        )
    }
}

/// One guide the player can see for a pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideSuggestion {
    /// The comment’s own words, or the summary/official text on a fallback card.
    pub text: String,
    /// Allowlisted HTTPS image URL, or empty for a text-only guide.
    pub image_url: String,
}

#[derive(Debug, Clone, Default)]
pub struct CommentPage {
    pub comments: Vec<GuideSuggestion>,
    pub fallback: Option<GuideSuggestion>,
}

/// `true` when more than 30% of the letters are Chinese, Japanese or Korean.
pub fn is_cjk_dominant(text: &str) -> bool {
    let mut letters = 0usize;
    let mut cjk = 0usize;
    for c in text.chars() {
        if !c.is_alphabetic() {
            continue;
        }
        letters += 1;
        let u = c as u32;
        if matches!(u,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF)
        {
            cjk += 1;
        }
    }
    letters > 0 && cjk * 10 > letters * 3
}

/// Drops text the HUD cannot show to an English player (HoYoLAB rule: never put CJK-only
/// text into an English guide). `lang_tag` is a HoYoLAB tag such as `en-us`.
pub fn text_for_hud_lang(text: &str, lang_tag: &str) -> String {
    let short = lang_tag.split('-').next().unwrap_or("").to_ascii_lowercase();
    let cjk_reader = matches!(short.as_str(), "zh" | "ja" | "ko");
    if !cjk_reader && is_cjk_dominant(text) {
        String::new()
    } else {
        text.to_owned()
    }
}

fn is_emoji_like(c: char) -> bool {
    let u = c as u32;
    matches!(u,
        0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE00..=0xFE0F | 0x200D | 0xE0000..=0xE007F)
}

/// Removes emoji (the HUD font has no glyphs for them) and collapses whitespace.
fn tidy_text(raw: &str) -> String {
    let no_emoji: String = raw.chars().filter(|c| !is_emoji_like(*c)).collect();
    no_emoji.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_url_only(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty() && !t.contains(' ') && (t.starts_with("http://") || t.starts_with("https://"))
}

fn mostly_ascii_letters(text: &str) -> bool {
    let letters: Vec<char> = text.chars().filter(|c| c.is_alphabetic()).collect();
    !letters.is_empty() && letters.iter().filter(|c| c.is_ascii()).count() * 10 >= letters.len() * 9
}

/// The comment's words in the player's language, else English, else nothing.
fn comment_text(comment: &Value, short_lang: &str) -> String {
    let content = comment.get("content").and_then(Value::as_str).unwrap_or("").trim();
    let lang = comment
        .get("lang")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let trans = |key: &str| {
        comment
            .get("trans")
            .and_then(|t| t.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let picked = if !content.is_empty() && lang == short_lang {
        content.to_owned()
    } else if let Some(t) = trans(short_lang) {
        t
    } else if !content.is_empty() && lang == "en" {
        content.to_owned()
    } else if let Some(t) = trans("en") {
        t
    } else if !content.is_empty() && mostly_ascii_letters(content) {
        // Untagged or mis-tagged short Latin text ("on the rock"): readable as English.
        content.to_owned()
    } else {
        String::new()
    };
    if is_url_only(&picked) {
        return String::new();
    }
    tidy_text(&picked)
}

/// AppSample CDN URL for a well-formed comment image path.
pub fn comment_image_url(path: &str) -> Option<String> {
    let p = path.trim();
    let lower = p.to_ascii_lowercase();
    let ok_ext = [".jpg", ".jpeg", ".png", ".webp"].iter().any(|e| lower.ends_with(e));
    let ok_chars = p
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.'));
    let item_image = p
        .strip_prefix("/gim/item-imgs/")
        .and_then(|name| name.split_once('.'))
        .is_some_and(|(id, ext)| {
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && !ext.contains('.')
        });
    ((p.starts_with("/gim/comments/") || item_image)
        && !p.contains("..")
        && !p.contains("//")
        && ok_ext
        && ok_chars)
        .then(|| format!("{APPSAMPLE_MEDIA_BASE}{p}"))
}

/// Builds the first-page comment ring and its separate official/summary fallback.
/// `lang_tag` is the HUD's HoYoLAB tag (`en-us`). The caller allowlists the official image.
pub fn build_suggestions(
    body: &Value,
    lang_tag: &str,
    official_text: &str,
    official_image: &str,
) -> CommentPage {
    let short = lang_tag.split('-').next().unwrap_or("en").to_ascii_lowercase();
    let data = body.get("data").unwrap_or(&Value::Null);
    let summary_raw = data
        .get("summary")
        .and_then(|s| s.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    // The summary is written in English by the site; it is the English text for the HUD.
    let summary = text_for_hud_lang(&tidy_text(summary_raw), lang_tag);
    let lead_text = if summary.is_empty() {
        text_for_hud_lang(&tidy_text(official_text), lang_tag)
    } else {
        summary
    };
    let official_image = official_image.trim();
    let official_image = if official_image.starts_with("https://") {
        official_image
    } else {
        ""
    };
    let fallback = (!lead_text.is_empty() || !official_image.is_empty()).then(|| GuideSuggestion {
        text: lead_text,
        image_url: official_image.to_owned(),
    });

    let mut comments: Vec<(i64, usize, &Value)> = data
        .get("comments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(i, c)| (c.get("vote").and_then(Value::as_i64).unwrap_or(0), i, c))
                .collect()
        })
        .unwrap_or_default();
    // Highest votes first, ties in the site's own order.
    comments.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    let comments = comments
        .into_iter()
        .filter_map(|(_, _, comment)| {
            let text = text_for_hud_lang(&comment_text(comment, &short), lang_tag);
            let image_url = comment
                .get("image")
                .and_then(Value::as_str)
                .and_then(comment_image_url)
                .unwrap_or_default();
            (!text.is_empty() || !image_url.is_empty())
                .then_some(GuideSuggestion { text, image_url })
        })
        .collect();
    CommentPage { comments, fallback }
}

/// Whether downloaded bytes look like a game screenshot: decodable, at least
/// `MIN_SCREENSHOT_W` x `MIN_SCREENSHOT_H`, and within the accepted aspect range.
/// Only the image header is read.
pub fn looks_like_screenshot(bytes: &[u8]) -> bool {
    let Ok(reader) = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format() else {
        return false;
    };
    let Ok((w, h)) = reader.into_dimensions() else {
        return false;
    };
    if w < MIN_SCREENSHOT_W || h < MIN_SCREENSHOT_H {
        return false;
    }
    let aspect = f64::from(w) / f64::from(h);
    (MIN_SCREENSHOT_ASPECT..=MAX_SCREENSHOT_ASPECT).contains(&aspect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::new(w, h);
        let mut out = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn thread() -> Value {
        // Synthetic thread shaped like the live cache response: a top-voted off-topic post,
        // useful posts below it, junk the list must skip.
        json!({"data": {
            "summary": {"content": "Behind the crates at the bottom of the stairs."},
            "comments": [
                {"content": "greetings from my favourite character", "lang": "en", "vote": 300,
                 "image": "/gim/comments/o17/900/a1.jpg", "trans": {"ru": "привет"}},
                {"content": "behind the crates", "lang": "en", "vote": 120,
                 "image": "/gim/item-imgs/11790.jpg", "trans": {}},
                {"content": "за ящиками внизу", "lang": "ru", "vote": 80,
                 "image": "/gim/comments/o17/900/c3.jpg", "trans": {"en": "behind the boxes below"}},
                {"content": "https://youtu.be/xyz", "lang": "en", "vote": 70, "image": ""},
                {"content": "no picture here", "lang": "en", "vote": 60},
                {"content": "spam", "lang": "en", "vote": -4, "image": "/gim/comments/o17/900/d4.jpg"},
                {"content": "evil", "lang": "en", "vote": 50, "image": "https://evil.example/x.jpg"},
                {"content": "dots", "lang": "en", "vote": 40, "image": "/gim/comments/../secret.jpg"},
                {"content": "宝箱在箱子后面", "lang": "zh", "vote": 30, "image": "/gim/comments/o17/900/e5.png"},
                {"content": "ok 👍🏻 right here", "lang": "", "vote": 10, "image": "/gim/comments/o17/900/f6.webp"}
            ]
        }})
    }

    #[test]
    fn source_builds_the_page_cache_url_and_rejects_unsafe_keys() {
        let s = CommunitySource::appsample("o17", "107156").unwrap();
        assert_eq!(
            s.comments_url(),
            "https://cache-v2.lemonapi.com/comments/v2?app=gim&ttl=1800&collection=o17&docId=107156&sort=&page=1&pageSize=100"
        );
        assert!(CommunitySource::appsample("o17&x=1", "1").is_none());
        assert!(CommunitySource::appsample("o17", "../1").is_none());
        assert!(CommunitySource::appsample("", "1").is_none());
        assert!(CommunitySource::appsample(&"o".repeat(40), "1").is_none());
    }

    #[test]
    fn comments_keep_readable_text_without_media_even_with_negative_votes() {
        let page = build_suggestions(&thread(), "en-us", "", "");
        let text: Vec<_> = page
            .comments
            .iter()
            .map(|comment| comment.text.as_str())
            .collect();
        assert_eq!(
            text,
            [
                "greetings from my favourite character",
                "behind the crates",
                "behind the boxes below",
                "no picture here",
                "evil",
                "dots",
                "",
                "ok right here",
                "spam",
            ]
        );
        assert!(
            page.comments[3..6]
                .iter()
                .all(|comment| comment.image_url.is_empty())
        );
        assert!(page.comments[6].image_url.ends_with("/e5.png"));
    }

    #[test]
    fn item_image_paths_keep_their_image_in_the_comment_ring() {
        let path = "/gim/item-imgs/11790.jpg";
        let url = format!("{APPSAMPLE_MEDIA_BASE}{path}");
        assert_eq!(comment_image_url(path).as_deref(), Some(url.as_str()));
        assert_eq!(
            build_suggestions(&thread(), "en-us", "", "").comments[1].image_url,
            url
        );
        for path in [
            "/gim/item-imgs/../x.jpg",
            "/gim/item-imgs//1.jpg",
            "/gim/item-imgs/.jpg",
            "/gim/item-imgs/a1.jpg",
            "/gim/item-imgs/1/2.jpg",
            "/gim/item-imgs/1.svg",
            "/gim/item-imgs/1.jpg?x=y",
            "/gim/other/1.jpg",
        ] {
            assert_eq!(comment_image_url(path), None, "{path}");
        }
        for ext in ["jpeg", "png", "webp"] {
            assert!(comment_image_url(&format!("/gim/item-imgs/11790.{ext}")).is_some());
        }
    }

    #[test]
    fn localized_comments_keep_site_tie_order_even_with_shared_media() {
        let body = json!({"data": {"comments": [
            {"content": "one", "lang": "en", "vote": 2, "image": "/gim/comments/o1/1/a.jpg",
             "trans": {"fr": "un"}},
            {"content": "deux", "lang": "fr", "vote": 2, "image": "/gim/comments/o1/1/a.jpg"},
            {"content": "top", "lang": "en", "vote": 3}
        ]}});
        let comments = build_suggestions(&body, "fr-fr", "", "").comments;
        let text: Vec<_> = comments
            .iter()
            .map(|comment| comment.text.as_str())
            .collect();
        assert_eq!(text, ["top", "un", "deux"]);
        assert_eq!(comments[1].image_url, comments[2].image_url);
    }

    #[test]
    fn official_image_and_summary_are_not_comments() {
        let official = "https://game-cdn.appsample.com/gim/item-imgs/1.jpg";
        let page = build_suggestions(&thread(), "en-us", "", official);
        assert_eq!(page.comments.len(), 9);
        let fallback = page.fallback.unwrap();
        assert_eq!(fallback.image_url, official);
        assert_eq!(
            fallback.text,
            "Behind the crates at the bottom of the stairs."
        );

        let body = json!({"data": {"summary": {"content": "On the roof."}, "comments": []}});
        let page = build_suggestions(&body, "en-us", "", "");
        assert!(page.comments.is_empty());
        assert_eq!(page.fallback.unwrap().text, "On the roof.");
        assert!(
            build_suggestions(&Value::Null, "en-us", "", "")
                .fallback
                .is_none()
        );
    }

    fn hundred_comment_page() -> Value {
        let comments: Vec<Value> = (0..100)
            .map(|i| {
                json!({"content": "Readable", "lang": "en", "vote": i,
                           "image": format!("/gim/comments/o1/1/{i}.jpg")})
            })
            .collect();
        json!({"data": {"comments": comments}})
    }

    #[test]
    fn readable_comments_are_not_capped_at_twenty() {
        let page = build_suggestions(&hundred_comment_page(), "en-us", "", "");
        assert_eq!(page.comments.len(), 100);
        assert!(page.comments[0].image_url.ends_with("/99.jpg"));
    }

    #[test]
    #[ignore]
    fn bench_comment_list_of_100() {
        use std::{hint::black_box, time::Instant};

        let page = hundred_comment_page();
        let mut samples = Vec::with_capacity(1001);
        for _ in 0..1001 {
            let start = Instant::now();
            let list = black_box(build_suggestions(black_box(&page), "en-us", "", ""));
            samples.push(start.elapsed().as_nanos());
            assert_eq!(list.comments.len(), 100);
        }
        samples.sort_unstable();
        println!(
            "100-comment builder median: {} ns",
            samples[samples.len() / 2]
        );
    }

    #[test]
    fn screenshot_shape_check() {
        assert!(looks_like_screenshot(&png(1920, 1080)));
        assert!(looks_like_screenshot(&png(800, 600)));
        assert!(looks_like_screenshot(&png(2400, 1080)));
        assert!(!looks_like_screenshot(&png(250, 154)), "tiny reaction image");
        assert!(looks_like_screenshot(&png(885, 1080)), "portrait");
        assert!(looks_like_screenshot(&png(1000, 1000)), "square");
        assert!(looks_like_screenshot(&png(3000, 1000)), "3:1 crop");
        assert!(looks_like_screenshot(&png(700, 200)), "upper boundary");
        assert!(looks_like_screenshot(&png(200, 400)), "lower boundary");
        assert!(!looks_like_screenshot(&png(199, 262)), "short side");
        assert!(!looks_like_screenshot(&png(200, 401)), "too tall");
        assert!(!looks_like_screenshot(&png(3501, 1000)), "too wide");
        assert!(!looks_like_screenshot(b"not an image"));
    }

    #[test]
    fn hud_language_filter_drops_cjk_text_for_en_only() {
        assert_eq!(text_for_hud_lang("宝箱在箱子后面", "en-us"), "");
        assert_eq!(
            text_for_hud_lang("宝箱在箱子后面", "zh-cn"),
            "宝箱在箱子后面"
        );
        assert_eq!(
            text_for_hud_lang("Chest behind 箱子", "en-us"),
            "Chest behind 箱子"
        );
        assert_eq!(
            text_for_hud_lang("Coffre derrière la caisse", "en-us"),
            "Coffre derrière la caisse"
        );
    }
}
