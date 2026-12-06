//! Discord message bodies.

use crate::escape::{escape_markdown, truncate};

/// Discord's limit on `content`.
pub const MAX_CONTENT: usize = 2000;

/// `SUPPRESS_EMBEDS`: no link previews under the message.
const SUPPRESS_EMBEDS: u64 = 1 << 2;

/// A post to a tournament's channel, before rendering.
#[derive(Debug, Clone, Copy)]
pub struct ChannelPost<'a> {
    /// The tournament's name (user text).
    pub tournament_name: &'a str,
    /// What happened, e.g. "Match live".
    pub title: &'a str,
    /// The sentence about it; carries team names (user text).
    pub body: &'a str,
    /// SPA path of the page the post is about.
    pub link: &'a str,
}

/// Whether `link` can go inside `<…>` as is.
fn safe_link(link: &str) -> bool {
    !link.is_empty()
        && link
            .chars()
            .all(|c| !c.is_whitespace() && !c.is_control() && !matches!(c, '<' | '>' | '"'))
}

/// The webhook body for `post`: one line,
/// `**Tournament** — Title: body <public_url + link>`.
///
/// Everything but the link is user text or carries it (team and player
/// names), so it is escaped; the link is the portal's own and is wrapped in
/// `<…>` so Discord shows no preview. No mention can ping anybody, whatever
/// the text says.
#[must_use]
pub fn channel_message(post: &ChannelPost<'_>, public_url: Option<&str>) -> serde_json::Value {
    let link = public_url
        .filter(|_| safe_link(post.link))
        .filter(|base| safe_link(base))
        .map(|base| format!(" <{base}{}>", post.link))
        .unwrap_or_default();
    let text = format!(
        "**{}** — {}: {}",
        truncate(&escape_markdown(post.tournament_name), 200),
        escape_markdown(post.title),
        escape_markdown(post.body),
    );
    let room = MAX_CONTENT.saturating_sub(link.chars().count());
    serde_json::json!({
        "content": format!("{}{link}", truncate(&text, room)),
        "allowed_mentions": { "parse": [] },
        "flags": SUPPRESS_EMBEDS,
    })
}

/// The webhook body of the organiser's test message.
#[must_use]
pub fn test_message(tournament_name: &str) -> serde_json::Value {
    serde_json::json!({
        "content": format!(
            "**{}** — Test message from the portal",
            truncate(&escape_markdown(tournament_name), 200)
        ),
        "allowed_mentions": { "parse": [] },
        "flags": SUPPRESS_EMBEDS,
    })
}

#[cfg(test)]
mod tests {
    use super::{ChannelPost, MAX_CONTENT, channel_message, test_message};

    fn post<'a>(name: &'a str, body: &'a str) -> ChannelPost<'a> {
        ChannelPost {
            tournament_name: name,
            title: "Map result",
            body,
            link: "/tournaments/cup/matches/1",
        }
    }

    #[test]
    fn renders_one_line_with_a_link() {
        let msg = channel_message(&post("Cup", "A won 13-7."), Some("https://portal.example"));
        assert_eq!(
            msg["content"],
            "**Cup** — Map result: A won 13-7. <https://portal.example/tournaments/cup/matches/1>"
        );
        assert_eq!(msg["allowed_mentions"], serde_json::json!({ "parse": [] }));
        assert_eq!(msg["flags"], 4);
    }

    #[test]
    fn user_text_cannot_inject_links_or_pings() {
        let msg = channel_message(
            &post("**Cup**", "[Prize](https://evil.example) won @everyone"),
            None,
        );
        let content = msg["content"].as_str().unwrap();
        assert!(content.starts_with("**\\*\\*Cup\\*\\*** — "), "{content}");
        assert!(!content.contains("]("), "{content}");
        assert!(!content.contains("https://"), "{content}");
        assert!(!content.contains("@everyone"), "{content}");
    }

    #[test]
    fn a_link_that_could_break_out_is_dropped() {
        let mut p = post("Cup", "x");
        p.link = "/a> [b](c)";
        let msg = channel_message(&p, Some("https://portal.example"));
        assert_eq!(msg["content"], "**Cup** — Map result: x");
    }

    #[test]
    fn long_text_fits_discord_and_keeps_the_link() {
        let body = "x".repeat(5000);
        let msg = channel_message(&post("Cup", &body), Some("https://portal.example"));
        let content = msg["content"].as_str().unwrap();
        assert!(content.chars().count() <= MAX_CONTENT);
        assert!(content.ends_with("/tournaments/cup/matches/1>"));
    }

    #[test]
    fn test_message_escapes_the_name() {
        let msg = test_message("[x](https://y)");
        assert_eq!(
            msg["content"],
            "**\\[x\\]\\(https:\u{200B}//y\\)** — Test message from the portal"
        );
    }
}
