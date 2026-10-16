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
    }
}
