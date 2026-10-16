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
        let grants = self.state.lock().data.grants.clone();
        hits.retain(|hit| {
            let stat = Request::Stat {
                source: hit.source.clone(),
                path: hit.path.clone(),
            };
            permitted(&grants, ctx.peer, &stat)
        });
        let mut truncated = hits.len() > max;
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
            Response::Hits { hits, truncated } => {
                ensure!(
                    hits.len() <= max.clamp(1, SEARCH_LIMIT) as usize,
                    "malformed search answer"
                );
                Ok((hits, truncated))
            }
            Response::Denied(why) => bail!("the device refused: {why}"),
            Response::Error(e) => bail!("the device failed: {e}"),
            _ => bail!("unexpected answer to a search"),
        }
    }
}
