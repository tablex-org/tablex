//! The four controls of a time zone conversion (unit, "read a value without an offset as", target
//! zone, pattern) as official `Select`s, shared by the cell details' "Date/time → time zone"
//! preview and the per-column format dialog. The zone pickers are searchable lists of every IANA
//! zone; the values live in one [`TimeFormat`] the selects write to.

use super::*;
use crate::time_zone::{Pattern, TimeFormat, Unit, ZoneChoices};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use gpui::SharedString;
use gpui_component::IndexPath;
use std::cell::RefCell;
use std::rc::Rc;

type ZoneSelect = SelectState<SearchableVec<SharedString>>;
type ListSelect = SelectState<Vec<SharedString>>;

pub(super) fn unit_label(unit: Unit) -> SharedString {
    SharedString::from(match unit {
        Unit::Auto => t!("time_zone.unit_auto"),
        Unit::Seconds => t!("time_zone.unit_seconds"),
        Unit::Millis => t!("time_zone.unit_millis"),
        Unit::Micros => t!("time_zone.unit_micros"),
        Unit::Nanos => t!("time_zone.unit_nanos"),
    }
    .to_string())
}

pub(super) fn pattern_label(pattern: Pattern) -> SharedString {
    SharedString::from(match pattern {
        Pattern::Iso => t!("time_zone.pattern_iso"),
        Pattern::DateTime => t!("time_zone.pattern_date_time"),
        Pattern::DateTimeMillis => t!("time_zone.pattern_date_time_millis"),
        Pattern::DateTimeOffset => t!("time_zone.pattern_date_time_offset"),
        Pattern::DateTimeZone => t!("time_zone.pattern_date_time_zone"),
        Pattern::Source => t!("time_zone.as_returned"),
    }
    .to_string())
}

/// The controls and the format they edit.
pub(in crate::app) struct TimeFormatForm {
    pub(in crate::app) format: Rc<RefCell<TimeFormat>>,
    unit: gpui::Entity<ListSelect>,
    read_as: gpui::Entity<ZoneSelect>,
    target: gpui::Entity<ZoneSelect>,
    pattern: gpui::Entity<ListSelect>,
}

impl TimeFormatForm {
    pub(in crate::app) fn new<T: 'static>(initial: &TimeFormat, window: &mut Window, cx: &mut Context<T>) -> Self {
        let format = Rc::new(RefCell::new(initial.clone()));
        let zones = Rc::new(ZoneChoices::new(false));
        let units: Vec<Unit> = Unit::ALL.to_vec();
        let unit = cx.new(|cx| {
            SelectState::new(
                units.iter().map(|unit| unit_label(*unit)).collect::<Vec<_>>(),
                units.iter().position(|unit| *unit == initial.unit).map(|row| IndexPath::default().row(row)),
                window,
                cx,
            )
        });
        cx.subscribe(&unit, {
            let format = format.clone();
            move |_, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Some(unit) = Unit::ALL.into_iter().find(|unit| unit_label(*unit) == *label) {
                        format.borrow_mut().unit = unit;
                        cx.notify();
                    }
                }
            }
        })
        .detach();
        let pattern = cx.new(|cx| {
            SelectState::new(
                Pattern::CHOICES.iter().map(|pattern| pattern_label(*pattern)).collect::<Vec<_>>(),
                Pattern::CHOICES
                    .iter()
                    .position(|pattern| *pattern == initial.pattern)
                    .map(|row| IndexPath::default().row(row)),
                window,
                cx,
            )
        });
        cx.subscribe(&pattern, {
            let format = format.clone();
            move |_, _, event: &SelectEvent<Vec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Some(pattern) = Pattern::CHOICES.into_iter().find(|pattern| pattern_label(*pattern) == *label) {
                        format.borrow_mut().pattern = pattern;
                        cx.notify();
                    }
                }
            }
        })
        .detach();
        let zone_select = |chosen: &crate::time_zone::Zone, window: &mut Window, cx: &mut Context<T>| {
            let row = zones.index_of(chosen);
            cx.new(|cx| {
                SelectState::new(
                    SearchableVec::new(zones.labels.clone()),
                    row.map(|row| IndexPath::default().row(row)),
                    window,
                    cx,
                )
                .searchable(true)
            })
        };
        let read_as = zone_select(&initial.read_as, window, cx);
        cx.subscribe(&read_as, {
            let (format, zones) = (format.clone(), zones.clone());
            move |_, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Some(zone) = zones.zone_of(label) {
                        format.borrow_mut().read_as = zone.clone();
                        cx.notify();
                    }
                }
            }
        })
        .detach();
        let target = zone_select(&initial.target, window, cx);
        cx.subscribe(&target, {
            let (format, zones) = (format.clone(), zones.clone());
            move |_, _, event: &SelectEvent<SearchableVec<SharedString>>, cx| {
                if let SelectEvent::Confirm(Some(label)) = event {
                    if let Some(zone) = zones.zone_of(label) {
                        format.borrow_mut().target = zone.clone();
                        cx.notify();
                    }
                }
            }
        })
        .detach();
        Self { format, unit, read_as, target, pattern }
    }

    /// The controls under `prefix` (their debug selectors are `<prefix>-unit`, `-read-as`, `-target`,
    /// `-pattern`, and each select's own `<prefix>-<name>-select`); the unit and the read-as zone only where the value needs them.
    pub(in crate::app) fn controls(&self, prefix: &'static str, show_unit: bool, show_read_as: bool) -> AnyElement {
        let labelled = |selector: &'static str, label: SharedString, select: AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .debug_selector(move || format!("{prefix}-{selector}"))
                .child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label))
                .child(div().debug_selector(move || format!("{prefix}-{selector}-select")).child(select))
        };
        let zone_picker = |state: &gpui::Entity<ZoneSelect>| {
            Select::new(state)
                .small()
                .w_full()
                .search_placeholder(t!("time_zone.search"))
                .menu_max_h(px(280.0))
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .when(show_unit, |this| {
                this.child(labelled(
                    "unit",
                    t!("time_zone.unit").to_string().into(),
                    Select::new(&self.unit).small().w_full().into_any_element(),
                ))
            })
            .when(show_read_as, |this| {
                this.child(labelled("read-as", t!("time_zone.read_as").to_string().into(), zone_picker(&self.read_as)))
            })
            .child(labelled("target", t!("time_zone.target").to_string().into(), zone_picker(&self.target)))
            .child(labelled(
                "pattern",
                t!("time_zone.pattern").to_string().into(),
                Select::new(&self.pattern).small().w_full().into_any_element(),
            ))
            .into_any_element()
    }
}
