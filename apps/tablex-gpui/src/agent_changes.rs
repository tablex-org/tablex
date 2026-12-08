//! The "Ask before agent changes" choice shared by the Connection Types editor (a type's level), the
//! connection dialog (a connection's own level) and the sidebar folder menu (a folder's level): the
//! levels as `Select` items, each with its one-line explanation in the dropdown, plus "Default"
//! (nothing stored). The levels, their ids and how they resolve live in `engine-connect::profile`
//! and `engine-agent::policy`. `Never` is shown but disabled while the item is told the connection
//! is of a production type, and a stored `never` there still resolves to `dangerous`.

use crate::theme;
use engine_connect::profile::{approval_of, ApprovalLevel};
use gpui::prelude::FluentBuilder;
use gpui::{
    div, px, App, AppContext, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window,
};
use gpui_component::select::{SelectItem, SelectState};
use gpui_component::IndexPath;
use std::cell::Cell;
use std::rc::Rc;

/// `None` is "Default": nothing stored, the next layer applies.
pub type Level = Option<ApprovalLevel>;

pub fn level_label(level: Level) -> std::borrow::Cow<'static, str> {
    match level {
        None => t!("agent_changes.default"),
        Some(level) => crate::i18n::lookup(&format!("agent_changes.{}", level.id())),
    }
}

/// Where a dropdown sits: what "Default" follows there. A connection follows its folder, then its type,
/// then Settings → AI; a type follows Settings → AI.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Connection,
    Type,
}

pub fn level_description(level: Level, scope: Scope) -> std::borrow::Cow<'static, str> {
    match level {
        None if scope == Scope::Type => t!("agent_changes.default_description_type"),
        None => t!("agent_changes.default_description_connection"),
        Some(level) => crate::i18n::lookup(&format!("agent_changes.{}_description", level.id())),
    }
}

/// The choices of one control: Default and the four levels, in that order.
pub const LEVELS: [Level; 5] = [
    None,
    Some(ApprovalLevel::Every),
    Some(ApprovalLevel::SchemaAndDangerous),
    Some(ApprovalLevel::Dangerous),
    Some(ApprovalLevel::Never),
];

/// One level as a `Select` row: the label alone in the closed control, label and explanation in the
/// list. `never` is disabled (with the reason as its explanation) while `production` is set; the flag
/// is shared with the dialog, whose type may change while it is open.
#[derive(Clone)]
pub struct ChangesChoice {
    level: Level,
    scope: Scope,
    production: Rc<Cell<bool>>,
}

impl ChangesChoice {
    fn blocked(&self) -> bool {
        self.level == Some(ApprovalLevel::Never) && self.production.get()
    }
}

impl SelectItem for ChangesChoice {
    type Value = Level;

    fn title(&self) -> SharedString {
        level_label(self.level).into_owned().into()
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let note = if self.blocked() { t!("agent_changes.never_production") } else { level_description(self.level, self.scope) };
        div()
            .id(("agent-changes-item", self.level.map_or(0, |level| level as usize + 1)))
            .flex()
            .flex_col()
            .gap(px(1.0))
            // The list truncates its rows to one line and gives every row the height of one; the explanation
            // ends with what matters, so it wraps over two lines and every row is two lines tall.
            .h(px(60.0))
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .child(div().text_size(px(13.0)).text_color(theme::text()).child(level_label(self.level)))
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).line_clamp(2).child(note.clone()))
            .when(self.blocked(), |this| {
                this.opacity(0.5).tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(t!("agent_changes.never_production").into_owned())
                        .build(window, cx)
                })
            })
    }

    fn value(&self) -> &Level {
        &self.level
    }

    fn disabled(&self) -> bool {
        self.blocked()
    }
}

/// The text a stored level reads as, for the selected row: an id nobody knows is `every`.
pub fn level_of(stored: Option<&str>) -> Level {
    approval_of(stored)
}

/// A `Select` over [`LEVELS`] showing `selected`.
pub fn changes_select(
    selected: Level,
    scope: Scope,
    production: Rc<Cell<bool>>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SelectState<Vec<ChangesChoice>>> {
    let items: Vec<ChangesChoice> =
        LEVELS.iter().map(|level| ChangesChoice { level: *level, scope, production: production.clone() }).collect();
    let row = LEVELS.iter().position(|level| *level == selected).unwrap_or(0);
    cx.new(|cx| SelectState::new(items, Some(IndexPath::default().row(row)), window, cx))
}
