use std::process::{Command, Stdio};

use crate::{command_hits, Hit, Query, Searcher};

/// Linux search through `plocate` or `locate`.
pub(crate) struct Locate(&'static str);

impl Locate {
    /// `None` when no locate database is readable.
    pub(crate) fn new() -> Option<Self> {
        ["plocate", "locate"].into_iter().find_map(|tool| {
            // "/" matches every indexed path, so success means the tool runs
            // and its database is readable.
            Command::new(tool)
                .args(["-l", "1", "--", "/"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
                .then_some(Self(tool))
        })
    }
}

impl Searcher for Locate {
    fn query(&self, query: &Query) -> anyhow::Result<Vec<Hit>> {
        // locate cannot read Everything's language: walk the folder, or evaluate it over
        // the paths holding its lead word (always `-i`; keel-query decides case).
        if crate::walkindex::needs_query(query) {
            let match_path = query.match_path;
            return crate::walk_query::query_candidates("locate", query, |word| {
                let mut command = Command::new(self.0);
                command.args(candidate_args(word, match_path));
                command
            });
        }
        let mut command = Command::new(self.0);
        if !query.match_case {
            command.arg("-i");
        }
        if query.regex {
            command.arg("--regex");
        }
        // `in:<folder>` or a pane's folder keeps the hits under it (locate has no such
        // filter of its own).
        let (within, text) = crate::scope(query);
        command.arg("--").arg(&text);
        command_hits(command, query, within.as_deref())
    }

    fn available(&self) -> bool {
        true
    }
}

/// locate's arguments for the paths holding `word`: basenames only (`-b`) unless Match
/// Path is on, so folder words such as `src` do not flood the candidates.
fn candidate_args(word: &str, match_path: bool) -> Vec<&str> {
    if match_path {
        vec!["-i", "--", word]
    } else {
        vec!["-i", "-b", "--", word]
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn basename_candidates_unless_match_path() {
        assert!(super::candidate_args("src", false).contains(&"-b"));
        assert!(!super::candidate_args("src", true).contains(&"-b"));
    }
}
