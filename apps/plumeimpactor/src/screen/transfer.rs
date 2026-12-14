//! The export and import dialogs over the accounts page. What goes into the
//! file, and how it is taken in, is [`crate::transfer`].

use std::collections::BTreeSet;
use std::path::PathBuf;

use iced::Length::Fill;
use iced::widget::{button, checkbox, column, container, row, scrollable, text, text_input};
use iced::{Alignment, Element, Task};
use rust_i18n::t;

use super::Impactor;
use crate::transfer::{Bundle, EXTENSION, Error, PASSWORD_MIN_CHARS};
use crate::{appearance, defaults};

#[derive(Clone)]
pub enum Message {
    ShowExport,
    ShowImport,
    /// The file to import, once picked; `None` when the dialog was dismissed.
    FilePicked(Option<PathBuf>),
    ToggleAccount(String),
    SetAll(bool),
    PasswordEdited(String),
    RepeatEdited(String),
    Confirm,
    Cancel,
    /// `None` when the save dialog was dismissed.
    Exported(Result<Option<PathBuf>, Error>),
    Opened(Result<Bundle, Error>),
}

impl std::fmt::Debug for Message {
    /// Hand written so a derived `Debug` can never put a password in a log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("transfer::Message")
    }
}

enum Kind {
    Export { selected: BTreeSet<String> },
    Import { file: PathBuf },
}

/// Open state of either dialog.
pub struct Prompt {
    kind: Kind,
    password: String,
    repeat: String,
    error: Option<String>,
    /// Encrypting, decrypting, or waiting on the save dialog.
    busy: bool,
}

impl Prompt {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            password: String::new(),
            repeat: String::new(),
            error: None,
            busy: false,
        }
    }
}

/// Runs `work` off the UI thread; stretching the password takes seconds in a
/// debug build.
async fn on_thread<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let (tx, rx) = iced::futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    rx.await
        .unwrap_or_else(|_| Err(Error::Io("the worker thread stopped".to_string())))
}

fn show_result(title: String, description: String) {
    // Off the UI thread: rfd's dialog blocks until it is dismissed.
    std::thread::spawn(move || {
        rfd::MessageDialog::new()
            .set_title(&title)
            .set_description(&description)
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    });
}

impl Impactor {
    pub(super) fn update_transfer(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ShowExport => {
                // Start from the account ticked in the list, the likeliest one.
                let selected = self
                    .account_store
                    .as_ref()
                    .and_then(|store| store.selected_account())
                    .map(|account| account.email().clone())
                    .into_iter()
                    .collect();
                self.transfer = Some(Prompt::new(Kind::Export { selected }));
                Task::none()
            }
            Message::ShowImport => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .add_filter(t!("transfer_file_type"), &[EXTENSION])
                        .set_title(t!("transfer_import_title"))
                        .pick_file()
                        .await
                        .map(|file| file.path().to_path_buf())
                },
                Message::FilePicked,
            ),
            Message::FilePicked(file) => {
                if let Some(file) = file {
                    self.transfer = Some(Prompt::new(Kind::Import { file }));
                }
                Task::none()
            }
            Message::Cancel => {
                self.transfer = None;
                Task::none()
            }
            Message::Confirm => self.confirm_transfer(),
            Message::Exported(result) => {
                let Some(prompt) = &mut self.transfer else {
                    return Task::none();
                };
                prompt.busy = false;
                match result {
                    Ok(None) => {}
                    Ok(Some(path)) => {
                        self.transfer = None;
                        show_result(
                            t!("transfer_export_title").to_string(),
                            t!("transfer_exported", path = path.display()).to_string(),
                        );
                    }
                    Err(error) => {
                        log::error!("Failed to export accounts: {error}");
                        prompt.error = Some(error.to_string());
                    }
                }
                Task::none()
            }
            Message::Opened(result) => {
                let imported = result.and_then(|bundle| {
                    // The file on disk is what a run or the refresh daemon
                    // last wrote; this window's copy may be behind it.
                    let mut store = Self::init_account_store_sync();
                    let imported = bundle.install(&defaults::get_data_path(), &mut store);
                    self.account_store = Some(store);
                    imported
                });

                match imported {
                    Ok(imported) => {
                        self.transfer = None;

                        let mut lines = vec![
                            t!("transfer_import_added", count = imported.added.len()).to_string(),
                        ];
                        lines.extend(imported.added.iter().map(|email| format!("  {email}")));
                        if !imported.skipped.is_empty() {
                            lines.push(String::new());
                            lines.push(
                                t!("transfer_import_skipped", count = imported.skipped.len())
                                    .to_string(),
                            );
                            lines.extend(imported.skipped.iter().map(|email| format!("  {email}")));
                        }
                        show_result(t!("transfer_import_title").to_string(), lines.join("\n"));
                    }
                    Err(error) => {
                        log::error!("Failed to import accounts: {error}");
                        if let Some(prompt) = &mut self.transfer {
                            prompt.busy = false;
                            prompt.error = Some(error.to_string());
                        }
                    }
                }
                Task::none()
            }
            edit => {
                let emails: Vec<String> = self
                    .account_store
                    .as_ref()
                    .map(|store| store.accounts().keys().cloned().collect())
                    .unwrap_or_default();
                let Some(prompt) = &mut self.transfer else {
                    return Task::none();
                };
                prompt.error = None;

                match (edit, &mut prompt.kind) {
                    (Message::PasswordEdited(password), _) => prompt.password = password,
                    (Message::RepeatEdited(repeat), _) => prompt.repeat = repeat,
                    (Message::ToggleAccount(email), Kind::Export { selected }) => {
                        if !selected.remove(&email) {
                            selected.insert(email);
                        }
                    }
                    (Message::SetAll(all), Kind::Export { selected }) => {
                        selected.clear();
                        if all {
                            selected.extend(emails);
                        }
                    }
                    _ => {}
                }
                Task::none()
            }
        }
    }

    fn confirm_transfer(&mut self) -> Task<Message> {
        let Some(prompt) = &mut self.transfer else {
            return Task::none();
        };
        if prompt.busy {
            return Task::none();
        }
        let password = prompt.password.clone();

        match &prompt.kind {
            Kind::Export { selected } => {
                let problem = if selected.is_empty() {
                    Some(t!("transfer_none_selected"))
                } else if password.chars().count() < PASSWORD_MIN_CHARS {
                    Some(t!("transfer_password_short", min = PASSWORD_MIN_CHARS))
                } else if password != prompt.repeat {
                    Some(t!("transfer_password_mismatch"))
                } else {
                    None
                };
                if let Some(problem) = problem {
                    prompt.error = Some(problem.to_string());
                    return Task::none();
                }

                // Gathered before asking where to save, so an account that
                // cannot be exported is reported while it can be unticked.
                let emails: Vec<String> = selected.iter().cloned().collect();
                let store = self.account_store.clone().unwrap_or_default();
                let bundle = match Bundle::collect(&defaults::get_data_path(), &store, &emails) {
                    Ok(bundle) => bundle,
                    Err(error) => {
                        prompt.error = Some(error.to_string());
                        return Task::none();
                    }
                };

                prompt.error = None;
                prompt.busy = true;
                let name = format!("accounts-{}.{EXTENSION}", chrono::Utc::now().format("%Y%m%d"));

                Task::perform(
                    async move {
                        let Some(file) = rfd::AsyncFileDialog::new()
                            .add_filter(t!("transfer_file_type"), &[EXTENSION])
                            .set_title(t!("transfer_export_title"))
                            .set_file_name(name)
                            .save_file()
                            .await
                        else {
                            return Ok(None);
                        };
                        let path = file.path().to_path_buf();

                        on_thread(move || {
                            let sealed = bundle.seal(&password)?;
                            std::fs::write(&path, sealed)
                                .map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
                            Ok(Some(path))
                        })
                        .await
                    },
                    Message::Exported,
                )
            }
            Kind::Import { file } => {
                // Both write the account list from a copy of their own, and
                // would drop what is imported meanwhile.
                if self.install_in_flight || self.bulk_queue.is_some() {
                    prompt.error = Some(t!("transfer_wait_for_run").to_string());
                    return Task::none();
                }

                let path = file.clone();
                prompt.error = None;
                prompt.busy = true;

                Task::perform(
                    on_thread(move || {
                        let file = std::fs::read(&path)
                            .map_err(|e| Error::Io(format!("{}: {e}", path.display())))?;
                        Bundle::open(&file, &password)
                    }),
                    Message::Opened,
                )
            }
        }
    }

    pub(super) fn view_transfer_prompt(&self) -> Element<'_, Message> {
        let Some(prompt) = &self.transfer else {
            return container(text("")).into();
        };

        let small = appearance::THEME_FONT_SIZE - 2.0;
        let password_input = |placeholder: String, value: &str| {
            text_input(&placeholder, value)
                .secure(true)
                .size(appearance::THEME_FONT_SIZE)
                .width(Fill)
        };

        let mut body = column![].spacing(appearance::THEME_PADDING);

        let start = match &prompt.kind {
            Kind::Export { selected } => {
                let mut accounts: Vec<_> = self
                    .account_store
                    .iter()
                    .flat_map(|store| store.accounts().values())
                    .collect();
                accounts.sort_by_key(|account| account.email());
                let all = !accounts.is_empty() && selected.len() == accounts.len();

                let list = accounts.into_iter().fold(
                    column![].spacing(appearance::THEME_PADDING),
                    |list, account| {
                        let email = account.email().clone();
                        let label = if account.sign_in_needed() {
                            format!("{email} {}", t!("settings_sign_in_needed"))
                        } else {
                            email.clone()
                        };
                        list.push(
                            checkbox(selected.contains(&email))
                                .label(label)
                                .on_toggle(move |_| Message::ToggleAccount(email.clone())),
                        )
                    },
                );

                body = body
                    .push(
                        text(t!("transfer_export_title")).size(appearance::THEME_FONT_SIZE + 2.0),
                    )
                    .push(text(t!("transfer_export_hint")).size(small))
                    .push(container(scrollable(list).width(Fill)).max_height(130.0))
                    .push(
                        button(text(if all {
                            t!("multi_install_clear")
                        } else {
                            t!("multi_install_all")
                        }))
                        .on_press(Message::SetAll(!all))
                        .style(appearance::s_button),
                    )
                    .push(
                        row![
                            password_input(t!("transfer_password").to_string(), &prompt.password)
                                .on_input(Message::PasswordEdited)
                                .on_submit(Message::Confirm),
                            password_input(
                                t!("transfer_password_repeat").to_string(),
                                &prompt.repeat
                            )
                            .on_input(Message::RepeatEdited)
                            .on_submit(Message::Confirm),
                        ]
                        .spacing(appearance::THEME_PADDING),
                    );
                t!("transfer_export_start", count = selected.len())
            }
            Kind::Import { file } => {
                let name = file
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                body = body
                    .push(
                        text(t!("transfer_import_title")).size(appearance::THEME_FONT_SIZE + 2.0),
                    )
                    .push(text(name))
                    .push(text(t!("transfer_import_hint")).size(small))
                    .push(
                        password_input(t!("transfer_password").to_string(), &prompt.password)
                            .on_input(Message::PasswordEdited)
                            .on_submit(Message::Confirm),
                    );
                t!("transfer_import_start")
            }
        };

        if let Some(error) = &prompt.error {
            body = body.push(text(error).color(iced::Color::from_rgb(1.0, 0.3, 0.3)));
        }

        let start = if prompt.busy {
            t!("transfer_working")
        } else {
            start
        };
        body = body.push(
            row![
                container(text("")).width(Fill),
                button(text(t!("cancel")))
                    .on_press_maybe((!prompt.busy).then_some(Message::Cancel))
                    .style(appearance::s_button),
                button(text(start))
                    .on_press_maybe((!prompt.busy).then_some(Message::Confirm))
                    .style(appearance::p_button),
            ]
            .spacing(appearance::THEME_PADDING)
            .align_y(Alignment::Center),
        );

        let dialog = container(body)
            .padding(appearance::THEME_PADDING * 2.0)
            .max_width(500.0)
            .style(|theme: &iced::Theme| container::Style {
                background: Some(iced::Background::Color(theme.palette().background)),
                border: iced::Border {
                    width: 1.0,
                    color: theme.palette().primary,
                    radius: appearance::THEME_CORNER_RADIUS.into(),
                },
                ..Default::default()
            });

        container(dialog)
            .width(Fill)
            .height(Fill)
            .center(Fill)
            .style(|_theme: &iced::Theme| container::Style {
                background: Some(iced::Background::Color(iced::Color {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.45,
                })),
                ..Default::default()
            })
            .into()
    }
}
