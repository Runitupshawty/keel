//! Network indexes: a paired device searches this one's files (`Request::Search`).
//!
//! Off by default and per device (`Node::set_search_peers`, set by the host from its
//! config); forgetting a device turns it off. A device answers only devices search is on
//! with (`Response::Denied` otherwise), and only with hits inside what it granted the
//! asking device: the `Handler` filters, and the node drops every hit a `Stat` of it
//! would be refused for.

use crate::{protocol::permitted, wire, *};
use anyhow::{bail, ensure, Result};

/// Room kept in a `Response::Hits` for everything but the hits' strings.
const HIT_OVERHEAD: usize = 128;

fn valid_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_SEARCH_TEXT
}

/// A hit the asker can address back without escaping a source or spoofing its name
/// (a buggy or malicious host could send anything).
fn sane_hit(h: &SearchHit) -> bool {
    !h.path.is_empty()
        && scope::valid_path(&h.path)
        && crate::provider::valid_name(&h.entry.name)
        && h.path.rsplit('/').next() == Some(h.entry.name.as_str())
        && !h.source.is_empty()
        && h.source.len() <= 1024
        && !h.source.contains('/')
        && scope::valid_path(&h.source)
}

impl Node {
    /// The devices this one answers searches from (Settings → Devices). Devices that are
    /// not paired are ignored.
    pub fn set_search_peers(&self, peers: impl IntoIterator<Item = PeerId>) {
        *self.search.lock() = peers.into_iter().collect();
    }

    /// The paired devices this one answers searches from.
    pub fn search_peers(&self) -> Vec<PeerId> {
        let on = self.search.lock().clone();
        let state = self.state.lock();
        state
            .data
            .peers
            .iter()
            .map(|r| r.peer.id)
            .filter(|p| on.contains(p))
            .collect()
    }

    /// Whether this device answers `peer`'s searches (search is on and it is paired).
    pub fn searches_with(&self, peer: &PeerId) -> bool {
        let on = self.search.lock().contains(peer);
        on && self
            .state
            .lock()
            .data
            .peers
            .iter()
            .any(|r| &r.peer.id == peer)
    }

    /// Answers a `Search` from `ctx`'s device.
    pub(crate) async fn serve_search(
        &self,
        ctx: &RequestCtx,
        text: String,
        max: u32,
    ) -> Result<Response> {
        if !self.searches_with(&ctx.peer) {
            return Ok(Response::Denied("search is off".into()));
        }
        if !valid_text(&text) {
            return Ok(Response::Error(format!(
                "search text must be 1 to {MAX_SEARCH_TEXT} bytes"
            )));
        }
        let max = max.clamp(1, SEARCH_LIMIT) as usize;
        let (h, c) = (self.handler.clone(), ctx.clone());
        // One more than asked tells whether there were more.
        let mut hits = tokio::task::spawn_blocking(move || h.search(&c, &text, max + 1)).await??;
        // The handler stopped early even when the grant re-check below drops some hits.
        let more = hits.len() > max;
        let grants = self.state.lock().data.grants.clone();
        hits.retain(|hit| {
            let stat = Request::Stat {
                source: hit.source.clone(),
                path: hit.path.clone(),
            };
            permitted(&grants, ctx.peer, &stat)
        });
        let mut truncated = more || hits.len() > max;
        hits.truncate(max);
        // Long paths could push the answer past the header limit: cut there instead.
        let mut room = wire::MAX_HEADER / 2;
        if let Some(cut) = hits.iter().position(|hit| {
            let cost = hit.source.len() + hit.path.len() + hit.entry.name.len() + HIT_OVERHEAD;
            let over = cost > room;
            room = room.saturating_sub(cost);
            over
        }) {
            hits.truncate(cut);
            truncated = true;
        }
        Ok(Response::Hits { hits, truncated })
    }

    /// Searches `peer`'s files for `text`: at most `max` hits (capped at `SEARCH_LIMIT`)
    /// and whether more matched. Fails when that device has search off for this one
    /// (with its reason), or its Keel cannot search.
    pub async fn search(
        &self,
        peer: &PeerId,
        text: &str,
        max: u32,
    ) -> Result<(Vec<SearchHit>, bool)> {
        ensure!(
            valid_text(text),
            "search text must be 1 to {MAX_SEARCH_TEXT} bytes"
        );
        let req = Request::Search {
            text: text.into(),
            max,
        };
        // A Keel that predates search cannot read the request and resets the stream.
        let response = self
            .request(peer, req)
            .await
            .map_err(|e| e.context("that device's Keel cannot search, or it did not answer"))?;
        match response {
            Response::Hits {
                mut hits,
                truncated,
            } => {
                ensure!(
                    hits.len() <= max.clamp(1, SEARCH_LIMIT) as usize,
                    "malformed search answer"
                );
                let sent = hits.len();
                hits.retain(sane_hit);
                if hits.len() < sent {
                    tracing::warn!(peer = %peer.0, dropped = sent - hits.len(), "dropped bad search hits");
                }
                Ok((hits, truncated))
            }
            Response::Denied(why) => bail!("the device refused: {}", peer_text(&why)),
            Response::Error(e) => bail!("the device failed: {}", peer_text(&e)),
            _ => bail!("unexpected answer to a search"),
        }
    }
}

/// A paired device's refusal or error text, safe for a terminal or a banner: control and
/// bidi characters dropped, whitespace collapsed, at most 200 characters.
fn peer_text(s: &str) -> String {
    const MAX: usize = 200;
    let bidi = |c: char| matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
    let kept: String = s
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|&c| !c.is_control() && !bidi(c))
        .collect();
    let mut out = kept.split_whitespace().collect::<Vec<_>>().join(" ");
    if out.is_empty() {
        return "no reason given".into();
    }
    if let Some((cut, _)) = out.char_indices().nth(MAX) {
        out.truncate(cut);
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(source: &str, path: &str, name: &str) -> SearchHit {
        SearchHit {
            source: source.into(),
            path: path.into(),
            entry: EntryInfo {
                name: name.into(),
                is_dir: false,
                size: 1,
                modified: None,
                content_id: None,
            },
        }
    }

    #[test]
    fn sane_hit_drops_what_a_host_should_never_send() {
        assert!(sane_hit(&hit("docs", "shared/file", "file")));
        assert!(sane_hit(&hit("docs", "file", "file")));
        let long = "s".repeat(1025);
        for bad in [
            hit("docs", "../x", "x"),
            hit("docs", "/etc/passwd", "passwd"),
            hit("docs", "a//b", "b"),
            hit("docs", "", ""),
            hit("docs", "shared/a/b", "a/b"),
            hit("docs", "shared/\u{202e}txt.exe", "\u{202e}txt.exe"),
            hit("docs", "shared/file", "other"),
            hit("", "shared/file", "file"),
            hit(&long, "shared/file", "file"),
            hit("do/cs", "shared/file", "file"),
            hit("..", "shared/file", "file"),
        ] {
            assert!(!sane_hit(&bad), "{bad:?}");
        }
    }

    #[test]
    fn a_peer_reason_is_cleaned_and_capped() {
        let dirty = "no\x1b[2J\x1b]0;pwned\x07 \u{202e}way\n\r\t  back";
        let clean = peer_text(dirty);
        assert!(
            !clean.chars().any(|c| c.is_control() || c == '\u{202e}'),
            "{clean:?}"
        );
        assert_eq!(clean, "no[2J]0;pwned way back");
        let long = peer_text(&"é".repeat(5000));
        assert!(long.chars().count() <= 201 && long.ends_with('…'), "{long}");
        assert_eq!(peer_text(""), "no reason given");
        assert_eq!(peer_text(" \n\u{200e} "), "no reason given");
        assert_eq!(peer_text("search is off"), "search is off");
    }
}
