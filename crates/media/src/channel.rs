//! Finds the live video a default station plays today. A channel now and then ends a
//! live stream and starts it again under a new id, and the id that a version was
//! shipped with, or that a user's settings hold, is dead from then on.

use serde_json::Value;

/// A live stream that is known by its channel and title instead of its id.
#[derive(Debug)]
pub struct KnownStream {
    /// Every id it had so far, the newest last.
    ids: &'static [&'static str],
    handle: &'static str,
    /// What its title holds, all of it, in small letters.
    title: &'static [&'static str],
}

const KNOWN: &[KnownStream] = &[
    KnownStream { ids: &["YmQ7jRgf4f0", "tRsQsTMvPNg"], handle: "claude", title: &["claude fm"] },
    KnownStream {
        ids: &["X4VbdwhkE10", "rFZHOHl-L8A"],
        handle: "LofiGirl",
        // One to sleep to begins the same, others end the same.
        title: &["lofi hip hop", "relax"],
    },
    KnownStream { ids: &["4xDzrJKXOOY"], handle: "LofiGirl", title: &["synthwave"] },
    KnownStream { ids: &["A8jDx9TLMQc"], handle: "LofiGirl", title: &["relaxing", "jazz"] },
];

/// The known stream that has or had this id.
pub fn known(id: &str) -> Option<&'static KnownStream> {
    KNOWN.iter().find(|k| k.ids.contains(&id))
}

impl KnownStream {
    /// The page that lists the live videos of its channel.
    pub fn page(&self) -> String {
        format!("https://www.youtube.com/@{}/streams", self.handle)
    }

    /// The id to use when the page does not help.
    pub fn newest_id(&self) -> &'static str {
        self.ids.last().copied().unwrap_or_default()
    }

    /// The id it is live under, read from its channel's page. One of its own ids wins
    /// over a title, which another stream may share.
    pub fn find(&self, page: &str) -> Option<String> {
        let live = live_videos(page);
        let own = live.iter().find(|(id, _)| self.ids.contains(&id.as_str()));
        let named = || {
            live.iter().find(|(_, title)| {
                let title = title.to_lowercase();
                self.title.iter().all(|words| title.contains(words))
            })
        };
        own.or_else(named).map(|(id, _)| id.clone())
    }
}

/// Id and title of every video that a channel page marks as live.
fn live_videos(page: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let data = page.split_once("var ytInitialData = ").and_then(|(_, rest)| {
        serde_json::Deserializer::from_str(rest).into_iter::<Value>().next()?.ok()
    });
    if let Some(data) = data {
        each_object(&data, &mut |object| {
            let Some(video) = object.get("lockupViewModel") else { return };
            let title = video.pointer("/metadata/lockupMetadataViewModel/title/content");
            if let (Some(id), Some(title)) =
                (video["contentId"].as_str(), title.and_then(Value::as_str))
            {
                if is_video_id(id) && is_live(video) {
                    found.push((id.to_string(), title.to_string()));
                }
            }
        });
    }
    found
}

/// Whether this has the form of a video id. It becomes part of an address later.
fn is_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether the picture of a video carries the red "live" badge.
fn is_live(video: &Value) -> bool {
    let mut live = false;
    each_object(video, &mut |object| {
        live |= object
            .get("badgeStyle")
            .and_then(Value::as_str)
            .is_some_and(|style| style.ends_with("_BADGE_STYLE_LIVE"));
    });
    live
}

fn each_object(value: &Value, visit: &mut impl FnMut(&serde_json::Map<String, Value>)) {
    match value {
        Value::Object(object) => {
            visit(object);
            object.values().for_each(|v| each_object(v, visit));
        }
        Value::Array(list) => list.iter().for_each(|v| each_object(v, visit)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A channel page in YouTube's shape, with these ids, titles and badges.
    fn page(videos: &[(&str, &str, &str)]) -> String {
        let videos: Vec<Value> = videos
            .iter()
            .map(|(id, title, badge)| {
                serde_json::json!({"richItemRenderer": {"content": {"lockupViewModel": {
                    "contentId": id,
                    "contentImage": {"thumbnailViewModel": {"overlays": [
                        {"thumbnailBottomOverlayViewModel": {"badges": [{"thumbnailBadgeViewModel": {
                            "badgeStyle": format!("THUMBNAIL_OVERLAY_BADGE_STYLE_{badge}")
                        }}]}}
                    ]}},
                    "metadata": {"lockupMetadataViewModel": {"title": {"content": title}}}
                }}}})
            })
            .collect();
        let data = serde_json::json!({"contents": {"tabs": [{"contents": videos}]}});
        format!("<html><script>var ytInitialData = {data};</script><p>}};</p></html>")
    }

    /// Titles as LofiGirl had them, in that order.
    const LOFI_GIRL: &[(&str, &str, &str)] = &[
        ("asian000000", "asian lofi radio ⛩️ beats to relax/study to", "LIVE"),
        ("sleep000000", "lofi hip hop radio 💤 beats to sleep/chill to", "LIVE"),
        ("old00000000", "lofi hip hop radio - beats to relax/study to", "DEFAULT"),
        ("jazzlofi000", "jazz lofi radio 🎷 beats to chill/study to", "LIVE"),
        ("new00000000", "Lofi hip hop radio 📚 beats to relax/study to", "LIVE"),
        ("A8jDx9TLMQc", "a new title", "LIVE"),
        ("synth000000", "synthwave radio 🌌 beats to chill/game to", "LIVE"),
    ];

    #[test]
    fn a_new_id_is_found_by_its_title() {
        let page = page(LOFI_GIRL);
        let find = |id: &str| known(id).unwrap().find(&page);
        assert_eq!(find("X4VbdwhkE10").as_deref(), Some("new00000000"));
        assert_eq!(find("4xDzrJKXOOY").as_deref(), Some("synth000000"));
    }

    #[test]
    fn an_id_that_is_still_live_stays() {
        assert_eq!(known("A8jDx9TLMQc").unwrap().find(&page(LOFI_GIRL)).as_deref(), Some("A8jDx9TLMQc"));
    }

    #[test]
    fn only_a_real_id_is_taken() {
        let stream = known("YmQ7jRgf4f0").unwrap();
        let find = |id: &str| stream.find(&page(&[(id, "Claude FM", "LIVE")]));
        assert_eq!(find("aB3-_678901").as_deref(), Some("aB3-_678901"));
        for bad in ["", "short", "twelve_chars", "a&b=c/../12", "ééééé1"] {
            assert_eq!(find(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_page_without_the_stream_gives_nothing() {
        let stream = known("YmQ7jRgf4f0").unwrap();
        assert_eq!(stream.find(&page(LOFI_GIRL)), None);
        assert_eq!(stream.find(&page(&[("over0000000", "Claude FM", "DEFAULT")])), None);
        for broken in ["", "<html>", "var ytInitialData = ", "var ytInitialData = {\"a\": [", "var ytInitialData = 1;"] {
            assert_eq!(stream.find(broken), None, "{broken}");
        }
        assert_eq!(stream.newest_id(), "tRsQsTMvPNg");
    }

    #[test]
    fn other_ids_are_not_known() {
        assert!(known("EWrX250Zhko").is_none());
        assert!(known("").is_none());
    }
}
