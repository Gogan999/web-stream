//! The window's layout (tabs, save bar, scrolling page) and the settings on each tab.
//!
//! Kept apart from the app so tests can drive it without a host, the registry or the network: what
//! needs those comes in through [`Shell`].
//!
//! Every setting is at most three clicks from being saved (tab, control, Save), so none sits behind
//! a combo box or a collapsing header, and a control that another one switches off stays editable.

use std::path::PathBuf;

use eframe::egui::{self, Color32, RichText};

use crate::settings::{CODECS, GAMEPADS, QUALITIES, Settings, TUNNELS};
use crate::update_check;

const LABEL_WIDTH: f32 = 110.0;
const FIELD_WIDTH: f32 = 300.0;
/// Device and display lists scroll beyond this.
const LIST_HEIGHT: f32 = 110.0;

/// How tall the tabs and main buttons are.
const BUTTON_HEIGHT: f32 = 30.0;

/// Gives the main buttons added after this a larger target.
pub fn tall(ui: &mut egui::Ui) {
    let spacing = ui.spacing_mut();
    spacing.interact_size.y = BUTTON_HEIGHT;
    spacing.button_padding.x = 7.0;
}

/// A row of main buttons, with any text beside them lined up.
pub fn bar(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    ui.scope(|ui| {
        tall(ui);
        ui.horizontal_wrapped(add);
    });
}

pub fn display_label(id: u32, width: u32, height: u32, primary: bool) -> String {
    let primary = if primary { " (primary)" } else { "" };
    format!("Display {}: {width}x{height}{primary}", id + 1)
}

fn codec_label(value: &str) -> &str {
    match value {
        "h264" => "H.264",
        "h265" => "H.265",
        "av1" => "AV1",
        other => other,
    }
}

fn quality_label(value: &str) -> &str {
    match value {
        "speed" => "Speed",
        "balanced" => "Balanced",
        "clarity" => "Clarity",
        "source" => "Source",
        other => other,
    }
}

/// Green that reads on either theme.
pub fn good_color(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::GREEN
    } else {
        Color32::from_rgb(0, 120, 40)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tab {
    #[default]
    Home,
    Video,
    AudioInput,
    Access,
    Network,
    System,
}

impl Tab {
    pub const ALL: [Self; 6] = [
        Self::Home,
        Self::Video,
        Self::AudioInput,
        Self::Access,
        Self::Network,
        Self::System,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Video => "Video",
            Self::AudioInput => "Audio & input",
            Self::Access => "Access",
            Self::Network => "Network",
            Self::System => "System",
        }
    }
}

/// What the settings depend on outside the form.
#[derive(Debug, Clone, Copy, Default)]
pub struct Env {
    /// The Windows service is installed: it hosts instead of this app.
    pub service: bool,
    /// This app's own host is running.
    pub hosting: bool,
    /// This build can update itself from its source tree.
    pub from_source: bool,
}

/// What a click in the form asks of the app.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The draft was saved and now is [`Form::saved`].
    Saved,
    /// Already saved.
    Upnp(bool),
    /// Not done yet: the app changes it and sets [`Form::autostart`].
    Autostart(bool),
    /// For the activity log.
    Log(String),
}

pub struct Form {
    pub tab: Tab,
    /// What the host was last started with.
    pub saved: Settings,
    /// What the form shows.
    pub draft: Settings,
    pub data_dir: PathBuf,
    /// (id, label, the system's name for it).
    pub displays: Vec<(u32, String, String)>,
    /// Playback devices, for game audio and the browser mic.
    pub audio_devices: Vec<String>,
    pub error: Option<String>,
    /// `None` where starting with the system isn't offered.
    pub autostart: Option<bool>,
    pub update_prefs: update_check::Prefs,
}

impl Form {
    pub fn new(
        settings: Settings,
        data_dir: PathBuf,
        displays: Vec<(u32, String, String)>,
        audio_devices: Vec<String>,
    ) -> Self {
        Self {
            tab: Tab::default(),
            draft: settings.clone(),
            saved: settings,
            update_prefs: update_check::Prefs::load(&data_dir),
            data_dir,
            displays,
            audio_devices,
            error: None,
            autostart: None,
        }
    }

    /// Checks and saves the form; true if it was saved.
    pub fn save(&mut self) -> bool {
        if let Err(e) = self.draft.serve_options() {
            self.error = Some(format!("{e:#}"));
            return false;
        }
        if let Err(e) = self.draft.save(&self.data_dir) {
            self.error = Some(format!("could not save the settings: {e:#}"));
            return false;
        }
        self.draft.tunnel_token.clear();
        self.error = None;
        self.saved = self.draft.clone();
        true
    }

    /// Changes one setting that applies at once and saves it, leaving unsaved edits in the form as
    /// they are.
    pub fn save_one(&mut self, change: impl Fn(&mut Settings)) -> anyhow::Result<()> {
        change(&mut self.saved);
        change(&mut self.draft);
        self.saved.save(&self.data_dir)
    }

    fn needs_bar(&self) -> bool {
        self.draft != self.saved || self.error.is_some()
    }

    fn save_bar(&mut self, ui: &mut egui::Ui, env: Env) -> Option<Event> {
        let mut event = None;
        if let Some(e) = &self.error {
            // Option errors go on to list every host flag, which would push Save off the window.
            let headline = e.split("\n\n").next().unwrap_or(e);
            ui.colored_label(ui.visuals().error_fg_color, headline);
        }
        if self.draft == self.saved {
            bar(ui, |ui| {
                if ui.button("Dismiss").clicked() {
                    self.error = None;
                }
            });
            return None;
        }
        let (label, hover, effect) = if env.service {
            (
                "Save and apply to the service",
                "Reinstalls the service with these settings and restarts it (an administrator \
                 prompt, unless this app runs as one)",
                "Saving restarts the service.",
            )
        } else if env.hosting {
            (
                "Save and restart",
                "Restarts the host with these settings",
                "Saving disconnects the browser.",
            )
        } else {
            (
                "Save",
                "The host is stopped: the settings apply when it starts",
                "",
            )
        };
        bar(ui, |ui| {
            if ui.button(label).on_hover_text(hover).clicked() && self.save() {
                event = Some(Event::Saved);
            }
            if ui.button("Undo").clicked() {
                self.draft = self.saved.clone();
                self.error = None;
            }
            ui.strong("Unsaved changes");
        });
        if !effect.is_empty() {
            ui.weak(effect);
        }
        event
    }

    fn tab_ui(&mut self, ui: &mut egui::Ui, env: Env, events: &mut Vec<Event>) {
        match self.tab {
            Tab::Home => {}
            Tab::Video => self.video_ui(ui),
            Tab::AudioInput => self.audio_input_ui(ui),
            Tab::Access => self.access_ui(ui, env),
            Tab::Network => self.network_ui(ui, events),
            Tab::System => self.system_ui(ui, env, events),
        }
    }

    fn video_ui(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        row(ui, "Display", |ui, _| {
            let mut choices = vec![(None, "Primary".to_string(), "Primary".to_string())];
            choices.extend(
                self.displays
                    .iter()
                    .map(|(i, label, name)| (Some(*i), label.clone(), name.clone())),
            );
            if let Some(id) = d.display
                && !self.displays.iter().any(|(i, ..)| *i == id)
            {
                let label = format!("Display {}", id + 1);
                choices.push((d.display, label.clone(), label));
            }
            radio_list(ui, "display", &mut d.display, choices);
        });
        row(ui, "Codec", |ui, _| {
            segments(
                ui,
                &mut d.codec,
                CODECS.iter().map(|c| (c.to_string(), codec_label(c))),
            );
            ui.weak("How video is compressed. H.265 and AV1 look better at the same bitrate.");
        });
        row(ui, "Quality", |ui, _| {
            segments(
                ui,
                &mut d.quality,
                QUALITIES.iter().map(|q| (q.to_string(), quality_label(q))),
            );
            ui.weak("Speed: least delay. Clarity: more detail. Source: best for text.");
        });
        row(ui, "Width", |ui, label| {
            ui.add(egui::DragValue::new(&mut d.width).range(320..=7680))
                .labelled_by(label);
        });
        row(ui, "Height", |ui, label| {
            ui.add(egui::DragValue::new(&mut d.height).range(180..=4320))
                .labelled_by(label);
        });
        row(ui, "Frame rate", |ui, label| {
            ui.add(
                egui::DragValue::new(&mut d.fps)
                    .range(1..=240)
                    .suffix(" fps"),
            )
            .labelled_by(label);
        });
        row(ui, "Bitrate cap", |ui, label| {
            ui.add(
                egui::DragValue::new(&mut d.kbps)
                    .range(500..=200_000)
                    .speed(100)
                    .suffix(" kbps"),
            )
            .labelled_by(label);
            ui.weak("Most data per second the video may use.");
        });
    }

    fn audio_input_ui(&mut self, ui: &mut egui::Ui) {
        let d = &mut self.draft;
        row(ui, "Game audio", |ui, _| {
            ui.checkbox(&mut d.game_audio, "Send game audio");
        });
        row(ui, "Capture from", |ui, _| {
            device_list(
                ui,
                "audio-device",
                &mut d.audio_device,
                ("", "Default output"),
                &self.audio_devices,
            );
            unused(ui, d.game_audio, "game audio");
        });
        row(ui, "Audio bitrate", |ui, label| {
            ui.add(
                egui::DragValue::new(&mut d.audio_kbps)
                    .range(32..=510)
                    .suffix(" kbps"),
            )
            .labelled_by(label);
            ui.weak("192 kbps and up is hard to tell from the original.");
            unused(ui, d.game_audio, "game audio");
        });
        row(ui, "Audio frames", |ui, _| {
            segments(
                ui,
                &mut d.audio_frame_ms,
                [(10, "10 ms (lowest delay)"), (20, "20 ms (better sound)")].into_iter(),
            );
            unused(ui, d.game_audio, "game audio");
        });
        ui.separator();
        row(ui, "Browser mic", |ui, _| {
            ui.checkbox(&mut d.mic, "Play the browser's mic");
        });
        row(ui, "Play into", |ui, _| {
            device_list(
                ui,
                "mic-device",
                &mut d.mic_device,
                ("auto", "auto (CABLE Input, else Steam)"),
                &self.audio_devices,
            );
            unused(ui, d.mic, "the browser mic");
        });
        ui.separator();
        row(ui, "Gamepads", |ui, _| {
            segments(
                ui,
                &mut d.gamepad,
                GAMEPADS.iter().map(|(v, l)| (v.to_string(), *l)),
            );
            ui.weak("The virtual controller each browser gamepad becomes (ViGEmBus).");
        });
    }

    fn access_ui(&mut self, ui: &mut egui::Ui, env: Env) {
        let d = &mut self.draft;
        row(ui, "Clipboard", |ui, _| {
            ui.checkbox(&mut d.clipboard, "Share copied text")
                .on_hover_text(
                    "Text you copy here appears on the browser's clipboard and the other way \
                     round, up to 256 KiB, only while a browser is connected. In the Windows \
                     service the browser's page shows whether it works",
                );
            ui.weak("Any paired browser can read what you copy here while it is connected.");
        });
        row(ui, "Files", |ui, _| {
            ui.add_enabled(
                !env.service,
                egui::Checkbox::new(&mut d.allow_upload, "Receive files from the browser"),
            );
            ui.weak("They are marked as from the internet and never opened by the host.");
        });
        row(ui, "Save files in", |ui, label| {
            ui.add_enabled_ui(!env.service, |ui| {
                text(ui, label, &mut d.upload_dir, "Downloads\\web-stream");
            });
            if env.service {
                ui.weak("Files are not available while the Windows service hosts this PC");
            } else {
                unused(ui, d.allow_upload, "receiving files");
            }
        });
        row(ui, "Resolution", |ui, _| {
            ui.checkbox(&mut d.allow_resolution_change, "Let the browser change it");
        });
        row(ui, "Forget after", |ui, label| {
            ui.add(
                egui::DragValue::new(&mut d.forget_after_days)
                    .range(1..=3650)
                    .suffix(" days"),
            )
            .labelled_by(label);
            ui.weak("A paired browser unused this long has to pair again.");
        });
    }

    fn network_ui(&mut self, ui: &mut egui::Ui, events: &mut Vec<Event>) {
        let saved_token = self
            .data_dir
            .join(ws_host::options::TUNNEL_TOKEN_FILE)
            .exists();
        let d = &mut self.draft;
        ui.strong("Cloudflare Tunnel").on_hover_text(
            "Named: a tunnel made in the Cloudflare dashboard, with a name that stays. Quick: no \
             account, but a new trycloudflare.com address every time the host starts",
        );
        ui.weak(
            "Serves the web page through Cloudflare: no certificate warning and no HTTPS port to \
             forward. Video, audio and input still come straight to this PC.",
        );
        row(ui, "Tunnel", |ui, _| {
            segments(
                ui,
                &mut d.tunnel,
                TUNNELS.iter().map(|(v, l)| (v.to_string(), *l)),
            );
            ui.weak("Quick gives a new address, so pair again, at every start.");
        });
        row(ui, "Token", |ui, label| {
            let hint = if saved_token {
                "saved (paste to replace)"
            } else {
                "from the Cloudflare dashboard"
            };
            let field = egui::TextEdit::singleline(&mut d.tunnel_token)
                .password(true)
                .hint_text(hint)
                .desired_width(field_width(ui));
            if ui.add(field).labelled_by(label).changed() {
                d.tunnel = "named".into();
            }
        });
        row(ui, "Tunnel address", |ui, label| {
            if text(ui, label, &mut d.tunnel_hostname, "e.g. pc.example.com").changed() {
                d.tunnel = "named".into();
            }
            ui.weak(
                "The public hostname set for the tunnel in the dashboard. Optional: empty uses \
                 the one cloudflared reports.",
            );
        });

        ui.separator();
        ui.strong("Ports and addresses");
        row(ui, "Port", |ui, label| {
            ui.add(egui::DragValue::new(&mut d.port).range(1..=65534))
                .labelled_by(label);
            ui.weak("TCP and UDP.");
        });
        row(ui, "ICE-TCP", |ui, _| {
            ui.checkbox(&mut d.ice_tcp, "Fall back to TCP");
            ui.weak("For networks that block UDP.");
        });
        row(ui, "ICE-TCP port", |ui, label| {
            let next = d.port.saturating_add(1);
            let mut port = d.ice_tcp_port.unwrap_or(next);
            if ui
                .add(egui::DragValue::new(&mut port).range(1..=65535))
                .labelled_by(label)
                .changed()
            {
                d.ice_tcp_port = (port != next).then_some(port);
            }
            unused(ui, d.ice_tcp, "ICE-TCP");
        });
        row(ui, "Extra UDP ports", |ui, label| {
            text(ui, label, &mut d.extra_udp_ports, "e.g. 443 (optional)");
            ui.weak("For networks that block the main port. Forward them too.");
        });
        row(ui, "Public addresses", |ui, label| {
            text(
                ui,
                label,
                &mut d.public_ips,
                "WAN IPs that forward here (optional)",
            );
        });
        row(ui, "Host names", |ui, label| {
            text(ui, label, &mut d.hostnames, "e.g. a DDNS name (optional)").on_hover_text(
                "Names or IPs browsers use to reach this PC, put in its self-signed certificate",
            );
            ui.weak("Changing them makes a new certificate, which browsers warn about once.");
        });
        row(ui, "Allowed origins", |ui, label| {
            text(
                ui,
                label,
                &mut d.allow_origins,
                "e.g. https://pc.example.com (optional)",
            )
            .on_hover_text("The built-in addresses and the tunnel's are always allowed");
            ui.weak("Only for a reverse proxy in front of this PC.");
        });

        ui.separator();
        ui.strong("Away from home");
        let mut on = self.saved.upnp;
        if ui
            .checkbox(&mut on, "Let the router forward the ports (UPnP)")
            .on_hover_text(
                "Asks the router to forward only these ports to this PC, renewed every 20 \
                 minutes while the app runs. Quitting and uninstalling remove them",
            )
            .changed()
        {
            if let Err(e) = self.save_one(|s| s.upnp = on) {
                events.push(Event::Log(format!("could not save the settings: {e:#}")));
            }
            events.push(Event::Upnp(on));
        }
        ui.weak("Applies at once. Off: forward them yourself on the router's settings page.");
    }

    fn system_ui(&mut self, ui: &mut egui::Ui, env: Env, events: &mut Vec<Event>) {
        if let Some(mut on) = self.autostart
            && ui
                .checkbox(&mut on, "Start with Windows (in the tray)")
                .changed()
        {
            events.push(Event::Autostart(on));
        }
        if ui
            .checkbox(
                &mut self.update_prefs.notify_on_start,
                "Look for a new version when the app starts",
            )
            .on_hover_text("Only looks and tells you; nothing is installed until you click")
            .changed()
            && let Err(e) = self.update_prefs.save(&self.data_dir)
        {
            events.push(Event::Log(format!(
                "could not save the update setting: {e:#}"
            )));
        }
        let d = &mut self.draft;
        ui.checkbox(&mut d.start_hosting, "Start hosting when the app opens");
        if env.from_source {
            ui.add_enabled(
                !env.service,
                egui::Checkbox::new(
                    &mut d.allow_remote_update,
                    "Let the browser update and restart this host",
                ),
            )
            .on_hover_text(
                "Adds \"Update host\" to the browser's settings: it runs scripts\\update.ps1 \
                 here (pull main, build), then this app restarts on the new build",
            );
            if env.service {
                ui.weak("Not available while the Windows service hosts this PC");
            } else {
                ui.weak("Pulls and builds main on this PC. Paired browsers only.");
            }
        }
        row(ui, "Web client folder", |ui, label| {
            ui.add_enabled_ui(!env.service, |ui| {
                let hint = if env.service {
                    "not used by the Windows service"
                } else {
                    "empty: the one built into the host"
                };
                text(ui, label, &mut d.web_root, hint);
            });
        });
        row(ui, "Extra options", |ui, label| {
            text(
                ui,
                label,
                &mut d.extra_args,
                "host flags, e.g. --cert a.pem --key b.pem",
            );
        });
    }
}

/// What surrounds the settings, which the app draws.
pub trait Shell {
    fn form(&mut self) -> &mut Form;
    fn env(&self) -> Env;
    /// Under the tabs.
    fn banner(&mut self, ui: &mut egui::Ui);
    /// At the very bottom of the window.
    fn footer(&mut self, ui: &mut egui::Ui);
    /// Below the settings of `tab`; all of [`Tab::Home`].
    fn page(&mut self, tab: Tab, ui: &mut egui::Ui);
    fn handle(&mut self, event: Event);
}

pub fn window<S: Shell>(ctx: &egui::Context, shell: &mut S) {
    // egui's default hint grey is hard to read in both themes.
    ctx.all_styles_mut(|style| style.visuals.weak_text_alpha = 0.8);
    egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
        let form = shell.form();
        bar(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            for tab in Tab::ALL {
                ui.selectable_value(&mut form.tab, tab, tab.title());
            }
        });
        shell.banner(ui);
    });
    egui::TopBottomPanel::bottom("footer").show(ctx, |ui| shell.footer(ui));
    let env = shell.env();
    let mut events = Vec::new();
    if shell.form().needs_bar() {
        egui::TopBottomPanel::bottom("save").show(ctx, |ui| {
            events.extend(shell.form().save_bar(ui, env));
        });
    }
    egui::CentralPanel::default().show(ctx, |ui| {
        let tab = shell.form().tab;
        egui::ScrollArea::vertical()
            .id_salt(tab)
            .auto_shrink(false)
            .show(ui, |ui| {
                shell.form().tab_ui(ui, env, &mut events);
                if matches!(tab, Tab::Network | Tab::System) {
                    ui.separator();
                }
                shell.page(tab, ui);
            });
    });
    for event in events {
        shell.handle(event);
    }
}

/// A label and, beside it, its controls; the label's id names them for screen readers.
fn row(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui, egui::Id)) {
    ui.horizontal_top(|ui| {
        let size = egui::vec2(LABEL_WIDTH, ui.spacing().interact_size.y);
        let id = ui
            .allocate_ui_with_layout(
                size,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_min_width(LABEL_WIDTH);
                    ui.add(egui::Label::new(label).wrap()).id
                },
            )
            .inner;
        ui.vertical(|ui| add(ui, id));
    });
    ui.add_space(4.0);
}

fn field_width(ui: &egui::Ui) -> f32 {
    (ui.available_width() - ui.spacing().item_spacing.x).min(FIELD_WIDTH)
}

fn text(ui: &mut egui::Ui, label: egui::Id, value: &mut String, hint: &str) -> egui::Response {
    let width = field_width(ui);
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(RichText::new(hint))
            .desired_width(width),
    )
    .labelled_by(label)
}

/// Under a control that `parent`, being off, leaves without effect.
fn unused(ui: &mut egui::Ui, on: bool, parent: &str) {
    if !on {
        ui.weak(format!("Not used while {parent} is off."));
    }
}

/// A small fixed set of choices as buttons side by side.
fn segments<'a, T: PartialEq>(
    ui: &mut egui::Ui,
    current: &mut T,
    choices: impl Iterator<Item = (T, &'a str)>,
) {
    ui.horizontal_wrapped(|ui| {
        for (value, label) in choices {
            let button =
                egui::Button::selectable(*current == value, label).frame_when_inactive(true);
            if ui.add(button).clicked() {
                *current = value;
            }
        }
    });
}

fn radio_list<T: PartialEq>(
    ui: &mut egui::Ui,
    salt: &str,
    current: &mut T,
    choices: Vec<(T, String, String)>,
) {
    egui::ScrollArea::vertical()
        .id_salt(salt)
        .max_height(LIST_HEIGHT)
        .show(ui, |ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            for (value, label, hover) in choices {
                ui.radio_value(current, value, label).on_hover_text(hover);
            }
        });
}

/// A playback device by name: `first` (value, label) then `devices`, and the chosen name if it is
/// not among them.
fn device_list(
    ui: &mut egui::Ui,
    salt: &str,
    value: &mut String,
    first: (&str, &str),
    devices: &[String],
) {
    let named = |d: &String| (d.clone(), d.clone(), d.clone());
    let mut choices = vec![(
        first.0.to_string(),
        first.1.to_string(),
        first.1.to_string(),
    )];
    if value != first.0 && !devices.contains(value) {
        choices.push(named(value));
    }
    choices.extend(devices.iter().map(named));
    radio_list(ui, salt, value, choices);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use eframe::egui::accesskit::Role;
    use egui_kittest::Harness;
    use egui_kittest::kittest::{NodeT, Queryable};

    use super::*;

    const DEFAULT_SIZE: [f32; 2] = [560.0, 640.0];
    const MIN_SIZE: [f32; 2] = [420.0, 360.0];
    const DEVICE: &str = "Speakers (A very long USB audio interface name that will not fit in the \
                          window at its smallest size, not even nearly)";

    struct TestShell {
        form: Form,
        env: Env,
        events: Vec<Event>,
    }

    impl Shell for TestShell {
        fn form(&mut self) -> &mut Form {
            &mut self.form
        }
        fn env(&self) -> Env {
            self.env
        }
        fn banner(&mut self, _: &mut egui::Ui) {}
        fn footer(&mut self, ui: &mut egui::Ui) {
            ui.label("footer");
        }
        fn page(&mut self, _: Tab, _: &mut egui::Ui) {}
        fn handle(&mut self, event: Event) {
            if let Event::Autostart(on) = event {
                self.form.autostart = Some(on);
            }
            self.events.push(event);
        }
    }

    struct Window {
        harness: Harness<'static, TestShell>,
        clicks: u32,
        dir: tempfile::TempDir,
    }

    impl Window {
        fn open(size: [f32; 2], env: Env) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut form = Form::new(
                Settings::default(),
                dir.path().to_path_buf(),
                vec![(
                    1,
                    display_label(1, 2560, 1440, false),
                    "\\\\.\\DISPLAY2".into(),
                )],
                vec![DEVICE.into()],
            );
            form.autostart = Some(false);
            let shell = TestShell {
                form,
                env,
                events: Vec::new(),
            };
            let harness = Harness::builder()
                .with_size(size)
                .with_max_steps(60)
                .build_state(window, shell);
            Self {
                harness,
                clicks: 0,
                dir,
            }
        }

        /// The `nth` control (not text) named `label`, scrolled into view and clicked.
        fn click_nth(&mut self, label: &str, nth: usize) {
            let find = |h: &Harness<'static, TestShell>| {
                h.get_all_by_label(label)
                    .filter(|n| n.accesskit_node().role() != Role::Label)
                    .nth(nth)
                    .unwrap_or_else(|| panic!("no control {label:?}"))
                    .rect()
            };
            self.harness
                .get_all_by_label(label)
                .filter(|n| n.accesskit_node().role() != Role::Label)
                .nth(nth)
                .unwrap_or_else(|| panic!("no control {label:?}"))
                .scroll_to_me();
            self.harness.run();
            let pos = find(&self.harness).center();
            for pressed in [true, false] {
                let events = &mut self.harness.input_mut().events;
                events.push(egui::Event::PointerMoved(pos));
                events.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                });
            }
            self.harness.run();
            self.clicks += 1;
        }

        fn click(&mut self, label: &str) {
            self.click_nth(label, 0);
        }

        fn type_text(&mut self, text: &str) {
            let event = egui::Event::Text(text.into());
            self.harness.input_mut().events.push(event);
            self.harness.run();
        }

        fn on_disk(&self) -> Settings {
            Settings::load(self.dir.path()).unwrap()
        }

        fn shows(&self, label: &str) -> bool {
            self.harness.query_all_by_label(label).next().is_some()
        }
    }

    /// One setting: the tab, the control, what is typed into it, and what gets saved.
    struct Case {
        tab: Tab,
        control: &'static str,
        nth: usize,
        typed: Option<&'static str>,
        change: fn(&mut Settings),
    }

    fn case(
        tab: Tab,
        control: &'static str,
        typed: Option<&'static str>,
        change: fn(&mut Settings),
    ) -> Case {
        Case {
            tab,
            control,
            nth: 0,
            typed,
            change,
        }
    }

    fn cases() -> Vec<Case> {
        use Tab::{Access, AudioInput, Network, System, Video};
        vec![
            case(Video, "Display 2: 2560x1440", None, |s| s.display = Some(1)),
            case(Video, "AV1", None, |s| s.codec = "av1".into()),
            case(Video, "Clarity", None, |s| s.quality = "clarity".into()),
            case(Video, "Source", None, |s| s.quality = "source".into()),
            case(Video, "Width", Some("1280"), |s| s.width = 1280),
            case(Video, "Height", Some("720"), |s| s.height = 720),
            case(Video, "Frame rate", Some("30"), |s| s.fps = 30),
            case(Video, "Bitrate cap", Some("5000"), |s| s.kbps = 5000),
            case(AudioInput, "Send game audio", None, |s| {
                s.game_audio = false
            }),
            case(AudioInput, DEVICE, None, |s| s.audio_device = DEVICE.into()),
            case(AudioInput, "Audio bitrate", Some("256"), |s| {
                s.audio_kbps = 256
            }),
            case(AudioInput, "20 ms (better sound)", None, |s| {
                s.audio_frame_ms = 20
            }),
            case(AudioInput, "Play the browser's mic", None, |s| {
                s.mic = false
            }),
            Case {
                nth: 1,
                ..case(AudioInput, DEVICE, None, |s| s.mic_device = DEVICE.into())
            },
            case(AudioInput, "DualShock 4", None, |s| {
                s.gamepad = "ds4".into()
            }),
            case(Access, "Share copied text", None, |s| s.clipboard = false),
            case(Access, "Receive files from the browser", None, |s| {
                s.allow_upload = true
            }),
            case(Access, "Save files in", Some("D:\\in"), |s| {
                s.upload_dir = "D:\\in".into()
            }),
            case(Access, "Let the browser change it", None, |s| {
                s.allow_resolution_change = true
            }),
            case(Access, "Forget after", Some("7"), |s| {
                s.forget_after_days = 7
            }),
            case(Network, "Quick (no account)", None, |s| {
                s.tunnel = "quick".into()
            }),
            case(Network, "Tunnel address", Some("pc.example.com"), |s| {
                s.tunnel = "named".into();
                s.tunnel_hostname = "pc.example.com".into();
            }),
            case(Network, "Port", Some("9000"), |s| s.port = 9000),
            case(Network, "Fall back to TCP", None, |s| s.ice_tcp = false),
            case(Network, "ICE-TCP port", Some("9500"), |s| {
                s.ice_tcp_port = Some(9500)
            }),
            case(Network, "Extra UDP ports", Some("443"), |s| {
                s.extra_udp_ports = "443".into()
            }),
            case(Network, "Public addresses", Some("203.0.113.5"), |s| {
                s.public_ips = "203.0.113.5".into()
            }),
            case(Network, "Host names", Some("home.example.net"), |s| {
                s.hostnames = "home.example.net".into()
            }),
            case(
                Network,
                "Allowed origins",
                Some("https://pc.example.com"),
                |s| s.allow_origins = "https://pc.example.com".into(),
            ),
            case(System, "Start hosting when the app opens", None, |s| {
                s.start_hosting = false
            }),
            case(
                System,
                "Let the browser update and restart this host",
                None,
                |s| s.allow_remote_update = true,
            ),
            case(System, "Web client folder", Some("web"), |s| {
                s.web_root = "web".into()
            }),
            case(System, "Extra options", Some("--hostname pc.lan"), |s| {
                s.extra_args = "--hostname pc.lan".into()
            }),
        ]
    }

    fn source_build() -> Env {
        Env {
            from_source: true,
            ..Env::default()
        }
    }

    #[test]
    fn every_saved_setting_takes_at_most_three_clicks() {
        for size in [DEFAULT_SIZE, MIN_SIZE] {
            for c in cases() {
                let mut w = Window::open(size, source_build());
                w.click(c.tab.title());
                w.click_nth(c.control, c.nth);
                if let Some(text) = c.typed {
                    w.type_text(text);
                }
                w.click("Save");
                let mut want = Settings::default();
                (c.change)(&mut want);
                assert_eq!(w.on_disk(), want, "{} at {size:?}", c.control);
                assert_eq!(w.harness.state().events, [Event::Saved], "{}", c.control);
                assert!(w.clicks <= 3, "{}: {} clicks", c.control, w.clicks);
            }
        }
    }

    #[test]
    fn typing_a_tunnel_token_selects_the_named_tunnel() {
        let mut w = Window::open(MIN_SIZE, Env::default());
        w.click("Network");
        w.click("Token");
        w.type_text("eyJhIjoiMTIzIn0");
        w.click("Save");
        assert_eq!(w.clicks, 3);
        assert_eq!(w.on_disk().tunnel, "named");
        let token = w.dir.path().join(ws_host::options::TUNNEL_TOKEN_FILE);
        assert_eq!(std::fs::read_to_string(token).unwrap(), "eyJhIjoiMTIzIn0");
    }

    #[test]
    fn settings_that_apply_at_once_take_two_clicks() {
        let mut w = Window::open(MIN_SIZE, Env::default());
        w.click("Network");
        w.click("Let the router forward the ports (UPnP)");
        assert!(w.on_disk().upnp);
        assert!(!w.shows("Save"));
        w.click("System");
        w.click("Look for a new version when the app starts");
        assert!(update_check::Prefs::load(w.dir.path()).notify_on_start);
        w.click("Start with Windows (in the tray)");
        assert_eq!(w.harness.state().form.autostart, Some(true));
        assert_eq!(
            w.harness.state().events,
            [Event::Upnp(true), Event::Autostart(true)]
        );
    }

    /// Guards the case list against a new setting nothing reaches.
    #[test]
    fn the_cases_cover_every_setting() {
        let fields = |s: &Settings| serde_json::to_value(s).unwrap();
        let default = fields(&Settings::default());
        let mut covered = BTreeSet::from(["upnp".to_string()]);
        for c in cases() {
            let mut s = Settings::default();
            (c.change)(&mut s);
            let changed = fields(&s);
            for (name, value) in changed.as_object().unwrap() {
                if default[name] != *value {
                    covered.insert(name.clone());
                }
            }
        }
        // Not a setting: it records that first-run pairing was opened.
        covered.insert("setup_done".into());
        let all: BTreeSet<String> = default.as_object().unwrap().keys().cloned().collect();
        assert_eq!(covered, all);
    }

    #[test]
    fn unsaved_edits_stay_across_tabs_until_undone() {
        let mut w = Window::open(DEFAULT_SIZE, Env::default());
        w.click("Video");
        assert!(!w.shows("Save"));
        w.click("AV1");
        for tab in Tab::ALL {
            w.click(tab.title());
            assert!(w.shows("Save") && w.shows("Unsaved changes"), "{tab:?}");
        }
        w.click("Undo");
        assert!(!w.shows("Save"));
        assert_eq!(w.harness.state().form.draft, Settings::default());
    }

    #[test]
    fn an_error_shows_on_every_tab() {
        let mut w = Window::open(DEFAULT_SIZE, Env::default());
        w.click("System");
        w.click("Extra options");
        w.type_text("--bogus");
        w.click("Save");
        let error = w.harness.state().form.error.clone().expect("an error");
        w.click("Home");
        let (headline, usage) = error.split_once("\n\n").expect("usage after the error");
        assert!(w.shows(headline) && !usage.is_empty() && !w.shows(&error));
        let save = w.harness.get_by_label("Save").rect();
        assert!(save.max.y <= DEFAULT_SIZE[1], "{save:?}");
        assert_eq!(w.on_disk(), Settings::default());
        assert!(w.harness.state().events.is_empty());
    }

    #[test]
    fn a_start_error_without_edits_shows_on_every_tab_until_dismissed() {
        let mut w = Window::open(MIN_SIZE, Env::default());
        w.harness.state_mut().form.error = Some("no such display".into());
        for tab in Tab::ALL {
            w.click(tab.title());
            assert!(w.shows("no such display") && w.shows("Dismiss"), "{tab:?}");
            assert!(!w.shows("Save") && !w.shows("Undo"), "{tab:?}");
        }
        w.click("Dismiss");
        w.click("Home");
        assert!(!w.shows("no such display"));
    }

    #[test]
    fn a_control_without_effect_says_so() {
        let mut w = Window::open(DEFAULT_SIZE, Env::default());
        w.click("Network");
        assert!(!w.shows("Not used while ICE-TCP is off."));
        w.click("Fall back to TCP");
        assert!(w.shows("Not used while ICE-TCP is off."));
    }

    #[test]
    fn displays_are_counted_from_one() {
        assert_eq!(
            display_label(0, 2560, 1440, true),
            "Display 1: 2560x1440 (primary)"
        );
        assert_eq!(display_label(1, 1920, 1080, false), "Display 2: 1920x1080");
    }

    #[test]
    fn the_save_button_says_what_saving_does() {
        let hosting = Env {
            hosting: true,
            ..Env::default()
        };
        let service = Env {
            service: true,
            hosting: true,
            ..Env::default()
        };
        for (env, label) in [
            (Env::default(), "Save"),
            (hosting, "Save and restart"),
            (service, "Save and apply to the service"),
        ] {
            let mut w = Window::open(MIN_SIZE, env);
            w.click("Video");
            w.click("AV1");
            w.click(label);
            assert_eq!(w.on_disk().codec, "av1", "{label}");
        }
    }

    #[test]
    fn the_service_and_a_packaged_build_limit_what_can_be_changed() {
        let service = Env {
            service: true,
            from_source: true,
            ..Env::default()
        };
        let mut w = Window::open(DEFAULT_SIZE, service);
        w.click("Access");
        w.click("Receive files from the browser");
        w.click("System");
        w.click("Let the browser update and restart this host");
        assert_eq!(w.harness.state().form.draft, Settings::default());

        let mut w = Window::open(DEFAULT_SIZE, Env::default());
        w.click("System");
        assert!(!w.shows("Let the browser update and restart this host"));
    }

    #[test]
    fn nothing_is_clipped_sideways_at_the_minimum_size() {
        let env = Env {
            service: true,
            hosting: true,
            from_source: true,
        };
        let mut w = Window::open(MIN_SIZE, env);
        w.harness.state_mut().form.draft.port = 9000;
        for tab in Tab::ALL {
            w.click(tab.title());
            for node in w.harness.root().children_recursive() {
                if node.accesskit_node().bounding_box().is_some() {
                    let r = node.rect();
                    assert!(
                        r.min.x >= 0.0 && r.max.x <= MIN_SIZE[0],
                        "{tab:?}: {r:?} {node:?}"
                    );
                }
            }
        }
    }
}
