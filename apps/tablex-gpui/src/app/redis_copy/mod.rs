//! "Copy to Database…" of a Redis key, a namespace or a database: the keys go to another database of the same server, or to another open
//! Redis connection. The dialog asks where to and what happens to a key that is there, then shows how far it is. Both sides are read and
//! written on sessions of their own, so the browser and the console of the connections stay usable.

mod job;

use std::sync::Arc;

use engine_driver_api::Capability;
use gpui::{SharedString, WeakEntity};
use gpui_component::select::{Select, SelectState};
use gpui_component::IndexPath;

use super::*;
pub(in crate::app) use job::{Counts, End, Job, Keys, Progress};

/// How often the counts are drawn while it runs.
const TICK: std::time::Duration = std::time::Duration::from_millis(150);

/// Where the keys are.
#[derive(Debug, Clone)]
pub(in crate::app) struct CopySource {
    pub(in crate::app) connection: String,
    pub(in crate::app) db: String,
    pub(in crate::app) keys: Keys,
}

enum Phase {
    Form,
    Running(Arc<Progress>),
    Done(Counts, End),
}

type Choice = gpui::Entity<SelectState<Vec<SharedString>>>;

pub(in crate::app) struct RedisCopyDialog {
    root: WeakEntity<AppRoot>,
    source: CopySource,
    /// What is copied, in words.
    what: String,
    /// The open Redis connections: id and name.
    targets: Vec<(String, SharedString)>,
    target: Choice,
    db: gpui::Entity<InputState>,
    exists: Choice,
    error: Option<String>,
    /// The connection whose question ("this is Production") is on screen: the next press copies.
    asked: Option<(String, String)>,
    phase: Phase,
}

/// The database a copy goes to before one is chosen: the same number on another server, the next one on the same.
fn first_db(from: &str, same_connection: bool) -> String {
    if !same_connection {
        return from.to_owned();
    }
    from.parse::<u32>().map_or_else(|_| "0".to_owned(), |db| (db + 1).to_string())
}

impl RedisCopyDialog {
    fn running(&self) -> bool {
        matches!(self.phase, Phase::Running(_))
    }

    /// Starts the copy, or says why it cannot; `true`: there is nothing left to do here.
    fn submit(&mut self, cx: &mut Context<Self>) -> bool {
        match self.phase {
            Phase::Done(..) => return true,
            Phase::Running(_) => return false,
            Phase::Form => {}
        }
        self.error = None;
        cx.notify();
        let Some((target, _)) = self.target.read(cx).selected_index(cx).and_then(|index| self.targets.get(index.row)).cloned() else { return false };
        let db = self.db.read(cx).value().trim().to_owned();
        let Ok(number) = db.parse::<u32>() else {
            self.error = Some(t!("redis.copy_needs_a_database").into_owned());
            return false;
        };
        let db = number.to_string();
        if target == self.source.connection && db == self.source.db {
            self.error = Some(t!("redis.copy_same_database").into_owned());
            return false;
        }
        let overwrite = self.exists.read(cx).selected_index(cx).is_some_and(|index| index.row == 1);
        let asked = self.asked.as_ref().is_some_and(|(connection, _)| *connection == target);
        let job = Job { keys: self.source.keys.clone(), from: self.source.db.clone(), to: db, overwrite };
        let view = cx.entity();
        let started = self.root.update(cx, |root, cx| root.start_redis_copy(&self.source.connection, &target, job, asked, view, cx));
        match started {
            Ok(Ok(Started::Asks(subject))) => self.asked = Some((target, subject)),
            Ok(Ok(Started::Runs(progress))) => {
                self.phase = Phase::Running(progress);
                self.tick(cx);
            }
            Ok(Err(message)) => self.error = Some(message),
            Err(_) => return true,
        }
        false
    }

    fn tick(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(TICK).await;
            let running = this.update(cx, |this, cx| {
                cx.notify();
                this.running()
            });
            if !matches!(running, Ok(true)) {
                break;
            }
        })
        .detach();
    }

    fn finished(&mut self, end: End, cx: &mut Context<Self>) {
        if let Phase::Running(progress) = &self.phase {
            self.phase = Phase::Done(progress.counts(), end);
            cx.notify();
        }
    }

    fn render_form(&self) -> gpui::Div {
        let field = |label: String, selector: &'static str, control: gpui::AnyElement| {
            div().flex().flex_col().gap(px(4.0)).child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(label)).child(div().debug_selector(move || selector.into()).child(control))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(field(t!("redis.copy_to_connection").into_owned(), "redis-copy-target", Select::new(&self.target).into_any_element()))
            .child(field(t!("redis.copy_to_database").into_owned(), "redis-copy-db", Input::new(&self.db).into_any_element()))
            .child(field(t!("redis.copy_when_it_exists").into_owned(), "redis-copy-exists", Select::new(&self.exists).into_any_element()))
            .when(self.targets.len() == 1, |this| this.child(div().text_size(px(11.0)).text_color(theme::text_muted()).child(t!("redis.copy_connect_another"))))
            .when_some(self.asked.as_ref(), |this, (_, subject)| {
                this.child(div().debug_selector(|| "redis-copy-asks".into()).text_size(px(12.0)).text_color(theme::warning()).child(t!("redis.copy_asks", subject = subject)))
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(div().debug_selector(|| "redis-copy-error".into()).text_size(px(12.0)).text_color(theme::danger()).child(error))
            })
    }

    fn render_counts(&self, counts: &Counts) -> gpui::Div {
        let mut parts = vec![t!("redis.copy_copied", count = super::data_import::view::grouped(counts.copied)).into_owned()];
        if counts.skipped > 0 {
            parts.push(t!("redis.copy_skipped", count = super::data_import::view::grouped(counts.skipped)).into_owned());
        }
        if counts.failed > 0 {
            parts.push(t!("redis.copy_failed_count", count = super::data_import::view::grouped(counts.failed)).into_owned());
        }
        div().debug_selector(|| "redis-copy-counts".into()).text_size(px(13.0)).child(parts.join(" \u{00B7} "))
    }

    fn render_done(&self, counts: &Counts, end: &End) -> gpui::Div {
        let line = |text: String, color: gpui::Rgba| div().text_size(px(12.0)).text_color(color).child(text);
        let hidden = counts.failed.saturating_sub(counts.failures.len() as u64);
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(self.render_counts(counts))
            .when(*end == End::Stopped, |this| this.child(line(t!("redis.copy_stopped").into_owned(), theme::text_muted())))
            .when_some(if let End::Failed(error) = end { Some(error.clone()) } else { None }, |this, error| {
                this.child(line(t!("redis.copy_ended_early", error = error).into_owned(), theme::danger()).debug_selector(|| "redis-copy-ended".into()))
            })
            .when(counts.without_groups > 0, |this| this.child(line(t!("redis.copy_without_groups", count = counts.without_groups).into_owned(), theme::text_muted())))
            .children(counts.failures.iter().map(|(key, error)| line(format!("{key}: {error}"), theme::danger())))
            .when(hidden > 0, |this| this.child(line(t!("redis.copy_more_failures", count = hidden).into_owned(), theme::text_muted())))
    }
}

impl Render for RedisCopyDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let close = |label: String| {
            Button::new("redis-copy-close").label(label).compact().debug_selector(|| "redis-copy-close".into()).on_click(|_, window, cx| window.close_dialog(cx))
        };
        let buttons = div().flex().justify_end().gap(px(8.0));
        let (body, buttons) = match &self.phase {
            Phase::Form => {
                let copy = Button::new("redis-copy-start").debug_selector(|| "redis-copy-start".into()).compact().on_click(cx.listener(|this, _, _, cx| {
                    this.submit(cx);
                }));
                let copy = if self.asked.is_some() { copy.label(t!("redis.copy_anyway")).danger() } else { copy.label(t!("redis.copy")).primary() };
                (self.render_form(), buttons.child(close(t!("common.cancel").into_owned()).ghost()).child(copy))
            }
            Phase::Running(progress) => {
                let stopping = progress.is_stopping();
                let stop = progress.clone();
                let button = Button::new("redis-copy-stop")
                    .label(if stopping { t!("redis.copy_stopping") } else { t!("redis.copy_stop") })
                    .compact()
                    .disabled(stopping)
                    .debug_selector(|| "redis-copy-stop".into())
                    .on_click(cx.listener(move |_, _, _, cx| {
                        stop.stop();
                        cx.notify();
                    }));
                let counts = div().flex().items_center().gap(px(8.0)).child(gpui_component::spinner::Spinner::new().small()).child(self.render_counts(&progress.counts()));
                (counts, buttons.child(button))
            }
            Phase::Done(counts, end) => (self.render_done(counts, end), buttons.child(close(t!("redis.copy_close").into_owned()).primary())),
        };
        div().debug_selector(|| "redis-copy".into()).flex().flex_col().gap(px(12.0)).child(div().text_size(px(12.0)).child(self.what.clone())).child(body).child(buttons)
    }
}

enum Started {
    /// The settings of the target ask first: what it is ("Live (Production)").
    Asks(String),
    Runs(Arc<Progress>),
}

impl AppRoot {
    /// The open Redis connections, `first` before the others.
    fn redis_copy_targets(&self, source: &str) -> Vec<(String, SharedString)> {
        self.saved_connections
            .iter()
            .filter(|saved| saved.kind == ConnectionKind::Redis)
            .map(|saved| (saved.id.to_string(), SharedString::from(saved.name.clone())))
            .filter(|(id, _)| id == source || self.redis_panel_connected(id))
            .collect()
    }

    pub(in crate::app) fn open_redis_copy(&mut self, source: CopySource, window: &mut Window, cx: &mut Context<Self>) {
        let targets = self.redis_copy_targets(&source.connection);
        // Another server first: that is what the console cannot do.
        let chosen = targets.iter().position(|(id, _)| *id != source.connection).unwrap_or(0);
        let same = targets.get(chosen).is_none_or(|(id, _)| *id == source.connection);
        let what = match &source.keys {
            Keys::One(key) => t!("redis.copy_one", key = job::shown(key), db = source.db),
            Keys::Matching(filter) if filter.narrows() => t!("redis.copy_matching", filter = filter.summary(), db = source.db),
            Keys::Matching(_) => t!("redis.copy_all", db = source.db),
        }
        .into_owned();
        let row = |row: usize| Some(IndexPath::default().row(row));
        let target = cx.new(|cx| SelectState::new(targets.iter().map(|(_, name)| name.clone()).collect::<Vec<_>>(), row(chosen), window, cx));
        let exists = cx.new(|cx| SelectState::new(vec![SharedString::from(t!("redis.copy_keep").into_owned()), SharedString::from(t!("redis.copy_replace").into_owned())], row(0), window, cx));
        let db = cx.new(|cx| InputState::new(window, cx).default_value(first_db(&source.db, same)));
        let root = cx.entity().downgrade();
        let view = cx.new(|_| RedisCopyDialog { root, source, what, targets, target, db, exists, error: None, asked: None, phase: Phase::Form });
        window.open_dialog(cx, move |dialog, _, cx| {
            // While it runs only Stop ends it: a click beside the dialog must not.
            let running = view.read(cx).running();
            let enter = view.clone();
            dialog
                .title(t!("redis.copy_title"))
                .w(px(460.0))
                .overlay_closable(!running)
                .keyboard(!running)
                .close_button(!running)
                .child(view.clone())
                .on_ok(move |_, _, cx| enter.update(cx, |view, cx| view.submit(cx)))
        });
    }

    /// Checks both connections as they are now and starts the copy on a worker thread.
    fn start_redis_copy(&mut self, source: &str, target: &str, job: Job, asked: bool, view: gpui::Entity<RedisCopyDialog>, cx: &mut Context<Self>) -> Result<Started, String> {
        if let Some(message) = self.read_only_connection_message(target, &t!("redis.copy_writing_is")) {
            return Err(message);
        }
        let effective = self.effective_for(target);
        let production = effective.connection_type.as_ref().is_some_and(|ty| ty.is_production());
        if (production || effective.confirm_data_change || effective.confirm_execute) && !asked {
            return Ok(Started::Asks(self.connection_subject(target, &effective)));
        }
        let spec = |connection: &str| {
            if !self.redis_panel_connected(connection) {
                return Err(t!("redis.connection_closed").into_owned());
            }
            let saved = self.saved_connections.iter().find(|saved| saved.matches_id(connection)).ok_or_else(|| t!("redis.connection_gone").into_owned())?;
            self.secondary_session_spec_needing(saved, connection, Capability::QueryRedisCopy, &t!("redis.copy_old_driver"))
        };
        let (from, to) = (spec(source)?, spec(target)?);
        let progress = Arc::new(Progress::default());
        let shared = progress.clone();
        let db = job.to.clone();
        let work = cx.background_executor().spawn(async move {
            smol::unblock(move || {
                let mut source = match job::DriverStore::open(from) {
                    Ok(store) => store,
                    Err(error) => return End::Failed(error),
                };
                match job::DriverStore::open(to) {
                    Ok(mut target) => job::run(&mut source, &mut target, &job, &shared),
                    Err(error) => End::Failed(error),
                }
            })
            .await
        });
        let target = target.to_owned();
        cx.spawn(async move |this, cx| {
            let end = work.await;
            let _ = this.update(cx, |this, cx| {
                if let End::Failed(error) = &end {
                    this.report_error(Area::Mutation, Some(&target), error);
                }
                view.update(cx, |view, cx| view.finished(end, cx));
                #[cfg(test)]
                if let Phase::Done(counts, _) = &view.read(cx).phase {
                    this.last_redis_copy = Some(counts.clone());
                }
                this.reload_redis_database(&target, &db, cx);
                this.refresh_redis_database_tabs(&target, &db, cx);
            });
        })
        .detach();
        Ok(Started::Runs(progress))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_copy_goes_to_the_same_number_elsewhere_and_to_the_next_one_here() {
        assert_eq!(super::first_db("3", false), "3");
        assert_eq!(super::first_db("3", true), "4");
        assert_eq!(super::first_db("x", true), "0");
    }
}
