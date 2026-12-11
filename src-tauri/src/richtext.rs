//! A readable label for clips copied as a hyperlink.
//!
//! When a link is copied from a browser or a document, Windows puts two things
//! on the clipboard: the plain-text URL (`CF_UNICODETEXT`) and the rich payload
//! (`HTML Format`, a.k.a. CF_HTML) that still carries the anchor text the user
//! actually saw. Clipster stores and pastes the URL, but a history full of
//! links that share a long prefix is unreadable — every row looks the same
//! until it is truncated past the part that identifies it.
//!
//! This module recovers the anchor text so the list can show
//! "Q3 Release - Blockers - Boards" instead of
//! "https://example.com/team/project/_queries/query/a1b2c3d4-…".
//!
//! # The narrow rule
//!
//! [`display_text`] deliberately fires only for the case the request is about:
//! the plain text is a single bare URL *and* the copied fragment is exactly one
//! anchor element. Anything else — prose, a table, a mixed selection, several
//! links — is left alone, so no existing clip changes appearance. The label is
//! only ever a label: the stored and pasted value stays the plain-text URL.
//!
//! Nothing here produces HTML. The extracted text is plain text destined for
//! `textContent`, so a hostile page cannot inject markup into the UI.

/// Longest label worth keeping. Anchor text beyond this is prose, not a name,
/// and the list truncates it anyway — so such a clip keeps the URL.
pub const MAX_DISPLAY_LEN: usize = 300;

/// The label to show for a clip whose plain text is `plain` and whose rich
/// payload is the raw CF_HTML `cf_html`, or `None` to keep showing `plain`.
///
/// See the module docs for the rule. Returns `None` whenever the result would
/// not be an improvement: not a bare URL, not a single anchor, empty text, the
/// same string as the URL, or a label longer than [`MAX_DISPLAY_LEN`].
pub fn display_text(plain: &str, cf_html: &str) -> Option<String> {
    let plain = plain.trim();
    if !is_bare_url(plain) {
        return None;
    }
    let text = single_link_text(fragment(cf_html)?)?;
    if text == plain || text.chars().count() > MAX_DISPLAY_LEN {
        return None;
    }
    Some(text)
}

/// The copied fragment inside a clipboard HTML payload.
///
/// Three shapes arrive here, so all three are handled:
///
/// 1. **A bare fragment.** This is what `arboard` actually hands over:
///    `clipboard-win` applies the CF_HTML byte offsets itself before returning,
///    so the header is already gone. The payload *is* the fragment.
/// 2. **CF_HTML with `<!--StartFragment-->` markers**, which win wherever they
///    appear.
/// 3. **CF_HTML with a header but no markers**, where the byte offsets locate
///    the fragment. Offsets that do not land on a UTF-8 boundary are rejected
///    rather than panicking.
pub fn fragment(payload: &str) -> Option<&str> {
    const START: &str = "<!--StartFragment-->";
    const END: &str = "<!--EndFragment-->";

    let body = if let Some(at) = payload.find(START) {
        &payload[at + START.len()..]
    } else if let Some((start, end)) = header_offsets(payload) {
        payload.get(start..end)?
    } else {
        payload
    };
    Some(match body.find(END) {
        Some(at) => &body[..at],
        None => body,
    })
}

/// Visible text of a fragment that holds exactly one anchor element.
///
/// Returns `None` when the fragment contains no anchor, more than one, or any
/// content outside the anchor — those are selections, not a copied link.
pub fn single_link_text(fragment: &str) -> Option<String> {
    let inner = single_anchor_inner(fragment)?;
    let text = collapse_whitespace(&decode_entities(&strip_tags(inner)));
    (!text.is_empty()).then_some(text)
}

/// The fragment byte offsets of a payload that still carries a CF_HTML header.
///
/// Returns `None` for a payload that is already a bare fragment. CF_HTML always
/// opens with its version line, which makes a reliable discriminator.
fn header_offsets(payload: &str) -> Option<(usize, usize)> {
    if !payload.starts_with("Version:") {
        return None;
    }
    let start = header_offset(payload, "StartFragment:")?;
    let end = header_offset(payload, "EndFragment:")?;
    (end >= start).then_some((start, end))
}

/// Read a decimal byte offset out of a CF_HTML header line such as
/// `StartFragment:0000000141`.
fn header_offset(cf_html: &str, key: &str) -> Option<usize> {
    let rest = &cf_html[cf_html.find(key)? + key.len()..];
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Whether `s` is a single `http(s)` URL and nothing else — the only kind of
/// plain text that [`display_text`] can improve on.
///
/// Public so the clipboard monitor can skip reading the HTML payload (an extra
/// clipboard open) for the ordinary text copies that make up most of a history.
pub fn is_bare_url(s: &str) -> bool {
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    let has_scheme = lower.starts_with("http://") || lower.starts_with("https://");
    has_scheme
        && !s.chars().any(char::is_whitespace)
        && s.len() > "https://".len()
        && !s.contains('<')
}

/// The inner markup of a fragment whose only visible text comes from a single
/// anchor element.
///
/// Wrappers that contribute no text of their own are fine — real producers all
/// add them (a `<span data-teams>` from Teams, a `<meta>` charset hint from
/// Chromium, a `<p><span style>` from Word). Visible text *outside* the link
/// means the user copied a selection that happens to contain a link, which is
/// left alone.
fn single_anchor_inner(fragment: &str) -> Option<&str> {
    let lower = fragment.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    // Exactly one anchor: several means a selection spanning links.
    let mut opens = (0..bytes.len()).filter(|&i| starts_anchor(bytes, i));
    let open = opens.next()?;
    if opens.next().is_some() {
        return None;
    }

    let open_end = tag_end(fragment, open)?;
    let close = (open_end..bytes.len()).find(|&i| starts_anchor_close(bytes, i))?;
    let close_end = tag_end(fragment, close)?;

    let outside = format!(
        "{}{}",
        strip_tags(&fragment[..open]),
        strip_tags(&fragment[close_end..])
    );
    if !collapse_whitespace(&decode_entities(&outside)).is_empty() {
        return None;
    }
    Some(&fragment[open_end..close])
}

/// Whether an anchor's opening tag starts at `i` in the lowercased bytes.
fn starts_anchor(bytes: &[u8], i: usize) -> bool {
    bytes.get(i) == Some(&b'<')
        && bytes.get(i + 1) == Some(&b'a')
        && !is_anchor_name_end(bytes, i + 2)
}

/// Whether an anchor's closing tag starts at `i` in the lowercased bytes.
fn starts_anchor_close(bytes: &[u8], i: usize) -> bool {
    bytes.get(i) == Some(&b'<')
        && bytes.get(i + 1) == Some(&b'/')
        && bytes.get(i + 2) == Some(&b'a')
        && !is_anchor_name_end(bytes, i + 3)
}

/// Whether the byte at `i` would continue an element name (so `<abbr>` is not
/// mistaken for `<a>`).
fn is_anchor_name_end(bytes: &[u8], i: usize) -> bool {
    matches!(bytes.get(i), Some(c) if c.is_ascii_alphanumeric() || *c == b'-' || *c == b'_')
}

/// Index just past the `>` that closes the tag starting at `from`, honoring
/// quoted attribute values (a `>` inside `href="…"` does not end the tag).
fn tag_end(html: &str, from: usize) -> Option<usize> {
    let b = html.as_bytes();
    let mut quote = None;
    for (offset, &c) in b.get(from..)?.iter().enumerate() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, b'"') | (None, b'\'') => quote = Some(c),
            (None, b'>') => return Some(from + offset + 1),
            (None, _) => {}
        }
    }
    None
}

/// Drop every tag, keeping the text between them.
fn strip_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        rest = match tag_end(rest, open) {
            Some(end) => &rest[end..],
            // An unterminated `<` is text, not markup.
            None => {
                out.push_str(&rest[open..]);
                ""
            }
        };
    }
    out.push_str(rest);
    out
}

/// Resolve the HTML entities that show up in anchor text.
fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        match tail.find(';').filter(|end| *end <= 12) {
            Some(end) => match entity(&tail[1..end]) {
                Some(c) => {
                    out.push(c);
                    rest = &tail[end + 1..];
                }
                None => {
                    out.push('&');
                    rest = &tail[1..];
                }
            },
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// One entity body (the part between `&` and `;`) as a character.
fn entity(body: &str) -> Option<char> {
    match body.to_ascii_lowercase().as_str() {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        "nbsp" => return Some('\u{a0}'),
        _ => {}
    }
    let digits = body.strip_prefix('#')?;
    let code = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => digits.parse().ok()?,
    };
    char::from_u32(code)
}

/// Squeeze runs of whitespace (including the `&nbsp;` Windows loves) into
/// single spaces, so a label stays on one line.
fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str =
        "https://example.com/team/project/_queries/query/a1b2c3d4-0000-4000-8000-000000000001/";

    /// A CF_HTML payload shaped like the ones Chromium and Word produce.
    fn cf_html(fragment: &str) -> String {
        format!(
            "Version:0.9\r\nStartHTML:0000000105\r\nEndHTML:0000000359\r\n\
             StartFragment:0000000141\r\nEndFragment:0000000323\r\n\
             SourceURL:https://example.com/\r\n\
             <html><body>\r\n<!--StartFragment-->{fragment}<!--EndFragment-->\r\n</body></html>"
        )
    }

    #[test]
    fn anchor_text_replaces_a_bare_url() {
        let html = cf_html(&format!(
            "<a href=\"{URL}\">Q3 Release - Blockers - Boards</a>"
        ));
        assert_eq!(
            display_text(URL, &html).as_deref(),
            Some("Q3 Release - Blockers - Boards")
        );
    }

    #[test]
    fn surrounding_whitespace_in_the_plain_text_is_tolerated() {
        let html = cf_html(&format!("<a href=\"{URL}\">Sprint board</a>"));
        assert_eq!(
            display_text(&format!("  {URL}\r\n"), &html).as_deref(),
            Some("Sprint board")
        );
    }

    #[test]
    fn markup_inside_the_anchor_is_flattened() {
        let html = cf_html(&format!(
            "<a href=\"{URL}\"><span style=\"color:#06c\">Q3 <b>Planning</b></span>\r\n Notes</a>"
        ));
        assert_eq!(
            display_text(URL, &html).as_deref(),
            Some("Q3 Planning Notes")
        );
    }

    #[test]
    fn entities_are_decoded() {
        let html = cf_html(&format!(
            "<a href=\"{URL}\">Bugs&nbsp;&amp;&nbsp;Blockers &#8212; Q3 &lt;draft&gt;</a>"
        ));
        assert_eq!(
            display_text(URL, &html).as_deref(),
            Some("Bugs & Blockers — Q3 <draft>")
        );
    }

    #[test]
    fn a_charset_hint_or_comment_before_the_anchor_is_ignored() {
        let html = cf_html(&format!(
            "<meta charset='utf-8'><!--note--><a href=\"{URL}\">Sprint board</a>"
        ));
        assert_eq!(display_text(URL, &html).as_deref(), Some("Sprint board"));
    }

    /// Real producers wrap the anchor. This fragment is the one Teams actually
    /// put on the clipboard (attributes trimmed); the `<span>` around the link
    /// must not stop the label being recovered.
    #[test]
    fn a_wrapper_that_adds_no_text_is_ignored() {
        let teams = format!(
            "<span data-teams=\"true\"><a aria-label=\"Link Pull request 4210\" \
             id=\"menurjsg\" href=\"{URL}\" rel=\"noreferrer noopener\" target=\"_blank\" \
             class=\"fui-Link ___1q1shib f2hkw1w\" title=\"{URL}\">\
             Pull request 4210: Promote policy rules Learning -&gt; Enforced</a></span>"
        );
        assert_eq!(
            display_text(URL, &teams).as_deref(),
            Some("Pull request 4210: Promote policy rules Learning -> Enforced")
        );

        // Word / Outlook style: a paragraph and a styled span around the link.
        let word = format!(
            "<p class=MsoNormal><span style='font-size:11.0pt'>\
             <a href=\"{URL}\">Q3 Planning Notes</a></span></p>"
        );
        assert_eq!(
            display_text(URL, &word).as_deref(),
            Some("Q3 Planning Notes")
        );

        // Chromium style: a charset hint, then the bare anchor.
        let chromium = format!("<meta charset='utf-8'><a href=\"{URL}\">Q3 Release</a>");
        assert_eq!(display_text(URL, &chromium).as_deref(), Some("Q3 Release"));
    }

    /// The exact payload Teams' "Copy link" puts on the clipboard, captured
    /// live. The anchor is wrapped in a nested `<html><head></head><body>`,
    /// which the first version of this rule rejected outright.
    #[test]
    fn teams_copy_link_payload_is_recovered() {
        let url = "https://example.com/org/project/_git/app/pullrequest/4211";
        let fragment = format!(
            "<html><head></head><body><a href=\"{url}\">Pull request 4211: Query batching: \
             retry handling, result sampling, and run observa\u{2026}</a></body></html>"
        );
        assert_eq!(
            display_text(url, &fragment).as_deref(),
            Some(
                "Pull request 4211: Query batching: retry handling, \
                 result sampling, and run observa\u{2026}"
            )
        );
    }

    #[test]
    fn a_link_inside_an_abbr_still_resolves() {
        // `</abbr>` must not be mistaken for the anchor's closing tag.
        let html = cf_html(&format!("<a href=\"{URL}\"><abbr>QA</abbr> board</a>"));
        assert_eq!(display_text(URL, &html).as_deref(), Some("QA board"));
    }

    #[test]
    fn an_href_containing_a_bracket_does_not_end_the_tag_early() {
        let html = cf_html("<a href=\"https://example.com/a?q=1>2\">Report</a>");
        assert_eq!(
            display_text("https://example.com/a?q=1>2", &html).as_deref(),
            Some("Report")
        );
    }

    // --- Cases the narrow rule must decline -------------------------------

    #[test]
    fn plain_text_that_is_not_a_bare_url_is_left_alone() {
        let html = cf_html(&format!("<a href=\"{URL}\">Sprint board</a>"));
        assert_eq!(display_text("see the board", &html), None);
        // A sentence that merely contains a link is still a sentence.
        assert_eq!(display_text(&format!("see {URL}"), &html), None);
        // Other schemes stay as they are.
        assert_eq!(display_text("mailto:ned@example.com", &html), None);
        assert_eq!(display_text("https://", &html), None);
    }

    #[test]
    fn a_selection_spanning_two_links_is_left_alone() {
        let html = cf_html(&format!(
            "<a href=\"{URL}\">First</a> <a href=\"{URL}\">Second</a>"
        ));
        assert_eq!(display_text(URL, &html), None);
    }

    #[test]
    fn a_link_nested_in_other_content_is_left_alone() {
        let html = cf_html(&format!("<p>See <a href=\"{URL}\">the board</a> today</p>"));
        assert_eq!(display_text(URL, &html), None);
        // Even a single stray word outside the link disqualifies it.
        let html = cf_html(&format!("<span><a href=\"{URL}\">Board</a>!</span>"));
        assert_eq!(display_text(URL, &html), None);
    }

    #[test]
    fn trailing_content_after_the_anchor_is_left_alone() {
        let html = cf_html(&format!("<a href=\"{URL}\">Board</a> (updated)"));
        assert_eq!(display_text(URL, &html), None);
    }

    #[test]
    fn prose_without_any_anchor_is_left_alone() {
        let html = cf_html("<p>Just some copied prose.</p>");
        assert_eq!(display_text(URL, &html), None);
    }

    #[test]
    fn an_element_whose_name_merely_starts_with_a_is_not_an_anchor() {
        let html = cf_html("<abbr title=\"x\">API</abbr>");
        assert_eq!(display_text(URL, &html), None);
    }

    #[test]
    fn a_label_identical_to_the_url_is_not_an_improvement() {
        let html = cf_html(&format!("<a href=\"{URL}\">{URL}</a>"));
        assert_eq!(display_text(URL, &html), None);
    }

    #[test]
    fn an_empty_or_whitespace_label_is_declined() {
        assert_eq!(display_text(URL, &cf_html("<a href=\"x\"></a>")), None);
        assert_eq!(
            display_text(URL, &cf_html("<a href=\"x\">  \r\n &nbsp; </a>")),
            None
        );
        // An image-only link has no text to show.
        assert_eq!(
            display_text(URL, &cf_html("<a href=\"x\"><img src=\"i.png\"></a>")),
            None
        );
    }

    #[test]
    fn prose_length_labels_are_declined() {
        let long = "word ".repeat(MAX_DISPLAY_LEN);
        let html = cf_html(&format!("<a href=\"{URL}\">{long}</a>"));
        assert_eq!(display_text(URL, &html), None);
    }

    #[test]
    fn a_payload_without_html_is_declined() {
        assert_eq!(display_text(URL, ""), None);
        assert_eq!(display_text(URL, "not cf_html at all"), None);
    }

    // --- Fragment extraction ----------------------------------------------

    #[test]
    fn a_bare_fragment_without_a_header_is_used_as_is() {
        // The shape `arboard` actually delivers: clipboard-win applies the
        // CF_HTML offsets itself, so no header ever reaches us. Getting this
        // wrong silently disables the whole feature, so pin it.
        let bare = format!("<a href=\"{URL}\">Q3 Release - Blockers - Boards</a>");
        assert_eq!(fragment(&bare), Some(bare.as_str()));
        assert_eq!(
            display_text(URL, &bare).as_deref(),
            Some("Q3 Release - Blockers - Boards")
        );
    }

    #[test]
    fn a_bare_fragment_keeps_its_trailing_marker_trimmed() {
        // Some producers point StartFragment at the marker rather than past it,
        // so a stray marker can survive the slice clipboard-win performs.
        let bare = "<!--StartFragment--><a href=\"x\">Report</a><!--EndFragment-->";
        assert_eq!(fragment(bare), Some("<a href=\"x\">Report</a>"));
        assert_eq!(
            display_text("https://example.com/x", bare).as_deref(),
            Some("Report")
        );
    }

    #[test]
    fn fragment_is_read_from_the_markers() {
        assert_eq!(
            fragment(&cf_html("<a href=\"x\">y</a>")),
            Some("<a href=\"x\">y</a>")
        );
    }

    #[test]
    fn fragment_falls_back_to_the_header_offsets() {
        // No markers: the offsets must locate the fragment instead.
        let head = "Version:0.9\r\nStartFragment:0000000063\r\nEndFragment:0000000079\r\n";
        assert_eq!(head.len(), 63);
        let payload = format!("{head}<a href=x>hi</a> trailing");
        assert_eq!(fragment(&payload), Some("<a href=x>hi</a>"));
    }

    #[test]
    fn fragment_rejects_offsets_that_split_a_character() {
        // A payload that still has a header, whose offsets land in the middle
        // of a multi-byte character.
        let head = "Version:0.9\r\nStartFragment:0000000064\r\nEndFragment:0000000066\r\n";
        assert_eq!(head.len(), 63);
        let payload = format!("{head}—");
        assert_eq!(fragment(&payload), None);
    }

    #[test]
    fn fragment_without_an_end_marker_runs_to_the_tail() {
        let payload = "Version:0.9\r\n<!--StartFragment--><a href=x>hi</a>";
        assert_eq!(fragment(payload), Some("<a href=x>hi</a>"));
    }

    // --- Helper behavior ---------------------------------------------------

    #[test]
    fn strip_tags_keeps_only_text() {
        assert_eq!(strip_tags("<b>a</b>c<i x=\">\">d</i>"), "acd");
        // An unterminated tag is treated as literal text, not swallowed.
        assert_eq!(strip_tags("a<b"), "a<b");
    }

    #[test]
    fn decode_entities_handles_named_and_numeric_forms() {
        assert_eq!(decode_entities("&amp;&lt;&gt;&quot;&apos;"), "&<>\"'");
        assert_eq!(decode_entities("&#65;&#x42;&#8212;"), "AB—");
        // Unknown or unterminated entities survive verbatim.
        assert_eq!(decode_entities("a &notreal; b"), "a &notreal; b");
        assert_eq!(decode_entities("100% & more"), "100% & more");
    }

    #[test]
    fn is_bare_url_gates_the_whole_rule() {
        assert!(is_bare_url(URL));
        assert!(is_bare_url("http://example.com/x"));
        assert!(is_bare_url("  https://example.com/x  ")); // trimmed first
        assert!(!is_bare_url("https://"));
        assert!(!is_bare_url("see https://example.com"));
        assert!(!is_bare_url("mailto:ned@example.com"));
        assert!(!is_bare_url("just text"));
        assert!(!is_bare_url(""));
        assert!(!is_bare_url("https://example.com/<script>"));
    }

    #[test]
    fn collapse_whitespace_joins_runs_including_nbsp() {
        assert_eq!(collapse_whitespace("  a \r\n\t b\u{a0}c  "), "a b c");
    }

    /// Round-trip through the real Windows clipboard with the same `arboard`
    /// calls the monitor makes, so the parser is checked against a CF_HTML
    /// payload Windows actually produced rather than a hand-written one.
    ///
    /// Ignored by default (like the OCR sample test): it needs an interactive
    /// desktop session and it replaces the clipboard contents.
    /// Run with `cargo test --lib -- --ignored real_windows_clipboard`.
    #[test]
    #[ignore]
    fn real_windows_clipboard_roundtrip() {
        // Other live tests take over the same global clipboard.
        let _clipboard = crate::clipboard_test_lock();

        // The clipboard is a shared, contended resource: any app may hold it
        // open for a moment. Retry rather than fail on someone else's timing.
        fn retry<T>(what: &str, mut op: impl FnMut() -> Result<T, arboard::Error>) -> T {
            let mut last = None;
            for _ in 0..40 {
                match op() {
                    Ok(v) => return v,
                    Err(e) => {
                        last = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                }
            }
            panic!("{what} kept failing: {last:?}");
        }

        let mut clipboard = arboard::Clipboard::new().expect("open clipboard");
        let html = format!("<a href=\"{URL}\">Q3 Release - Blockers - Boards</a>");
        retry("placing html on the clipboard", || {
            clipboard.set().html(html.as_str(), Some(URL))
        });

        let plain = retry("reading plain text", || clipboard.get_text());
        let payload = retry("reading html", || clipboard.get().html());
        assert_eq!(plain, URL);
        // `clipboard-win` applies the CF_HTML offsets before handing the
        // payload over, so what arrives is the bare fragment, not a header.
        assert!(
            payload.contains("<a "),
            "expected an anchor in the payload, got {payload:?}"
        );
        assert_eq!(
            display_text(&plain, &payload).as_deref(),
            Some("Q3 Release - Blockers - Boards"),
            "real clipboard payload was {payload:?}"
        );

        // Plain text with no markup must leave the clip alone.
        retry("placing plain text", || clipboard.set_text(URL));
        let bare = clipboard.get().html().unwrap_or_default();
        assert_eq!(display_text(URL, &bare), None);
    }
}
