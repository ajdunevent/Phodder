//! Show-notes text processing.

pub const SEEK_LINK_SCHEME: &str = "phodder-seek:";

/// Wraps timestamps (`M:SS`, `MM:SS`, `H:MM:SS`) found in text content in
/// `<a href="phodder-seek:MILLISECONDS">` links. Tag contents and existing
/// links are left alone.
pub fn linkify_timestamps(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len() + 64);
    let mut i = 0;
    let mut link_depth = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let end = html[i..].find('>').map_or(bytes.len(), |e| i + e + 1);
            let tag = html[i..end].to_ascii_lowercase();
            if tag.starts_with("<a ") || tag == "<a>" {
                link_depth += 1;
            } else if tag.starts_with("</a") {
                link_depth = link_depth.saturating_sub(1);
            }
            out.push_str(&html[i..end]);
            i = end;
            continue;
        }
        if link_depth == 0 && bytes[i].is_ascii_digit() && (i == 0 || !is_time_char(bytes[i - 1])) {
            if let Some((len, ms)) = parse_timestamp(&bytes[i..]) {
                let text = &html[i..i + len];
                out.push_str(&format!("<a href=\"{SEEK_LINK_SCHEME}{ms}\">{text}</a>"));
                i += len;
                continue;
            }
        }
        let ch = html[i..].chars().next().expect("index is on a char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Parses a seek link produced by [`linkify_timestamps`].
pub fn parse_seek_link(uri: &str) -> Option<u64> {
    uri.strip_prefix(SEEK_LINK_SCHEME)?.parse().ok()
}

fn is_time_char(b: u8) -> bool {
    b.is_ascii_digit() || b == b':'
}

/// Returns the matched length and position in milliseconds.
fn parse_timestamp(s: &[u8]) -> Option<(usize, u64)> {
    let mut groups: Vec<(u64, usize)> = Vec::with_capacity(3);
    let mut i = 0;
    loop {
        let start = i;
        while i < s.len() && s[i].is_ascii_digit() {
            i += 1;
        }
        let digits = i - start;
        if digits == 0 || digits > 2 {
            return None;
        }
        let value: u64 = std::str::from_utf8(&s[start..i]).ok()?.parse().ok()?;
        groups.push((value, digits));
        if groups.len() < 3 && i + 1 < s.len() && s[i] == b':' && s[i + 1].is_ascii_digit() {
            i += 1;
            continue;
        }
        break;
    }
    if i < s.len() && is_time_char(s[i]) {
        return None;
    }
    let (h, m, sec) = match groups.as_slice() {
        [(m, _), (sec, 2)] => (0, *m, *sec),
        [(h, _), (m, 2), (sec, 2)] => (*h, *m, *sec),
        _ => return None,
    };
    if sec >= 60 || (groups.len() == 3 && m >= 60) {
        return None;
    }
    Some((i, ((h * 60 + m) * 60 + sec) * 1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_timestamps_in_text() {
        assert_eq!(
            linkify_timestamps("<p>Intro 0:00, news at 12:34 and 1:02:03.</p>"),
            "<p>Intro <a href=\"phodder-seek:0\">0:00</a>, news at <a href=\"phodder-seek:754000\">12:34</a> \
             and <a href=\"phodder-seek:3723000\">1:02:03</a>.</p>"
        );
    }

    #[test]
    fn leaves_tags_links_and_non_times_alone() {
        let html = r#"<a href="https://x.com/12:34">at 5:00</a> <span data-t="1:00">ratio 3:2, 10:60, 123:45, 2026:01:01</span>"#;
        assert_eq!(linkify_timestamps(html), html);
    }

    #[test]
    fn handles_multibyte_text() {
        assert_eq!(linkify_timestamps("Café — 2:30"), "Café — <a href=\"phodder-seek:150000\">2:30</a>");
    }

    #[test]
    fn parses_seek_links() {
        assert_eq!(parse_seek_link("phodder-seek:754000"), Some(754_000));
        assert_eq!(parse_seek_link("https://example.com"), None);
    }
}

/// Converts show notes HTML to Pango markup for a label. The HTML is parsed
/// as a browser would, so an unclosed list or a heading inside one doesn't
/// lose what follows (html2pango dropped everything after an unclosed
/// `<ul>`). Paragraphs and headings are separated by a blank line; list items
/// get bullets or numbers, indented per level, with a `<p>` inside an item
/// staying on the bullet's line.
pub fn to_pango(html: &str) -> String {
    use html5ever::tendril::TendrilSink;
    let dom = html5ever::parse_document(markup5ever_rcdom::RcDom::default(), Default::default()).one(html);
    let mut writer = PangoWriter::default();
    writer.walk(&dom.document);
    writer.out.trim_end().to_string()
}

#[derive(Default)]
struct PangoWriter {
    out: String,
    /// Line breaks owed before the next text: 1 ends the line, 2 also leaves
    /// a blank line.
    pending_breaks: u8,
    /// Written at the start of each new line: list indentation.
    indent: String,
    /// A list item's bullet, written before its first text.
    pending_bullet: Option<String>,
    /// (ordered, next number) for each open list.
    lists: Vec<(bool, u32)>,
    in_pre: bool,
    /// (open tag, close tag, written yet) for each enclosing inline element.
    inline_tags: Vec<(String, String, bool)>,
}

impl PangoWriter {
    fn walk(&mut self, node: &markup5ever_rcdom::Handle) {
        use markup5ever_rcdom::NodeData;
        match &node.data {
            NodeData::Document => self.children(node),
            NodeData::Text { contents } => self.text(&contents.borrow()),
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.as_ref().to_ascii_lowercase();
                self.element(&tag, &attrs.borrow(), node);
            }
            _ => {}
        }
    }

    fn children(&mut self, node: &markup5ever_rcdom::Handle) {
        for child in node.children.borrow().iter() {
            self.walk(child);
        }
    }

    fn element(&mut self, tag: &str, attrs: &[html5ever::Attribute], node: &markup5ever_rcdom::Handle) {
        let attr = |name: &str| attrs.iter().find(|a| a.name.local.as_ref() == name).map(|a| a.value.to_string());
        match tag {
            "script" | "style" | "head" | "title" | "img" | "iframe" | "noscript" | "svg" => {}
            "br" => {
                self.pending_bullet_out();
                self.out.push('\n');
                self.out.push_str(&self.indent);
            }
            "hr" => self.block(2),
            "p" | "div" | "section" | "article" | "header" | "footer" | "table" | "tr" | "dl" | "dt" | "dd" | "figure" => {
                self.block(if self.lists.is_empty() { 2 } else { 1 });
                self.children(node);
                self.block(if self.lists.is_empty() { 2 } else { 1 });
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block(2);
                self.inline("<b>", "</b>", node);
                self.block(if self.lists.is_empty() { 2 } else { 1 });
            }
            "blockquote" => {
                self.block(2);
                let nested = format!("{}    ", self.indent);
                let outer = std::mem::replace(&mut self.indent, nested);
                self.children(node);
                self.indent = outer;
                self.block(2);
            }
            "pre" => {
                self.block(2);
                self.in_pre = true;
                self.inline("<tt>", "</tt>", node);
                self.in_pre = false;
                self.block(2);
            }
            "ul" | "ol" | "menu" => {
                self.block(if self.lists.is_empty() { 2 } else { 1 });
                self.lists.push((tag == "ol", 1));
                self.children(node);
                self.lists.pop();
                self.block(if self.lists.is_empty() { 2 } else { 1 });
            }
            "li" => {
                self.block(1);
                let marker = match self.lists.last_mut() {
                    Some((true, number)) => {
                        let marker = format!("{number}. ");
                        *number += 1;
                        marker
                    }
                    _ => "• ".to_string(),
                };
                // A nested list starts at its parent item's text.
                let outer = self.indent.clone();
                self.pending_bullet = Some(format!("{outer}{marker}"));
                self.indent = format!("{outer}   ");
                self.children(node);
                self.pending_bullet = None;
                self.indent = outer;
                self.block(1);
            }
            "a" => match attr("href").filter(|href| !href.trim_start().to_ascii_lowercase().starts_with("javascript:")) {
                Some(href) => self.inline(&format!("<a href=\"{}\">", escape(&href)), "</a>", node),
                None => self.children(node),
            },
            "b" | "strong" => self.inline("<b>", "</b>", node),
            "i" | "em" | "cite" => self.inline("<i>", "</i>", node),
            "u" | "ins" => self.inline("<u>", "</u>", node),
            "s" | "strike" | "del" => self.inline("<s>", "</s>", node),
            "code" | "tt" | "kbd" | "samp" => self.inline("<tt>", "</tt>", node),
            "sup" => self.inline("<sup>", "</sup>", node),
            "sub" => self.inline("<sub>", "</sub>", node),
            "small" => self.inline("<small>", "</small>", node),
            "big" => self.inline("<big>", "</big>", node),
            _ => self.children(node),
        }
    }

    /// Wraps the node's content in a Pango tag, opened only once text is
    /// written: Pango rejects some empty tags, and they show nothing anyway.
    fn inline(&mut self, open: &str, close: &str, node: &markup5ever_rcdom::Handle) {
        self.inline_tags.push((open.to_string(), close.to_string(), false));
        self.children(node);
        if let Some((_, close, true)) = self.inline_tags.pop() {
            self.out.push_str(&close);
        }
    }

    fn open_inline_tags(&mut self) {
        for (open, _, opened) in self.inline_tags.iter_mut() {
            if !*opened {
                self.out.push_str(open);
                *opened = true;
            }
        }
    }

    fn block(&mut self, breaks: u8) {
        // A list item whose content hasn't started keeps its bullet on the
        // same line as that content.
        if self.pending_bullet.is_some() || self.out.is_empty() {
            return;
        }
        self.pending_breaks = self.pending_breaks.max(breaks);
    }

    fn at_line_start(&self) -> bool {
        self.out.is_empty() || self.out.ends_with('\n') || (!self.indent.is_empty() && self.out.ends_with(&self.indent))
    }

    fn flush_breaks(&mut self) {
        if self.pending_breaks > 0 && !self.out.is_empty() {
            for _ in 0..self.pending_breaks {
                self.out.push('\n');
            }
            if self.pending_bullet.is_none() {
                self.out.push_str(&self.indent);
            }
        }
        self.pending_breaks = 0;
        self.pending_bullet_out();
    }

    fn pending_bullet_out(&mut self) {
        if let Some(bullet) = self.pending_bullet.take() {
            if !self.out.is_empty() && !self.out.ends_with('\n') {
                self.out.push('\n');
            }
            self.out.push_str(&bullet);
        }
    }

    fn text(&mut self, text: &str) {
        let text = if self.in_pre {
            text.to_string()
        } else {
            let mut collapsed = String::with_capacity(text.len());
            let mut last_space = false;
            for c in text.chars() {
                if c.is_whitespace() {
                    if !last_space {
                        collapsed.push(' ');
                    }
                    last_space = true;
                } else {
                    collapsed.push(c);
                    last_space = false;
                }
            }
            collapsed
        };
        if text.trim().is_empty() && !self.in_pre {
            // Whitespace between words stays; whitespace between blocks goes.
            if !text.is_empty() && self.pending_breaks == 0 && self.pending_bullet.is_none() && !self.at_line_start() && !self.out.ends_with(' ') {
                self.out.push(' ');
            }
            return;
        }
        self.flush_breaks();
        let text = if self.at_line_start() || self.out.ends_with(' ') { text.trim_start() } else { &text };
        self.open_inline_tags();
        self.out.push_str(&escape(text));
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

#[cfg(test)]
mod pango_tests {
    use super::to_pango;

    #[test]
    fn everything_after_an_unclosed_list_is_kept() {
        let html = "<h4>Contact Us</h4><ul><li>We are on <a href=\"https://t.example\">Telegram</a></li>\
                    <li>You can email us</li><h4>Support Us</h4><p>Send us some love</p><h4>Attribution</h4><p>Music by someone.</p>";
        let markup = to_pango(html);
        assert!(markup.contains("Support Us") && markup.ends_with("Music by someone."), "{markup}");
    }

    #[test]
    fn list_items_keep_their_text_on_the_bullet_line() {
        let html = "<ul><li>\n<p><a href=\"https://f.example\">Fluxer</a></p>\n<ul><li><p>Go <a href=\"https://h.example\">here</a> to chat</p></li></ul></li>\
                    <li><p>Mumble</p></li></ul><p>After</p>";
        assert_eq!(
            to_pango(html),
            "• <a href=\"https://f.example\">Fluxer</a>\n   • Go <a href=\"https://h.example\">here</a> to chat\n• Mumble\n\nAfter"
        );
    }

    #[test]
    fn paragraphs_headings_and_ordered_lists() {
        let html = "<p>One <b>bold</b>   and <i>slanted</i>.</p><h3>Heading</h3><ol><li>First</li><li>Second<br>line</li></ol>";
        assert_eq!(to_pango(html), "One <b>bold</b> and <i>slanted</i>.\n\n<b>Heading</b>\n\n1. First\n2. Second\n   line");
    }

    #[test]
    fn text_is_escaped_and_scripts_dropped() {
        assert_eq!(to_pango("Fish &amp; chips <script>alert(1)</script>&lt;3"), "Fish &amp; chips &lt;3");
        assert_eq!(to_pango("<a href=\"javascript:x()\">link</a>"), "link");
        assert_eq!(to_pango("<b></b>plain"), "plain");
    }

    #[test]
    fn plain_text_notes_stay_as_they_are() {
        assert_eq!(to_pango("Just some words."), "Just some words.");
    }
}
