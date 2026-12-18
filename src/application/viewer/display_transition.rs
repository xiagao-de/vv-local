//! Local feedback for a submitted physical resolution change; never sends a command.
use crate::features::stream_control::StreamControlHandle;
use crate::i18n::t;
use crate::ui::theme;

pub(super) fn show(
    ctx: &egui::Context,
    handle: &StreamControlHandle,
    screen_id: i32,
    viewport: egui::Rect,
) -> bool {
    let snap = handle.snapshot();
    let topology = snap.topology;
    let mode = handle.pending_display_resolution(screen_id);
    let topology_visible = topology.blocks(screen_id);
    if !topology_visible && mode.is_none() {
        if snap.session_transitioning {
            egui::Area::new(egui::Id::new(("session-transition-pill", screen_id)))
                .order(egui::Order::Foreground)
                .interactable(false)
                .constrain_to(viewport)
                .pivot(egui::Align2::CENTER_TOP)
                .fixed_pos(viewport.center_top() + egui::vec2(0.0, 14.0))
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_rgba_unmultiplied(18, 22, 32, 224))
                        .corner_radius(egui::CornerRadius::same(16))
                        .stroke(egui::Stroke::new(
                            1.0,
                            egui::Color32::from_rgba_unmultiplied(120, 160, 255, 110),
                        ))
                        .inner_margin(egui::Margin::symmetric(16, 8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.add(egui::Spinner::new().size(14.0).color(theme::ACCENT));
                                ui.label(
                                    egui::RichText::new(t().viewer.session_transitioning)
                                        .size(13.0)
                                        .color(theme::TEXT),
                                );
                            });
                        });
                });
            ctx.request_repaint_after(std::time::Duration::from_millis(33));
        }
        return false;
    }
    egui::Area::new(egui::Id::new(("display-transition", screen_id)))
        .order(egui::Order::Background)
        .fixed_pos(viewport.min)
        .movable(false)
        .show(ctx, |ui| {
            ui.set_min_size(viewport.size());
            ui.set_clip_rect(viewport);
            ui.painter().rect_filled(viewport, 0.0, theme::VIEWER_SCRIM);
            ui.allocate_rect(viewport, egui::Sense::click());
            let card = egui::Rect::from_center_size(
                viewport.center(),
                egui::vec2(viewport.width().min(280.0), 152.0),
            );
            let mut content = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(card)
                    .layout(egui::Layout::top_down(egui::Align::Center)),
            );
            crate::ui::controls::configure(content.style_mut(), theme::CONTROL_HEIGHT);
            content.add(
                egui::Spinner::new()
                    .size(theme::CONTROL_HEIGHT)
                    .color(theme::ACCENT),
            );
            content.add_space(8.0);
            let heading = if topology_visible {
                topology.message.as_str()
            } else {
                t().viewer.changing_resolution
            };
            content.label(egui::RichText::new(heading).size(theme::SECTION));
            if !topology_visible && let Some(mode) = mode {
                content.label(egui::RichText::new(mode.label()).color(theme::MUTED));
            }
            content.add_space(8.0);
            if content
                .add_sized(
                    [120.0, theme::CONTROL_HEIGHT],
                    crate::ui::controls::secondary(t().viewer.keep_watching),
                )
                .clicked()
            {
                if topology_visible {
                    handle.dismiss_display_topology();
                } else {
                    handle.cancel_display_change(screen_id);
                }
                ctx.request_repaint();
            }
        });
    ctx.request_repaint_after(std::time::Duration::from_millis(33));
    true
}
