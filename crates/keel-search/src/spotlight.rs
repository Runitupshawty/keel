use std::process::{Command, Stdio};

use crate::{command_hits, Hit, Query, Searcher};

/// macOS search through Spotlight's `mdfind`.
pub(crate) struct Spotlight;

impl Spotlight {
    /// `None` when `mdfind` cannot run.
    pub(crate) fn new() -> Option<Self> {
        Command::new("mdfind")
            .args(["-count", "-onlyin", "/tmp", "keel"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
            .then_some(Self)
    }
}

impl Searcher for Spotlight {
    fn query(&self, query: &Query) -> anyhow::Result<Vec<Hit>> {
        // mdfind cannot read Everything's language: walk the folder, or evaluate it over
        // the files named like its lead word.
        if crate::walkindex::needs_query(query) {
            // Match Path matches words anywhere in the path; `mdfind -name` knows only names.
            if query.match_path && crate::scope(query).0.is_none() {
                anyhow::bail!(
                    "Spotlight needs a folder (in:) for this search when Match Path is on"
                );
            }
            return crate::walk_query::query_candidates("Spotlight", query, |word| {
                let mut command = Command::new("mdfind");
                command.args(["-onlyin", "/", "-name", word]);
                command
            });
        }
        // `in:<folder>` or a pane's folder is Spotlight's own `-onlyin`.
        let (within, text) = crate::scope(query);
        let mut command = Command::new("mdfind");
        command
            .arg("-onlyin")
            .arg(within.unwrap_or_else(|| "/".into()));
        if query.folders_only && text.is_empty() {
            command.arg("kMDItemContentTypeTree == \"public.folder\"");
        } else if query.folders_only {
            command.arg("-name").arg(&text);
        } else {
            command.arg(&text);
        }
        command_hits(command, query, None)
    }

    fn available(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::Spotlight;
    use crate::{Query, Searcher};

    fn q(text: String) -> Query {
        Query {
            text,
            ..Query::default()
        }
    }

    #[test]
    fn spotlight_walks_a_typed_folder_for_everything_queries() {
        let Some(spotlight) = Spotlight::new() else {
            return;
        };
        let root = std::env::temp_dir().join(format!("keel-spot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.pdf"), b"x").unwrap();
        std::fs::write(root.join("b.txt"), b"x").unwrap();
        let hits = (spotlight.query(&q(format!("in:\"{}\" ext:pdf", root.display())))).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(hits.len(), 1);
        assert!(hits[0].path.display().ends_with("a.pdf"));
    }

    #[test]
    fn match_path_without_a_folder_is_refused() {
        let query = Query {
            match_path: true,
            ..q("projects ext:pdf".into())
        };
        let err = Spotlight.query(&query).unwrap_err().to_string();
        assert!(err.contains("Match Path"), "{err}");
    }

    #[test]
    fn spotlight_without_a_word_or_folder_says_why() {
        let err = Spotlight
            .query(&q("ext:pdf".into()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("plain name word"), "{err}");
    }
}
