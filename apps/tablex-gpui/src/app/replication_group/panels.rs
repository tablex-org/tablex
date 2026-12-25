//! The central page's detection card: the connections a scan checks, the proposal the
//! scan derives, and the save of the detected group. Everything standard is a
//! `gpui-component` control; the statements behind it are the constant reads of
//! [`super::discover`]. Headless tests find the controls by their `debug_selector`s.
//! The layout follows the app's own idiom (connection_overview): a muted semibold
//! section title with its action button, then a rounded, bordered surface card whose
//! rows are separated by dividers, and alert icons on the warning rows.

use gpui::{AnyElement, Context, Div, SharedString};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Icon, IconName};

use super::discover::{Detection, MatchVia};
use super::groups::GroupsView;
use super::model::{NodeId, Target, Topology};
use super::super::*;
use crate::ui;

impl GroupsView {
    fn node_label(&self, id: &NodeId) -> String {
        let name = self
            .targets
            .iter()
            .find(|target| target.connection_id == id.connection_id)
            .map(|target| target.name.as_str())
            .unwrap_or(id.connection_id.as_str());
        format!("{} ({})", name, id.database)
    }

    /// The detection card of the left column, under the saved groups: the connections
    /// to scan, the proposal, and the name + save of the detected group.
    pub(in crate::app) fn detect_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy.is_some();
        let can_save = matches!(&self.detection, Some(Ok(_))) && !busy;
        let mut target_rows = Vec::new();
        for (index, target) in self.targets.iter().enumerate() {
            target_rows.push(
                Checkbox::new(("replication-target", index))
                    .debug_selector(move || format!("replication-target-{index}").into())
                    .label(SharedString::from(format!("{} — {}", target.name, target.database)))
                    .checked(target.checked)
                    .disabled(busy)
                    .on_click(cx.listener(move |this, checked: &bool, _, cx| this.toggle_target(index, *checked, cx)))
                    .into_any_element(),
            );
        }
        let mut rows: Vec<AnyElement> = vec![div()
            .debug_selector(|| "replication-targets".into())
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(target_rows)
            .into_any_element()];
        rows.extend(self.detection_rows());
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(section_header(
                t!("replication.detection"),
                ui::action_button("replication-run-detect", 0u64, if self.busy == Some("detect") { t!("replication.running") } else { t!("replication.detect_links") })
                    .debug_selector(|| "replication-run-detect".into())
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.run_detect(cx)))
                    .into_any_element(),
            ))
            .child(card(rows))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().debug_selector(|| "replication-group-name".into()).child(Input::new(&self.group_name).small()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                ui::action_button("replication-save", 0u64, t!("replication.save_group"))
                                    .debug_selector(|| "replication-save".into())
                                    .disabled(!can_save)
                                    .on_click(cx.listener(|this, _, _, cx| this.save_group(cx))),
                            )
                            // The monitor: a scheduled health task for the saved group, run by
                            // the Tasks tab. Read-only, like the page's own checks.
                            .children(self.saved_group_id.is_some().then(|| {
                                ui::action_button("replication-monitor", 0u64, t!("replication.monitor"))
                                    .debug_selector(|| "replication-monitor".into())
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| this.monitor_group(cx)))
                                    .into_any_element()
                            })),
                    ),
            )
            .into_any_element()
    }

    fn detection_rows(&self) -> Vec<AnyElement> {
        match &self.detection {
            None => vec![div()
                .debug_selector(|| "replication-detect-empty".into())
                .text_size(px(11.5))
                .text_color(theme::text_muted())
                .child(t!("replication.not_run"))
                .into_any_element()],
            Some(Err(error)) => vec![div()
                .debug_selector(|| "replication-detect-error".into())
                .text_size(px(11.5))
                .text_color(theme::danger())
                .child(error.clone())
                .into_any_element()],
            Some(Ok(detection)) => self.detection_detail(detection),
        }
    }

    fn detection_detail(&self, detection: &Detection) -> Vec<AnyElement> {
        let mut rows: Vec<AnyElement> = Vec::new();
        if detection.edges.is_empty() {
            rows.push(
                div()
                    .debug_selector(|| "replication-no-edges".into())
                    .text_size(px(11.5))
                    .text_color(theme::text_muted())
                    .child(t!("replication.no_links"))
                    .into_any_element(),
            );
        }
        for edge in &detection.edges {
            // One pill per credential that saw this link; the tooltip names the connections.
            let mut pills: Vec<(&str, Vec<&Target>)> = Vec::new();
            for id in &edge.variants {
                let Some(target) = self.targets.iter().find(|target| target.connection_id == id.connection_id) else {
                    continue;
                };
                let label = if target.user.is_empty() { target.name.as_str() } else { target.user.as_str() };
                match pills.iter_mut().find(|(name, _)| *name == label) {
                    Some((_, targets)) => targets.push(target),
                    None => pills.push((label, vec![target])),
                }
            }
            rows.push(
                div()
                    .debug_selector(|| "replication-edge".into())
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.5))
                            .child(format!(
                                "{} → {} · {} · {}",
                                self.node_label(&edge.publisher),
                                self.node_label(&edge.subscriber),
                                edge.subscription,
                                via_text(edge.via)
                            )),
                    )
                    .children(pills.into_iter().enumerate().map(|(pill_index, (label, targets))| {
                        let names = targets.iter().map(|target| target.name.as_str()).collect::<Vec<_>>().join(", ");
                        div()
                            .id(("replication-pill", pill_index))
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(theme::text_muted())
                            .text_size(px(10.0))
                            .text_color(theme::text_muted())
                            .child(label.to_string())
                            .tooltip(move |window, cx| Tooltip::new(names.clone()).build(window, cx))
                    }))
                    .into_any_element(),
            );
        }
        if let Some(topology) = detection.topology {
            rows.push(
                div()
                    .debug_selector(|| "replication-topology".into())
                    .text_size(px(11.5))
                    .child(format!("{}: {}", t!("replication.topology"), topology_text(topology)))
                    .into_any_element(),
            );
        }
        for (node, subscription) in &detection.unmatched {
            rows.push(alert_row(
                theme::warning(),
                format!("{}: {} · {}", t!("replication.unmatched"), self.node_label(node), subscription),
                None,
            ));
        }
        for warning in &detection.warnings {
            rows.push(alert_row(theme::warning(), warning.clone(), None));
        }
        for note in &self.notes {
            rows.push(div().text_size(px(11.0)).text_color(theme::text_muted()).child(note.clone()).into_any_element());
        }
        rows
    }
}

/// The app's section title (connection_overview's idiom): small, semibold, muted.
fn section_title(title: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(11.0))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::text_muted())
        .child(title.into())
}

/// A section header in the app's idiom: the muted title on the left, the section's
/// action button on the right.
fn section_header(title: impl Into<SharedString>, action: AnyElement) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(div().flex_1().min_w_0().child(section_title(title)))
        .child(action)
        .into_any_element()
}

/// The app's standard info card (connection_overview's idiom): a rounded, bordered
/// surface whose rows are separated by dividers.
fn card(rows: Vec<AnyElement>) -> Div {
    let count = rows.len();
    div()
        .flex()
        .flex_col()
        .rounded(px(6.0))
        .border_1()
        .border_color(theme::border())
        .bg(theme::surface())
        .children(rows.into_iter().enumerate().map(|(index, row)| {
            div()
                .px(px(12.0))
                .py(px(6.0))
                .when(index + 1 < count, |row| row.border_b_1().border_color(theme::divider()))
                .child(row)
        }))
}

/// A warning or critical row with the app's alert icon (connection_overview's idiom).
pub(in crate::app) fn alert_row(color: gpui::Rgba, text: impl Into<SharedString>, selector: Option<&'static str>) -> AnyElement {
    let row = div()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(Icon::new(IconName::TriangleAlert).text_color(color))
        .child(div().flex_1().min_w_0().text_size(px(11.5)).text_color(color).child(text.into()));
    match selector {
        Some(selector) => row.debug_selector(move || selector.into()).into_any_element(),
        None => row.into_any_element(),
    }
}

fn via_text(via: MatchVia) -> &'static str {
    match via {
        MatchVia::ConninfoExact => tstatic!("replication.via_conninfo"),
        MatchVia::ConninfoHostDb => tstatic!("replication.via_conninfo_host"),
        MatchVia::SlotName => tstatic!("replication.via_slot"),
        MatchVia::SenderAddr => tstatic!("replication.via_sender"),
    }
}

fn topology_text(topology: Topology) -> &'static str {
    match topology {
        Topology::FullMesh => tstatic!("replication.topology_full_mesh"),
        Topology::Ring => tstatic!("replication.topology_ring"),
        Topology::Custom => tstatic!("replication.topology_custom"),
    }
}
