//! The controls for the next step of an update, shown in the banner and on the System tab.

use eframe::egui;

use crate::settings_ui::bar;
use crate::update_check::State;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Download,
    Cancel,
    Install,
}

/// `heading` shares the button's line. `connected`: the browser, when the app knows of one.
/// `unsaved`: the form has edits, which installing would throw away.
pub fn step(
    ui: &mut egui::Ui,
    heading: Option<&str>,
    state: &State,
    connected: Option<&str>,
    unsaved: bool,
) -> Option<Action> {
    let mut action = None;
    // Each button has its own id: a press that began on one must never release on another.
    let mut button = |ui: &mut egui::Ui, enabled: bool, label: &str, on_click: Action| {
        ui.push_id(label, |ui| {
            if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                action = Some(on_click);
            }
        });
    };
    let title = |ui: &mut egui::Ui| {
        if let Some(heading) = heading {
            ui.strong(heading);
        }
    };
    match state {
        State::Available(_) => {
            bar(ui, |ui| {
                title(ui);
                button(ui, true, "Download", Action::Download);
            });
            // Without a heading this is the System tab, which says it below.
            if heading.is_some() {
                ui.weak(if cfg!(windows) {
                    "Nothing installs until you press Install now."
                } else {
                    "Installing is only done on Windows."
                });
            }
        }
        State::Downloading(release, done) => {
            bar(ui, |ui| {
                title(ui);
                button(ui, true, "Cancel", Action::Cancel);
            });
            let fraction = (*done as f32 / release.size.max(1) as f32).clamp(0.0, 1.0);
            ui.add(egui::ProgressBar::new(fraction).text(format!(
                "{:.1} of {:.1} MB",
                *done as f64 / 1e6,
                release.size as f64 / 1e6
            )));
        }
        State::Ready(..) if cfg!(windows) => {
            // As tall as the row Cancel was on, so that Install now starts below where it was:
            // the download can finish as Cancel is pressed.
            bar(ui, |ui| {
                ui.strong(heading.unwrap_or("Downloaded and verified."));
            });
            let who = match connected {
                Some(name) => format!("{name:?}"),
                None => "any connected browser".to_string(),
            };
            ui.label(format!(
                "Stops hosting, disconnects {who} and restarts the app."
            ));
            if unsaved {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "Save or Undo your settings changes first",
                );
            }
            bar(ui, |ui| {
                button(ui, !unsaved, "Install now", Action::Install)
            });
        }
        State::Ready(..) => {
            title(ui);
            ui.weak("Downloaded. Installing is only done on Windows.");
        }
        State::Idle | State::Checking | State::UpToDate | State::Failed(_) => {}
    }
    action
}

#[cfg(test)]
mod tests {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    use super::*;
    use crate::update_check::fake::release;

    /// The action from clicking `button` in the controls for `state`.
    fn click(state: State, unsaved: bool, button: &'static str) -> Option<Action> {
        let mut harness = Harness::new_ui_state(
            move |ui, got: &mut Option<Action>| {
                if let Some(action) = step(ui, None, &state, None, unsaved) {
                    *got = Some(action);
                }
            },
            None,
        );
        harness.get_by_label(button).click();
        harness.run();
        *harness.state()
    }

    #[cfg(windows)]
    fn ready() -> State {
        State::Ready(release(), "setup.exe".into())
    }

    #[test]
    fn a_release_can_be_downloaded_and_a_download_cancelled() {
        let available = State::Available(release());
        assert_eq!(click(available, true, "Download"), Some(Action::Download));
        let downloading = State::Downloading(release(), 1_000_000);
        assert_eq!(click(downloading, true, "Cancel"), Some(Action::Cancel));
    }

    #[cfg(windows)]
    #[test]
    fn unsaved_edits_hold_back_install_now() {
        assert_eq!(click(ready(), false, "Install now"), Some(Action::Install));
        assert_eq!(click(ready(), true, "Install now"), None);
        let state = ready();
        let harness = Harness::new_ui(move |ui| {
            step(ui, None, &state, None, true);
        });
        harness.get_by_label("Save or Undo your settings changes first");
    }

    #[cfg(windows)]
    #[test]
    fn installing_says_who_it_disconnects() {
        for (connected, text) in [
            (
                Some("Sam's phone"),
                "Stops hosting, disconnects \"Sam's phone\" and restarts the app.",
            ),
            (
                None,
                "Stops hosting, disconnects any connected browser and restarts the app.",
            ),
        ] {
            let state = ready();
            let harness = Harness::new_ui(move |ui| {
                step(ui, None, &state, connected, false);
            });
            harness.get_by_label(text);
        }
    }
}
