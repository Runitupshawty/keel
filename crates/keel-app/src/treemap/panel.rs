//! The chart options panel: style preset, layout, cushion shading, light source (a point
//! to drag), grid, folder frames, extension highlight and the extension palette.

use super::layout::Algorithm;
use super::shade::{Options, Preset, PALETTE};
use crate::i18n::tr;
use egui::{Color32, Sense, Stroke, Ui};

/// Edits `o`; true when anything changed.
pub fn options_ui(ui: &mut Ui, o: &mut Options) -> bool {
    let before = o.clone();
    ui.horizontal(|ui| {
        ui.label(tr("treemap_panel.style"));
        let current = o.preset().map_or(tr("treemap_panel.custom"), Preset::name);
        egui::ComboBox::from_id_salt("keel-treemap-preset")
            .selected_text(current)
            .show_ui(ui, |ui| {
                for p in Preset::ALL {
                    if ui
                        .selectable_label(o.preset() == Some(p), p.name())
                        .clicked()
                    {
                        *o = p.options();
                    }
                }
            });
        if ui
            .button(tr("treemap_panel.reset"))
            .on_hover_text(tr("treemap_panel.reset_tip"))
            .clicked()
        {
            *o = Options::default();
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr("treemap_panel.layout"));
        egui::ComboBox::from_id_salt("keel-treemap-layout")
            .selected_text(o.algorithm.name())
            .show_ui(ui, |ui| {
                for a in Algorithm::ALL {
                    ui.selectable_value(&mut o.algorithm, a, a.name());
                }
            });
    });
    ui.checkbox(&mut o.cushion, tr("treemap_panel.cushion"))
        .on_hover_text(tr("treemap_panel.cushion_tip"));
    ui.add_enabled_ui(o.cushion, |ui| {
        ui.add(
            egui::Slider::new(&mut o.height, 0.0..=1.0).text(tr("treemap_panel.cushion_height")),
        );
        ui.add(egui::Slider::new(&mut o.scale, 0.0..=1.0).text(tr("treemap_panel.scale_factor")))
            .on_hover_text(tr("treemap_panel.scale_tip"));
        ui.add(egui::Slider::new(&mut o.ambient, 0.0..=1.0).text(tr("treemap_panel.ambient")));
        ui.horizontal(|ui| {
            light_pad(ui, &mut o.light);
            ui.vertical(|ui| {
                ui.label(tr("treemap_panel.light_source"));
                ui.add(egui::Slider::new(&mut o.light[0], -2.0..=2.0).text("x"));
                ui.add(egui::Slider::new(&mut o.light[1], -2.0..=2.0).text("y"));
            });
        });
    });
    ui.add(egui::Slider::new(&mut o.brightness, 0.0..=1.0).text(tr("treemap_panel.brightness")));
    ui.horizontal(|ui| {
        ui.checkbox(&mut o.grid, tr("treemap_panel.grid"));
        ui.color_edit_button_srgb(&mut o.grid_color)
            .on_hover_text(tr("treemap_panel.grid_color"));
    });
    ui.horizontal(|ui| {
        ui.checkbox(&mut o.frames, tr("treemap_panel.frames"));
        ui.color_edit_button_srgb(&mut o.frame_color)
            .on_hover_text(tr("treemap_panel.frame_color"));
    });
    ui.add_enabled(
        o.frames,
        egui::Slider::new(&mut o.frame_min, 4.0..=400.0)
            .logarithmic(true)
            .text(tr("treemap_panel.frame_min")),
    );
    ui.checkbox(&mut o.highlight_ext, tr("treemap_panel.highlight_ext"));
    ui.label(tr("treemap_panel.palette"));
    ui.horizontal_wrapped(|ui| {
        for c in &mut o.palette {
            ui.color_edit_button_srgb(c);
        }
        if ui
            .small_button(tr("treemap_panel.default_colors"))
            .on_hover_text(tr("treemap_panel.default_colors_tip"))
            .clicked()
        {
            o.palette = PALETTE.to_vec();
        }
    });
    *o != before
}

/// A square to drag the light source in: the dot is where the light comes from.
fn light_pad(ui: &mut Ui, light: &mut [f32; 2]) {
    let (rect, r) = ui.allocate_exact_size(egui::vec2(72.0, 72.0), Sense::click_and_drag());
    let r = crate::a11y::Named::named(r, tr("treemap_panel.light_pad"));
    if let Some(p) = r.interact_pointer_pos() {
        let f = (p - rect.center()) / (rect.width() / 2.0);
        light[0] = (f.x * 2.0).clamp(-2.0, 2.0);
        light[1] = (f.y * 2.0).clamp(-2.0, 2.0);
    }
    let v = ui.visuals();
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, v.extreme_bg_color);
    let c = rect.center();
    let line = Stroke::new(1.0_f32, v.weak_text_color());
    painter.hline(rect.x_range(), c.y, line);
    painter.vline(c.x, rect.y_range(), line);
    let dot = c + egui::vec2(light[0], light[1]) * (rect.width() / 4.0);
    painter.circle_filled(dot, 5.0, Color32::from_rgb(255, 210, 60));
    painter.circle_stroke(dot, 5.0, Stroke::new(1.0_f32, v.text_color()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn treemap_panel_reads_in_spanish() {
        crate::i18n::set("es");
        let got = [
            tr("treemap_panel.cushion"),
            tr("treemap_panel.default_colors"),
            tr("treemap_panel.reset_tip"),
        ];
        crate::i18n::set("en");
        assert_eq!(
            got,
            [
                "Sombreado de cojín",
                "Colores predeterminados",
                "Volver al estilo de WinDirStat"
            ]
        );
    }
}
