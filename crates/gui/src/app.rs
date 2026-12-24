//! The window: status, pairing, the connected browser and settings.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
#[cfg(windows)]
use ws_host::serve::Notice;
use ws_host::serve::{Command, Event};

use crate::firstrun::{self, FirstRun};
use crate::host::{FileStatus, Host, PairingCode, Status};
use crate::repaint::{repaint, repaint_after};
use crate::settings::Settings;
use crate::settings_ui::{self, Env, Form, Tab, bar, display_label, good_color};
use crate::update_check::{self, Updater};
use crate::update_ui;
use crate::{portcheck, qr, upnp};

pub struct App {
    host: Host,
    form: Form,
    /// The pairing code last seen, to show a new one.
    last_code: Option<String>,
    /// Restart the host once the running one has stopped.
    restart: bool,
    confirm_unpair: bool,
    /// The web-stream service.
    #[cfg(windows)]
    service: crate::service_watch::Watcher,
    first_run: FirstRun,
    /// First run: open pairing once the host is up and say what to do with the QR code.
    first_pairing: bool,
    /// Shows the first-run hint in the pairing card, until a browser connects.
    first_hint: bool,
    upnp: &'static upnp::Mapper,
    /// Frames until the window hides itself, for `--hidden`.
    #[cfg_attr(not(windows), allow(dead_code))]
    hide_in_frames: Option<u8>,
    updater: Updater,
    /// A download or install was started here, so the banner reports how it failed.
    update_clicked: bool,
    /// Set for the first run after an update: "Updated to vX".
    updated_to: Option<String>,
    /// The version the tray menu names as available, to change it only on a change.
    #[cfg(windows)]
    tray_update: Option<String>,
    /// The tray's Quit item says the service keeps running.
    #[cfg(windows)]
    tray_service_label: bool,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        settings: Settings,
        data_dir: PathBuf,
        hidden: bool,
        pair: bool,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        let host = Host::new(Arc::new(move |e: Option<&Event>| {
            #[cfg(windows)]
            if let Some(Event::Notice(Notice::PairingCode { .. })) = e {
                crate::win::show_window();
                // It may still be hidden here, but not for long.
                ctx.request_repaint();
                return;
            }
            #[cfg(not(windows))]
            let _ = e;
            repaint(&ctx);
        }));

        #[cfg(windows)]
        {
            crate::win::set_window(cc);
            crate::win::listen_for_quit(host.clone());
            if let Err(e) = crate::win::create_tray(host.clone(), cc.egui_ctx.clone()) {
                host.log(format!("could not add the tray icon: {e:#}"));
            }
        }
        #[cfg(windows)]
        let service = {
            let mut unseen = crate::repaint::Unseen::new(cc.egui_ctx.clone());
            let ctx = cc.egui_ctx.clone();
            crate::service_watch::Watcher::start(host.clone(), pair, move |changed| {
                if changed {
                    repaint(&ctx);
                }
                unseen.look()
            })
        };

        let displays = match ws_capture::list_displays() {
            Ok(list) => list
                .into_iter()
                .map(|d| {
                    let label = display_label(d.id.0, d.width, d.height, d.primary);
                    (d.id.0, label, d.name)
                })
                .collect(),
            Err(e) => {
                tracing::warn!("could not list displays: {e}");
                Vec::new()
            }
        };

        let audio_devices = ws_host::audio_devices().unwrap_or_else(|e| {
            tracing::warn!("could not list audio devices: {e}");
            Vec::new()
        });

        let ctx = cc.egui_ctx.clone();
        let upnp = upnp::mapper(move || repaint(&ctx));
        if settings.upnp {
            upnp.want(Some(settings.forwarded_ports()));
        }

        let ctx = cc.egui_ctx.clone();
        let updater = Updater::new(&data_dir, move || repaint(&ctx));
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut form = Form::new(settings, data_dir, displays, audio_devices);
        #[cfg(windows)]
        {
            form.autostart = Some(crate::win::autostart_enabled());
        }
        if form.update_prefs.notify_on_start {
            updater.check(false);
        }
        let updated_to = update_check::take_updated_notice(&form.data_dir, update_check::VERSION);
        if let Some(v) = &updated_to {
            host.log(format!("updated to version {v}"));
        }

        let first_pairing = !form.saved.setup_done;
        let mut app = Self {
            updater,
            update_clicked: false,
            updated_to,
            #[cfg(windows)]
            tray_update: None,
            first_run: FirstRun::new(),
            first_pairing,
            first_hint: first_pairing,
            upnp,
            host,
            form,
            last_code: None,
            restart: false,
            confirm_unpair: false,
            #[cfg(windows)]
            service,
            hide_in_frames: hidden.then_some(2),
            #[cfg(windows)]
            tray_service_label: false,
        };
        let restarting = app.host.clone();
        ws_host::update::enable(move || crate::restart_after_update(&restarting));

        // The service hosts on the same ports.
        if app.service_installed().is_some() {
            #[cfg(windows)]
            app.host.log(if app.service.elevated {
                "the Windows service hosts this PC: this app shows it and applies saved \
                 settings to it"
            } else {
                "the Windows service hosts this PC: \"Connect\" (administrator) shows it here"
            });
        } else if app.form.saved.start_hosting || pair {
            app.start();
            if pair {
                app.host.command(Command::OpenPairing);
            }
        }
        app
    }

    /// Whether the service is installed (`Some`), and running.
    fn service_installed(&self) -> Option<bool> {
        #[cfg(windows)]
        return self.service.installed();
        #[cfg(not(windows))]
        None
    }

    /// Starts this app's own host, unless the service is installed: only one host may run.
    fn start(&mut self) {
        if self.service_installed().is_some() {
            self.host.log(
                "the Windows service is installed and hosts this PC, so this app doesn't \
                 start a host of its own (uninstall the service first)",
            );
            return;
        }
        match self.form.saved.serve_options() {
            Ok(opts) => {
                self.form.error = None;
                self.host.start(opts);
            }
            Err(e) => {
                let e = format!("{e:#}");
                self.host.log(format!("cannot start: {e}"));
                self.form.error = Some(e);
            }
        }
    }

    /// Reaching the host from outside: what the tunnel and the router are doing.
    fn remote_access_ui(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "At home on the same Wi-Fi nothing is needed. From elsewhere, a Cloudflare Tunnel \
             (above) serves the page with no certificate warning, and the router has to forward \
             these ports to this PC:",
        );
        ui.monospace(forward_ports(&self.form.saved));
        match (
            self.form.saved.tunnel_on(),
            self.host.state().tunnel_url.clone(),
        ) {
            (true, Some(url)) => {
                ui.colored_label(good_color(ui), format!("Cloudflare Tunnel up at {url}/"));
            }
            (true, None) => {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "Cloudflare Tunnel not up yet (it is when the host is running and the \
                     token is right).",
                );
            }
            (false, _) => {
                ui.weak("Cloudflare Tunnel: off.");
            }
        }
        firstrun::upnp_status_ui(ui, &self.upnp.status());

        let (testing, report) = self.first_run.report();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!testing, egui::Button::new("Test the ports"))
                .on_hover_text(
                    "Connects to this PC's public address the way a phone away from home would",
                )
                .clicked()
            {
                let fingerprint = match &self.host.state().status {
                    Status::Running { fingerprint, .. } => Some(fingerprint.clone()),
                    _ => None,
                };
                let settings = &self.form.saved;
                let input = portcheck::Input {
                    port: settings.port,
                    ice_tcp_port: settings.ice_tcp.then(|| {
                        settings
                            .ice_tcp_port
                            .unwrap_or(settings.port.saturating_add(1))
                    }),
                    fingerprint,
                    tunnel: settings
                        .tunnel_on()
                        .then(|| self.host.state().tunnel_url.clone()),
                    public_ips: settings
                        .public_ips
                        .split([' ', ',', ';'])
                        .filter_map(|s| s.trim().parse().ok())
                        .collect(),
                };
                self.first_run.start_check(input, ui.ctx().clone());
            }
            if testing {
                ui.spinner();
                ui.weak("testing...");
            }
        });
        if let Some(report) = &report {
            firstrun::report_ui(ui, report);
        }
    }

    /// The public address the port test found this host at, for the QR code.
    fn public_ips(&self) -> Vec<std::net::IpAddr> {
        match self.first_run.report() {
            (_, Some(r)) => r.verified_ip.into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// The addresses a device could open the client at, and the one in use.
    fn pairing_addresses(&self) -> Option<(Vec<String>, String)> {
        let (port, lan, tunnel_url) = {
            let state = self.host.state();
            match &state.status {
                Status::Running { port, ips, .. } => (*port, ips.clone(), state.tunnel_url.clone()),
                _ => return None,
            }
        };
        let choices = firstrun::addresses(
            &self.form.saved,
            port,
            tunnel_url.as_deref(),
            &lan,
            &self.public_ips(),
        );
        let first = choices.first().cloned()?;
        let host = match &self.first_run.qr_host {
            Some(h) if choices.contains(h) => h.clone(),
            _ => first,
        };
        Some((choices, host))
    }

    /// The choice of address, remembered for the instructions and the QR code.
    fn address_combo(&mut self, ui: &mut egui::Ui, choices: &[String], host: &str) {
        let mut selected = host.to_string();
        egui::ComboBox::from_id_salt("qr-host")
            .selected_text(&selected)
            .show_ui(ui, |ui| {
                for c in choices {
                    ui.selectable_value(&mut selected, c.clone(), c);
                }
            })
            .response
            .on_hover_text(
                "The Cloudflare Tunnel address works anywhere. A home address works on the \
                 same Wi-Fi; the public address away from home, once the ports are forwarded",
            );
        if selected != host {
            self.first_run.qr_host = Some(selected);
        }
    }

    /// What to do while pairing is open and no device has asked yet.
    fn pairing_instructions_ui(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        match self.pairing_addresses() {
            Some((choices, host)) => {
                ui.label(
                    RichText::new(format!(
                        "On the device, open {host} and ask for a pairing code there."
                    ))
                    .size(18.0)
                    .strong(),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label("Address:");
                    self.address_combo(ui, &choices, &host);
                });
            }
            None => {
                ui.label(
                    RichText::new(
                        "On the device, open this PC's address and ask for a \
                         pairing code there.",
                    )
                    .size(18.0)
                    .strong(),
                );
            }
        }
        ui.weak("The code appears here, with the device's name.");
    }

    /// The pairing link as a QR code.
    fn pairing_qr_ui(&mut self, ui: &mut egui::Ui, link: &str, with_choice: bool) {
        let Some((choices, host)) = self.pairing_addresses() else {
            ui.weak(
                "No address to put in a QR code yet: the host is not running or has no \
                 address.",
            );
            return;
        };
        if with_choice {
            // Its own line: beside the text the combo runs off a small window.
            ui.label("Scan with the phone's camera. Address:");
            self.address_combo(ui, &choices, &host);
        } else {
            ui.label("Scan with the phone's camera.");
        }
        let url = firstrun::pairing_url(&host, link);
        qr::show(ui, &url, 200.0).on_hover_text("Pairs one browser, once, while pairing is open");
        ui.weak("Pairs once, while pairing is open. Anyone who can see this code can pair.");
    }

    /// Under the QR code: what the phone's certificate warning means, and the ends of the
    /// fingerprint to compare.
    fn certificate_hint_ui(&self, ui: &mut egui::Ui) {
        let Some((_, host)) = self.pairing_addresses() else {
            return;
        };
        let (fingerprint, self_signed, tunnel_url) = {
            let state = self.host.state();
            match &state.status {
                Status::Running {
                    fingerprint,
                    self_signed,
                    ..
                } => (fingerprint.clone(), *self_signed, state.tunnel_url.clone()),
                _ => return,
            }
        };
        let Some(hint) = certificate_hint(&host, tunnel_url.as_deref(), self_signed, &fingerprint)
        else {
            return;
        };
        ui.add_space(4.0);
        ui.label(CERT_WARNING_TEXT);
        ui.weak(format!(
            "Only if you want to check: tap the warning's certificate details. They should \
             start {} and end {}.",
            hint.start, hint.end
        ));
        ui.horizontal_wrapped(|ui| {
            ui.weak("To stop the warning and save this PC in the iPhone app:");
            ui.hyperlink_to("install this PC's certificate", format!("{host}/ca.crt"));
        });
        ui.weak(CA_INSTALL_TEXT);
    }

    /// First run: open pairing once, as soon as the host is up.
    fn open_first_pairing(&mut self) {
        if !self.first_pairing || !matches!(self.host.state().status, Status::Running { .. }) {
            return;
        }
        #[cfg(windows)]
        if self.service_installed() == Some(true) && !self.service.elevated {
            return;
        }
        self.first_pairing = false;
        self.host.command(Command::OpenPairing);
        if let Err(e) = self.form.save_one(|s| s.setup_done = true) {
            self.host.log(format!("could not save the settings: {e:#}"));
        }
    }

    fn quit(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        {
            let _ = ctx;
            crate::win::quit(&self.host);
        }
        #[cfg(not(windows))]
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn status_ui(&mut self, ui: &mut egui::Ui) {
        let active = self.host.is_active();
        let status = self.host.state().status.clone();
        #[cfg(windows)]
        if let Some(running) = self.service_installed() {
            self.service_status_ui(ui, running, &status);
        } else {
            self.own_status_ui(ui, active, &status);
        }
        #[cfg(not(windows))]
        self.own_status_ui(ui, active, &status);
        if let Status::Failed(e) = &status {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
    }

    /// Start and Stop for this app's own host.
    fn own_status_ui(&mut self, ui: &mut egui::Ui, active: bool, status: &Status) {
        bar(ui, |ui| {
            let warn = ui.visuals().warn_fg_color;
            let (text, color) = match &status {
                Status::Stopped => ("Stopped".to_string(), ui.visuals().text_color()),
                Status::Starting => ("Starting...".to_string(), warn),
                Status::Stopping => ("Stopping...".to_string(), warn),
                Status::Running { port, .. } => (format!("Hosting on port {port}"), good_color(ui)),
                Status::Failed(_) => (
                    "Stopped with an error".to_string(),
                    ui.visuals().error_fg_color,
                ),
            };
            ui.label(RichText::new(text).strong().color(color));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if active {
                    if ui
                        .add_enabled(
                            !matches!(status, Status::Stopping),
                            egui::Button::new("Stop"),
                        )
                        .clicked()
                    {
                        self.host.stop();
                    }
                } else if ui.button("Start").clicked() {
                    self.start();
                }
            });
        });
    }

    /// The service's state, and what this app can do about it: attached (elevated), it shows the
    /// service's host like its own.
    #[cfg(windows)]
    fn service_status_ui(&mut self, ui: &mut egui::Ui, running: bool, status: &Status) {
        let elevated = self.service.elevated;
        let attached = self.host.attached();
        bar(ui, |ui| {
            let good = good_color(ui);
            let (text, color) = match (running, status) {
                (false, _) => (
                    "The Windows service is stopped".to_string(),
                    ui.visuals().text_color(),
                ),
                (true, Status::Running { port, .. }) if attached => (
                    format!("The Windows service is hosting on port {port}"),
                    good,
                ),
                (true, _) if elevated => (
                    "The Windows service is starting its host...".to_string(),
                    ui.visuals().warn_fg_color,
                ),
                (true, _) => ("The Windows service hosts this PC".to_string(), good),
            };
            ui.label(RichText::new(text).strong().color(color))
                .on_hover_text(
                    "While the service is installed it hosts this PC, and this app doesn't: \
                     only one host can have the ports",
                );
            if !running {
                if ui.button("Start the service").clicked() {
                    self.run_service(&["start"]);
                }
            } else if !elevated {
                if ui
                    .button("Connect (administrator)")
                    .on_hover_text(
                        "Opens this app as administrator, which pairing, the connected browser \
                         and files for the service take",
                    )
                    .clicked()
                {
                    self.hand_over(false);
                }
            } else if ui
                .button("Stop the service")
                .on_hover_text("Until you start it again, or Windows restarts")
                .clicked()
            {
                self.run_service(&["stop"]);
            }
        });
        if running && !attached && !elevated {
            ui.weak(
                "Pairing, the connected browser and sending files take administrator rights \
                 while the service hosts: click Connect.",
            );
        }
    }

    /// Hands over to a copy of this app run as administrator (a UAC prompt).
    #[cfg(windows)]
    fn hand_over(&mut self, pair: bool) {
        let mut args = vec!["--after".to_string(), std::process::id().to_string()];
        if pair {
            args.push("--pair".into());
        }
        match crate::win::run_elevated(&args) {
            Ok(()) => crate::win::hand_over(&self.host),
            Err(e) => self.host.log(format!("connect to the service: {e:#}")),
        }
    }

    /// Keeps the tray's update item in step with what the updater knows, and answers its "Check for
    /// updates".
    #[cfg(windows)]
    fn sync_update_tray(&mut self) {
        if crate::win::take_update_request() {
            self.form.tab = Tab::System;
            self.updater.check(true);
        }
        let known = match self.updater.state() {
            update_check::State::Available(r)
            | update_check::State::Downloading(r, _)
            | update_check::State::Ready(r, _) => Some(r.version),
            _ => None,
        };
        if known != self.tray_update {
            crate::win::set_tray_update(known.as_deref());
            self.tray_update = known;
        }
    }

    /// Hands over to the downloaded setup: stops the host, lets go of the single-instance lock,
    /// starts the installer and exits.
    #[cfg(windows)]
    fn install_update(&mut self, release: &update_check::Release, setup: &std::path::Path) {
        let _locked = match update_check::open_verified(release, setup) {
            Ok(f) => f,
            Err(e) => {
                self.host.log(format!("update: {e:#}"));
                self.updater
                    .set(update_check::State::Failed(format!("{e:#}")));
                return;
            }
        };
        self.host.log("update: handing over to the installer");
        let was_hosting = self.host.is_active();
        self.host.stop_and_wait(Duration::from_secs(15));
        crate::win::release_instance();
        match crate::win::run_setup(setup) {
            Ok(()) => crate::win::hand_over(&self.host),
            Err(e) => {
                crate::win::retake_instance();
                self.host.log(format!("update cancelled: {e:#}"));
                if was_hosting {
                    self.start();
                }
                self.updater.set(update_check::State::Failed(
                    "Update cancelled: the installer was not allowed to start. \
                     This version keeps running."
                        .into(),
                ));
            }
        }
    }

    /// Runs `service <rest>` as administrator: in a child process when this app already is one,
    /// else with a UAC prompt.
    #[cfg(windows)]
    fn run_service(&mut self, rest: &[&str]) {
        let args: Vec<String> = std::iter::once("service")
            .chain(rest.iter().copied())
            .map(String::from)
            .collect();
        let what = rest.first().copied().unwrap_or_default().to_string();
        if self.service.elevated {
            let host = self.host.clone();
            let service = self.service.clone();
            host.log(format!("service {what}..."));
            let failed = format!("service {what}");
            let spawned = std::thread::Builder::new()
                .name("ws-service-cmd".into())
                .spawn(move || {
                    let result = std::env::current_exe().and_then(|exe| {
                        std::process::Command::new(exe)
                            .args(&args)
                            .arg("--quiet")
                            .output()
                    });
                    match result {
                        Ok(out) if out.status.success() => {
                            host.log(format!("service {what}: done"))
                        }
                        Ok(out) => {
                            let text = String::from_utf8_lossy(&out.stdout);
                            let last = text.lines().rev().find(|l| !l.trim().is_empty());
                            host.log(format!(
                                "service {what} failed: {}",
                                last.unwrap_or("see service.log")
                            ));
                        }
                        Err(e) => host.log(format!("service {what}: {e}")),
                    }
                    service.refresh();
                });
            if let Err(e) = spawned {
                self.host.log(format!("{failed}: {e}"));
            }
        } else if let Err(e) = crate::win::run_elevated(&args) {
            self.host.log(format!("service: {e:#}"));
        }
        self.service.refresh();
    }

    /// Where the running host can be reached.
    fn running_ui(&mut self, ui: &mut egui::Ui) {
        let status = self.host.state().status.clone();
        if let Status::Running {
            port,
            ips,
            fingerprint,
            self_signed,
            web_root,
        } = &status
        {
            let tunnel_url = self.host.state().tunnel_url.clone();
            ui.label("Open in the browser");
            if let Some(url) = &tunnel_url {
                let url = format!("{url}/");
                if ui
                    .link(RichText::new(&url).monospace())
                    .on_hover_text("Through the Cloudflare Tunnel. Click to copy")
                    .clicked()
                {
                    ui.ctx().copy_text(url);
                }
            }
            if ips.is_empty() {
                ui.monospace(format!("https://<this PC>:{port}/"));
            }
            for ip in ips {
                let url = format!("https://{ip}:{port}/");
                if ui
                    .link(RichText::new(&url).monospace())
                    .on_hover_text("Click to copy")
                    .clicked()
                {
                    ui.ctx().copy_text(url);
                }
            }
            ui.add_space(4.0);
            ui.label("Forward on the router")
                .on_hover_text("Only to reach this PC from outside your network");
            ui.monospace(forward_ports(&self.form.saved));
            ui.add_space(4.0);
            ui.label("Certificate SHA-256");
            ui.add(egui::Label::new(RichText::new(fingerprint).monospace().small()).wrap());
            if *self_signed {
                ui.weak(
                    "Self-signed: browsers warn until you accept it. Compare this \
                         fingerprint before you do. The Cloudflare Tunnel address (Network tab) \
                         has no warning.",
                )
                .on_hover_text(
                    "Someone on the network could show a different certificate; clicking \
                         past that warning would let them pair",
                );
            }
            if let Some(dir) = web_root {
                ui.label(format!("Web client from {}", dir.display()));
            }
            ui.separator();
        }
    }

    fn session_ui(&mut self, ui: &mut egui::Ui) {
        let running = matches!(self.host.state().status, Status::Running { .. });
        let now = Instant::now();
        let (connected, pairing_until, code, locked) = {
            let mut s = self.host.state();
            s.expire(now);
            (
                s.connected.clone(),
                s.pairing_until,
                s.code.clone(),
                s.pairing_locked,
            )
        };

        ui.horizontal(|ui| {
            ui.label("Connected:");
            match &connected {
                Some(name) => {
                    ui.strong(name);
                    if ui.button("Disconnect").clicked() {
                        self.host.command(Command::DropSession);
                    }
                }
                None => {
                    ui.weak("no browser");
                }
            }
        });

        if connected.is_some() {
            self.files_ui(ui);
        }

        let link = self.host.state().pairing_link.clone();
        let view = pairing_view(pairing_until, code.as_ref(), link.is_some(), locked, now);

        bar(ui, |ui| {
            // The service hosts, and its pairing takes an administrator.
            #[cfg(windows)]
            let hand_over = self.service_installed() == Some(true) && !self.service.elevated;
            #[cfg(not(windows))]
            let hand_over = false;
            if hand_over {
                if ui
                    .button("Pair a device (administrator)")
                    .on_hover_text(
                        "Opens this app as administrator, attached to the service, and lets a \
                         browser ask for a pairing code for two minutes",
                    )
                    .clicked()
                {
                    #[cfg(windows)]
                    self.hand_over(true);
                }
            } else if ui
                .add_enabled(running, egui::Button::new("Pair a device"))
                .on_hover_text("Lets a browser ask for a pairing code for two minutes")
                .clicked()
            {
                self.host.command(Command::OpenPairing);
            }
            if let Some(left) = view.countdown {
                let tail = if view.locked {
                    ""
                } else {
                    ": request a code in the browser"
                };
                ui.label(format!(
                    "Pairing open for {}:{:02}{tail}",
                    left / 60,
                    left % 60
                ));
            }
        });
        if let Some(notice) = locked_notice(&view) {
            ui.colored_label(ui.visuals().error_fg_color, notice);
        }
        match (view.stage, &code) {
            (PairingStage::Code, Some(code)) => {
                ui.add_space(4.0);
                ui.label(format!("Type this code in {:?}:", code.device_name));
                ui.label(RichText::new(&code.code).monospace().size(36.0).strong());
                let left = code.expires.saturating_duration_since(now).as_secs();
                ui.weak(format!("expires in {left}s"));
            }
            (PairingStage::AwaitingCode, _) => self.pairing_instructions_ui(ui),
            (PairingStage::CodesLocked, _) => {}
            _ => {}
        }
        if let (true, Some(link)) = (view.offer_qr, &link) {
            if self.first_hint && connected.is_none() {
                ui.label(
                    RichText::new(
                        "First time? Scan this QR code with your phone's camera, then open \
                         the link.",
                    )
                    .strong(),
                );
            }
            self.pairing_qr_ui(ui, link, view.stage != PairingStage::AwaitingCode);
            self.certificate_hint_ui(ui);
        }
        if pairing_until.is_some() || code.is_some() {
            repaint_after(ui.ctx(), Duration::from_millis(500));
        }

        ui.horizontal_wrapped(|ui| {
            if self.confirm_unpair {
                ui.label("Forget every paired browser?");
                if ui.button("Yes, forget them").clicked() {
                    self.host.command(Command::UnpairAll);
                    self.confirm_unpair = false;
                }
                if ui.button("No").clicked() {
                    self.confirm_unpair = false;
                }
            } else if ui
                .add_enabled(running, egui::Button::new("Forget paired browsers..."))
                .clicked()
            {
                self.confirm_unpair = true;
            }
        });
    }

    /// Files shared with the connected browser: pick more, see how they are doing, stop sharing
    /// one.
    fn files_ui(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            #[cfg(windows)]
            if ui
                .button("Send file...")
                .on_hover_text(
                    "Offer files to the browser; it saves them when you click Save there",
                )
                .clicked()
            {
                pick_files(self.host.clone());
            }
            ui.weak("or drop files on this window");
        });
        if self.form.saved.allow_upload {
            ui.horizontal_wrapped(|ui| {
                ui.label("Files from the browser go to");
                let dir = match self.form.saved.upload_dir.trim() {
                    "" => ws_host::options::default_upload_dir(),
                    d => PathBuf::from(d),
                };
                if ui.link(dir.display().to_string()).clicked() {
                    open_folder(&dir);
                }
            });
        }
        let shared = self.host.state().shared.clone();
        if shared.is_empty() {
            return;
        }
        for f in &shared {
            ui.add(egui::Label::new(&f.name).truncate())
                .on_hover_text(&f.name);
            let status = match &f.status {
                FileStatus::Offered => format!("{}, waiting for Save", size(f.size)),
                FileStatus::Sending(n) => {
                    let pct = (n * 100).checked_div(f.size).unwrap_or(100);
                    format!("{pct}% of {}", size(f.size))
                }
                FileStatus::Sent => format!("{}, sent", size(f.size)),
                FileStatus::Cancelled => "stopped by the browser".into(),
                FileStatus::Failed(e) => format!("failed: {e}"),
            };
            ui.horizontal_wrapped(|ui| {
                ui.weak(status);
                if ui.small_button("Stop sharing").clicked() {
                    self.host.command(Command::StopSharing(f.id));
                }
            });
        }
    }

    /// Reinstalls the service with the saved settings.
    #[cfg(windows)]
    fn apply_to_service(&mut self) {
        match self.form.saved.service_args() {
            Ok(rest) => {
                let mut args = vec!["install"];
                args.extend(rest.iter().map(String::as_str));
                self.run_service(&args);
            }
            Err(e) => {
                let e = format!("{e:#}");
                self.host.log(format!("cannot set up the service: {e}"));
                self.form.error = Some(e);
            }
        }
    }

    /// The web-stream service: streams the sign-in screen, UAC prompts and elevated programs.
    #[cfg(windows)]
    fn service_ui(&mut self, ui: &mut egui::Ui) {
        let installed = self.service_installed();
        ui.label(RichText::new("Windows service").strong())
            .on_hover_text(
                "Runs the host as a Windows service, so the browser can also use the sign-in \
                 screen, UAC prompts and programs running as administrator. It uses the saved \
                 settings except the web client folder, received files and browser updates, \
                 and has its own paired browsers",
            );
        ui.label(match installed {
            None => "Not installed: this app hosts",
            Some(_) => "Installed: it hosts this PC instead of this app, with the saved settings",
        });
        ui.scope(|ui| {
            settings_ui::tall(ui);
            ui.horizontal_wrapped(|ui| match installed {
                None => {
                    if ui
                        .button("Install the service")
                        .on_hover_text(
                            "With the saved settings. This app stops its own host first: they \
                         share the ports",
                        )
                        .clicked()
                    {
                        self.apply_to_service();
                    }
                }
                Some(running) => {
                    let (label, action) = if running {
                        ("Stop the service", "stop")
                    } else {
                        ("Start the service", "start")
                    };
                    if ui.button(label).clicked() {
                        self.run_service(&[action]);
                    }
                    if ui
                        .button("Update the service")
                        .on_hover_text("Copies this build to the service and restarts it")
                        .clicked()
                    {
                        self.run_service(&["update"]);
                    }
                    if ui
                        .button("Uninstall")
                        .on_hover_text(
                            "Removes the service; its paired browsers and logs stay. Then this \
                         app hosts again (Start)",
                        )
                        .clicked()
                    {
                        self.run_service(&["uninstall"]);
                    }
                }
            });
        });
    }

    /// Under the tabs: "Updated to vX" once after an update, and a newer version from when a check
    /// finds one until it is installed. The System tab has the latter itself.
    fn update_banner_ui(&mut self, ui: &mut egui::Ui) {
        if let Some(v) = self.updated_to.clone() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(good_color(ui), format!("Updated to version {v}."));
                if ui.small_button("Dismiss").clicked() {
                    self.updated_to = None;
                }
            });
        }
        if self.form.tab == Tab::System {
            return;
        }
        match self.updater.state() {
            update_check::State::Available(r) => {
                let heading = format!("Version {} is available.", r.version);
                self.update_step_ui(ui, Some(&heading));
            }
            update_check::State::Ready(r, _) => {
                let heading = format!("Version {} is downloaded.", r.version);
                self.update_step_ui(ui, Some(&heading));
            }
            update_check::State::Downloading(r, _) => {
                let heading = format!("Downloading version {}", r.version);
                self.update_step_ui(ui, Some(&heading));
            }
            update_check::State::Failed(e) if self.update_clicked => {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                    if ui.small_button("Dismiss").clicked() {
                        self.update_clicked = false;
                    }
                });
            }
            _ => {}
        }
    }

    /// The System tab's updates: this version and the manual check.
    fn updates_ui(&mut self, ui: &mut egui::Ui) {
        ui.strong("Updates");
        ui.label(format!("This is version {}.", update_check::VERSION));
        let busy = matches!(self.updater.state(), update_check::State::Downloading(..));
        bar(ui, |ui| {
            if ui
                .add_enabled(!busy, egui::Button::new("Check for updates"))
                .clicked()
            {
                self.update_clicked = true;
                self.updater.check(true);
            }
            ui.weak("Also downloads the update when there is one.");
        });
        match self.updater.state() {
            update_check::State::Idle => {}
            update_check::State::Checking => {
                ui.weak("Asking GitHub...");
            }
            update_check::State::UpToDate => {
                ui.label("You have the latest version.");
            }
            update_check::State::Available(r) | update_check::State::Ready(r, _) => {
                ui.label(format!("Version {} is newer.", r.version));
                self.update_step_ui(ui, None);
                // Below the button, so that its coming and going doesn't move it.
                if let Some(note) = self.updater.note() {
                    ui.weak(note);
                }
                if !r.notes.is_empty() {
                    ui.weak(&r.notes);
                }
            }
            update_check::State::Downloading(..) => self.update_step_ui(ui, None),
            update_check::State::Failed(e) => {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
        }
        ui.weak(
            "Nothing installs until you press Install now. The installer is not signed: Windows \
             may warn about it.",
        );
    }

    /// The controls for the next step of an update.
    fn update_step_ui(&mut self, ui: &mut egui::Ui, heading: Option<&str>) {
        let connected = self.host.state().connected.clone();
        let action = update_ui::step(
            ui,
            heading,
            &self.updater.state(),
            connected.as_deref(),
            self.form.draft != self.form.saved,
        );
        match action {
            Some(update_ui::Action::Download) => {
                self.update_clicked = true;
                self.updater.download();
            }
            Some(update_ui::Action::Cancel) => self.updater.cancel(),
            Some(update_ui::Action::Install) => {
                #[cfg(windows)]
                if let update_check::State::Ready(release, path) = self.updater.state() {
                    self.update_clicked = true;
                    self.install_update(&release, &path);
                }
            }
            None => {}
        }
    }

    /// A browser asking for a code brings up the tab that shows it.
    fn show_new_code(&mut self) {
        let (code, connected) = {
            let s = self.host.state();
            (
                s.code.as_ref().map(|c| c.code.clone()),
                s.connected.is_some(),
            )
        };
        if code.is_some() && code != self.last_code {
            self.form.tab = Tab::Home;
        }
        self.last_code = code;
        if connected {
            self.first_hint = false;
        }
    }

    fn log_ui(&self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .max_height(140.0)
            .stick_to_bottom(true)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for line in &self.host.state().log {
                    ui.monospace(line);
                }
            });
    }
}

/// The ports a router forwards to this PC, as the host was started.
fn forward_ports(s: &Settings) -> String {
    let mut out = if s.tunnel_on() {
        format!("UDP {}", s.port)
    } else {
        format!("TCP {p}, UDP {p}", p = s.port)
    };
    if s.ice_tcp {
        let tcp = s.ice_tcp_port.unwrap_or(s.port.saturating_add(1));
        out.push_str(&format!(", TCP {tcp}"));
    }
    for p in s
        .extra_udp_ports
        .split([' ', ',', ';'])
        .filter(|p| !p.is_empty())
    {
        out.push_str(&format!(", UDP {p}"));
    }
    out
}

impl settings_ui::Shell for App {
    fn form(&mut self) -> &mut Form {
        &mut self.form
    }

    fn env(&self) -> Env {
        Env {
            service: self.service_installed().is_some(),
            hosting: self.host.is_active(),
            from_source: ws_host::update::can_update_from_source(),
        }
    }

    fn banner(&mut self, ui: &mut egui::Ui) {
        self.update_banner_ui(ui);
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("Open data folder")
                .on_hover_text("Certificate, paired browsers, settings and log")
                .clicked()
            {
                open_folder(&self.form.data_dir);
            }
            let (label, hover) = if self.service_installed().is_some() {
                (
                    "Close tray (service keeps running)",
                    "Closes this app and its tray icon. The Windows service goes on hosting; \
                     stop it on the System tab",
                )
            } else {
                ("Quit", "Stops hosting and closes this app")
            };
            if ui.button(label).on_hover_text(hover).clicked() {
                self.quit(ui.ctx());
            }
        });
    }

    fn page(&mut self, tab: Tab, ui: &mut egui::Ui) {
        match tab {
            Tab::Home => {
                self.status_ui(ui);
                ui.separator();
                self.session_ui(ui);
                ui.separator();
                self.running_ui(ui);
                ui.strong("Activity");
                self.log_ui(ui);
            }
            Tab::Network => self.remote_access_ui(ui),
            Tab::System => {
                self.updates_ui(ui);
                #[cfg(windows)]
                {
                    ui.separator();
                    self.service_ui(ui);
                }
            }
            Tab::Video | Tab::AudioInput | Tab::Access => {}
        }
    }

    fn handle(&mut self, event: settings_ui::Event) {
        match event {
            settings_ui::Event::Saved => {
                let saved = &self.form.saved;
                self.upnp.want(saved.upnp.then(|| saved.forwarded_ports()));
                if self.service_installed().is_some() {
                    #[cfg(windows)]
                    self.apply_to_service();
                } else if self.host.is_active() {
                    self.host.stop();
                    self.restart = true;
                } else {
                    self.host
                        .log("settings saved; they apply when hosting starts");
                }
            }
            settings_ui::Event::Upnp(on) => {
                self.upnp
                    .want(on.then(|| self.form.saved.forwarded_ports()));
            }
            settings_ui::Event::Autostart(on) => {
                #[cfg(windows)]
                match crate::win::set_autostart(on) {
                    Ok(()) => self.form.autostart = Some(on),
                    Err(e) => self.host.log(format!("could not change autostart: {e:#}")),
                }
                #[cfg(not(windows))]
                let _ = on;
            }
            settings_ui::Event::Log(line) => self.host.log(line),
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        #[cfg(windows)]
        {
            if let Some(n) = self.hide_in_frames {
                if n == 0 {
                    crate::win::hide_window();
                    self.hide_in_frames = None;
                } else {
                    self.hide_in_frames = Some(n - 1);
                    ctx.request_repaint();
                }
            }
            if ctx.input(|i| i.viewport().close_requested()) {
                // Closing the window leaves the host running in the tray.
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                crate::win::hide_window();
            }
        }

        #[cfg(windows)]
        {
            self.sync_update_tray();
            if crate::win::take_pair_request() {
                self.form.tab = Tab::Home;
            }
        }
        self.show_new_code();
        self.open_first_pairing();
        if self.restart && !self.host.is_active() {
            self.restart = false;
            self.start();
        }
        #[cfg(windows)]
        {
            let service = self.service_installed().is_some();
            if service != self.tray_service_label && crate::win::set_service_mode(service) {
                self.tray_service_label = service;
            }
        }

        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !dropped.is_empty() {
            if self.host.state().connected.is_some() {
                self.host.command(Command::ShareFiles(dropped));
            } else {
                self.host
                    .log("no browser is connected: connect one, then share the file");
            }
        }

        settings_ui::window(ctx, self);

        // A pending restart waits for the old host to stop.
        if self.restart {
            repaint_after(ctx, Duration::from_millis(100));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.host.stop_and_wait(Duration::from_secs(15));
        upnp::shutdown();
    }
}

/// Opens the file dialog on a thread of its own.
#[cfg(windows)]
fn pick_files(host: Host) {
    let spawned = std::thread::Builder::new()
        .name("ws-pick-files".into())
        .spawn(move || {
            if let Some(paths) = rfd::FileDialog::new()
                .set_title("Send to the browser")
                .pick_files()
            {
                host.command(Command::ShareFiles(paths));
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("file dialog: {e}");
    }
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut unit = 0;
    v /= 1024.0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if v < 10.0 {
        format!("{v:.1} {}", UNITS[unit])
    } else {
        format!("{v:.0} {}", UNITS[unit])
    }
}

fn open_folder(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(windows)]
    let opener = "explorer";
    #[cfg(not(windows))]
    let opener = "xdg-open";
    if let Err(e) = std::process::Command::new(opener).arg(dir).spawn() {
        tracing::warn!("could not open {}: {e}", dir.display());
    }
}

/// Which part of the pairing flow the window is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PairingStage {
    /// Nothing to pair.
    Closed,
    /// Pairing is open and no device has asked for a code yet.
    AwaitingCode,
    /// A device asked and its code is on screen.
    Code,
    /// Pairing is open but codes are locked after wrong guesses.
    CodesLocked,
}

/// What the pairing area shows, decided apart from egui.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PairingView {
    stage: PairingStage,
    /// Whole seconds until pairing closes, while it is open.
    countdown: Option<u64>,
    /// Codes are locked after wrong guesses.
    locked: bool,
    /// Whether the QR code is offered: only with a link.
    offer_qr: bool,
}

/// The code is minted per request and bound to the asking device.
fn pairing_view(
    pairing_until: Option<Instant>,
    code: Option<&PairingCode>,
    has_link: bool,
    locked: bool,
    now: Instant,
) -> PairingView {
    let stage = match (code, pairing_until) {
        (Some(_), _) => PairingStage::Code,
        (None, Some(_)) if locked => PairingStage::CodesLocked,
        (None, Some(_)) => PairingStage::AwaitingCode,
        (None, None) => PairingStage::Closed,
    };
    PairingView {
        stage,
        countdown: pairing_until.map(|u| u.saturating_duration_since(now).as_secs()),
        locked,
        offer_qr: has_link,
    }
}

/// What the pairing card tells a friend about the browser's certificate warning.
const CA_INSTALL_TEXT: &str = "iPhone: open that link in Safari, Allow, then Settings > \
     Profile Downloaded > Install, then Settings > General > About > Certificate Trust Settings > \
     turn on web-stream host CA. Android: Settings > Security > Install a certificate > CA certificate.";

const CERT_WARNING_TEXT: &str = "Your phone will warn that the connection isn't private. That \
     is expected the first time. Tap Show Details > visit this website (iPhone) or Advanced > \
     Proceed (Chrome).";

/// The first and last 8 hex digits of the certificate fingerprint.
#[derive(Debug, PartialEq)]
struct CertificateHint {
    start: String,
    end: String,
}

/// The certificate guidance for the address in the QR code, or `None` when there is nothing to warn
/// about: a CA-signed certificate, or the Cloudflare Tunnel address.
fn certificate_hint(
    host: &str,
    tunnel_url: Option<&str>,
    self_signed: bool,
    fingerprint: &str,
) -> Option<CertificateHint> {
    let through_tunnel = tunnel_url.is_some_and(|t| t.trim_end_matches('/') == host);
    if !self_signed || through_tunnel {
        return None;
    }
    // "AA:BB:...": four bytes at each end.
    let groups: Vec<&str> = fingerprint.split(':').collect();
    if groups.len() < 8 {
        return None;
    }
    Some(CertificateHint {
        start: groups[..4].join(":"),
        end: groups[groups.len() - 4..].join(":"),
    })
}

/// The red notice for locked codes, if any.
fn locked_notice(view: &PairingView) -> Option<&'static str> {
    if !view.locked {
        return None;
    }
    match view.stage {
        PairingStage::CodesLocked => Some(
            "Codes are locked after too many wrong tries. The QR code still works, \
             or click Pair a device again to unlock codes.",
        ),
        PairingStage::Closed => Some(
            "Codes are locked after too many wrong tries. Click Pair a device to \
             unlock them.",
        ),
        PairingStage::AwaitingCode | PairingStage::Code => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(now: Instant) -> PairingCode {
        PairingCode {
            code: "123456".into(),
            device_name: "Phone".into(),
            expires: now + Duration::from_secs(60),
        }
    }

    #[test]
    fn certificate_hint_shows_the_fingerprint_ends() {
        let fp = (0..32)
            .map(|i| format!("{i:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        let h = certificate_hint("https://192.168.1.20:8443", None, true, &fp).unwrap();
        assert_eq!(h.start, "00:01:02:03");
        assert_eq!(h.end, "1C:1D:1E:1F");
    }

    #[test]
    fn no_certificate_hint_for_the_tunnel_or_a_trusted_certificate() {
        let fp = vec!["AB"; 32].join(":");
        let tunnel = Some("https://pc.example.com/");
        assert!(certificate_hint("https://pc.example.com", tunnel, true, &fp).is_none());
        assert!(certificate_hint("https://192.168.1.20:8443", None, false, &fp).is_none());
        assert!(certificate_hint("https://192.168.1.20:8443", tunnel, true, &fp).is_some());
        assert!(certificate_hint("https://x:1", None, true, "short").is_none());
    }

    #[test]
    fn open_without_a_code_asks_the_device_for_one() {
        let now = Instant::now();
        let v = pairing_view(Some(now + Duration::from_secs(90)), None, true, false, now);
        assert_eq!(v.stage, PairingStage::AwaitingCode);
        assert_eq!(v.countdown, Some(90));
        assert!(v.offer_qr);
        assert!(!v.locked);
    }

    #[test]
    fn a_code_takes_over_from_the_instructions() {
        let now = Instant::now();
        let c = code(now);
        let v = pairing_view(
            Some(now + Duration::from_secs(90)),
            Some(&c),
            true,
            false,
            now,
        );
        assert_eq!(v.stage, PairingStage::Code);
        assert_eq!(v.countdown, Some(90));
        assert!(v.offer_qr);
    }

    #[test]
    fn locked_is_reported_whatever_the_stage() {
        let now = Instant::now();
        let v = pairing_view(None, None, false, true, now);
        assert_eq!(v.stage, PairingStage::Closed);
        assert!(v.locked);
        let open = pairing_view(Some(now + Duration::from_secs(5)), None, true, true, now);
        assert_eq!(open.stage, PairingStage::CodesLocked);
        assert!(open.locked);
    }

    #[test]
    fn locked_with_the_window_open_names_the_qr_and_reopening() {
        let now = Instant::now();
        let v = pairing_view(Some(now + Duration::from_secs(60)), None, true, true, now);
        assert_eq!(v.countdown, Some(60));
        assert!(v.offer_qr);
        let notice = locked_notice(&v).expect("a notice while locked");
        assert!(notice.contains("QR code still works"));
        assert!(!notice.contains("Show QR code"));
        assert!(notice.contains("again to unlock"));
        assert!(!notice.contains("ask for"));
    }

    #[test]
    fn locked_with_the_window_closed_promises_no_qr() {
        let now = Instant::now();
        let v = pairing_view(None, None, false, true, now);
        assert!(!v.offer_qr);
        let notice = locked_notice(&v).expect("a notice while locked");
        assert!(!notice.contains("QR"));
        assert!(notice.contains("unlock"));
    }

    #[test]
    fn unlocked_has_no_locked_notice() {
        let now = Instant::now();
        let open = pairing_view(Some(now + Duration::from_secs(5)), None, true, false, now);
        assert_eq!(locked_notice(&open), None);
        assert_eq!(
            locked_notice(&pairing_view(None, None, false, false, now)),
            None
        );
    }

    #[test]
    fn closed_shows_nothing() {
        let now = Instant::now();
        let v = pairing_view(None, None, false, false, now);
        assert_eq!(
            v,
            PairingView {
                stage: PairingStage::Closed,
                countdown: None,
                locked: false,
                offer_qr: false,
            }
        );
    }

    #[test]
    fn a_deadline_already_past_counts_down_to_zero() {
        let deadline = Instant::now();
        let now = deadline + Duration::from_secs(30);
        let v = pairing_view(Some(deadline), None, true, false, now);
        assert_eq!(v.stage, PairingStage::AwaitingCode);
        assert_eq!(v.countdown, Some(0));
        assert!(v.offer_qr);
        assert!(!v.locked);
    }

    #[test]
    fn a_code_without_a_link_offers_no_qr_toggle() {
        let now = Instant::now();
        let c = code(now);
        let v = pairing_view(None, Some(&c), false, false, now);
        assert_eq!(v.stage, PairingStage::Code);
        assert!(!v.offer_qr);
    }
}

/// The whole window, on an `App` that started no host and asked the system nothing.
#[cfg(all(test, windows))]
mod window_tests {
    use egui_kittest::Harness;
    use egui_kittest::kittest::{NodeT, Queryable};

    use super::*;
    use crate::host::SharedFile;
    use crate::update_check::fake;

    const MIN_SIZE: [f32; 2] = [420.0, 360.0];

    fn app(dir: &std::path::Path, updater: Updater) -> App {
        let settings = Settings {
            setup_done: true,
            ..Settings::default()
        };
        App {
            host: Host::new(Arc::new(|_| {})),
            form: Form::new(settings, dir.to_path_buf(), Vec::new(), Vec::new()),
            last_code: None,
            restart: false,
            confirm_unpair: false,
            service: crate::service_watch::Watcher::fake(None),
            first_run: FirstRun::new(),
            first_pairing: false,
            first_hint: false,
            upnp: upnp::mapper(|| {}),
            hide_in_frames: None,
            updater,
            update_clicked: false,
            updated_to: None,
            tray_update: None,
            tray_service_label: false,
        }
    }

    fn window(app: App) -> Harness<'static, App> {
        Harness::builder()
            .with_size(MIN_SIZE)
            .with_max_steps(60)
            .build_state(settings_ui::window, app)
    }

    fn click(harness: &mut Harness<'static, App>, label: &str) {
        harness.get_by_label(label).scroll_to_me();
        harness.run();
        harness.get_by_label(label).click();
        harness.run();
    }

    #[test]
    fn an_update_is_installed_in_three_clicks_and_only_by_the_third() {
        let dir = tempfile::tempdir().unwrap();
        let (source, downloads) = fake::source(Some(fake::release()));
        let updater = Updater::with_source(dir.path(), || {}, source);
        let mut h = window(app(dir.path(), updater));

        click(&mut h, "System");
        click(&mut h, "Check for updates");
        downloads
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .send(Ok(()))
            .unwrap();
        fake::wait(&h.state().updater, |s| {
            matches!(s, update_check::State::Ready(..))
        });
        h.run();
        assert!(matches!(
            h.state().updater.state(),
            update_check::State::Ready(..)
        ));
        click(&mut h, "Install now");
        // The press reached the installer step, which refuses a file that isn't there.
        let state = h.state().updater.state();
        assert!(
            matches!(&state, update_check::State::Failed(e) if e.contains("installer")),
            "{state:?}"
        );
    }

    fn button(h: &Harness<'static, App>, label: &str) -> egui::Rect {
        h.get_by_label(label).rect()
    }

    fn pointer(h: &mut Harness<'static, App>, pos: egui::Pos2, pressed: bool) {
        h.input_mut().events.push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }

    /// The download finishing as Cancel is pressed must not turn the press into an install.
    #[test]
    fn a_press_meant_for_cancel_never_installs() {
        let release = fake::release;
        let downloading = || update_check::State::Downloading(release(), 1_000_000);
        for (size, tab) in [MIN_SIZE, [560.0, 640.0]]
            .into_iter()
            .flat_map(|size| [(size, Tab::Home), (size, Tab::System)])
        {
            for held in [true, false] {
                let what = format!("{size:?} {tab:?} held: {held}");
                let dir = tempfile::tempdir().unwrap();
                let updater = Updater::new(dir.path(), || {});
                let mut a = app(dir.path(), updater);
                a.form.tab = tab;
                a.updater.set(downloading());
                let mut h = window(a);
                h.set_size(size.into());
                h.run();
                h.get_by_label("Cancel").scroll_to_me();
                h.run();
                let cancel = button(&h, "Cancel");
                let pos = cancel.center();
                h.input_mut().events.push(egui::Event::PointerMoved(pos));
                h.step();
                let ready = update_check::State::Ready(release(), "setup.exe".into());
                if held {
                    pointer(&mut h, pos, true);
                    h.step();
                    h.state().updater.set(ready);
                    h.step();
                    h.step();
                } else {
                    h.state().updater.set(ready);
                    pointer(&mut h, pos, true);
                }
                pointer(&mut h, pos, false);
                h.run();
                // An install would have failed on the missing file.
                let state = h.state().updater.state();
                assert!(
                    matches!(state, update_check::State::Ready(..)),
                    "{what}: {state:?}"
                );
                let install = button(&h, "Install now");
                assert!(
                    !install.intersects(cancel),
                    "{what}: {install:?} {cancel:?}"
                );
            }
        }
    }

    fn check_width(h: &Harness<'static, App>, what: &str) {
        for node in h.root().children_recursive() {
            if node.accesskit_node().bounding_box().is_some() {
                let r = node.rect();
                assert!(
                    r.min.x >= 0.0 && r.max.x <= MIN_SIZE[0],
                    "{what}: {r:?} {node:?}"
                );
            }
        }
    }

    #[test]
    fn home_updates_and_service_controls_fit_the_minimum_width() {
        let dir = tempfile::tempdir().unwrap();
        let updater = Updater::new(dir.path(), || {});
        let mut a = app(dir.path(), updater);
        a.host.fake_thread();
        {
            let mut s = a.host.state();
            s.status = Status::Running {
                port: 8443,
                ips: vec!["192.168.100.200".parse().unwrap()],
                fingerprint: vec!["AB"; 32].join(":"),
                self_signed: true,
                web_root: None,
            };
            s.pairing_until = Some(Instant::now() + Duration::from_secs(100));
            s.pairing_link = Some("abcdefghijklmnopqrstuvwxyz012345".into());
            s.code = Some(PairingCode {
                code: "482913".into(),
                device_name: "A phone with a rather long name".into(),
                expires: Instant::now() + Duration::from_secs(50),
            });
            s.connected = Some("A phone with a rather long name".into());
            s.shared = vec![SharedFile {
                id: ws_host::serve::FileId(1),
                name: "a file with a very long name that cannot fit on one line.zip".into(),
                size: 48_000_000,
                status: FileStatus::Offered,
            }];
        }
        a.updated_to = Some("9.0.0".into());
        let mut h = window(a);
        check_width(&h, "home");
        for state in [
            update_check::State::Available(fake::release()),
            update_check::State::Downloading(fake::release(), 1_000_000),
            update_check::State::Ready(fake::release(), "setup.exe".into()),
            update_check::State::Failed("could not reach GitHub: connection timed out".into()),
        ] {
            h.state_mut().update_clicked = true;
            h.state().updater.set(state);
            for tab in [Tab::Home, Tab::System] {
                h.state_mut().form.tab = tab;
                h.run();
                check_width(&h, tab.title());
            }
        }
        for installed in [Some(true), Some(false)] {
            h.state_mut().service = crate::service_watch::Watcher::fake(installed);
            for tab in [Tab::Home, Tab::System] {
                h.state_mut().form.tab = tab;
                h.run();
                check_width(&h, tab.title());
            }
        }
    }
}
