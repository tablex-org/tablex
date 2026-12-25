//! The looks of the replication groups page's live discovery view and its cards.
//! Everything standard is a `gpui-component` control; the statements behind the
//! views are the constant reads of [`super::checks`] and [`super::discover`].
//! Headless tests find the controls by their `debug_selector`s. The layout follows
//! the app's own idiom (connection_overview): a muted semibold section title with
//! its action button, then a rounded, bordered surface card whose rows are separated
//! by dividers, and alert icons on the warning rows.

use gpui::{AnyElement, Div, SharedString};
use gpui_component::{Icon, IconName};

use super::discover::MatchVia;
use super::model::Topology;
use super::super::*;

/// The app's standard info card (connection_overview's idiom): a rounded, bordered
/// surface whose rows are separated by dividers.
pub(in crate::app) fn card(rows: Vec<AnyElement>) -> Div {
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

pub(in crate::app) fn via_text(via: MatchVia) -> &'static str {
    match via {
        MatchVia::ConninfoExact => tstatic!("replication.via_conninfo"),
        MatchVia::ConninfoHostDb => tstatic!("replication.via_conninfo_host"),
        MatchVia::SlotName => tstatic!("replication.via_slot"),
        MatchVia::SenderAddr => tstatic!("replication.via_sender"),
    }
}

pub(in crate::app) fn topology_text(topology: Topology) -> &'static str {
    match topology {
        Topology::FullMesh => tstatic!("replication.topology_full_mesh"),
        Topology::Ring => tstatic!("replication.topology_ring"),
        Topology::Custom => tstatic!("replication.topology_custom"),
    }
}
