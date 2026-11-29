//! The "Agent access" choice shared by the connection dialog (a connection's own setting) and the
//! Settings page (a connection type's default): the levels as `Select` items, each with its
//! one-line explanation in the dropdown. The levels, their ids and the policy live in
//! `engine-connect::profile` (`engine-agent` computes the effective level).

use crate::theme;
use engine_connect::profile::AgentLevel;
use gpui::{div, px, App, AppContext, Entity, IntoElement, ParentElement, SharedString, Styled, Window};
use gpui_component::select::{SelectItem, SelectState};
use gpui_component::IndexPath;

/// The label of `level` in the interface language (the Settings text of the option).
pub fn level_label(level: AgentLevel) -> std::borrow::Cow<'static, str> {
    crate::i18n::lookup_or(
        &format!("settings.item.ai.agent_access.options.{}", level.id()),
        level.label(),
    )
}

/// The one-line explanation of `level` in the interface language.
pub fn level_description(level: AgentLevel) -> std::borrow::Cow<'static, str> {
    match level {
        AgentLevel::Off => t!("assistant.level_off_description"),
        AgentLevel::Schema => t!("assistant.level_schema_description"),
        AgentLevel::Read => t!("assistant.level_read_description"),
        AgentLevel::ReadWrite => t!("assistant.level_read_write_description"),
    }
}

/// One level as a `Select` row: the label alone in the closed control, label and explanation in the list.
#[derive(Clone)]
pub struct AgentChoice {
    level: AgentLevel,
}

impl AgentChoice {
    pub fn list(levels: &[AgentLevel]) -> Vec<Self> {
        levels.iter().map(|level| Self { level: *level }).collect()
    }
}

impl SelectItem for AgentChoice {
    type Value = AgentLevel;

    fn title(&self) -> SharedString {
        level_label(self.level).into_owned().into()
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(1.0))
            .child(div().text_size(px(13.0)).text_color(theme::text()).child(level_label(self.level)))
            .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(level_description(self.level)))
    }

    fn value(&self) -> &AgentLevel {
        &self.level
    }
}

/// A `Select` over `levels` showing `selected` (`None`: nothing chosen, e.g. a hand-edited level
/// the list does not offer).
pub fn agent_select(
    levels: &[AgentLevel],
    selected: Option<AgentLevel>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SelectState<Vec<AgentChoice>>> {
    let row = selected.and_then(|level| levels.iter().position(|offered| *offered == level));
    cx.new(|cx| SelectState::new(AgentChoice::list(levels), row.map(|row| IndexPath::default().row(row)), window, cx))
}
