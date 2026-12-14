//! The export dialog over the accounts page, and importing. What goes into the
//! file, and how it is taken in, is [`crate::transfer`].

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use iced::Length::Fill;
use iced::widget::{button, checkbox, column, container, row, scrollable, text};
use iced::{Alignment, Element, Task};
use rust_i18n::t;

use super::Impactor;
use crate::transfer::{Bundle, EXTENSION, Error, Imported};
use crate::{appearance, defaults};

#[derive(Debug, Clone)]
pub enum Message {
    ShowImport,
    /// The file to import, once picked; `None` when the dialog was dismissed.
    FilePicked(Option<PathBuf>),

    ShowExport,
    ToggleAccount(String),
    SetAll(bool),
    ToggleRemoveAfter(bool),
    Confirm,
    Cancel,
    /// Where the file went, `None` when the save dialog was dismissed, and the
    /// accounts to remove now that it is written: fixed when the file was put
    /// together, so a tick changed since cannot remove one that is not in it.
    Exported(Result<Option<PathBuf>, Error>, Vec<String>),
}

/// Open state of the export dialog.
#[derive(Default)]
pub struct Prompt {
    selected: BTreeSet<String>,
    /// Take the accounts off this computer once the file is written.
    remove_after: bool,
    error: Option<String>,
    /// The save dialog is up.
    busy: bool,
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

/// Writes the export and reads it back: the accounts may be removed from here
/// on the strength of this file.
fn write_checked(path: &Path, contents: &[u8]) -> Result<(), Error> {
    let io = |error: std::io::Error| Error::Io(format!("{}: {error}", path.display()));

    std::fs::write(path, contents).map_err(io)?;
    if std::fs::read(path).map_err(io)? != contents {
        return Err(io(std::io::Error::other("the file was not written whole")));
    }
    Ok(())
}

fn listed(emails: &[String]) -> impl Iterator<Item = String> {
    emails.iter().map(|email| format!("  {email}"))
}

impl Impactor {
    pub(super) fn update_transfer(&mut self, message: Message) -> Task<Message> {
        match message {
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
            Message::FilePicked(None) => Task::none(),
            Message::FilePicked(Some(file)) => {
                let description = if self.accounts_in_use() {
                    t!("transfer_wait_for_run").to_string()
                } else {
                    match self.import_accounts(&file) {
                        Ok(imported) => {
                            let mut lines =
                                vec![
                                    t!("transfer_import_added", count = imported.added.len())
                                        .to_string(),
                                ];
                            lines.extend(listed(&imported.added));
                            if !imported.skipped.is_empty() {
                                lines.push(String::new());
                                lines.push(
                                    t!("transfer_import_skipped", count = imported.skipped.len())
                                        .to_string(),
                                );
                                lines.extend(listed(&imported.skipped));
                            }
                            lines.join("\n")
                        }
                        Err(error) => {
                            log::error!("Failed to import accounts: {error}");
                            error.to_string()
                        }
                    }
                };
                show_result(t!("transfer_import_title").to_string(), description);
                Task::none()
            }

            Message::ShowExport => {
                // Start from the account ticked in the list, the likeliest one.
                let selected = self
                    .account_store
                    .as_ref()
                    .and_then(|store| store.selected_account())
                    .map(|account| account.email().clone())
                    .into_iter()
                    .collect();
                self.transfer = Some(Prompt {
                    selected,
                    ..Default::default()
                });
                Task::none()
            }
            Message::Cancel => {
                self.transfer = None;
                Task::none()
            }
            Message::ToggleAccount(email) => {
                if let Some(prompt) = &mut self.transfer {
                    prompt.error = None;
                    if !prompt.selected.remove(&email) {
                        prompt.selected.insert(email);
                    }
                }
                Task::none()
            }
            Message::SetAll(all) => {
                if let (Some(prompt), Some(store)) = (&mut self.transfer, &self.account_store) {
                    prompt.error = None;
                    prompt.selected.clear();
                    if all {
                        prompt.selected.extend(store.accounts().keys().cloned());
                    }
                }
                Task::none()
            }
            Message::ToggleRemoveAfter(remove) => {
                if let Some(prompt) = &mut self.transfer {
                    prompt.error = None;
                    prompt.remove_after = remove;
                }
                Task::none()
            }
            Message::Confirm => self.confirm_export(),
            Message::Exported(result, to_remove) => {
                if let Some(prompt) = &mut self.transfer {
                    prompt.busy = false;
                }

                match result {
                    Ok(None) => {}
                    Ok(Some(path)) => {
                        self.transfer = None;

                        let mut lines = vec![
                            t!("transfer_exported", path = path.display()).to_string(),
                            String::new(),
                        ];
                        if to_remove.is_empty() {
                            lines.push(t!("transfer_keep_on_one").to_string());
                        } else {
                            let removed = self.remove_accounts(&to_remove);
                            lines.push(t!("transfer_removed", count = removed.len()).to_string());
                            lines.extend(listed(&removed));
                        }
                        show_result(t!("transfer_export_title").to_string(), lines.join("\n"));
                    }
                    Err(error) => {
                        log::error!("Failed to export accounts: {error}");
                        if let Some(prompt) = &mut self.transfer {
                            prompt.error = Some(error.to_string());
                        }
                    }
                }
                Task::none()
            }
        }
    }

    /// Whether something is running that writes the account list from a copy
    /// of its own, and would undo what is added or removed meanwhile.
    fn accounts_in_use(&self) -> bool {
        self.install_in_flight || self.bulk_queue.is_some()
    }

    fn import_accounts(&mut self, file: &Path) -> Result<Imported, Error> {
        let contents = std::fs::read(file)
            .map_err(|error| Error::Io(format!("{}: {error}", file.display())))?;
        let bundle = Bundle::from_file(&contents)?;

        // The file on disk is what a run or the refresh daemon last wrote;
        // this window's copy may be behind it.
        let mut store = Self::init_account_store_sync();
        let imported = bundle.install(&defaults::get_data_path(), &mut store);
        self.account_store = Some(store);
        imported
    }

    /// Takes exported accounts off this computer, as the Remove button does.
    /// Returns the ones that are gone.
    fn remove_accounts(&mut self, emails: &[String]) -> Vec<String> {
        let mut store = Self::init_account_store_sync();
        let mut removed = Vec::new();
        for email in emails {
            match store.accounts_remove_sync(email) {
                Ok(()) => removed.push(email.clone()),
                Err(error) => log::error!("Failed to remove account after export: {error}"),
            }
        }
        self.account_store = Some(store);
        removed
    }

    fn confirm_export(&mut self) -> Task<Message> {
        let in_use = self.accounts_in_use();
        let Some(prompt) = &mut self.transfer else {
            return Task::none();
        };
        if prompt.busy {
            return Task::none();
        }

        if prompt.selected.is_empty() {
            prompt.error = Some(t!("transfer_none_selected").to_string());
            return Task::none();
        }
        if prompt.remove_after && in_use {
            prompt.error = Some(t!("transfer_wait_for_run").to_string());
            return Task::none();
        }

        // Gathered before asking where to save, so an account that cannot be
        // exported is reported while it can be unticked.
        let emails: Vec<String> = prompt.selected.iter().cloned().collect();
        let store = self.account_store.clone().unwrap_or_default();
        let contents = match Bundle::collect(&defaults::get_data_path(), &store, &emails)
            .and_then(|bundle| bundle.to_file())
        {
            Ok(contents) => contents,
            Err(error) => {
                prompt.error = Some(error.to_string());
                return Task::none();
            }
        };

        prompt.error = None;
        prompt.busy = true;
        let to_remove = if prompt.remove_after {
            emails
        } else {
            Vec::new()
        };
        let name = format!(
            "accounts-{}.{EXTENSION}",
            chrono::Utc::now().format("%Y%m%d")
        );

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
                write_checked(file.path(), &contents)?;
                Ok(Some(file.path().to_path_buf()))
            },
            move |result| Message::Exported(result, to_remove.clone()),
        )
    }

    pub(super) fn view_transfer_prompt(&self) -> Element<'_, Message> {
        let Some(prompt) = &self.transfer else {
            return container(text("")).into();
        };

        let mut accounts: Vec<_> = self
            .account_store
            .iter()
            .flat_map(|store| store.accounts().values())
            .collect();
        accounts.sort_by_key(|account| account.email());
        let all = !accounts.is_empty() && prompt.selected.len() == accounts.len();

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
                    checkbox(prompt.selected.contains(&email))
                        .label(label)
                        .on_toggle(move |_| Message::ToggleAccount(email.clone())),
                )
            },
        );

        let mut body = column![
            text(t!("transfer_export_title")).size(appearance::THEME_FONT_SIZE + 2.0),
            text(t!("transfer_export_hint")).size(appearance::THEME_FONT_SIZE - 2.0),
            container(scrollable(list).width(Fill)).max_height(160.0),
            button(text(if all {
                t!("multi_install_clear")
            } else {
                t!("multi_install_all")
            }))
            .on_press(Message::SetAll(!all))
            .style(appearance::s_button),
            checkbox(prompt.remove_after)
                .label(t!("transfer_remove_after"))
                .on_toggle(Message::ToggleRemoveAfter),
        ]
        .spacing(appearance::THEME_PADDING);

        if let Some(error) = &prompt.error {
            body = body.push(text(error).color(iced::Color::from_rgb(1.0, 0.3, 0.3)));
        }

        body = body.push(
            row![
                container(text("")).width(Fill),
                button(text(t!("cancel")))
                    .on_press_maybe((!prompt.busy).then_some(Message::Cancel))
                    .style(appearance::s_button),
                button(text(t!(
                    "transfer_export_start",
                    count = prompt.selected.len()
                )))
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
