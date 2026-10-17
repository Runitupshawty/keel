//! Obsidian vaults (Backlog 10, first slice): the tags written in a note, `#tag` in the body
//! and `tags:` in its YAML frontmatter, so `keel tag import-obsidian` can apply them as
//! library tags. Only the tags key of the frontmatter is read (no YAML parser).

use std::collections::HashSet;
use std::path::Path;

/// Longer tags are ignored.
const MAX_TAG_BYTES: usize = 200;
/// Tags read from one note at most.
const MAX_TAGS: usize = 1000;

/// A Markdown note (`.md`, any case).
pub fn is_note(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("md"))
}

/// The tags of one note, without the leading `#`, deduplicated ignoring case (the first
/// spelling wins) in the order they first appear: frontmatter `tags:` / `tag:` first, then
/// `#tag` in the body outside code, headings and URL fragments.
pub fn note_tags(text: &str) -> Vec<String> {
    let mut tags = Tags::default();
    let body = match frontmatter(text) {
        Some((front, body)) => {
            front_tags(front, &mut tags);
            body
        }
        None => text,
    };
    body_tags(body, &mut tags);
    tags.list
}

#[derive(Default)]
struct Tags {
    list: Vec<String>,
    seen: HashSet<String>,
}

impl Tags {
    fn full(&self) -> bool {
        self.list.len() >= MAX_TAGS
    }

    /// Adds `raw` (quotes and one leading `#` removed, trailing `/` trimmed) when it is a tag.
    fn add(&mut self, raw: &str) {
        let t = raw.trim().trim_matches(|c| c == '"' || c == '\'').trim();
        let t = t.strip_prefix('#').unwrap_or(t).trim_end_matches('/');
        let valid = !t.is_empty()
            && t.len() <= MAX_TAG_BYTES
            && t.chars().all(tag_char)
            && t.chars().any(|c| !c.is_ascii_digit());
        if valid && !self.full() && self.seen.insert(t.to_lowercase()) {
            self.list.push(t.to_owned());
        }
    }
}

fn tag_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '/')
}

/// `(frontmatter, body)` when the note starts with a `---` line closed by another.
fn frontmatter(text: &str) -> Option<(&str, &str)> {
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        if line.trim_end() == "---" {
            return Some((&rest[..at], &rest[at + line.len()..]));
        }
        at += line.len();
    }
    None
}

fn front_tags(front: &str, tags: &mut Tags) {
    let mut lines = front.lines().peekable();
    while let Some(line) = lines.next() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim_end();
        if line.starts_with(char::is_whitespace)
            || !(key.eq_ignore_ascii_case("tags") || key.eq_ignore_ascii_case("tag"))
        {
            continue;
        }
        let value = strip_comment(value).trim();
        if let Some(inner) = value.strip_prefix('[') {
            inner
                .trim_end_matches(']')
                .split(',')
                .for_each(|v| tags.add(v));
        } else if !value.is_empty() {
            value
                .split(|c: char| c == ',' || c.is_whitespace())
                .for_each(|v| tags.add(v));
        } else {
            // A block list: `- a` lines (indented or not) until the next key.
            while let Some(item) = lines.peek().map(|l| l.trim_start()) {
                if let Some(v) = item.strip_prefix('-') {
                    tags.add(strip_comment(v));
                } else if !item.is_empty() {
                    break;
                }
                lines.next();
            }
        }
    }
}

/// `value` without a YAML comment: a `#` at the start or after whitespace, outside quotes.
fn strip_comment(value: &str) -> &str {
    let mut quote = None;
    let mut prev = ' ';
    for (i, c) in value.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if matches!(c, '"' | '\'')
                && (prev.is_whitespace() || matches!(prev, '[' | ',')) =>
            {
                quote = Some(c)
            }
            None if c == '#' && prev.is_whitespace() => return &value[..i],
            None => {}
        }
        prev = c;
    }
    value
}

fn body_tags(body: &str, tags: &mut Tags) {
    let mut fence: Option<char> = None;
    for line in body.lines() {
        if tags.full() {
            return;
        }
        let start = line.trim_start();
        if start.starts_with("```") || start.starts_with("~~~") {
            let c = start.chars().next().unwrap_or('`');
            match fence {
                None => fence = Some(c),
                Some(f) if f == c => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_none() {
            line_tags(line, tags);
        }
    }
}

fn line_tags(line: &str, tags: &mut Tags) {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '`' => {
                // A code span ends at the next run of as many backticks; an unclosed run is text.
                let run = chars[i..].iter().take_while(|&&c| c == '`').count();
                let mut j = i + run;
                let mut end = None;
                while j < chars.len() {
                    let n = chars[j..].iter().take_while(|&&c| c == '`').count();
                    if n == run {
                        end = Some(j + n);
                        break;
                    }
                    j += n.max(1);
                }
                i = end.unwrap_or(i + run);
            }
            '[' if chars.get(i + 1) == Some(&'[') => {
                // A wiki link (`[[Note#Heading]]`, `[[Note|#x]]`) to `]]`; unclosed is text.
                i = close(&chars, i + 2, &[']', ']']).unwrap_or(i + 2);
            }
            ']' if chars.get(i + 1) == Some(&'(') => {
                // A Markdown link target (`[t](page.md#a)`) to `)`; unclosed is text.
                i = close(&chars, i + 2, &[')']).unwrap_or(i + 2);
            }
            '#' => {
                // `page#anchor`, `##` and `&#38;` are not tags; `(#tag)` and `, #tag` are.
                let after_word = i > 0 && {
                    let p = chars[i - 1];
                    !(p.is_whitespace() || p.is_ascii_punctuation())
                        || matches!(p, '#' | '&')
                        || tag_char(p)
                };
                let len = chars[i + 1..].iter().take_while(|&&c| tag_char(c)).count();
                if !after_word && len > 0 {
                    tags.add(&chars[i + 1..i + 1 + len].iter().collect::<String>());
                }
                i += 1 + len;
            }
            _ => i += 1,
        }
    }
}

/// The index just past the first `end` at or after `from`.
fn close(chars: &[char], from: usize, end: &[char]) -> Option<usize> {
    chars
        .get(from..)?
        .windows(end.len())
        .position(|w| w == end)
        .map(|p| from + p + end.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_tags_in_every_form() {
        let inline = "---\ntitle: x\ntags: [alpha, \"#beta\", 'gamma']\n---\nbody";
        assert_eq!(note_tags(inline), ["alpha", "beta", "gamma"]);
        let scalar = "---\ntag: one, two three\n---\n";
        assert_eq!(note_tags(scalar), ["one", "two", "three"]);
        let block = "---\ntags:\n  - a\n- \"#b\"\n\n  - c/d\naliases:\n  - notatag\n---\n#e";
        assert_eq!(note_tags(block), ["a", "b", "c/d", "e"]);
        // Other keys and indented `tags:` (inside another key) are not read.
        let other = "---\nkeywords: [x]\nmeta:\n  tags: [y]\n---\n";
        assert!(note_tags(other).is_empty());
        // Not at the very start, or never closed: not frontmatter.
        assert!(note_tags("\n---\ntags: [x]\n---\n").is_empty());
        assert!(note_tags("---\ntags: [x]\n").is_empty());
    }

    #[test]
    fn inline_tags_skip_code_headings_and_anchors() {
        let note = "# Title\n## Sub #real\nsee page#anchor and http://x.com/#frag\n\
                    `#code` and ``a ` #code2`` but (#paren), #comma,\n\
                    ```\n#fenced\n```\n~~~rust\n#tilde ``` #still\n~~~\n#after &#38; ##double";
        assert_eq!(note_tags(note), ["real", "paren", "comma", "after"]);
        // An unclosed backtick is text.
        assert_eq!(note_tags("a ` #tick"), ["tick"]);
    }

    #[test]
    fn wiki_and_markdown_links_are_not_tags() {
        let note = "[[#Heading]] [[Note#Heading]] [[Note|#x]] [[Note#^block]] #real\n\
                    [text](#section) [t](page.md#a) [label] #tag (#paren)";
        assert_eq!(note_tags(note), ["real", "tag", "paren"]);
        // Unclosed links are text.
        assert_eq!(note_tags("[[ #open"), ["open"]);
        assert_eq!(note_tags("[t]( #open2"), ["open2"]);
    }

    #[test]
    fn frontmatter_comments_are_not_tags() {
        assert_eq!(note_tags("---\ntags: work # old\n---\n"), ["work"]);
        assert_eq!(note_tags("---\ntags: [a, b] # x\n---\n"), ["a", "b"]);
        assert_eq!(note_tags("---\ntags: \"#quoted\"\n---\n"), ["quoted"]);
        assert_eq!(note_tags("---\ntags: [a, '#b']\n---\n"), ["a", "b"]);
        assert_eq!(
            note_tags("---\ntags:\n  - a # note\n  - c\n---\n"),
            ["a", "c"]
        );
        assert!(note_tags("---\ntags: # none\n---\n").is_empty());
    }

    #[test]
    fn numeric_only_is_not_a_tag() {
        assert_eq!(note_tags("#123 #2026-10 #1a #_1"), ["2026-10", "1a", "_1"]);
        assert!(note_tags("---\ntags: [42]\n---\n#7").is_empty());
    }

    #[test]
    fn nested_tags_keep_their_slashes() {
        assert_eq!(
            note_tags("#project/alpha/beta and #area/ end"),
            ["project/alpha/beta", "area"]
        );
    }

    #[test]
    fn tags_dedupe_ignoring_case() {
        assert_eq!(
            note_tags("---\ntags: [Work]\n---\n#work #WORK #Café #café #b"),
            ["Work", "Café", "b"]
        );
        let long = format!("#{} #ok", "x".repeat(201));
        assert_eq!(note_tags(&long), ["ok"]);
        let many: String = (0..1500).map(|i| format!("#t{i} ")).collect();
        assert_eq!(note_tags(&many).len(), MAX_TAGS);
        assert!(is_note(Path::new("a/b.MD")) && !is_note(Path::new("a/b.txt")));
    }
}
