//! Adding or editing a connection profile.

use datadrop_core::{
    AwsTarget, Command, CoreError, Driver, Keychain, Output, PasswordStorage, Profile, SshAuth,
    SshTunnel, SslMode,
};
use egui::RichText;
use egui_phosphor::regular as icon;

use crate::backend::{Backend, Task, poll};
use crate::kit::{self, ModalExt};
use crate::theme;

/// The text fields' width, in the form's right-hand column.
const FIELD_WIDTH: f32 = 380.0;

pub struct ProfileForm {
    /// The profile being edited (`None` for a new one).
    pub previous: Option<String>,
    pub name: String,
    pub driver: Driver,
    pub use_url: bool,
    pub url: String,
    pub host: String,
    pub port: String,
    pub database: String,
    pub user: String,
    pub password: String,
    pub ssl_mode: SslMode,
    pub ssl_root_cert: String,
    pub create_if_missing: bool,
    pub use_ssh: bool,
    pub ssh_host: String,
    pub ssh_port: String,
    pub ssh_user: String,
    pub ssh_method: SshMethod,
    pub ssh_password: String,
    pub ssh_key: String,
    pub ssh_passphrase: String,
    pub passwords: PasswordStorage,
    pub aws_profile: String,
    pub aws_region: String,
    pub aws_endpoint: String,
    pub aws_warn_scans: bool,
    /// Whether the keychain can be used (and why not).
    keychain: Result<(), String>,
    show_password: bool,
    test: Option<Task>,
    /// The server version and, for a database file, its number of tables.
    test_result: Option<Result<(String, Option<u64>), String>>,
    /// A database file was picked or dropped: test it on the next frame.
    probe: bool,
    /// The SSH server's key isn't known: offer to trust it.
    pub untrusted: Option<TrustPrompt>,
    trusting: Option<Task>,
    saving: Option<Task>,
    pub error: Option<String>,
    focused: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SshMethod {
    Agent,
    Password,
    Key,
}

/// An SSH server whose key isn't known yet.
#[derive(Clone, Debug)]
pub struct TrustPrompt {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub key: String,
}

impl TrustPrompt {
    pub fn from_error(e: &CoreError) -> Option<Self> {
        match e {
            CoreError::UnknownHostKey {
                host,
                port,
                fingerprint,
                key,
            } => Some(Self {
                host: host.clone(),
                port: *port,
                fingerprint: fingerprint.clone(),
                key: key.clone(),
            }),
            _ => None,
        }
    }

    pub fn command(&self) -> Command {
        Command::SshTrustHost {
            host: self.host.clone(),
            port: self.port,
            key: self.key.clone(),
        }
    }
}

pub enum FormDone {
    Saved(String),
    Cancelled,
}

impl ProfileForm {
    /// A new profile: its passwords go in the keychain if there is one.
    pub fn new(keychain: Result<(), String>) -> Self {
        let mut f = Self::from_profile(None, &Profile::default());
        if keychain.is_ok() {
            f.passwords = PasswordStorage::Keychain;
        }
        f.keychain = keychain;
        f
    }

    pub fn edit(p: &Profile, keychain: Result<(), String>) -> Self {
        let mut f = Self::from_profile(Some(p.name.clone()), p);
        f.keychain = keychain;
        f
    }

    pub fn new_url(keychain: Result<(), String>) -> Self {
        let mut f = Self::new(keychain);
        f.use_url = true;
        f
    }

    fn from_profile(previous: Option<String>, p: &Profile) -> Self {
        Self {
            previous,
            name: p.name.clone(),
            driver: p.driver,
            use_url: p.url.is_some(),
            url: p.url.clone().unwrap_or_default(),
            host: p.host.clone(),
            port: p.port.map(|n| n.to_string()).unwrap_or_default(),
            database: p.database.clone(),
            user: p.user.clone(),
            password: p.password.clone().unwrap_or_default(),
            ssl_mode: p.ssl_mode,
            ssl_root_cert: p
                .ssl_root_cert
                .as_ref()
                .map(|c| c.display().to_string())
                .unwrap_or_default(),
            create_if_missing: p.create_if_missing,
            use_ssh: p.ssh.is_some(),
            ssh_host: p.ssh.as_ref().map(|t| t.host.clone()).unwrap_or_default(),
            ssh_port: p
                .ssh
                .as_ref()
                .and_then(|t| t.port)
                .map(|n| n.to_string())
                .unwrap_or_default(),
            ssh_user: p.ssh.as_ref().map(|t| t.user.clone()).unwrap_or_default(),
            ssh_method: match p.ssh.as_ref().map(|t| &t.auth) {
                Some(SshAuth::Password { .. }) => SshMethod::Password,
                Some(SshAuth::Key { .. }) => SshMethod::Key,
                _ => SshMethod::Agent,
            },
            ssh_password: match p.ssh.as_ref().map(|t| &t.auth) {
                Some(SshAuth::Password { password }) => password.clone(),
                _ => String::new(),
            },
            ssh_key: match p.ssh.as_ref().map(|t| &t.auth) {
                Some(SshAuth::Key { path, .. }) => path.display().to_string(),
                _ => String::new(),
            },
            ssh_passphrase: match p.ssh.as_ref().map(|t| &t.auth) {
                Some(SshAuth::Key {
                    passphrase: Some(pp),
                    ..
                }) => pp.clone(),
                _ => String::new(),
            },
            passwords: p.passwords,
            aws_profile: p
                .aws
                .as_ref()
                .map(|a| a.profile.clone())
                .unwrap_or_default(),
            aws_region: p.aws.as_ref().map(|a| a.region.clone()).unwrap_or_default(),
            aws_endpoint: p
                .aws
                .as_ref()
                .map(|a| a.endpoint.clone())
                .unwrap_or_default(),
            aws_warn_scans: !p.aws.as_ref().is_some_and(|a| a.skip_scan_warning),
            keychain: Ok(()),
            show_password: false,
            test: None,
            test_result: None,
            probe: false,
            untrusted: None,
            trusting: None,
            saving: None,
            error: None,
            focused: false,
        }
    }

    pub fn build(&self) -> Result<Profile, String> {
        if self.driver.is_aws() {
            let p = Profile {
                name: self.name.trim().to_owned(),
                driver: self.driver,
                aws: Some(AwsTarget {
                    profile: self.aws_profile.trim().to_owned(),
                    region: self.aws_region.trim().to_owned(),
                    endpoint: self.aws_endpoint.trim().to_owned(),
                    skip_scan_warning: !self.aws_warn_scans,
                }),
                ..Profile::default()
            };
            p.validate().map_err(|e| e.to_string())?;
            return Ok(p);
        }
        if self.driver.is_file() {
            let p = Profile {
                name: self.name.trim().to_owned(),
                driver: self.driver,
                database: self.database.trim().to_owned(),
                create_if_missing: self.create_if_missing,
                ..Profile::default()
            };
            p.validate().map_err(|e| e.to_string())?;
            return Ok(p);
        }
        let mut p = Profile {
            name: self.name.trim().to_owned(),
            driver: self.driver,
            user: self.user.trim().to_owned(),
            password: (!self.password.is_empty()).then(|| self.password.clone()),
            passwords: self.passwords,
            ssl_mode: self.ssl_mode,
            ssl_root_cert: (!self.ssl_root_cert.trim().is_empty())
                .then(|| self.ssl_root_cert.trim().into()),
            ..Profile::default()
        };
        if self.use_url {
            if self.url.trim().is_empty() {
                return Err("enter the connection URL".into());
            }
            p.url = Some(self.url.trim().to_owned());
        } else {
            p.host = self.host.trim().to_owned();
            p.port = match self.port.trim() {
                "" => None,
                s => Some(
                    s.parse::<u16>()
                        .map_err(|_| format!("'{s}' isn't a port number"))?,
                ),
            };
            p.database = self.database.trim().to_owned();
        }
        if self.use_ssh {
            p.ssh = Some(SshTunnel {
                host: self.ssh_host.trim().to_owned(),
                port: match self.ssh_port.trim() {
                    "" => None,
                    s => Some(
                        s.parse::<u16>()
                            .map_err(|_| format!("'{s}' isn't an SSH port number"))?,
                    ),
                },
                user: self.ssh_user.trim().to_owned(),
                auth: match self.ssh_method {
                    SshMethod::Agent => SshAuth::Agent,
                    SshMethod::Password => SshAuth::Password {
                        password: self.ssh_password.clone(),
                    },
                    SshMethod::Key => SshAuth::Key {
                        path: self.ssh_key.trim().into(),
                        passphrase: (!self.ssh_passphrase.is_empty())
                            .then(|| self.ssh_passphrase.clone()),
                    },
                },
            });
        }
        p.validate().map_err(|e| e.to_string())?;
        Ok(p)
    }

    /// The form as a modal. Returns once it's saved or cancelled.
    pub fn ui(&mut self, ctx: &egui::Context, backend: &Backend) -> Option<FormDone> {
        if let Some(r) = poll(&mut self.test) {
            self.untrusted = r.as_ref().err().and_then(TrustPrompt::from_error);
            self.test_result = Some(match r {
                Ok(Output::Connected {
                    server_version,
                    tables,
                }) => Ok((server_version, tables)),
                Ok(_) => Ok(("Connected".into(), None)),
                Err(e) if self.untrusted.is_some() => Err(e.to_string()),
                Err(e) => Err(e.to_string()),
            });
        }
        if let Some(r) = poll(&mut self.trusting) {
            match r {
                // Trusted: test again.
                Ok(_) => {
                    self.untrusted = None;
                    if let Ok(profile) = self.build() {
                        self.test_result = None;
                        self.test = Some(backend.run(Command::ConnectionTest { profile }));
                    }
                }
                Err(e) => self.test_result = Some(Err(e.to_string())),
            }
        }
        if std::mem::take(&mut self.probe)
            && let Ok(profile) = self.build()
        {
            if let Some(t) = &self.test {
                t.cancel();
            }
            self.untrusted = None;
            self.test = Some(backend.run(Command::ConnectionTest { profile }));
        }
        if let Some(r) = poll(&mut self.saving) {
            match r {
                Ok(_) => return Some(FormDone::Saved(self.name.trim().to_owned())),
                Err(e) => self.error = Some(e.to_string()),
            }
        }

        let mut done = None;
        let title = if self.previous.is_some() {
            "Edit connection"
        } else {
            "New connection"
        };
        egui::Modal::new(egui::Id::new("profile-form"))
            .styled(ctx)
            .show(ctx, |ui| {
                ui.set_width(760.0);
                kit::sheet_header(ui, title, Some("Pick a database, then how to reach it."));
                let busy = self.saving.is_some();
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| ui.add_enabled_ui(!busy, |ui| self.driver_list(ui)));
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        ui.set_width(520.0);
                        ui.add_enabled_ui(!busy, |ui| self.fields(ui));

                        if let Some(r) = &self.test_result {
                            ui.add_space(6.0);
                            match r {
                                Ok((v, tables)) => ui.label(
                                    RichText::new(format!(
                                        "{} {}",
                                        icon::CHECK_CIRCLE,
                                        connected_text(v, *tables)
                                    ))
                                    .color(theme::colors(ui).ok),
                                ),
                                Err(e) => ui.label(
                                    RichText::new(format!("{} {e}", icon::WARNING_CIRCLE))
                                        .color(ui.visuals().error_fg_color),
                                ),
                            };
                        }
                        if let Some(t) = self.untrusted.clone() {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(format!("{} Key fingerprint:", icon::FINGERPRINT));
                                ui.monospace(&t.fingerprint);
                            });
                            if ui
                                .add_enabled(
                                    self.trusting.is_none(),
                                    egui::Button::new(format!(
                                        "{} Trust this server and connect",
                                        icon::SEAL_CHECK
                                    )),
                                )
                                .on_hover_text(
                                    "Only if the fingerprint matches the server's real key",
                                )
                                .clicked()
                            {
                                self.trusting = Some(backend.run(t.command()));
                            }
                        }
                        if let Some(e) = &self.error {
                            ui.add_space(6.0);
                            ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                        }
                        ui.add_space(6.0);
                        if self.driver.is_aws() {
                            ui.weak(
                                "Credentials come from the AWS profile or the environment \
                                 (including SSO); none are saved here.",
                            );
                        } else if !self.driver.is_file() {
                            ui.weak(
                "Passwords are saved as plain text in your profile files (~/.datadrop/profiles), \
                 readable only by your user account.",
                );
                        }
                    });
                });
                kit::sheet_footer(ui, |ui| {
                    if ui.add_enabled(!busy, kit::primary(ui, "Save")).clicked() {
                        self.error = None;
                        match self.build() {
                            Ok(profile) => {
                                self.saving = Some(backend.run(Command::ProfileSave {
                                    profile,
                                    previous_name: self.previous.clone(),
                                    overwrite: false,
                                }));
                            }
                            Err(e) => self.error = Some(e),
                        }
                    }
                    if ui.add(kit::ghost(ui, "Cancel")).clicked() {
                        if let Some(t) = &self.test {
                            t.cancel();
                        }
                        done = Some(FormDone::Cancelled);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let testing = self.test.is_some();
                        if ui
                            .add_enabled(
                                !testing && !busy,
                                egui::Button::new(format!("{} Test", icon::PLUGS)),
                            )
                            .clicked()
                        {
                            self.test_result = None;
                            match self.build() {
                                Ok(profile) => {
                                    self.test =
                                        Some(backend.run(Command::ConnectionTest { profile }))
                                }
                                Err(e) => self.test_result = Some(Err(e)),
                            }
                        }
                        if testing {
                            ui.spinner();
                        }
                    });
                });
            });
        done
    }

    /// The databases, one per row with its badge: picking one is the driver.
    fn driver_list(&mut self, ui: &mut egui::Ui) {
        let p = theme::colors(ui);
        egui::Frame::new()
            .fill(p.bg)
            .stroke(egui::Stroke::new(1.0, p.border))
            .corner_radius(10)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                ui.set_width(190.0);
                ui.spacing_mut().item_spacing.y = 2.0;
                for d in Driver::ALL {
                    let on = self.driver == d;
                    egui::Frame::new()
                        .fill(if on {
                            p.accent_soft
                        } else {
                            egui::Color32::TRANSPARENT
                        })
                        .corner_radius(8)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                kit::driver_badge(ui, d, 20.0);
                                let text = RichText::new(d.label())
                                    .font(egui::FontId::new(13.0, theme::medium()))
                                    .color(if on { p.text } else { p.muted });
                                if ui
                                    .add(egui::Button::selectable(on, text).frame(false))
                                    .clicked()
                                {
                                    self.driver = d;
                                }
                                if d.is_file() {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new("file").size(11.0).color(p.faint),
                                            )
                                        },
                                    );
                                }
                            });
                        });
                }
            });
    }

    fn fields(&mut self, ui: &mut egui::Ui) {
        let wide = |ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str| {
            let l = ui.label(label);
            let r = ui
                .add(
                    egui::TextEdit::singleline(value)
                        .hint_text(hint)
                        .margin(egui::Margin::symmetric(8, 5))
                        .desired_width(FIELD_WIDTH),
                )
                .labelled_by(l.id);
            ui.end_row();
            r
        };
        egui::Grid::new("profile-fields")
            .num_columns(2)
            .spacing([12.0, 8.0])
            .min_col_width(90.0)
            .show(ui, |ui| {
                let name = wide(ui, "Name", &mut self.name, "e.g. Shop (production)");
                if !self.focused {
                    name.request_focus();
                    self.focused = true;
                }
                if self.driver.is_file() {
                    self.file_fields(ui);
                    return;
                }
                if self.driver.is_aws() {
                    wide(ui, "AWS profile", &mut self.aws_profile, "default");
                    wide(
                        ui,
                        "Region",
                        &mut self.aws_region,
                        "the profile's, e.g. eu-west-2",
                    );
                    wide(
                        ui,
                        "Endpoint",
                        &mut self.aws_endpoint,
                        "optional, e.g. http://localhost:8000 for DynamoDB Local",
                    );
                    ui.label("");
                    ui.checkbox(
                        &mut self.aws_warn_scans,
                        "Warn before a query scans a whole table",
                    );
                    ui.end_row();
                    return;
                }
                ui.label("Connect with");
                ui.horizontal(|ui| {
                    ui.radio_value(&mut self.use_url, false, "Host and port");
                    ui.radio_value(&mut self.use_url, true, "URL");
                });
                ui.end_row();
                if self.use_url {
                    let hint = match self.driver {
                        Driver::Postgres => "postgres://user@host:5432/database",
                        Driver::Mysql | Driver::Sqlite => "mysql://user@host:3306/database",
                        Driver::SqlServer => "sqlserver://user@host:1433/database",
                        Driver::ClickHouse => "clickhouse://user@host:8123/database",
                        Driver::DuckDb => "duckdb:/path/to/file.duckdb",
                        Driver::DynamoDb => "",
                    };
                    wide(ui, "URL", &mut self.url, hint);
                    // Pick the driver from the URL as it's typed.
                    if let Some(d) = Driver::from_url(&self.url) {
                        self.driver = d;
                    }
                } else {
                    wide(ui, "Host", &mut self.host, "localhost");
                    let port_hint = self.driver.default_port().to_string();
                    wide(ui, "Port", &mut self.port, &port_hint);
                    wide(ui, "Database", &mut self.database, "");
                }
                let user_hint = if self.use_url {
                    "if not in the URL"
                } else {
                    ""
                };
                wide(ui, "User", &mut self.user, user_hint);
                let l = ui.label("Password");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.password)
                            .password(!self.show_password)
                            .margin(egui::Margin::symmetric(8, 5))
                            .desired_width(FIELD_WIDTH - 36.0),
                    )
                    .labelled_by(l.id);
                    let eye = if self.show_password {
                        icon::EYE_SLASH
                    } else {
                        icon::EYE
                    };
                    if ui
                        .small_button(eye)
                        .on_hover_text("Show or hide the password")
                        .clicked()
                    {
                        self.show_password = !self.show_password;
                    }
                });
                ui.end_row();
                self.storage_field(ui);
                ui.label("SSL");
                egui::ComboBox::from_id_salt("ssl-mode")
                    .selected_text(self.ssl_mode.as_str())
                    .show_ui(ui, |ui| {
                        for m in SslMode::ALL {
                            ui.selectable_value(&mut self.ssl_mode, m, m.as_str());
                        }
                    })
                    .response
                    .on_hover_text(
                        "prefer: TLS if the server offers it. require: always TLS. \
                         verify-ca / verify-full: also check the certificate (and host name).",
                    );
                ui.end_row();
                let l = ui.label("CA certificate");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.ssl_root_cert)
                            .hint_text("optional, a PEM file")
                            .margin(egui::Margin::symmetric(8, 5))
                            .desired_width(FIELD_WIDTH - 90.0),
                    )
                    .labelled_by(l.id);
                    if ui.button("Browse…").clicked()
                        && let Some(f) = rfd::FileDialog::new()
                            .add_filter("Certificates", &["pem", "crt", "cer"])
                            .add_filter("All files", &["*"])
                            .pick_file()
                    {
                        self.ssl_root_cert = f.display().to_string();
                    }
                });
                ui.end_row();
                ui.label("SSH tunnel");
                ui.checkbox(&mut self.use_ssh, "Connect through an SSH server");
                ui.end_row();
                if self.use_ssh {
                    self.ssh_fields(ui);
                }
            });
    }

    fn ssh_fields(&mut self, ui: &mut egui::Ui) {
        let field =
            |ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, secret: bool| {
                let l = ui.label(label);
                ui.add(
                    egui::TextEdit::singleline(value)
                        .hint_text(hint)
                        .password(secret)
                        .margin(egui::Margin::symmetric(8, 5))
                        .desired_width(FIELD_WIDTH),
                )
                .labelled_by(l.id);
                ui.end_row();
            };
        field(
            ui,
            "SSH host",
            &mut self.ssh_host,
            "bastion.example.com",
            false,
        );
        field(ui, "SSH port", &mut self.ssh_port, "22", false);
        field(ui, "SSH user", &mut self.ssh_user, "", false);
        ui.label("Sign in with");
        ui.horizontal(|ui| {
            ui.radio_value(&mut self.ssh_method, SshMethod::Agent, "SSH agent");
            ui.radio_value(&mut self.ssh_method, SshMethod::Key, "Key file");
            ui.radio_value(&mut self.ssh_method, SshMethod::Password, "Password");
        });
        ui.end_row();
        match self.ssh_method {
            SshMethod::Agent => {}
            SshMethod::Password => {
                field(ui, "SSH password", &mut self.ssh_password, "", true);
            }
            SshMethod::Key => {
                let l = ui.label("Key file");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.ssh_key)
                            .hint_text("~/.ssh/id_ed25519")
                            .margin(egui::Margin::symmetric(8, 5))
                            .desired_width(FIELD_WIDTH - 90.0),
                    )
                    .labelled_by(l.id);
                    if ui.button("Browse…").clicked() {
                        let mut d = rfd::FileDialog::new();
                        if let Some(home) = std::env::home_dir() {
                            d = d.set_directory(home.join(".ssh"));
                        }
                        if let Some(f) = d.pick_file() {
                            self.ssh_key = f.display().to_string();
                        }
                    }
                });
                ui.end_row();
                field(
                    ui,
                    "Passphrase",
                    &mut self.ssh_passphrase,
                    "if the key has one",
                    true,
                );
            }
        }
    }
}

impl ProfileForm {
    /// Where the passwords are kept.
    fn storage_field(&mut self, ui: &mut egui::Ui) {
        ui.label("Keep passwords");
        let text = |s: PasswordStorage| match s {
            PasswordStorage::Keychain => "In the keychain",
            PasswordStorage::File => "In the profile file",
        };
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("password-storage")
                .selected_text(text(self.passwords))
                .show_ui(ui, |ui| {
                    ui.add_enabled_ui(self.keychain.is_ok(), |ui| {
                        ui.selectable_value(
                            &mut self.passwords,
                            PasswordStorage::Keychain,
                            text(PasswordStorage::Keychain),
                        )
                    });
                    ui.selectable_value(
                        &mut self.passwords,
                        PasswordStorage::File,
                        text(PasswordStorage::File),
                    );
                })
                .response
                .on_hover_text(format!(
                    "The keychain is {}. The profile file is plain text, readable only by \
                     your user account.",
                    Keychain::name()
                ));
            if let Err(why) = &self.keychain {
                ui.label(RichText::new(icon::WARNING).color(ui.visuals().warn_fg_color))
                    .on_hover_text(why);
            }
        });
        ui.end_row();
    }

    fn file_fields(&mut self, ui: &mut egui::Ui) {
        let l = ui.label("File");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.database)
                    .hint_text("the database file")
                    .margin(egui::Margin::symmetric(8, 5))
                    .desired_width(FIELD_WIDTH - 90.0),
            )
            .labelled_by(l.id);
            if ui.button("Browse…").clicked() {
                let dialog = if self.driver == Driver::DuckDb {
                    rfd::FileDialog::new().add_filter("DuckDB databases", &["duckdb", "ddb", "db"])
                } else {
                    rfd::FileDialog::new()
                        .add_filter("SQLite databases", &["db", "sqlite", "sqlite3", "db3"])
                }
                .add_filter("All files", &["*"]);
                let picked = if self.create_if_missing {
                    let name = if self.driver == Driver::DuckDb {
                        "database.duckdb"
                    } else {
                        "database.db"
                    };
                    dialog.set_file_name(name).save_file()
                } else {
                    dialog.pick_file()
                };
                if let Some(f) = picked {
                    self.take_file(&f);
                }
            }
        });
        ui.end_row();
        ui.label("");
        ui.checkbox(
            &mut self.create_if_missing,
            "Create the file if it doesn't exist",
        );
        ui.end_row();
        ui.label("");
        drop_zone(ui);
        ui.end_row();
    }

    /// Files dropped on the window while the form is open: the first database file
    /// (or, for SQLite and DuckDB, the first file) becomes the connection's file.
    pub fn drop_files(&mut self, paths: &[std::path::PathBuf]) {
        let file = paths
            .iter()
            .find(|p| crate::welcome::is_database_file(p))
            .or_else(|| paths.first().filter(|_| self.driver.is_file()));
        if let Some(path) = file {
            self.take_file(path);
        }
    }

    /// A database file, picked or dropped: its driver comes from the file, its name
    /// from the file name (unless one was typed), and it's opened to show what it has.
    fn take_file(&mut self, path: &std::path::Path) {
        self.database = path.display().to_string();
        self.use_url = false;
        self.test_result = None;
        if !path.is_file() {
            // A file to create: nothing to look at yet.
            if !self.driver.is_file() {
                self.driver = crate::welcome::driver_for_path(path);
            }
            return;
        }
        self.driver = crate::welcome::driver_for_file(path)
            .unwrap_or_else(|_| crate::welcome::driver_for_path(path));
        if self.name.trim().is_empty() {
            self.name = crate::welcome::profile_name_from_path(path);
        }
        self.probe = true;
    }
}

/// Where a database file can be dropped (anywhere on the window works; this says so).
fn drop_zone(ui: &mut egui::Ui) {
    let p = theme::colors(ui);
    let hovering = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
    let (rect, _) = ui.allocate_exact_size(egui::vec2(FIELD_WIDTH, 96.0), egui::Sense::hover());
    let painter = ui.painter();
    if hovering {
        painter.rect_filled(rect, 8, p.accent_soft);
    }
    let stroke = egui::Stroke::new(1.0, if hovering { p.accent } else { p.border2 });
    let r = rect.shrink(0.5);
    let corners = [
        r.left_top(),
        r.right_top(),
        r.right_bottom(),
        r.left_bottom(),
        r.left_top(),
    ];
    painter.extend(egui::Shape::dashed_line(&corners, stroke, 6.0, 4.0));
    painter.text(
        rect.center() - egui::vec2(0.0, 10.0),
        egui::Align2::CENTER_CENTER,
        "Drop a .duckdb, .db or .sqlite file here",
        egui::FontId::proportional(13.0),
        if hovering { p.accent } else { p.muted },
    );
    painter.text(
        rect.center() + egui::vec2(0.0, 12.0),
        egui::Align2::CENTER_CENTER,
        "or pass it on the command line: datadrop-gui shop.duckdb",
        egui::FontId::proportional(11.5),
        p.faint,
    );
}

/// "Opened DuckDB v1.4.1 · 14 tables" for a database file; "Connected: …" otherwise.
fn connected_text(version: &str, tables: Option<u64>) -> String {
    match tables {
        Some(n) => {
            let tables = if n == 1 {
                "1 table".into()
            } else {
                format!("{n} tables")
            };
            format!("Opened {} · {tables}", short(version))
        }
        None => format!("Connected: {}", short(version)),
    }
}

fn short(s: &str) -> String {
    let first: String = s.chars().take(70).collect();
    if first.len() < s.len() {
        format!("{first}…")
    } else {
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_profiles() {
        let mut f = ProfileForm::new(Ok(()));
        f.name = "shop".into();
        f.host = "db".into();
        f.port = "6543".into();
        f.user = "me".into();
        f.password = "pw".into();
        let p = f.build().unwrap();
        assert_eq!(p.port, Some(6543));
        assert_eq!(p.password.as_deref(), Some("pw"));
        assert!(p.url.is_none());

        f.port = "huge".into();
        assert!(f.build().is_err());

        f.use_url = true;
        f.url = "mysql://h/db".into();
        f.driver = Driver::Mysql;
        let p = f.build().unwrap();
        assert_eq!(p.url.as_deref(), Some("mysql://h/db"));
        assert!(p.host.is_empty(), "host fields aren't saved with a URL");

        // Through SSH, with a key.
        let mut t = ProfileForm::new(Ok(()));
        t.name = "tunnelled".into();
        t.host = "10.0.0.5".into();
        t.use_ssh = true;
        t.ssh_host = "bastion".into();
        t.ssh_user = "ops".into();
        t.ssh_method = SshMethod::Key;
        assert!(t.build().is_err(), "needs the key file");
        t.ssh_key = "/home/me/.ssh/id_ed25519".into();
        t.ssh_passphrase = "pp".into();
        let p = t.build().unwrap();
        let ssh = p.ssh.clone().unwrap();
        assert_eq!(ssh.port(), 22);
        assert_eq!(
            ssh.auth,
            SshAuth::Key {
                path: "/home/me/.ssh/id_ed25519".into(),
                passphrase: Some("pp".into())
            }
        );
        assert_eq!(ProfileForm::edit(&p, Ok(())).build().unwrap(), p);

        // DynamoDB: an AWS profile, a region and maybe an endpoint; nothing else.
        let mut aws = ProfileForm::new(Ok(()));
        aws.name = "orders".into();
        aws.driver = Driver::DynamoDb;
        aws.host = "ignored".into();
        aws.aws_profile = " work ".into();
        aws.aws_region = "eu-west-2".into();
        let p = aws.build().unwrap();
        assert_eq!(
            p.aws,
            Some(AwsTarget {
                profile: "work".into(),
                region: "eu-west-2".into(),
                ..AwsTarget::default()
            })
        );
        assert!(p.host.is_empty());
        assert_eq!(ProfileForm::edit(&p, Ok(())).build().unwrap(), p);
        aws.aws_warn_scans = false;
        let quiet = aws.build().unwrap();
        assert!(quiet.aws.as_ref().unwrap().skip_scan_warning);
        assert_eq!(ProfileForm::edit(&quiet, Ok(())).build().unwrap(), quiet);
        aws.aws_endpoint = "nope".into();
        assert!(aws.build().is_err());

        // SQLite needs only the file.
        let mut lite = ProfileForm::new(Ok(()));
        lite.name = "local".into();
        lite.driver = Driver::Sqlite;
        assert!(lite.build().is_err());
        lite.database = "/tmp/x.db".into();
        lite.create_if_missing = true;
        lite.password = "ignored".into();
        let l = lite.build().unwrap();
        assert_eq!(l.database, "/tmp/x.db");
        assert!(l.create_if_missing && l.password.is_none());

        // Editing round-trips.
        let again = ProfileForm::edit(&p, Ok(())).build().unwrap();
        assert_eq!(again, p);
    }
}
