//! Network indexes between two in-process nodes (offline, loopback).
use super::tests::{allow, open, pair};
use super::*;
use std::sync::Arc;

async fn two() -> ([tempfile::TempDir; 2], Arc<Node>, Arc<Node>, PeerId, PeerId) {
    let dirs = [(); 2].map(|_| tempfile::tempdir().unwrap());
    let a = open(&dirs[0], Arc::default()).await;
    let b = open(&dirs[1], Arc::default()).await;
    let (aid, bid) = pair(&a, &b).await;
    allow(&a, bid, Access::Read);
    (dirs, a, b, aid, bid)
}

fn search(text: &str) -> Request {
    Request::Search {
        text: text.into(),
        max: 10,
    }
}

#[tokio::test]
async fn search_is_denied_until_the_host_turns_it_on() {
    let (_dirs, a, b, aid, bid) = two().await;
    assert!(!a.searches_with(&bid));
    assert_eq!(
        b.request(&aid, search("file")).await.unwrap(),
        Response::Denied("search is off".into())
    );
    let e = b.search(&aid, "file", 10).await.unwrap_err();
    assert!(format!("{e:#}").contains("search is off"), "{e:#}");
    a.set_search_peers([bid]);
    assert!(a.searches_with(&bid));
    let (hits, truncated) = b.search(&aid, "file", 10).await.unwrap();
    assert_eq!((hits.len(), truncated), (1, false));
    a.set_search_peers([]);
    assert!(b.search(&aid, "file", 10).await.is_err());
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn search_returns_hits_only_inside_granted_sources() {
    let (_dirs, a, b, aid, bid) = two().await;
    a.set_search_peers([bid]);
    let (hits, truncated) = b.search(&aid, "file", 10).await.unwrap();
    assert!(!truncated);
    assert_eq!(
        hits.iter()
            .map(|h| (h.source.as_str(), h.path.as_str()))
            .collect::<Vec<_>>(),
        [("docs", "shared/file")]
    );
    assert_eq!(hits[0].entry.name, "file");
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn search_caps_max_and_reports_truncated() {
    let (_dirs, a, b, aid, bid) = two().await;
    a.set_search_peers([bid]);
    let (hits, truncated) = b.search(&aid, "many", 3).await.unwrap();
    assert_eq!((hits.len(), truncated), (3, true));
    let (hits, truncated) = b.search(&aid, "many", u32::MAX).await.unwrap();
    assert_eq!((hits.len(), truncated), (SEARCH_LIMIT as usize, true));
    let (hits, _) = b.search(&aid, "many", 0).await.unwrap();
    assert_eq!(hits.len(), 1);
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn search_refuses_overlong_text() {
    let (_dirs, a, b, aid, bid) = two().await;
    a.set_search_peers([bid]);
    let long = "x".repeat(MAX_SEARCH_TEXT + 1);
    // The asker checks first; a host refuses what gets past.
    assert!(b.search(&aid, &long, 10).await.is_err());
    assert!(b.search(&aid, "", 10).await.is_err());
    for text in [long.as_str(), ""] {
        assert!(
            matches!(b.request(&aid, search(text)).await.unwrap(), Response::Error(e) if e.contains("1024"))
        );
    }
    let longest = "x".repeat(MAX_SEARCH_TEXT);
    assert!(b.search(&aid, &longest, 10).await.is_ok());
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn forgetting_a_device_turns_its_search_off() {
    let (_dirs, a, b, aid, bid) = two().await;
    a.set_search_peers([bid]);
    assert!(b.search(&aid, "file", 10).await.is_ok());
    a.forget_peer(&bid).unwrap();
    assert!(!a.searches_with(&bid));
    // Paired again, search stays off until the host turns it on again.
    pair(&a, &b).await;
    allow(&a, bid, Access::Read);
    assert!(!a.searches_with(&bid));
    let e = b.search(&aid, "file", 10).await.unwrap_err();
    assert!(format!("{e:#}").contains("search is off"), "{e:#}");
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn search_drops_hits_a_host_should_never_send() {
    let (_dirs, a, b, aid, bid) = two().await;
    a.set_search_peers([bid]);
    let (hits, _) = b.search(&aid, "evil", 10).await.unwrap();
    assert_eq!(
        hits.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(),
        ["shared/evil"]
    );
    a.close().await;
    b.close().await;
}

#[tokio::test]
async fn search_reports_truncated_when_the_grant_check_drops_hits() {
    let (_dirs, a, b, aid, bid) = two().await;
    a.set_search_peers([bid]);
    let (hits, truncated) = b.search(&aid, "edge", 10).await.unwrap();
    assert_eq!((hits.len(), truncated), (10, true));
    a.close().await;
    b.close().await;
}
