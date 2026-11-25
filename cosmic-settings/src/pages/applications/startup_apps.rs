use cosmic::iced::{Alignment, Length};
use cosmic::widget::text_input::focus;
use cosmic::widget::{ContextDrawer, button, icon, settings, text};
use cosmic::{Apply, Element, Task, task, widget};
use cosmic_settings_page::section::Entity;
use cosmic_settings_page::{self as page, Content, Info, Section};
use freedesktop_desktop_entry::DesktopEntry;
use itertools::Itertools;
use slotmap::{Key, SlotMap};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tracing::error;

pub static ADD_APPLICATION_SEARCH: LazyLock<widget::Id> =
    LazyLock::new(|| widget::Id::new("ADD_APPLICATION_SEARCH"));

#[derive(Clone, Debug)]
pub struct CachedApps {
    apps: HashMap<DirectoryType, Vec<DesktopEntry>>,
    all_apps: Vec<DesktopEntry>,
    locales: Vec<String>,
}
#[derive(Clone, Debug)]
pub struct Page {
    entity: page::Entity,
    on_enter_handle: Option<cosmic::iced::task::Handle>,
    cached_startup_apps: Option<CachedApps>,
    application_search: String,
    context: Context,
    app_to_remove: Option<DesktopEntry>,
    target_directory_type: Option<DirectoryType>,
}

impl Default for Page {
    fn default() -> Self {
        Self {
            entity: page::Entity::null(),
            on_enter_handle: None,
            cached_startup_apps: None,
            application_search: String::new(),
            context: Context::AddApplication(DirectoryType::User),
            app_to_remove: None,
            target_directory_type: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum Message {
    AddStartupApplication(DirectoryType, DesktopEntry),
    ApplicationSearch(String),
    CancelRemoveStartupApplication,
    RemoveStartupApplication(DirectoryType, DesktopEntry, bool),
    ShowApplicationSidebar(DirectoryType),
    UpdateApplications(CachedApps),
    UpdateStartupApplications(CachedApps),
    FocusAddApplicationSearch,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum DirectoryType {
    User,
}

#[derive(Clone, Debug)]
enum Context {
    AddApplication(DirectoryType),
}

impl From<DirectoryType> for Vec<PathBuf> {
    fn from(val: DirectoryType) -> Self {
        match val {
            DirectoryType::User => vec![
                dirs::config_dir()
                    .expect("config dir not found")
                    .join("autostart"),
            ],
        }
    }
}

impl std::fmt::Display for DirectoryType {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            DirectoryType::User => write!(f, "{}", fl!("startup-apps", "user")),
        }
    }
}

impl From<Message> for crate::app::Message {
    fn from(message: Message) -> Self {
        crate::pages::Message::StartupApps(message).into()
    }
}

impl From<Message> for crate::pages::Message {
    fn from(message: Message) -> Self {
        crate::pages::Message::StartupApps(message)
    }
}

impl page::AutoBind<crate::pages::Message> for Page {}

impl page::Page<crate::pages::Message> for Page {
    fn info(&self) -> Info {
        page::Info::new("startup-apps", "preferences-startup-applications-symbolic")
            .title(fl!("startup-apps"))
            .description(fl!("xdg-entry-startup-apps-comment"))
    }
    fn content(
        &self,
        sections: &mut SlotMap<Entity, Section<crate::pages::Message>>,
    ) -> Option<Content> {
        Some(vec![sections.insert(apps())])
    }

    fn context_drawer(&self) -> ContextDrawer<'_, crate::pages::Message> {
        match &self.context {
            Context::AddApplication(directory_type) => {
                let search = widget::search_input("", &self.application_search)
                    .on_input(|i| Message::ApplicationSearch(i).into())
                    .on_clear(Message::ApplicationSearch(String::new()).into())
                    .id(ADD_APPLICATION_SEARCH.clone())
                    .apply(Element::from);

                cosmic::widget::context_drawer(
                    self.add_application_context_view(directory_type.clone()),
                    crate::pages::Message::CloseContextDrawer,
                )
                .title(fl!("startup-apps", "add-startup-app"))
                .header(search)
            }
        }
    }

    fn on_enter(&mut self) -> Task<crate::pages::Message> {
        if self.app_to_remove.is_some() {
            return Task::none();
        }
        let (task, on_enter_handle) = Task::future(async move {
            let locales = freedesktop_desktop_entry::get_languages_from_env();

            let user_dirs: Vec<PathBuf> = DirectoryType::User.into();
            let user_entries =
                freedesktop_desktop_entry::Iter::new(user_dirs.into_iter()).entries(Some(&locales));

            let mut user_entries_vec = user_entries.collect_vec();
            sort_entries_by_name(&mut user_entries_vec, &locales);

            let mut apps_hash = HashMap::with_capacity(1);
            apps_hash.insert(DirectoryType::User, user_entries_vec);

            Message::UpdateStartupApplications(CachedApps {
                apps: apps_hash,
                all_apps: get_all_apps(locales.clone()),
                locales,
            })
            .into()
        })
        .abortable();

        self.on_enter_handle = Some(on_enter_handle);

        task
    }

    fn dialog(&self) -> Option<crate::pages::Element<'_>> {
        if let Some(app_to_remove) = &self.app_to_remove
            && let Some(cached_startup_apps) = &self.cached_startup_apps
            && let Some(target_directory_type) = &self.target_directory_type
        {
            return Some(
                widget::dialog()
                    .title(fl!(
                        "startup-apps",
                        "remove-dialog-title",
                        name = app_to_remove.name(&cached_startup_apps.locales)
                    ))
                    .icon(icon::from_name("dialog-warning").size(64))
                    .body(fl!("startup-apps", "remove-dialog-description"))
                    .primary_action(
                        button::suggested(fl!("remove")).on_press(
                            Message::RemoveStartupApplication(
                                target_directory_type.clone(),
                                app_to_remove.clone(),
                                true,
                            )
                            .into(),
                        ),
                    )
                    .secondary_action(
                        button::standard(fl!("cancel"))
                            .on_press(Message::CancelRemoveStartupApplication.into()),
                    )
                    .apply(Element::from),
            );
        }
        None
    }

    fn on_leave(&mut self) -> Task<crate::pages::Message> {
        if let Some(handle) = self.on_enter_handle.take() {
            handle.abort();
        }

        Task::none()
    }

    fn set_id(&mut self, entity: page::Entity) {
        self.entity = entity;
    }
}

impl Page {
    pub fn update(&mut self, core: &mut cosmic::Core, message: Message) -> Task<crate::Message> {
        match message {
            Message::UpdateStartupApplications(cached_apps) => {
                self.cached_startup_apps = Some(cached_apps);
            }
            Message::ApplicationSearch(search) => {
                self.application_search = search;
            }
            Message::ShowApplicationSidebar(directory_type) => {
                self.context = Context::AddApplication(directory_type);
                return cosmic::task::message(crate::app::Message::OpenContextDrawer(self.entity))
                    .chain(task::message(Message::FocusAddApplicationSearch));
            }
            Message::AddStartupApplication(directory_type, app) => {
                let mut file_name = app.clone().appid;
                file_name.push_str(".desktop");

                let directories: Vec<PathBuf> = directory_type.clone().into();

                let directory_to_target =
                    directories.first().expect("Always at least one directory");

                _ = std::fs::create_dir_all(directory_to_target.as_path());

                let link_path = directory_to_target.join(file_name);

                // when adding an application, we want to symlink to be more user-friendly
                // this ensures that, as an application gets updated / removed, so does the
                // symlink
                match create_autostart_symlink(&link_path, &app.path) {
                    Ok(true) => {
                        if let Some(ref mut cached_startup_apps) = self.cached_startup_apps {
                            let target_apps = cached_startup_apps.apps.get(&directory_type);
                            if let Some(target_apps) = target_apps {
                                let mut new_apps = target_apps.clone();
                                new_apps.push(app.clone());
                                sort_entries_by_name(&mut new_apps, &cached_startup_apps.locales);

                                cached_startup_apps
                                    .apps
                                    .insert(directory_type.clone(), new_apps);
                            }
                        }
                    }
                    Ok(false) => {}
                    Err(e) => {
                        error!(?e, "Failed to symlink");
                    }
                }

                return cosmic::Task::done(crate::pages::Message::CloseContextDrawer.into());
            }
            Message::RemoveStartupApplication(directory_type, app, confirm) => {
                if !confirm {
                    self.app_to_remove = Some(app);
                    self.target_directory_type = Some(directory_type);
                    return cosmic::task::message(crate::app::Message::Page(self.entity));
                } else {
                    let mut file_name = app.clone().appid;
                    file_name.push_str(".desktop");

                    let directories: Vec<PathBuf> = directory_type.clone().into();

                    let directory_to_target =
                        directories.first().expect("Always at least one directory");

                    let file_path = directory_to_target.join(file_name);

                    if std::fs::symlink_metadata(&file_path).is_ok() {
                        // remove_file works for both regular files & symlinks
                        match std::fs::remove_file(&file_path) {
                            Ok(_) => {
                                if let Some(ref mut cached_startup_apps) = self.cached_startup_apps
                                {
                                    let target_apps = cached_startup_apps.apps.get(&directory_type);
                                    if let Some(target_apps) = target_apps {
                                        let mut new_apps = Vec::new();
                                        for old_app in target_apps {
                                            if old_app != &app {
                                                new_apps.push(old_app.clone());
                                            }
                                        }

                                        cached_startup_apps
                                            .apps
                                            .insert(directory_type.clone(), new_apps);
                                    }
                                }
                            }
                            Err(e) => {
                                error!(?e, "Failed to remove file");
                            }
                        }
                    }
                    self.app_to_remove = None;
                    self.target_directory_type = None;
                }
            }
            Message::CancelRemoveStartupApplication => {
                self.app_to_remove = None;
                self.target_directory_type = None;
            }
            Message::FocusAddApplicationSearch if core.show_context() => {
                // retry until the widget is in the tree and focused or the dialog is removed.
                return cosmic::iced::runtime::task::widget(
                    cosmic::iced::core::widget::operation::focusable::find_focused(),
                )
                .collect()
                .then(|id| {
                    if id
                        .first()
                        .is_some_and(|id| *id == ADD_APPLICATION_SEARCH.clone())
                    {
                        Task::none()
                    } else {
                        focus(ADD_APPLICATION_SEARCH.clone())
                            .chain(task::message(Message::FocusAddApplicationSearch))
                    }
                });
            }
            _ => {}
        }

        Task::none()
    }

    pub fn add_application_context_view(
        &self,
        directory_type: DirectoryType,
    ) -> crate::pages::Element<'_> {
        let cosmic::cosmic_theme::Spacing { space_xs, .. } = cosmic::theme::spacing();

        let mut list = widget::list_column();
        let search_input = &self.application_search.trim().to_lowercase();

        if let Some(startup_apps) = &self.cached_startup_apps {
            let all_startup_apps: HashSet<(&str, PathBuf)> = startup_apps
                .apps
                .values()
                .flatten()
                .map(|app| {
                    (
                        app.appid.as_str(),
                        std::fs::read_link(app.path.clone()).unwrap_or(app.path.clone()),
                    )
                })
                .collect();
            for app in &startup_apps.all_apps {
                if !all_startup_apps.contains(&(app.appid.as_str(), app.path.clone()))
                    && let Some(name) = app.name(&startup_apps.locales)
                    && let Some(exec) = app.exec()
                    && (search_input.is_empty()
                        || exec.to_lowercase().contains(search_input)
                        || name.to_lowercase().contains(search_input))
                {
                    let mut row = widget::row::with_capacity(3)
                        .spacing(space_xs)
                        .align_y(Alignment::Center);

                    row = row.push(
                        icon::from_name(app.icon().unwrap_or("application-default")).size(32),
                    );

                    if let Some(name) = app.name(&startup_apps.locales) {
                        row = row.push(text(name).width(Length::Fill));
                    } else {
                        row = row.push(text(&app.appid).width(Length::Fill));
                    }
                    row = row.push(widget::button::text(fl!("add")).on_press(
                        Message::AddStartupApplication(directory_type.clone(), app.clone()).into(),
                    ));

                    list = list.add(row)
                }
            }
        }

        list.into()
    }
}

fn apps() -> Section<crate::pages::Message> {
    let cosmic::cosmic_theme::Spacing {
        space_xxs,
        space_xs,
        ..
    } = cosmic::theme::spacing();

    Section::default()
        .title(fl!("startup-apps"))
        .view::<Page>(move |_binder, page, _section| {
            let mut view = widget::column::with_capacity(3).spacing(space_xxs);

            if let Some(startup_apps) = &page.cached_startup_apps {
                let order = vec![DirectoryType::User];
                for directory_type in order {
                    let mut section = settings::section();

                    view = view.push(text::heading(directory_type.to_string()));

                    if let Some(apps) = startup_apps.apps.get(&directory_type) {
                        if apps.is_empty() {
                            section = section.add(text::body(fl!("startup-apps", "none")))
                        } else {
                            for app in apps {
                                let mut row = widget::row::with_capacity(3)
                                    .spacing(space_xs)
                                    .align_y(Alignment::Center);

                                row = row.push(
                                    icon::from_name(app.icon().unwrap_or("application-default"))
                                        .size(32),
                                );

                                if let Some(name) = app.name(&startup_apps.locales) {
                                    row = row.push(text::body(name).width(Length::Fill));
                                } else {
                                    row = row.push(text::body(&app.appid).width(Length::Fill));
                                }

                                row = row.push(
                                    button::icon(icon::from_name("edit-delete-symbolic"))
                                        .extra_small()
                                        .on_press(
                                            Message::RemoveStartupApplication(
                                                directory_type.clone(),
                                                app.clone(),
                                                false,
                                            )
                                            .into(),
                                        ),
                                );

                                section = section.add(row)
                            }
                        }
                    }

                    let add_startup_app = widget::button::standard(fl!("startup-apps", "add"))
                        .on_press(Message::ShowApplicationSidebar(directory_type.clone()).into());

                    view = view.push(section).push(
                        widget::container(add_startup_app)
                            .width(Length::Fill)
                            .align_x(Alignment::End),
                    );
                }
            }

            view.into()
        })
}

/// Creates a symbolic link at `link_path` pointing to `target` for the autostart entry.
///
/// Returns `Ok(true)` if the symbolic link was created; `Ok(false)` if the entry already exists and remains unchanged;
/// or an error if the symbolic link could not be created.
fn create_autostart_symlink(link_path: &Path, target: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(link_path) {
        Ok(metadata) => {
            let broken_symlink =
                metadata.file_type().is_symlink() && std::fs::metadata(link_path).is_err();
            if !broken_symlink {
                // A valid entry already exists; leave it as is.
                return Ok(false);
            }
            // Replace the broken symbolic link with a new one.
            std::fs::remove_file(link_path)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    std::os::unix::fs::symlink(target, link_path)?;
    Ok(true)
}

fn sort_entries_by_name(entries: &mut [DesktopEntry], locales: &[String]) {
    entries.sort_by_cached_key(|e| {
        e.name(locales)
            .map(|n| n.to_lowercase())
            .unwrap_or_else(|| e.appid.to_lowercase())
    });
}

fn is_eligible_app(entry: &DesktopEntry) -> bool {
    entry.exec().is_some()
        && super::desktop_entry_is_visible(entry)
        && entry.desktop_entry("X-CosmicApplet").is_none()
        && entry
            .only_show_in()
            .is_none_or(|only_show_in| only_show_in.contains(&"COSMIC"))
        && entry
            .not_show_in()
            .is_none_or(|not_show_in| !not_show_in.contains(&"COSMIC"))
}

fn collect_eligible_apps(entries: impl IntoIterator<Item = DesktopEntry>) -> Vec<DesktopEntry> {
    let mut dedupe = HashSet::new();
    let mut result = Vec::new();

    for entry in entries {
        let app_id = entry.flatpak().unwrap_or_else(|| entry.appid.as_ref());

        // Reserve the ID before eligibility checks: a hidden or otherwise ineligible
        // higher-priority entry must still shadow lower-priority entries with that ID.
        if !dedupe.insert(app_id.to_owned()) {
            continue;
        }

        if is_eligible_app(&entry) {
            result.push(entry);
        }
    }

    result
}

fn get_all_apps(locales: Vec<String>) -> Vec<DesktopEntry> {
    let entries = freedesktop_desktop_entry::Iter::new(freedesktop_desktop_entry::default_paths())
        .entries(Some(&locales));

    let mut result = collect_eligible_apps(entries);
    sort_entries_by_name(&mut result, &locales);
    result
}

#[cfg(test)]
mod visibility_tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn entry(contents: &str, id: &str) -> DesktopEntry {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cosmic-settings-{id}-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join(format!("{id}.desktop"));
        fs::write(&path, contents).unwrap();
        let entry = DesktopEntry::from_path(&path, None::<&[String]>).unwrap();
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
        entry
    }

    const BASE: &str = "[Desktop Entry]\nType=Application\nName=Same Name\nExec=/bin/true\n";

    #[test]
    fn visibility_and_cosmic_show_rules_are_applied() {
        let normal = entry(BASE, "normal");
        assert!(is_eligible_app(&normal));

        assert!(!is_eligible_app(&entry(
            &format!("{BASE}NoDisplay=true\n"),
            "nodisplay"
        )));
        assert!(!is_eligible_app(&entry(
            &format!("{BASE}Hidden=true\n"),
            "hidden"
        )));
        assert!(is_eligible_app(&entry(
            &format!("{BASE}OnlyShowIn=COSMIC;\n"),
            "cosmic"
        )));
        assert!(!is_eligible_app(&entry(
            &format!("{BASE}OnlyShowIn=GNOME;\n"),
            "gnome"
        )));
        assert!(!is_eligible_app(&entry(
            &format!("{BASE}NotShowIn=COSMIC;\n"),
            "not-cosmic"
        )));
    }

    #[test]
    fn hidden_first_entry_shadows_visible_duplicate() {
        let hidden = entry(&format!("{BASE}Hidden=true\n"), "same");
        let visible = entry(BASE, "same");
        assert!(collect_eligible_apps([hidden, visible]).is_empty());
    }

    #[test]
    fn visible_first_entry_shadows_system_duplicate() {
        let user = entry(
            "[Desktop Entry]\nType=Application\nName=User version\nExec=/bin/true\n",
            "same",
        );
        let system = entry(
            "[Desktop Entry]\nType=Application\nName=System version\nExec=/bin/true\n",
            "same",
        );
        let result = collect_eligible_apps([user, system]);
        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0].name(&[] as &[String]).as_deref(),
            Some("User version")
        );
    }

    #[test]
    fn different_desktop_ids_with_the_same_name_remain_distinct() {
        let first = entry(BASE, "first");
        let second = entry(BASE, "second");
        let result = collect_eligible_apps([first, second]);
        assert_eq!(result.len(), 2);
        assert_eq!(
            result[0].name(&[] as &[String]).as_deref(),
            result[1].name(&[] as &[String]).as_deref()
        );
    }
}
