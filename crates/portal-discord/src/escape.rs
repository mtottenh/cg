//! Make untrusted text safe to put in a Discord message.
//!
//! Team, player and tournament names are chosen by users. Discord renders
//! markdown in webhook messages, including masked links (`[text](url)`), so
//! a team called `[Claim your prize](https://evil.example)` would otherwise
//! become a clickable link posted under the portal's name. [`escape_markdown`]
//! makes such text render exactly as typed: every markdown character is
//! backslash-escaped, bare URLs are broken so Discord does not link them,
//! mentions are defused, and line breaks are flattened.

/// Characters Discord's markdown gives a meaning to somewhere: emphasis,
/// strike, spoilers, code, quotes, headings, lists, masked links, mentions
/// and timestamps (`<@id>`, `<#id>`, `<t:…>`), and emoji shortcodes. Line
/// breaks are flattened (below), so the line-start-only syntax (`-` lists,
/// `1.` lists) cannot occur and those characters are left alone.
const SPECIAL: &[char] = &[
    '\\', '*', '_', '~', '`', '|', '>', '<', '#', '[', ']', '(', ')', ':',
];

/// A zero-width space: invisible, but it stops Discord recognising a URL
/// scheme or an `@everyone`.
const ZWSP: char = '\u{200B}';

/// Escape `text` so Discord shows it literally.
///
/// - markdown characters are backslash-escaped, so `**x**` shows the stars
///   and `[a](b)` is not a link;
/// - `://` gets a zero-width space after the colon, so a bare URL is not
///   turned into a link;
/// - `@` gets a zero-width space after it, so `@everyone` and `@here` read as
///   text even if a message were sent without `allowed_mentions`;
/// - line breaks and other control characters become spaces, so a name
///   cannot start a heading, a quote or a fake second message.
#[must_use]
pub fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ':' if chars.peek() == Some(&'/') => {
                out.push(':');
                out.push(ZWSP);
            }
            '@' => {
                out.push('@');
                out.push(ZWSP);
            }
            // U+2028/U+2029 are line breaks too, though not "control".
            c if c.is_control() || c == '\u{2028}' || c == '\u{2029}' => out.push(' '),
            c if SPECIAL.contains(&c) => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Shorten `text` to at most `max` characters, ending with an ellipsis when
/// it was cut. Never splits inside a backslash escape.
#[must_use]
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    // A trailing lone backslash would escape the ellipsis.
    let trailing = out.chars().rev().take_while(|c| *c == '\\').count();
    if trailing % 2 == 1 {
        out.pop();
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::{escape_markdown, truncate};

    #[test]
    fn plain_text_is_unchanged() {
        assert_eq!(escape_markdown("Team Liquid 2"), "Team Liquid 2");
    }

    #[test]
    fn masked_links_are_not_links() {
        let out = escape_markdown("[Click to claim prize](https://evil.example)");
        assert_eq!(
            out,
            "\\[Click to claim prize\\]\\(https:\u{200B}//evil.example\\)"
        );
        assert!(!out.contains("]("));
        assert!(!out.contains("://"));
    }

    #[test]
    fn bare_urls_are_broken() {
        let out = escape_markdown("visit http://x.example now");
        assert!(!out.contains("http://"), "{out}");
    }

    #[test]
    fn emphasis_code_spoilers_and_quotes_are_escaped() {
        assert_eq!(escape_markdown("**bold**"), "\\*\\*bold\\*\\*");
        assert_eq!(escape_markdown("__u__"), "\\_\\_u\\_\\_");
        assert_eq!(escape_markdown("~~s~~"), "\\~\\~s\\~\\~");
        assert_eq!(escape_markdown("`code`"), "\\`code\\`");
        assert_eq!(escape_markdown("||spoiler||"), "\\|\\|spoiler\\|\\|");
        assert_eq!(escape_markdown("> quote"), "\\> quote");
        assert_eq!(escape_markdown("# head"), "\\# head");
        assert_eq!(escape_markdown("\\"), "\\\\");
    }

    #[test]
    fn mentions_timestamps_and_emoji_are_defused() {
        assert_eq!(escape_markdown("@everyone"), "@\u{200B}everyone");
        assert_eq!(escape_markdown("<@123>"), "\\<@\u{200B}123\\>");
        assert_eq!(escape_markdown("<t:1:F>"), "\\<t\\:1\\:F\\>");
        assert_eq!(escape_markdown(":smile:"), "\\:smile\\:");
    }

    #[test]
    fn line_breaks_are_flattened() {
        assert_eq!(escape_markdown("a\n# b\r\nc"), "a \\# b  c");
        assert_eq!(escape_markdown("a\u{2028}> b\u{2029}c"), "a \\> b c");
    }

    #[test]
    fn truncate_cuts_with_an_ellipsis() {
        assert_eq!(truncate("abcdef", 10), "abcdef");
        assert_eq!(truncate("abcdef", 4), "abc…");
        // Never leaves a dangling escape.
        assert_eq!(truncate("ab\\*cd", 4), "ab…");
    }
}
