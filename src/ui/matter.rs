//! Adds a Matter device for the frontend's "Add device" flow. Sanctum
//! commissions the device over Bluetooth, then hands it to Home Assistant
//! through a pairing window.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gettextrs::gettext;
use gtk::glib;
use serde_json::json;

use super::scanner::{Outcome, Request, Scanner};
use crate::matter::{self, Device, Failure, Network, Session, trust, wifi};

const MAX_NETWORKS: usize = 12;

type Finish = Box<dyn FnOnce(bool)>;

enum Retry {
    Code,
    Commission,
    Handoff,
}

struct Choice {
    network: Option<wifi::Network>,
    row: adw::ActionRow,
    check: gtk::CheckButton,
}

pub struct AddDevice {
    parent: gtk::Widget,
    dialog: adw::Dialog,
    stack: gtk::Stack,
    code_row: adw::EntryRow,
    code_next: gtk::Button,
    network_group: adw::PreferencesGroup,
    network_note: gtk::Label,
    hidden_row: adw::EntryRow,
    password_row: adw::PasswordEntryRow,
    add_button: gtk::Button,
    other_button: gtk::Button,
    progress: adw::StatusPage,
    failure: adw::StatusPage,
    retry_button: gtk::Button,
    choices: RefCell<Vec<Choice>>,
    scanner: RefCell<Option<Rc<Scanner>>>,
    code: RefCell<String>,
    /// An operational dataset from Home Assistant's preferred Thread network.
    thread: Option<Vec<u8>>,
    roots: RefCell<Option<glib::JoinHandle<Result<trust::Roots, String>>>>,
    ready_roots: RefCell<Option<Rc<trust::Roots>>>,
    session: RefCell<Option<Rc<Session>>>,
    device: RefCell<Option<Rc<Device>>>,
    retry: RefCell<Retry>,
    /// Bumped on each network choice so a slow keyring lookup for an earlier
    /// choice does not fill the password.
    lookup: Cell<u64>,
    closed: Cell<bool>,
    on_finish: RefCell<Option<Finish>>,
}

impl AddDevice {
    /// `dataset` is the hex `active_operational_dataset` the frontend sends
    /// when Home Assistant has a preferred Thread network.
    pub fn start(
        parent: &impl IsA<gtk::Widget>,
        dataset: Option<&str>,
        on_finish: impl FnOnce(bool) + 'static,
    ) -> Rc<Self> {
        let this = Rc::new(Self::build(parent.as_ref(), dataset, Box::new(on_finish)));
        this.connect();
        this.roots
            .replace(Some(glib::spawn_future_local(trust::prepare())));
        let flow = this.clone();
        glib::spawn_future_local(async move {
            if flow.check_connection().await {
                flow.open_scanner();
            } else {
                flow.finish(false);
            }
        });
        this
    }

    fn build(parent: &gtk::Widget, dataset: Option<&str>, on_finish: Finish) -> Self {
        let code_row = adw::EntryRow::builder()
            .title(gettext("Setup Code"))
            .input_purpose(gtk::InputPurpose::Number)
            .build();
        let code_group = adw::PreferencesGroup::builder()
            .description(gettext(
                "Enter the 11- or 21-digit code printed on the device or its packaging.",
            ))
            .build();
        code_group.add(&code_row);
        let code_next = pill(&gettext("_Continue"));
        code_next.set_sensitive(false);
        let code_page = page(&[code_group.upcast_ref(), code_next.upcast_ref()]);

        let network_note = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .visible(false)
            .css_classes(["error"])
            .build();
        let network_group = adw::PreferencesGroup::builder()
            .title(gettext("Wi-Fi Network"))
            .description(gettext(
                "Most Matter devices can only join 2.4 GHz networks.",
            ))
            .build();
        let hidden_row = adw::EntryRow::builder()
            .title(gettext("Network Name"))
            .visible(false)
            .build();
        let password_row = adw::PasswordEntryRow::builder()
            .title(gettext("Password"))
            .build();
        let password_group = adw::PreferencesGroup::new();
        password_group.add(&hidden_row);
        password_group.add(&password_row);
        let add_button = pill(&gettext("_Add Device"));
        let other_button = gtk::Button::builder()
            .label(gettext("_Use Another Network"))
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let network_page = page(&[
            network_note.upcast_ref(),
            network_group.upcast_ref(),
            password_group.upcast_ref(),
            add_button.upcast_ref(),
            other_button.upcast_ref(),
        ]);

        let progress = adw::StatusPage::builder()
            .paintable(&adw::SpinnerPaintable::new(None::<&gtk::Widget>))
            .title(gettext("Adding Device"))
            .build();
        progress.add_css_class("compact");
        let retry_button = pill(&gettext("_Try Again"));
        let failure = adw::StatusPage::builder()
            .icon_name("dialog-warning-symbolic")
            .child(&retry_button)
            .build();
        failure.add_css_class("compact");

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .vhomogeneous(false)
            .build();
        stack.add_named(&code_page, Some("code"));
        stack.add_named(&network_page, Some("network"));
        stack.add_named(&progress, Some("progress"));
        stack.add_named(&failure, Some("failure"));
        let view = adw::ToolbarView::builder().content(&stack).build();
        view.add_top_bar(&adw::HeaderBar::new());
        let dialog = adw::Dialog::builder()
            .title(gettext("Add Matter Device"))
            .content_width(420)
            .content_height(640)
            .child(&view)
            .build();

        Self {
            parent: parent.clone(),
            dialog,
            stack,
            code_row,
            code_next,
            network_group,
            network_note,
            hidden_row,
            password_row,
            add_button,
            other_button,
            progress,
            failure,
            retry_button,
            choices: RefCell::default(),
            scanner: RefCell::default(),
            code: RefCell::default(),
            thread: dataset.and_then(from_hex),
            roots: RefCell::default(),
            ready_roots: RefCell::default(),
            session: RefCell::default(),
            device: RefCell::default(),
            retry: RefCell::new(Retry::Code),
            lookup: Cell::new(0),
            closed: Cell::new(false),
            on_finish: RefCell::new(Some(on_finish)),
        }
    }

    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.code_row.connect_changed({
            let weak = weak.clone();
            move |row| {
                if let Some(this) = weak.upgrade() {
                    this.code_next
                        .set_sensitive(matter::is_setup_code(&row.text()));
                }
            }
        });
        let submit_code = {
            let weak = weak.clone();
            move || {
                if let Some(this) = weak.upgrade() {
                    let text = this.code_row.text();
                    if matter::is_setup_code(&text) {
                        this.code_found(text.to_string());
                    }
                }
            }
        };
        self.code_row.connect_entry_activated({
            let submit = submit_code.clone();
            move |_| submit()
        });
        self.code_next.connect_clicked(move |_| submit_code());
        self.add_button.connect_clicked({
            let weak = weak.clone();
            move |_| {
                if let Some(this) = weak.upgrade() {
                    this.submit_network();
                }
            }
        });
        self.other_button.connect_clicked({
            let weak = weak.clone();
            move |_| {
                if let Some(this) = weak.upgrade() {
                    this.set_listing(true);
                }
            }
        });
        self.retry_button.connect_clicked({
            let weak = weak.clone();
            move |_| {
                if let Some(this) = weak.upgrade() {
                    this.retry();
                }
            }
        });
        self.dialog.connect_closed(move |_| {
            if let Some(this) = weak.upgrade() {
                this.closed();
            }
        });
    }

    /// Commissioning finishes over the local network, so the phone has to be
    /// on it. Returns false when the user cancels.
    async fn check_connection(&self) -> bool {
        while wifi::on_local_network().await == Some(false) {
            let alert = adw::AlertDialog::builder()
                .heading(gettext("Connect to Wi-Fi"))
                .body(gettext(
                    "To add a Matter device, the phone must be on the same network the device will use. Connect to your home Wi-Fi, then continue.",
                ))
                .close_response("cancel")
                .default_response("continue")
                .build();
            alert.add_responses(&[
                ("cancel", &gettext("_Cancel")),
                ("continue", &gettext("C_ontinue")),
            ]);
            if alert.choose_future(Some(&self.parent)).await != "continue" {
                return false;
            }
        }
        true
    }

    fn open_scanner(self: &Rc<Self>) {
        let request = Request {
            title: gettext("Add Matter Device"),
            description: gettext("Scan the Matter QR code on the device or its packaging."),
            alternative: Some(gettext("Enter Setup Code")),
        };
        let weak = Rc::downgrade(self);
        let scanner = Scanner::open(&self.parent, request, move |outcome| {
            let Some(this) = weak.upgrade() else {
                return;
            };
            match outcome {
                Outcome::Found { raw, .. } => {
                    if matter::is_setup_code(&raw) {
                        if let Some(scanner) = this.scanner.take() {
                            scanner.close();
                        }
                        this.present();
                        this.code_found(raw);
                    } else if let Some(scanner) = this.scanner.borrow().as_ref() {
                        scanner.notify(&gettext("That is not a Matter code"));
                    }
                }
                Outcome::Alternative => {
                    this.scanner.take();
                    this.present();
                    this.show("code");
                    this.code_row.grab_focus();
                }
                Outcome::Canceled => {
                    this.scanner.take();
                    this.finish(false);
                }
            }
        });
        self.scanner.replace(Some(scanner));
    }

    fn present(&self) {
        self.dialog.present(Some(&self.parent));
    }

    fn show(&self, name: &str) {
        self.stack.set_visible_child_name(name);
    }

    fn code_found(self: &Rc<Self>, code: String) {
        self.code.replace(code);
        let this = self.clone();
        glib::spawn_future_local(async move {
            if matter::on_network_only(&this.code.borrow()) {
                let code = this.code.borrow().clone();
                this.hand_off(code).await;
            } else if let Some(dataset) = this.thread.clone() {
                this.commission(Network::Thread(dataset)).await;
            } else {
                this.show_networks(None).await;
            }
        });
    }

    async fn show_networks(self: &Rc<Self>, note: Option<String>) {
        self.network_note.set_visible(note.is_some());
        self.network_note
            .set_label(note.as_deref().unwrap_or_default());
        if self.choices.borrow().is_empty() {
            self.progress
                .set_description(Some(&gettext("Looking for Wi-Fi networks…")));
            self.show("progress");
            self.fill_networks(wifi::networks().await);
            let current = self
                .choices
                .borrow()
                .first()
                .and_then(|choice| choice.network.clone())
                .filter(|network| network.current);
            match current {
                Some(network) if !network.two_ghz && note.is_none() => {
                    self.network_note.set_label(&gettext(
                        "The phone's network has no 2.4 GHz access point, which most Matter devices need. Choose a 2.4 GHz network if there is one.",
                    ));
                    self.network_note.set_visible(true);
                    self.set_listing(true);
                }
                Some(_) => self.set_listing(false),
                None => self.set_listing(true),
            }
        }
        self.show("network");
    }

    fn fill_networks(self: &Rc<Self>, networks: Vec<wifi::Network>) {
        let mut choices = Vec::new();
        let mut group: Option<gtk::CheckButton> = None;
        let entries = networks
            .into_iter()
            .take(MAX_NETWORKS)
            .map(Some)
            .chain(std::iter::once(None));
        for network in entries {
            let check = gtk::CheckButton::builder()
                .valign(gtk::Align::Center)
                .build();
            if let Some(first) = &group {
                check.set_group(Some(first));
            } else {
                group = Some(check.clone());
            }
            let row = adw::ActionRow::builder().activatable_widget(&check).build();
            row.add_prefix(&check);
            match &network {
                Some(network) => {
                    row.set_title(&glib::markup_escape_text(&network.name));
                    row.set_subtitle(&subtitle(network));
                }
                None => row.set_title(&gettext("Hidden Network")),
            }
            let weak = Rc::downgrade(self);
            check.connect_toggled(move |check| {
                if check.is_active()
                    && let Some(this) = weak.upgrade()
                {
                    this.network_chosen();
                }
            });
            self.network_group.add(&row);
            choices.push(Choice {
                network,
                row,
                check,
            });
        }
        self.choices.replace(choices);
        if let Some(first) = &group {
            first.set_active(true);
        }
    }

    /// Shows the phone's network for confirmation, or every network to
    /// choose from.
    fn set_listing(&self, listing: bool) {
        for choice in self.choices.borrow().iter() {
            let current = choice.network.as_ref().is_some_and(|n| n.current);
            choice.row.set_visible(listing || current);
            choice.check.set_visible(listing);
        }
        self.other_button.set_visible(!listing);
        self.network_group.set_description(Some(&if listing {
            gettext("Most Matter devices can only join 2.4 GHz networks.")
        } else {
            gettext("The device will join this network.")
        }));
    }

    fn selected(&self) -> Option<Option<wifi::Network>> {
        self.choices
            .borrow()
            .iter()
            .find(|choice| choice.check.is_active())
            .map(|choice| choice.network.clone())
    }

    /// The password row fills from the keyring for the chosen network.
    fn network_chosen(self: &Rc<Self>) {
        let Some(selected) = self.selected() else {
            return;
        };
        self.hidden_row.set_visible(selected.is_none());
        self.password_row.set_text("");
        let Some(network) = selected else {
            return;
        };
        let lookup = self.lookup.get() + 1;
        self.lookup.set(lookup);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let saved = wifi::saved_password(&network.name).await;
            if this.lookup.get() == lookup
                && let Some(password) = saved
            {
                this.password_row.set_text(&password);
            }
        });
    }

    fn submit_network(self: &Rc<Self>) {
        let Some(selected) = self.selected() else {
            return;
        };
        let (ssid, name) = match selected {
            Some(network) => (network.ssid, network.name),
            None => {
                let name = self.hidden_row.text().trim().to_owned();
                if name.is_empty() {
                    self.hidden_row.grab_focus();
                    return;
                }
                (name.as_bytes().to_vec(), name)
            }
        };
        let password = self.password_row.text().to_string();
        let this = self.clone();
        glib::spawn_future_local(async move {
            if this
                .commission(Network::WiFi {
                    ssid,
                    password: password.clone(),
                })
                .await
            {
                wifi::save_password(&name, &password).await;
            }
        });
    }

    async fn roots(&self) -> Result<Rc<trust::Roots>, String> {
        if let Some(roots) = self.ready_roots.borrow().clone() {
            return Ok(roots);
        }
        let task = self.roots.take();
        let result = match task {
            Some(task) => task.await.unwrap_or_else(|_| Err("canceled".into())),
            None => trust::prepare().await,
        };
        let roots = Rc::new(result?);
        self.ready_roots.replace(Some(roots.clone()));
        Ok(roots)
    }

    /// Returns whether the device joined the network.
    async fn commission(self: &Rc<Self>, network: Network) -> bool {
        let is_thread = matches!(network, Network::Thread(_));
        self.retry.replace(Retry::Commission);
        self.progress
            .set_description(Some(&gettext("Getting device certificates…")));
        self.show("progress");
        let roots = match self.roots().await {
            Ok(roots) => roots,
            Err(err) => {
                log::warn!("Could not get the Matter attestation roots: {err}");
                self.fail(
                    &gettext("Device Certificates Unavailable"),
                    &gettext("The list of certified device makers could not be downloaded. Check the connection and try again."),
                );
                return false;
            }
        };
        if self.closed.get() {
            return false;
        }
        self.progress.set_description(Some(&gettext(
            "Setting up the device over Bluetooth. Keep the phone near the device.",
        )));
        let session = match Session::start(&roots).await {
            Ok(session) => Rc::new(session),
            Err(err) => {
                self.fail_with(&err);
                return false;
            }
        };
        self.session.replace(Some(session.clone()));
        let code = self.code.borrow().clone();
        let result = session.commission(&code, network).await;
        if self.closed.get() {
            if let Ok(device) = result {
                leave(&session, &device).await;
            }
            return false;
        }
        match result {
            Ok(device) => {
                self.device.replace(Some(Rc::new(device)));
                self.open_window().await;
                true
            }
            Err(Failure::Unsupported(_)) if is_thread => {
                self.show_networks(None).await;
                false
            }
            Err(Failure::Unsupported(_)) => {
                self.retry.replace(Retry::Code);
                self.fail(
                    &gettext("Thread Device"),
                    &gettext("This device joins a Thread network. Set up a Thread network in Home Assistant, then add the device again."),
                );
                false
            }
            Err(Failure::PasswordRejected) => {
                self.show_networks(Some(gettext(
                    "The device could not join the network because the password was rejected.",
                )))
                .await;
                false
            }
            Err(Failure::NetworkNotFound) => {
                self.show_networks(Some(gettext(
                    "The device could not find that network. Choose a 2.4 GHz network if there is one.",
                )))
                .await;
                false
            }
            Err(err) => {
                self.fail_with(&err);
                false
            }
        }
    }

    async fn open_window(self: &Rc<Self>) {
        let (Some(session), Some(device)) =
            (self.session.borrow().clone(), self.device.borrow().clone())
        else {
            return;
        };
        self.retry.replace(Retry::Handoff);
        self.progress.set_description(Some(&gettext(
            "Adding the device to Home Assistant. This can take a minute.",
        )));
        self.show("progress");
        match session.open_window(&device).await {
            Ok(code) => self.hand_off(code).await,
            Err(err) => {
                log::warn!("Could not open a pairing window: {err}");
                self.fail(
                    &gettext("Could Not Add Device"),
                    &gettext("The device did not open a pairing window for Home Assistant."),
                );
            }
        }
    }

    async fn hand_off(self: &Rc<Self>, code: String) {
        self.retry.replace(Retry::Handoff);
        self.progress.set_description(Some(&gettext(
            "Adding the device to Home Assistant. This can take a minute.",
        )));
        self.show("progress");
        let result = crate::ui::app()
            .client()
            .call(json!({ "type": "matter/commission", "code": code, "network_only": true }))
            .await;
        if self.closed.get() {
            return;
        }
        match result {
            Ok(_) => {
                if let (Some(session), Some(device)) = (self.session.take(), self.device.take()) {
                    glib::spawn_future_local(async move { leave(&session, &device).await });
                }
                self.finish(true);
                self.dialog.force_close();
            }
            Err(err) => {
                log::warn!("Home Assistant could not add the Matter device: {err}");
                self.fail(
                    &gettext("Home Assistant Could Not Add the Device"),
                    &err.to_string(),
                );
            }
        }
    }

    fn fail_with(&self, failure: &Failure) {
        log::warn!("Matter commissioning failed: {failure}");
        let (title, body) = match failure {
            Failure::BluetoothUnavailable(_) => (
                gettext("Bluetooth Is Off"),
                gettext("Turn on Bluetooth and try again."),
            ),
            Failure::DeviceNotFound => (
                gettext("Device Not Found"),
                gettext(
                    "Make sure the device is powered on, close to the phone, and ready to pair. A device that was set up before may need a factory reset.",
                ),
            ),
            Failure::Unreachable => (
                gettext("Device Not Reachable"),
                gettext(
                    "The device joined the network, but the phone could not reach it there. Make sure the phone is on the same network as the device.",
                ),
            ),
            Failure::Attestation(_) => (
                gettext("Device Not Certified"),
                gettext("The device's certificates could not be verified, so it was not added."),
            ),
            Failure::InvalidCode => {
                self.retry.replace(Retry::Code);
                (
                    gettext("Invalid Setup Code"),
                    gettext("Check the code and try again."),
                )
            }
            other => (gettext("Could Not Add Device"), other.to_string()),
        };
        self.fail(&title, &body);
    }

    fn fail(&self, title: &str, body: &str) {
        self.failure.set_title(title);
        self.failure
            .set_description(Some(&glib::markup_escape_text(body)));
        self.show("failure");
    }

    fn retry(self: &Rc<Self>) {
        let retry = std::mem::replace(&mut *self.retry.borrow_mut(), Retry::Code);
        match retry {
            Retry::Code => {
                self.code_row.set_text("");
                self.show("code");
            }
            Retry::Commission => {
                let code = self.code.borrow().clone();
                self.code_found(code);
            }
            Retry::Handoff => {
                let this = self.clone();
                glib::spawn_future_local(async move {
                    if this.device.borrow().is_some() {
                        this.open_window().await;
                    } else {
                        let code = this.code.borrow().clone();
                        this.hand_off(code).await;
                    }
                });
            }
        }
    }

    fn finish(&self, success: bool) {
        if let Some(on_finish) = self.on_finish.take() {
            on_finish(success);
        }
    }

    fn closed(&self) {
        self.closed.set(true);
        if let Some(scanner) = self.scanner.take() {
            scanner.close();
        }
        if let (Some(session), Some(device)) = (self.session.take(), self.device.take()) {
            glib::spawn_future_local(async move { leave(&session, &device).await });
        }
        self.finish(false);
    }
}

/// A device left on Sanctum's fabric takes one of its few fabric slots.
async fn leave(session: &Session, device: &Device) {
    if let Err(err) = session.leave(device).await {
        log::warn!("Could not remove Sanctum's fabric from the Matter device: {err}");
    }
}

fn subtitle(network: &wifi::Network) -> String {
    let band = if network.two_ghz {
        gettext("2.4 GHz")
    } else {
        gettext("5 GHz or higher")
    };
    if network.current {
        format!("{} · {band}", gettext("Connected"))
    } else {
        band
    }
}

fn pill(label: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build()
}

fn page(children: &[&gtk::Widget]) -> gtk::ScrolledWindow {
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(18)
        .margin_start(12)
        .margin_end(12)
        .margin_top(12)
        .margin_bottom(24)
        .build();
    for child in children {
        column.append(*child);
    }
    let clamp = adw::Clamp::builder().child(&column).build();
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .child(&clamp)
        .build()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_datasets() {
        assert_eq!(from_hex("0e08ff"), Some(vec![0x0e, 0x08, 0xff]));
        assert_eq!(from_hex("0e0"), None);
        assert_eq!(from_hex("zz"), None);
    }
}
