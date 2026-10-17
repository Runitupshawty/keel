//! Settings → Disk usage (Task 86): the Disk Usage window's options. They are the same
//! `[disk_usage]` struct the window reads, so an open window follows on the next frame.

use egui::Ui;

use super::{Column, DuSettings, Layout};
use crate::i18n::tr;

pub fn settings_page(ui: &mut Ui, s: &mut DuSettings) {
    egui::ComboBox::from_label(tr("disk_usage.layout"))
        .selected_text(s.layout.label())
        .show_ui(ui, |ui| {
            for l in Layout::ALL {
                ui.selectable_value(&mut s.layout, l, l.label());
            }
        });
    ui.checkbox(
        &mut s.physical,
        tr("settings.disk_usage_page.sizes_on_disk"),
    )
    .on_hover_text(tr("disk_usage.size_on_disk_tip"));
    ui.checkbox(&mut s.relative, tr("disk_usage.percent_of_parent"));
    ui.checkbox(
        &mut s.group_unregistered,
        tr("disk_usage.group_unregistered"),
    )
    .on_hover_text(tr("disk_usage.group_unregistered_tip"));
    ui.checkbox(&mut s.grid, tr("disk_usage.grid_lines"));
    ui.checkbox(&mut s.stripes, tr("disk_usage.striped_rows"));
    ui.checkbox(&mut s.seconds, tr("disk_usage.seconds_in_times"));
    ui.checkbox(&mut s.chart_free, tr("disk_usage.show_free"))
        .on_hover_text(tr("disk_usage.show_free_tip"));
    ui.checkbox(&mut s.chart_unknown, tr("disk_usage.show_unknown"))
        .on_hover_text(tr("disk_usage.show_unknown_tip"));
    ui.separator();
    ui.strong(tr("settings.disk_usage_page.scanning"));
    ui.checkbox(
        &mut s.count_hard_links_once,
        tr("settings.disk_usage_page.hard_links_once"),
    )
    .on_hover_text(tr("settings.disk_usage_page.hard_links_once_tip"));
    ui.checkbox(
        &mut s.follow_symlinks,
        tr("settings.disk_usage_page.follow_symlinks"),
    )
    .on_hover_text(tr("settings.disk_usage_page.follow_symlinks_tip"));
    if cfg!(windows) {
        ui.checkbox(
            &mut s.follow_junctions,
            tr("settings.disk_usage_page.follow_junctions"),
        )
        .on_hover_text(tr("settings.disk_usage_page.follow_junctions_tip"));
    }
    ui.checkbox(
        &mut s.follow_mount_points,
        tr("settings.disk_usage_page.follow_mount_points"),
    )
    .on_hover_text(tr("settings.disk_usage_page.follow_mount_points_tip"));
    ui.checkbox(
        &mut s.exclude_links,
        tr("settings.disk_usage_page.exclude_links"),
    )
    .on_hover_text(tr("settings.disk_usage_page.exclude_links_tip"));
    ui.checkbox(
        &mut s.low_priority,
        tr("settings.disk_usage_page.low_priority"),
    )
    .on_hover_text(tr("settings.disk_usage_page.low_priority_tip"));
    ui.horizontal(|ui| {
        ui.label(tr("settings.disk_usage_page.exclude_names"));
        ui.add(egui::TextEdit::singleline(&mut s.exclude_names).hint_text("*.tmp; node_modules"))
            .on_hover_text(tr("settings.disk_usage_page.exclude_names_tip"));
    });
    ui.horizontal(|ui| {
        ui.label(tr("settings.disk_usage_page.min_size"));
        ui.add(egui::TextEdit::singleline(&mut s.min_size).hint_text("1MB"))
            .on_hover_text(tr("settings.disk_usage_page.min_size_tip"));
    });
    ui.label(tr("settings.disk_usage_page.exclude_paths"));
    ui.add(
        egui::TextEdit::multiline(&mut s.exclude_paths)
            .hint_text("~/Library; /Volumes/Backup")
            .desired_rows(2),
    )
    .on_hover_text(tr("settings.disk_usage_page.exclude_paths_tip"));
    ui.horizontal(|ui| {
        ui.label(tr("settings.disk_usage_page.path_regex"));
        ui.add(egui::TextEdit::singleline(&mut s.exclude_path_regex).hint_text("\\.cache/"))
            .on_hover_text(tr("settings.disk_usage_page.path_regex_tip"));
    });
    for (key, days) in [
        (
            "settings.disk_usage_page.older_than",
            &mut s.older_than_days,
        ),
        (
            "settings.disk_usage_page.newer_than",
            &mut s.newer_than_days,
        ),
    ] {
        ui.horizontal(|ui| {
            ui.label(tr(key));
            ui.add(egui::TextEdit::singleline(days).desired_width(60.0))
                .on_hover_text(tr("settings.disk_usage_page.age_tip"));
        });
    }
    ui.checkbox(
        &mut s.exclude_hidden,
        tr("settings.disk_usage_page.exclude_hidden"),
    )
    .on_hover_text(tr("settings.disk_usage_page.exclude_hidden_tip"));
    if cfg!(windows) {
        ui.checkbox(
            &mut s.exclude_system,
            tr("settings.disk_usage_page.exclude_system"),
        )
        .on_hover_text(tr("settings.disk_usage_page.exclude_system_tip"));
    }
    if let Err(e) = s.scan_filters() {
        ui.colored_label(ui.visuals().error_fg_color, e);
    }
    ui.separator();
    ui.strong(tr("disk_usage.columns"));
    ui.horizontal_wrapped(|ui| {
        for c in Column::ALL {
            let mut on = c == Column::Name || s.columns.contains(&c);
            let r = ui.add_enabled(c != Column::Name, egui::Checkbox::new(&mut on, c.label()));
            if r.changed() {
                s.toggle_column(c);
            }
        }
    });
    ui.separator();
    if ui
        .button(tr("settings.disk_usage_page.reset"))
        .on_hover_text(tr("settings.disk_usage_page.reset_tip"))
        .clicked()
    {
        let (w, t, h) = (s.types_width, s.treemap_size, s.tree_height);
        *s = DuSettings::default();
        (s.types_width, s.treemap_size, s.tree_height) = (w, t, h);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;
    use egui_kittest::Harness;

    fn harness(s: DuSettings) -> Harness<'static, DuSettings> {
        Harness::new_ui_state(|ui, s: &mut DuSettings| settings_page(ui, s), s)
    }

    #[test]
    fn disk_usage_page_changes_the_window_options() {
        crate::i18n::set("en");
        let mut h = harness(DuSettings::default());
        h.get_by_label("Grid lines").click();
        h.run();
        h.get_by_label("Owner").click();
        h.run();
        h.get_by_role(egui::accesskit::Role::ComboBox).click();
        h.run();
        h.get_by_label("Lists only").click();
        h.run();
        let s = h.state();
        assert!(s.grid);
        assert_eq!(s.layout, Layout::ListsOnly);
        assert!(s.columns.contains(&Column::Owner));
    }

    #[test]
    fn settings_page_toggles_follow_symbolic_links() {
        crate::i18n::set("en");
        let mut h = harness(DuSettings::default());
        h.get_by_label("Follow symbolic links").click();
        h.run();
        assert!(h.state().follow_symlinks);
        assert!(h.state().scan_options().follow_symlinks);
        assert!(h.state().scan_options().low_priority);
        h.get_by_label("Scan at low priority").click();
        h.run();
        assert!(!h.state().low_priority);
        assert!(!h.state().scan_options().low_priority);
    }

    #[test]
    fn disk_usage_page_reset_keeps_splitters() {
        crate::i18n::set("en");
        let mut s = DuSettings {
            layout: Layout::TreemapLeft,
            grid: true,
            stripes: false,
            physical: true,
            chart_free: false,
            follow_symlinks: true,
            count_hard_links_once: false,
            low_priority: false,
            types_width: 111.0,
            treemap_size: 222.0,
            tree_height: 333.0,
            ..DuSettings::default()
        };
        s.toggle_column(Column::Owner);
        let mut h = harness(s);
        h.get_by_label("Reset to defaults").click();
        h.run();
        let s = h.state();
        assert_eq!(
            (s.types_width, s.treemap_size, s.tree_height),
            (111.0, 222.0, 333.0)
        );
        let mut want = s.clone();
        (want.types_width, want.treemap_size, want.tree_height) = (360.0, 260.0, 320.0);
        assert_eq!(want, DuSettings::default());
    }

    #[test]
    fn disk_usage_page_speaks_spanish() {
        let shows = |lang: &str| {
            crate::i18n::set(lang);
            let h = harness(DuSettings::default());
            let found = |label| h.query_by_label(label).is_some();
            (
                found("Restablecer valores predeterminados"),
                found("Reset to defaults"),
            )
        };
        assert_eq!(shows("es"), (true, false));
        assert_eq!(shows("en"), (false, true));
        crate::i18n::set("es");
        assert!(harness(DuSettings::default())
            .query_by_label("Dejar fuera los elementos ocultos")
            .is_some());
        crate::i18n::set("en");
    }

    #[test]
    fn scan_filters_from_settings() {
        crate::i18n::set("en");
        let s = DuSettings {
            exclude_names: "*.tmp; node_modules,".into(),
            min_size: "1MB".into(),
            exclude_hidden: true,
            ..DuSettings::default()
        };
        let f = s.scan_filters().unwrap();
        assert_eq!(f.exclude_names, ["*.tmp", "node_modules"]);
        assert_eq!(f.min_size, keel_vfs::du::analysis::parse_size("1MB"));
        assert!(f.min_size.is_some());
        assert!(f.exclude_hidden && !f.exclude_system);
        assert_eq!(s.scan_options().filters, f);
        assert!(DuSettings::default().scan_filters().unwrap().is_empty());
    }

    #[test]
    fn bad_min_size_is_an_error_and_shown() {
        crate::i18n::set("en");
        let s = DuSettings {
            min_size: "abc".into(),
            ..DuSettings::default()
        };
        let e = s.scan_filters().unwrap_err();
        assert!(e.contains("abc"), "{e}");
        let h = harness(s);
        assert!(h.query_by_label_contains(&e).is_some());
        // The window refuses to scan rather than scanning without the filter.
        let ctx = egui::Context::default();
        let mut du = super::super::DiskUsage::default();
        du.poll(&ctx, h.state());
        du.start(vec![super::super::Root::Path(std::env::temp_dir())]);
        assert!(du.scanning().is_none());
        assert_eq!(du.error.as_deref(), Some(&*e));
    }

    #[test]
    fn scan_filters_carry_paths_regex_and_ages() {
        crate::i18n::set("en");
        let s = DuSettings {
            exclude_paths: "/a; ~/b\n/c".into(),
            exclude_path_regex: "\\.tmp$".into(),
            older_than_days: "30".into(),
            newer_than_days: "1.5".into(),
            ..DuSettings::default()
        };
        let f = s.scan_filters().unwrap();
        let home = directories::BaseDirs::new().unwrap().home_dir().to_owned();
        let abs = |p: &str| std::path::PathBuf::from(p);
        assert_eq!(f.exclude_paths, [abs("/a"), home.join("b"), abs("/c")]);
        assert_eq!(f.exclude_path_regex.as_deref(), Some("\\.tmp$"));
        assert_eq!(f.exclude_older_than, Some(2_592_000));
        assert_eq!(f.exclude_newer_than, Some(129_600));
        assert_eq!(s.scan_options().filters, f);
    }

    #[test]
    fn scan_filters_refuse_relative_folders_bad_days_and_an_empty_age_range() {
        crate::i18n::set("es");
        let err = |s: DuSettings| s.scan_filters().unwrap_err();
        let e = err(DuSettings {
            exclude_paths: "/ok; rel/dir".into(),
            ..DuSettings::default()
        });
        assert!(e.contains("rel/dir") && e.contains("ruta completa"), "{e}");
        for bad in ["abc", "-1", "inf"] {
            let e = err(DuSettings {
                older_than_days: bad.into(),
                ..DuSettings::default()
            });
            assert!(e.contains(bad) && e.contains("días"), "{e}");
        }
        let e = err(DuSettings {
            older_than_days: "1".into(),
            newer_than_days: "2".into(),
            ..DuSettings::default()
        });
        assert_eq!(e, tr("settings.disk_usage_page.bad_age_range"));
        assert!(e.contains("nada que analizar"), "{e}");
        crate::i18n::set("en");
    }

    #[test]
    fn new_filter_rows_render_in_spanish() {
        crate::i18n::set("es");
        let h = harness(DuSettings::default());
        for l in [
            "Dejar fuera las carpetas",
            "Dejar fuera las rutas que coinciden con",
            "Dejar fuera los archivos de más de (días)",
            "Dejar fuera los archivos de menos de (días)",
        ] {
            assert!(h.query_by_label(l).is_some(), "{l}");
        }
        crate::i18n::set("en");
    }

    #[test]
    fn old_config_without_the_new_filters_loads() {
        let c: DuSettings = toml::from_str("grid = true\nmin_size = \"1MB\"\n").unwrap();
        assert!(c.grid && c.min_size == "1MB");
        assert!(c.exclude_paths.is_empty() && c.exclude_path_regex.is_empty());
        assert!(c.older_than_days.is_empty() && c.newer_than_days.is_empty());
        let f = c.scan_filters().unwrap();
        assert!(f.exclude_paths.is_empty() && f.exclude_path_regex.is_none());
        assert!(f.exclude_older_than.is_none() && f.exclude_newer_than.is_none());
    }

    #[test]
    fn old_config_without_filters_loads() {
        #[derive(serde::Deserialize)]
        struct Cfg {
            disk_usage: DuSettings,
        }
        let c: Cfg = toml::from_str("[disk_usage]\ngrid = true\nexclude_links = true\n").unwrap();
        assert!(c.disk_usage.grid && c.disk_usage.exclude_links);
        assert!(c.disk_usage.exclude_names.is_empty() && c.disk_usage.min_size.is_empty());
        assert!(!c.disk_usage.exclude_hidden && !c.disk_usage.exclude_system);
        assert!(c.disk_usage.scan_filters().unwrap().is_empty());
    }
}
