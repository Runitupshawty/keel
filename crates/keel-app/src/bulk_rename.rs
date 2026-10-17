//! Bulk rename (Ctrl+F2): a pattern with placeholders, find/replace and a case transform
//! produce new names; the preview flags conflicts; applying renames through the provider in
//! an order that never collides with itself, and returns the steps so they can be undone.

use keel_vfs::VPath;
use regex::RegexBuilder;
use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use crate::i18n::tr;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Case {
    Keep,
    Lower,
    Upper,
    Title,
}

pub struct Item {
    pub path: VPath,
    pub name: String,
    pub is_dir: bool,
    pub modified: Option<SystemTime>,
}

pub struct BulkRename {
    pub items: Vec<Item>,
    /// `(parent, name)` of siblings that are not being renamed (folded when `fold`).
    pub others: HashSet<(VPath, String)>,
    pub pattern: String,
    pub start: String,
    pub step: String,
    pub find: String,
    pub replace: String,
    pub regex: bool,
    pub ignore_case: bool,
    pub case: Case,
    pub windows: bool,
    /// Compare names case-insensitively (Windows, macOS).
    pub fold: bool,
    pub focus: bool,
}

pub struct Row {
    pub old: String,
    pub new: String,
    pub problem: Option<String>,
}

impl BulkRename {
    pub fn new(items: Vec<Item>, others: impl IntoIterator<Item = (VPath, String)>) -> Self {
        let fold = cfg!(any(windows, target_os = "macos"));
        let others = others
            .into_iter()
            .map(|(d, n)| (d, fold_name(&n, fold)))
            .collect();
        Self {
            items,
            others,
            pattern: "{name}.{ext}".into(),
            start: "1".into(),
            step: "1".into(),
            find: String::new(),
            replace: String::new(),
            regex: false,
            ignore_case: false,
            case: Case::Keep,
            windows: cfg!(windows),
            fold,
            focus: true,
        }
    }

    /// A problem with the settings themselves (not with one name).
    #[cfg(test)]
    pub fn error(&self) -> Option<String> {
        self.check().err()
    }

    /// The settings problem, else the find matcher (compiled once; None without a find).
    fn check(&self) -> Result<Option<regex::Regex>, String> {
        if self.start.trim().parse::<i64>().is_err() {
            return Err(tr("bulk_rename.start_not_number").to_owned());
        }
        if self.step.trim().parse::<i64>().is_err() {
            return Err(tr("bulk_rename.step_not_number").to_owned());
        }
        if self.find.is_empty() {
            return Ok(None);
        }
        match self.matcher() {
            Err(e) if self.regex => {
                Err(tr("bulk_rename.bad_regex").replace("{error}", &e.to_string()))
            }
            m => Ok(m.ok()),
        }
    }

    fn matcher(&self) -> Result<regex::Regex, regex::Error> {
        let src = if self.regex {
            self.find.clone()
        } else {
            regex::escape(&self.find)
        };
        RegexBuilder::new(&src)
            .case_insensitive(self.ignore_case)
            .build()
    }

    /// The new name of item `i`, before any conflict check.
    fn new_name(&self, i: usize, matcher: Option<&regex::Regex>) -> String {
        let start = self.start.trim().parse::<i64>().unwrap_or(1);
        let step = self.step.trim().parse::<i64>().unwrap_or(1);
        let n = start.saturating_add(step.saturating_mul(i as i64));
        let mut name = expand(&self.pattern, &self.items[i], n);
        if let Some(re) = matcher {
            name = if self.regex {
                re.replace_all(&name, self.replace.as_str()).into_owned()
            } else {
                re.replace_all(&name, regex::NoExpand(&self.replace))
                    .into_owned()
            };
        }
        apply_case(&name, self.case)
    }

    #[cfg(test)]
    pub fn rows(&self) -> Vec<Row> {
        let matcher = if self.find.is_empty() {
            None
        } else {
            self.matcher().ok()
        };
        self.rows_with(matcher.as_ref())
    }

    /// shortcut: names are compared with a plain case fold, so an NFC / NFD sibling clash
    /// (café typed two ways on macOS) is not shown here; execute routes it through a temp
    /// name and the rename itself reports it. Use real normalisation if a crate is allowed.
    fn rows_with(&self, matcher: Option<&regex::Regex>) -> Vec<Row> {
        let news: Vec<String> = (0..self.items.len())
            .map(|i| self.new_name(i, matcher))
            .collect();
        let key = |i: usize| (self.items[i].path.parent(), fold_name(&news[i], self.fold));
        let mut seen: HashMap<(Option<VPath>, String), usize> = HashMap::new();
        for i in 0..news.len() {
            *seen.entry(key(i)).or_default() += 1;
        }
        (0..news.len())
            .map(|i| {
                let exists = self.items[i]
                    .path
                    .parent()
                    .is_some_and(|d| self.others.contains(&(d, fold_name(&news[i], self.fold))));
                let problem = if news[i].trim().is_empty() {
                    Some(tr("bulk_rename.empty_name").to_owned())
                } else if let Some(why) = crate::dialogs::invalid_name_for(&news[i], self.windows) {
                    Some(why)
                } else if too_long(&news[i], self.windows) {
                    Some(tr("bulk_rename.too_long").to_owned())
                } else if seen[&key(i)] > 1 {
                    Some(tr("bulk_rename.same_name").to_owned())
                } else if exists {
                    Some(tr("bulk_rename.exists").to_owned())
                } else {
                    None
                };
                Row {
                    old: self.items[i].name.clone(),
                    new: news[i].clone(),
                    problem,
                }
            })
            .collect()
    }

    /// `(item, new name)` for the items that change, or None while anything is wrong.
    #[cfg(test)]
    pub fn renames(&self) -> Option<Vec<(VPath, String)>> {
        let matcher = self.check().ok()?;
        self.renames_from(&self.rows_with(matcher.as_ref()))
    }

    fn renames_from(&self, rows: &[Row]) -> Option<Vec<(VPath, String)>> {
        if rows.iter().any(|r| r.problem.is_some()) {
            return None;
        }
        let out: Vec<_> = rows
            .iter()
            .zip(&self.items)
            .filter(|(r, _)| r.old != r.new)
            .map(|(r, it)| (it.path.clone(), r.new.clone()))
            .collect();
        (!out.is_empty()).then_some(out)
    }
}

/// Longer than a file name may be: 255 bytes, or 255 UTF-16 units on Windows.
fn too_long(name: &str, windows: bool) -> bool {
    if windows {
        name.encode_utf16().count() > 255
    } else {
        name.len() > 255
    }
}

fn fold_name(name: &str, fold: bool) -> String {
    if fold {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

/// Stem and extension (without the dot) of a file name; folders and dotfiles have none.
fn split_ext(name: &str, is_dir: bool) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && !is_dir && i + 1 < name.len() => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

/// Expands `{name} {ext} {n} {n:3} {date} {parent}`; anything else stays as typed. A dot
/// right before `{ext}` goes with it when the item has no extension.
pub fn expand(pattern: &str, item: &Item, n: i64) -> String {
    let (stem, ext) = split_ext(&item.name, item.is_dir);
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let key = &after[..close];
        let value = match key {
            "name" => Some(stem.to_owned()),
            "ext" => {
                if ext.is_empty() && out.ends_with('.') {
                    out.pop();
                }
                Some(ext.to_owned())
            }
            "n" => Some(n.to_string()),
            "date" => Some(
                item.modified
                    .map(|t| {
                        chrono::DateTime::<chrono::Local>::from(t)
                            .format("%Y-%m-%d")
                            .to_string()
                    })
                    .unwrap_or_default(),
            ),
            "parent" => Some(
                item.path
                    .parent()
                    .map(|p| p.name().to_owned())
                    .unwrap_or_default(),
            ),
            _ => key
                .strip_prefix("n:")
                .and_then(|w| w.parse::<usize>().ok())
                .map(|w| {
                    let w = w.min(18);
                    if n < 0 {
                        format!("-{:0w$}", n.unsigned_abs(), w = w.saturating_sub(1))
                    } else {
                        format!("{n:0w$}")
                    }
                }),
        };
        match value {
            Some(v) => out.push_str(&v),
            None => {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Case transform of the part before the last dot (the extension is left alone).
pub fn apply_case(name: &str, case: Case) -> String {
    if case == Case::Keep {
        return name.to_owned();
    }
    let (stem, ext) = split_ext(name, false);
    let stem = match case {
        Case::Lower => stem.to_lowercase(),
        Case::Upper => stem.to_uppercase(),
        _ => {
            let mut start = true;
            stem.chars()
                .map(|c| {
                    let out: String = if start {
                        c.to_uppercase().collect()
                    } else {
                        c.to_lowercase().collect()
                    };
                    start = !c.is_alphanumeric();
                    out
                })
                .collect()
        }
    };
    if ext.is_empty() {
        stem
    } else {
        format!("{stem}.{ext}")
    }
}

// ---- applying -------------------------------------------------------------------------

struct Slot {
    from: VPath,
    to: VPath,
    tmp: Option<VPath>,
}

pub struct Outcome {
    /// Every rename that happened, in order (undo reverses and swaps them).
    pub done: Vec<(VPath, VPath)>,
    /// `name: reason` of the items that did not get their name.
    pub failed: Vec<String>,
    pub renamed: usize,
}

/// Runs `renames` through `rename`. An item whose target is another renamed item's current
/// name goes through a temporary name first: blocked -> temp, the rest -> final, temp -> final.
/// Temp -> final runs from the end of each chain back, so an item that has to go back to its
/// own name finds it free.
pub fn execute(
    renames: &[(VPath, String)],
    fold: bool,
    mut rename: impl FnMut(&VPath, &VPath) -> anyhow::Result<()>,
) -> Outcome {
    // Over-matching (accent-blind) only routes an item through a temp name, which is harmless.
    let key = |dir: Option<VPath>, name: &str| {
        let name = if fold {
            keel_vfs::fold_key(name)
        } else {
            name.to_owned()
        };
        (dir, name)
    };
    let holders: HashMap<_, usize> = renames
        .iter()
        .enumerate()
        .map(|(i, (from, _))| (key(from.parent(), from.name()), i))
        .collect();
    let pid = std::process::id();
    // holder[i]: the renamed item that currently holds item i's target.
    let mut holder = vec![None; renames.len()];
    let slots: Vec<Slot> = renames
        .iter()
        .enumerate()
        .map(|(i, (from, name))| {
            let dir = from.parent().unwrap_or_else(|| from.clone());
            holder[i] = holders
                .get(&key(from.parent(), name))
                .copied()
                .filter(|&j| j != i);
            Slot {
                from: from.clone(),
                to: dir.join(name),
                tmp: holder[i].map(|_| dir.join(&format!(".keel-tmp-{pid}-{i}"))),
            }
        })
        .collect();
    let mut out = Outcome {
        done: Vec::new(),
        failed: Vec::new(),
        renamed: 0,
    };
    let mut ok = vec![true; slots.len()];
    let mut step = |out: &mut Outcome, a: &VPath, b: &VPath| -> anyhow::Result<()> {
        rename(a, b)?;
        out.done.push((a.clone(), b.clone()));
        Ok(())
    };
    let fail = |s: &Slot, e: anyhow::Error| format!("{}: {e:#}", s.from.name());
    for (i, s) in slots.iter().enumerate() {
        if let Some(tmp) = &s.tmp {
            if let Err(e) = step(&mut out, &s.from, tmp) {
                out.failed.push(fail(s, e));
                ok[i] = false;
            }
        }
    }
    for (i, s) in slots.iter().enumerate() {
        if s.tmp.is_none() {
            if let Err(e) = step(&mut out, &s.from, &s.to) {
                out.failed.push(fail(s, e));
                ok[i] = false;
            }
        }
    }
    for i in settle_order(&holder, &slots) {
        let s = &slots[i];
        let Some(tmp) = s.tmp.as_ref().filter(|_| ok[i]) else {
            continue;
        };
        if let Err(e) = step(&mut out, tmp, &s.to) {
            out.failed.push(fail(s, e));
            ok[i] = false;
            // Put it back under its own name rather than leave the temporary one.
            if let Err(e) = step(&mut out, tmp, &s.from) {
                out.failed
                    .push(format!("{}: left as {} ({e:#})", s.from.name(), tmp.name()));
            }
        }
    }
    out.renamed = ok.iter().filter(|b| **b).count();
    out
}

/// The temp -> final order: an item runs after the blocked item holding its target, so a
/// chain goes tail first. A cycle (a swap) has no tail; its members, all on temp names by
/// then, run in index order.
fn settle_order(holder: &[Option<usize>], slots: &[Slot]) -> Vec<usize> {
    let blocked = |j: usize| slots[j].tmp.is_some();
    let mut seen = vec![false; slots.len()];
    let mut order = Vec::new();
    for i in (0..slots.len()).filter(|&i| blocked(i)) {
        let mut path = Vec::new();
        let mut at = Some(i);
        while let Some(j) = at.filter(|&j| blocked(j) && !seen[j]) {
            seen[j] = true;
            path.push(j);
            at = holder[j];
        }
        if at == Some(i) {
            path.sort_unstable();
        } else {
            path.reverse();
        }
        order.extend(path);
    }
    order
}

/// The steps that undo `done`: reversed and swapped.
pub fn undo_steps(done: &[(VPath, VPath)]) -> Vec<(VPath, VPath)> {
    done.iter()
        .rev()
        .map(|(a, b)| (b.clone(), a.clone()))
        .collect()
}

/// Runs `steps` in order; used for undo.
pub fn run_steps(
    steps: &[(VPath, VPath)],
    mut rename: impl FnMut(&VPath, &VPath) -> anyhow::Result<()>,
) -> Outcome {
    let mut out = Outcome {
        done: Vec::new(),
        failed: Vec::new(),
        renamed: 0,
    };
    for (a, b) in steps {
        match rename(a, b) {
            Ok(()) => out.done.push((a.clone(), b.clone())),
            Err(e) => out.failed.push(format!("{}: {e:#}", a.name())),
        }
    }
    out.renamed = out.done.len();
    out
}

/// Toast text for an outcome and whether it is all good.
pub fn summary(o: &Outcome, total: usize, verb: &str) -> (String, bool) {
    if o.failed.is_empty() {
        let text = (tr("bulk_rename.done").replace("{verb}", verb))
            .replace("{items}", &crate::i18n::items(o.renamed));
        return (text, true);
    }
    let shown: Vec<&str> = o.failed.iter().take(3).map(String::as_str).collect();
    let more = o.failed.len().saturating_sub(3);
    let mut text = (tr("bulk_rename.done_some").replace("{verb}", verb))
        .replace("{done}", &o.renamed.to_string())
        .replace("{total}", &total.to_string())
        .replace("{failed}", &shown.join("; "));
    if more > 0 {
        text += &tr("bulk_rename.and_more").replace("{n}", &more.to_string());
    }
    (text, false)
}

// ---- dialog ---------------------------------------------------------------------------

/// Draws the dialog body; returns the renames to apply, and sets `cancel` on Cancel.
pub fn ui(
    ui: &mut egui::Ui,
    m: &mut BulkRename,
    cancel: &mut bool,
) -> Option<Vec<(VPath, String)>> {
    ui.set_width(560.0);
    ui.strong(tr("bulk_rename.heading").replace("{items}", &crate::i18n::items(m.items.len())));
    ui.add_space(4.0);
    egui::Grid::new("bulk-rename-fields")
        .num_columns(2)
        .spacing([8.0, 4.0])
        .show(ui, |ui| {
            ui.label(tr("bulk_rename.pattern"));
            let r = ui.add(egui::TextEdit::singleline(&mut m.pattern).desired_width(f32::INFINITY));
            if std::mem::take(&mut m.focus) {
                r.request_focus();
            }
            r.on_hover_text("{name} {ext} {n} {n:3} {date} {parent}");
            ui.end_row();
            ui.label(tr("bulk_rename.counter"));
            ui.horizontal(|ui| {
                ui.label(tr("bulk_rename.start"));
                ui.add(egui::TextEdit::singleline(&mut m.start).desired_width(50.0));
                ui.label(tr("bulk_rename.step"));
                ui.add(egui::TextEdit::singleline(&mut m.step).desired_width(50.0));
            });
            ui.end_row();
            ui.label(tr("bulk_rename.find"));
            ui.add(egui::TextEdit::singleline(&mut m.find).desired_width(f32::INFINITY));
            ui.end_row();
            ui.label(tr("bulk_rename.replace_with"));
            ui.add(egui::TextEdit::singleline(&mut m.replace).desired_width(f32::INFINITY));
            ui.end_row();
            ui.label("");
            ui.horizontal(|ui| {
                ui.checkbox(&mut m.regex, tr("bulk_rename.regex"));
                ui.checkbox(&mut m.ignore_case, tr("bulk_rename.case_insensitive"));
            });
            ui.end_row();
            ui.label(tr("bulk_rename.case"));
            ui.horizontal(|ui| {
                for (c, t) in [
                    (Case::Keep, tr("bulk_rename.case_keep")),
                    (Case::Lower, tr("bulk_rename.case_lower")),
                    (Case::Upper, tr("bulk_rename.case_upper")),
                    (Case::Title, tr("bulk_rename.case_title")),
                ] {
                    ui.selectable_value(&mut m.case, c, t);
                }
            });
            ui.end_row();
        });
    ui.add_space(6.0);
    let (error, rows) = match m.check() {
        Err(e) => (Some(e), Vec::new()),
        Ok(matcher) => (None, m.rows_with(matcher.as_ref())),
    };
    if let Some(e) = &error {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    let bad = ui.visuals().error_fg_color;
    let row_height = ui.text_style_height(&egui::TextStyle::Body);
    egui::ScrollArea::vertical().max_height(240.0).show_rows(
        ui,
        row_height,
        rows.len(),
        |ui, range| {
            egui::Grid::new("bulk-rename-preview")
                .num_columns(4)
                .striped(true)
                .start_row(range.start)
                .show(ui, |ui| {
                    for r in &rows[range] {
                        ui.label(&r.old);
                        ui.label("→");
                        match &r.problem {
                            Some(p) => {
                                ui.colored_label(bad, &r.new);
                                ui.colored_label(bad, p);
                            }
                            None => {
                                ui.label(&r.new);
                                ui.label("");
                            }
                        }
                        ui.end_row();
                    }
                });
        },
    );
    ui.add_space(8.0);
    let renames = if error.is_none() {
        m.renames_from(&rows)
    } else {
        None
    };
    let mut out = None;
    ui.horizontal(|ui| {
        let apply = ui.add_enabled(
            renames.is_some(),
            egui::Button::new(tr("bulk_rename.apply")),
        );
        let no = ui.button(tr("bulk_rename.cancel"));
        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter)) && !no.has_focus();
        if apply.clicked() || enter {
            out = renames.clone();
        }
        *cancel |= no.clicked();
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    fn dir() -> VPath {
        VPath::local(PathBuf::from("/data/pics"))
    }

    fn item(name: &str) -> Item {
        Item {
            path: dir().join(name),
            name: name.into(),
            is_dir: false,
            modified: None,
        }
    }

    fn model(names: &[&str]) -> BulkRename {
        let mut m = BulkRename::new(names.iter().map(|n| item(n)).collect(), []);
        m.windows = false;
        m.fold = false;
        m
    }

    fn news(m: &BulkRename) -> Vec<String> {
        m.rows().into_iter().map(|r| r.new).collect()
    }

    #[test]
    fn placeholders_counters_and_padding() {
        let mut m = model(&["a.txt", "b.txt", "c"]);
        m.pattern = "{parent}-{n:3}_{name}.{ext}".into();
        m.start = "8".into();
        m.step = "2".into();
        assert_eq!(news(&m), ["pics-008_a.txt", "pics-010_b.txt", "pics-012_c"]);
        m.pattern = "{n}{x}".into();
        assert_eq!(news(&m), ["8{x}", "10{x}", "12{x}"]);
        m.start = "-5".into();
        m.step = "1".into();
        m.pattern = "{n:3}".into();
        assert_eq!(news(&m)[0], "-05");
        // The shape is what matters; the day depends on the time zone.
        m.items[0].modified =
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(86400 * 365));
        m.pattern = "{date}".into();
        assert_eq!(news(&m)[0].len(), 10);
    }

    #[test]
    fn find_replace_plain_regex_and_case() {
        let mut m = model(&["IMG_1.JPG", "img_2.jpg"]);
        m.find = "img".into();
        m.replace = "pic".into();
        m.ignore_case = true;
        assert_eq!(news(&m), ["pic_1.JPG", "pic_2.jpg"]);
        m.ignore_case = false;
        assert_eq!(news(&m), ["IMG_1.JPG", "pic_2.jpg"]);
        m.regex = true;
        m.find = r"(\d)".into();
        m.replace = "<$1>".into();
        assert_eq!(news(&m), ["IMG_<1>.JPG", "img_<2>.jpg"]);
        m.find = "(".into();
        assert!(m.error().is_some() && m.renames().is_none());
        // Plain replace does not expand `$`.
        m.regex = false;
        m.find = "_".into();
        m.replace = "$1".into();
        assert_eq!(news(&m)[1], "img$12.jpg");
    }

    #[test]
    fn case_transforms_keep_the_extension() {
        assert_eq!(
            apply_case("Foo bar-BAZ.TxT", Case::Lower),
            "foo bar-baz.TxT"
        );
        assert_eq!(apply_case("Foo bar.txt", Case::Upper), "FOO BAR.txt");
        assert_eq!(
            apply_case("hELLO wORLD-x_y.md", Case::Title),
            "Hello World-X_Y.md"
        );
        assert_eq!(apply_case("a.b", Case::Keep), "a.b");
    }

    #[test]
    fn conflicts_are_flagged() {
        let problem = |m: &BulkRename| m.rows().into_iter().map(|r| r.problem).collect::<Vec<_>>();
        let mut m = model(&["a.txt", "b.txt"]);
        m.others.insert((dir(), "taken.txt".into()));
        m.pattern = "same.txt".into();
        assert!(problem(&m)
            .iter()
            .all(|p| p.as_deref() == Some("Two items would get this name")));
        m.items.truncate(1);
        m.pattern = "taken.txt".into();
        assert!(problem(&m)[0]
            .as_deref()
            .unwrap()
            .contains("already exists"));
        m.pattern = String::new();
        assert_eq!(problem(&m)[0].as_deref(), Some("Empty name"));
        m.pattern = "a/b".into();
        assert!(problem(&m)[0].is_some());
        assert!(m.renames().is_none());
        m.pattern = "ok.txt".into();
        assert_eq!(m.renames().unwrap().len(), 1);
        // Windows rules and case folding.
        m.windows = true;
        m.pattern = "CON.txt".into();
        assert!(problem(&m)[0].as_deref().unwrap().contains("reserved"));
        m.fold = true;
        m.others.insert((dir(), "low.txt".into()));
        m.pattern = "LOW.txt".into();
        assert!(problem(&m)[0].is_some());
    }

    /// A fake folder of names; rename fails when the target exists or equals `fail`.
    fn fake_rename<'a>(
        fs: &'a RefCell<Vec<String>>,
        log: &'a RefCell<Vec<String>>,
        fail: &'a str,
    ) -> impl FnMut(&VPath, &VPath) -> anyhow::Result<()> + 'a {
        move |a, b| {
            let mut fs = fs.borrow_mut();
            anyhow::ensure!(b.name() != fail, "refused");
            anyhow::ensure!(!fs.iter().any(|n| n == b.name()), "exists");
            let i = fs
                .iter()
                .position(|n| n == a.name())
                .ok_or_else(|| anyhow::anyhow!("gone"))?;
            fs[i] = b.name().to_owned();
            log.borrow_mut().push(format!("{}>{}", a.name(), b.name()));
            Ok(())
        }
    }

    /// The temp name execute gives item `i`.
    fn tmp(i: usize) -> String {
        format!(".keel-tmp-{}-{i}", std::process::id())
    }

    fn strings(v: &[&str]) -> RefCell<Vec<String>> {
        RefCell::new(v.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn swap_goes_through_temporary_names_and_undoes_in_reverse() {
        let renames = vec![
            (dir().join("a"), "b".to_owned()),
            (dir().join("b"), "a".to_owned()),
        ];
        let (fs, log) = (strings(&["a", "b"]), strings(&[]));
        let out = execute(&renames, false, fake_rename(&fs, &log, ""));
        assert!(out.failed.is_empty() && out.renamed == 2);
        let (t0, t1) = (tmp(0), tmp(1));
        assert_eq!(
            *log.borrow(),
            [
                format!("a>{t0}"),
                format!("b>{t1}"),
                format!("{t0}>b"),
                format!("{t1}>a")
            ]
        );
        assert_eq!(*fs.borrow(), ["b", "a"]);
        let log2 = strings(&[]);
        let back = run_steps(&undo_steps(&out.done), fake_rename(&fs, &log2, ""));
        assert!(back.failed.is_empty());
        assert_eq!(
            *log2.borrow(),
            [
                format!("a>{t1}"),
                format!("b>{t0}"),
                format!("{t1}>b"),
                format!("{t0}>a")
            ]
        );
        assert_eq!(*fs.borrow(), ["a", "b"]);
    }

    #[test]
    fn chain_orders_free_items_first_and_failure_is_partial() {
        // a -> b is blocked by b -> c; x -> y is free.
        let renames = vec![
            (dir().join("a"), "b".to_owned()),
            (dir().join("b"), "c".to_owned()),
            (dir().join("x"), "y".to_owned()),
        ];
        let (fs, log) = (strings(&["a", "b", "x"]), strings(&[]));
        let out = execute(&renames, false, fake_rename(&fs, &log, ""));
        let t0 = tmp(0);
        assert_eq!(
            *log.borrow(),
            [
                format!("a>{t0}"),
                "b>c".into(),
                "x>y".into(),
                format!("{t0}>b")
            ]
        );
        assert_eq!(out.renamed, 3);
        let (fs, log) = (strings(&["a", "b", "x"]), strings(&[]));
        let out = execute(&renames, false, fake_rename(&fs, &log, "y"));
        assert_eq!((out.renamed, out.failed.len()), (2, 1));
        let (text, ok) = summary(&out, 3, "Renamed");
        assert!(!ok && text.starts_with("Renamed 2 of 3 items. Failed: x: "));
        crate::i18n::set("es");
        let (es, _) = summary(&out, 3, tr("bulk_rename.renamed"));
        let (all, _) = summary(
            &execute(&renames, false, |_, _| Ok(())),
            3,
            tr("bulk_rename.renamed"),
        );
        crate::i18n::set("en");
        assert!(
            es.starts_with("Renombrado: 2 de 3 elementos. Fallaron: x: "),
            "{es}"
        );
        assert_eq!(all, "Renombrado: 3 elementos");
    }

    #[test]
    fn a_failed_chain_link_puts_every_item_back_under_its_own_name() {
        // 1 -> 2 -> 3 -> 4, and 3 -> 4 fails.
        let renames = vec![
            (dir().join("1.jpg"), "2.jpg".to_owned()),
            (dir().join("2.jpg"), "3.jpg".to_owned()),
            (dir().join("3.jpg"), "4.jpg".to_owned()),
        ];
        let (fs, log) = (strings(&["1.jpg", "2.jpg", "3.jpg"]), strings(&[]));
        let out = execute(&renames, false, fake_rename(&fs, &log, "4.jpg"));
        assert_eq!(
            *fs.borrow(),
            ["1.jpg", "2.jpg", "3.jpg"],
            "{:?}",
            log.borrow()
        );
        assert_eq!(out.renamed, 0);
        assert_eq!(
            out.failed,
            ["3.jpg: refused", "2.jpg: exists", "1.jpg: exists"]
        );
    }

    #[test]
    fn a_put_back_that_fails_names_the_temp_file() {
        let renames = vec![
            (dir().join("a"), "b".to_owned()),
            (dir().join("b"), "a".to_owned()),
        ];
        let (fs, log) = (strings(&["a", "b"]), strings(&[]));
        let mut inner = fake_rename(&fs, &log, "");
        // Nothing may land on `a` or `b` again: both temp -> final and the put-back fail.
        let out = execute(&renames, false, |a: &VPath, b: &VPath| {
            anyhow::ensure!(!["a", "b"].contains(&b.name()), "refused");
            inner(a, b)
        });
        assert_eq!(out.renamed, 0);
        assert_eq!(
            out.failed,
            [
                "a: refused".to_owned(),
                format!("a: left as {} (refused)", tmp(0)),
                "b: refused".to_owned(),
                format!("b: left as {} (refused)", tmp(1)),
            ]
        );
    }

    #[test]
    fn temp_names_stay_short_for_long_names() {
        let long = "x".repeat(250);
        let renames = vec![
            (dir().join(&long), "b".to_owned()),
            (dir().join("b"), "c".to_owned()),
        ];
        let out = execute(&renames, false, |_, _| Ok(()));
        let temp = out.done[0].1.name();
        assert!(temp.starts_with(".keel-tmp-") && temp.len() < 40, "{temp}");
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn an_nfd_holder_blocks_an_nfc_target_on_macos() {
        let renames = vec![
            (dir().join("x"), "caf\u{e9}".to_owned()),
            (dir().join("cafe\u{301}"), "y".to_owned()),
        ];
        let out = execute(&renames, true, |_, _| Ok(()));
        let steps: Vec<_> = out
            .done
            .iter()
            .map(|(a, b)| format!("{}>{}", a.name(), b.name()))
            .collect();
        let t0 = tmp(0);
        assert_eq!(
            steps,
            [
                format!("x>{t0}"),
                "cafe\u{301}>y".into(),
                format!("{t0}>caf\u{e9}")
            ]
        );
    }

    #[test]
    fn blocked_check_scales() {
        // One long chain f0 -> f1 -> ... in one folder: every item but the last is blocked.
        let n = 20_000;
        let renames: Vec<_> = (0..n)
            .map(|i| (dir().join(&format!("f{i}")), format!("f{}", i + 1)))
            .collect();
        let started = std::time::Instant::now();
        let out = execute(&renames, false, |_, _| Ok(()));
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(out.renamed, n);
        // The chain settles tail first: f19998's temp goes to f19999 before f0's goes to f1.
        let last = &out.done[out.done.len() - 1];
        assert_eq!(last.1.name(), "f1");
    }

    #[test]
    fn a_name_over_255_bytes_is_a_problem() {
        let mut m = model(&["a.txt"]);
        m.pattern = "\u{e9}".repeat(128); // 256 bytes, 128 UTF-16 units
        assert_eq!(
            m.rows()[0].problem.as_deref(),
            Some("Name is too long (more than 255 bytes)")
        );
        assert!(m.renames().is_none());
        m.windows = true;
        assert_eq!(m.rows()[0].problem, None);
        m.pattern = "x".repeat(255);
        assert_eq!(m.rows()[0].problem, None);
        m.pattern = "x".repeat(256);
        assert!(m.rows()[0].problem.is_some());
    }

    #[test]
    fn bulk_rename_reads_in_spanish() {
        crate::i18n::set("es");
        let mut m = model(&["a.txt", "b.txt"]);
        m.pattern = "same.txt".into();
        let problem = m.rows()[0].problem.clone();
        m.start = "x".into();
        let error = m.error();
        let apply = tr("bulk_rename.apply").to_owned();
        crate::i18n::set("en");
        assert_eq!(
            problem.as_deref(),
            Some("Dos elementos recibirían este nombre")
        );
        assert_eq!(
            error.as_deref(),
            Some("El inicio debe ser un número entero")
        );
        assert_eq!(apply, "Aplicar");
    }
}
