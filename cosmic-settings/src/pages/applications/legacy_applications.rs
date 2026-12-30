// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cosmic::cosmic_config::{self, ConfigGet, ConfigSet};
use cosmic::iced::stream;
use cosmic::widget::{self, ContextDrawer, dropdown, settings, text};
use cosmic::{Apply, Element, Task, surface};
use cosmic_comp_config::{
    CosmicCompConfig, EavesdroppingKeyboardMode, XwaylandDescaling, XwaylandEavesdropping,
    XwaylandEiDecision,
};
use cosmic_randr_shell::List;
use cosmic_settings_page::{self as page, Section, section};
use futures::SinkExt;
use slotmap::{Key, SlotMap};
use tokio::sync::oneshot;
use tracing::error;

#[derive(Clone, Debug)]
pub enum Message {
    CompConfigUpdate(Box<CosmicCompConfig>),
    RandrUpdate(Arc<Result<List, cosmic_randr_shell::Error>>),
    RandrResult(Arc<std::io::Result<ExitStatus>>),
    SetXwaylandDescaling(XwaylandDescaling),
    SetXwaylandKeyboardMode(EavesdroppingKeyboardMode),
    SetXwaylandMouseButtonMode(bool),
    SetXwaylandPrimaryOutput(usize),
    SetXwaylandEiNoPrompt(bool),
    SetXwaylandEiDecision(String, XwaylandEiDecision),
    RemoveXwaylandEiApp(String),
    XwaylandEiSession(HashMap<String, bool>),
    RememberXwaylandEiSessionApp(String),
    ForgetXwaylandEiSessionApp(String),
    OpenXwaylandEiApps,
    Surface(surface::Action<crate::app::Message>),
}

impl From<Message> for crate::pages::Message {
    fn from(message: Message) -> Self {
        crate::pages::Message::LegacyApplications(message)
    }
}

pub struct Page {
    entity: page::Entity,
    refresh_pending: Arc<AtomicBool>,
    randr_handle: Option<(oneshot::Sender<()>, cosmic::iced::task::Handle)>,
    output_options: Vec<String>,
    output_options_selected: usize,
    comp_config: cosmic_config::Config,
    comp_config_descale_xwayland: XwaylandDescaling,
    comp_config_xwayland_eavesdropping: XwaylandEavesdropping,
    comp_config_xwayland_ei_no_prompt: bool,
    comp_config_xwayland_ei_apps: HashMap<String, XwaylandEiDecision>,
    // Unsaved answers the compositor keeps until logout, `true` is allowed
    xwayland_ei_session: HashMap<String, bool>,
    xwayland_ei_decision_labels: [String; 2],
}

const EI_DECISIONS: [XwaylandEiDecision; 2] = [XwaylandEiDecision::Allow, XwaylandEiDecision::Deny];

#[zbus::proxy(
    interface = "com.system76.CosmicComp.Ei",
    default_service = "com.system76.CosmicComp",
    default_path = "/com/system76/CosmicComp/Ei"
)]
trait CompEi {
    #[zbus(property)]
    fn xwayland_session_apps(&self) -> zbus::Result<HashMap<String, bool>>;

    fn forget_xwayland_app(&self, name: &str) -> zbus::Result<()>;
}

impl Default for Page {
    fn default() -> Self {
        let comp_config = cosmic_config::Config::new("com.system76.CosmicComp", 1).unwrap();
        let comp_config_descale_xwayland =
            comp_config.get("descale_xwayland").unwrap_or_else(|err| {
                if err.is_err() {
                    error!(?err, "Failed to read config 'descale_xwayland'");
                }

                XwaylandDescaling::Disabled
            });
        let comp_config_xwayland_eavesdropping = comp_config
            .get("xwayland_eavesdropping")
            .unwrap_or_else(|err| {
                if err.is_err() {
                    error!(?err, "Failed to read config 'xwayland_eavesdropping'");
                }

                Default::default()
            });

        let no_display = fl!("legacy-app-scaling", "no-display");
        let mut page = Self {
            entity: page::Entity::null(),
            refresh_pending: Arc::new(AtomicBool::new(false)),
            randr_handle: None,
            output_options: vec![no_display],
            output_options_selected: 0,
            comp_config,
            comp_config_descale_xwayland,
            comp_config_xwayland_eavesdropping,
            comp_config_xwayland_ei_no_prompt: false,
            comp_config_xwayland_ei_apps: HashMap::new(),
            xwayland_ei_session: HashMap::new(),
            xwayland_ei_decision_labels: [
                fl!("legacy-app-input-emulation", "allow"),
                fl!("legacy-app-input-emulation", "deny"),
            ],
        };
        page.reload_xwayland_ei();
        page
    }
}

impl page::Page<crate::pages::Message> for Page {
    fn content(
        &self,
        sections: &mut SlotMap<section::Entity, Section<crate::pages::Message>>,
    ) -> Option<page::Content> {
        Some(vec![
            sections.insert(legacy_application_global_shortcuts()),
            sections.insert(legacy_application_input_emulation()),
            sections.insert(legacy_application_scaling()),
        ])
    }

    fn set_id(&mut self, entity: page::Entity) {
        self.entity = entity;
    }

    fn context_drawer(&self) -> ContextDrawer<'_, crate::pages::Message> {
        cosmic::widget::context_drawer(
            self.xwayland_ei_apps_view()
                .map(crate::pages::Message::LegacyApplications),
            crate::pages::Message::CloseContextDrawer,
        )
        .title(fl!("legacy-app-input-emulation", "apps"))
    }

    fn info(&self) -> page::Info {
        page::Info::new(
            "legacy-applications",
            "preferences-X11-applications-symbolic",
        )
        .title(fl!("legacy-applications"))
        .description(fl!("xdg-entry-x11-applications-comment"))
    }

    fn on_enter(&mut self) -> Task<crate::pages::Message> {
        let mut tasks = Vec::new();

        tasks.push(cosmic::task::future(on_enter()));

        let refresh_pending = self.refresh_pending.clone();
        let (tx, rx) = cosmic_randr::channel();
        let (canceller, cancelled) = oneshot::channel::<()>();
        let runtime = tokio::runtime::Handle::current();

        // Spawns a background service to monitor for display state changes.
        // This must be spawned onto its own thread because `*mut wayland_sys::client::wl_display` is not Send-able.
        tokio::task::spawn_blocking(move || {
            let dispatcher = std::pin::pin!(async move {
                let Ok((mut context, mut event_queue)) = cosmic_randr::connect(tx) else {
                    return;
                };

                loop {
                    if context.dispatch(&mut event_queue).await.is_err() {
                        return;
                    }
                }
            });

            runtime.block_on(futures::future::select(cancelled, dispatcher));
        });

        // Forward messages from another thread to prevent the monitoring thread from blocking.
        let (randr_task, randr_handle) = Task::stream(stream::channel(
            1,
            |mut sender: futures::channel::mpsc::Sender<_>| async move {
                while let Some(message) = rx.recv().await {
                    if let cosmic_randr::Message::ManagerDone = message
                        && !refresh_pending.swap(true, Ordering::SeqCst)
                    {
                        _ = sender.send(on_enter().await).await;
                    }
                }
            },
        ))
        .abortable();

        tasks.push(randr_task);
        self.randr_handle = Some((canceller, randr_handle));

        cosmic::task::batch(tasks)
    }

    fn subscription(
        &self,
        _core: &cosmic::Core,
    ) -> cosmic::iced::Subscription<crate::pages::Message> {
        use futures::StreamExt;
        cosmic::iced::Subscription::run(|| {
            stream::channel(
                1,
                |mut sender: futures::channel::mpsc::Sender<crate::pages::Message>| async move {
                    let result: zbus::Result<()> = async {
                        let conn = zbus::Connection::session().await?;
                        let proxy = CompEiProxy::new(&conn).await?;
                        // The first item is the current value
                        let mut changes = proxy.receive_xwayland_session_apps_changed().await;
                        while let Some(change) = changes.next().await {
                            let apps = change.get().await?;
                            let _ = sender.send(Message::XwaylandEiSession(apps).into()).await;
                        }
                        Ok(())
                    }
                    .await;
                    if let Err(err) = result {
                        error!(?err, "Failed to watch X11 input emulation session answers");
                    }
                    futures::future::pending::<()>().await;
                },
            )
        })
    }

    fn on_leave(&mut self) -> Task<crate::pages::Message> {
        if let Some((canceller, handle)) = self.randr_handle.take() {
            _ = canceller.send(());
            handle.abort();
        }

        Task::none()
    }
}

pub async fn on_enter() -> crate::pages::Message {
    let randr_fut = cosmic_randr_shell::list();

    crate::pages::Message::LegacyApplications(Message::RandrUpdate(Arc::new(randr_fut.await)))
}

impl page::AutoBind<crate::pages::Message> for Page {}

impl Page {
    fn reload_xwayland_ei(&mut self) {
        self.comp_config_xwayland_ei_no_prompt = self
            .comp_config
            .get("xwayland_ei_no_prompt")
            .unwrap_or_else(|err| {
                if err.is_err() {
                    error!(?err, "Failed to read config 'xwayland_ei_no_prompt'");
                }
                false
            });
        self.comp_config_xwayland_ei_apps = self
            .comp_config
            .get("xwayland_ei_apps")
            .unwrap_or_else(|err| {
                if err.is_err() {
                    error!(?err, "Failed to read config 'xwayland_ei_apps'");
                }
                HashMap::new()
            });
    }

    fn save_xwayland_ei_apps(&self) {
        if let Err(err) = self
            .comp_config
            .set("xwayland_ei_apps", &self.comp_config_xwayland_ei_apps)
        {
            error!(?err, "Failed to set config 'xwayland_ei_apps'");
        }
    }

    pub fn update(&mut self, message: Message) -> Task<crate::app::Message> {
        match message {
            Message::RandrUpdate(randr) => {
                match Arc::into_inner(randr) {
                    Some(Ok(outputs)) => {
                        let output_options_selected = outputs
                            .outputs
                            .values()
                            .filter(|o| o.xwayland_primary.is_some())
                            .position(|o| o.xwayland_primary.is_some_and(std::convert::identity))
                            .map(|x| x + 1)
                            .unwrap_or(0);
                        let mut output_options = vec![fl!("legacy-app-scaling", "no-display")];
                        output_options.extend(
                            outputs
                                .outputs
                                .values()
                                .flat_map(|o| o.xwayland_primary.is_some().then(|| o.name.clone())),
                        );

                        self.output_options_selected = output_options_selected;
                        self.output_options = output_options;
                    }

                    Some(Err(why)) => {
                        tracing::error!(why = why.to_string(), "error fetching displays");
                    }

                    None => (),
                }

                self.refresh_pending.store(false, Ordering::SeqCst);
            }
            Message::RandrResult(result) => {
                if let Some(Err(why)) = Arc::into_inner(result) {
                    tracing::error!(why = why.to_string(), "cosmic-randr error");
                }
            }
            Message::SetXwaylandDescaling(descale) => {
                self.comp_config_descale_xwayland = descale;
                if let Err(err) = self
                    .comp_config
                    .set("descale_xwayland", self.comp_config_descale_xwayland)
                {
                    error!(?err, "Failed to set config 'descale_xwayland'");
                }
            }
            Message::SetXwaylandKeyboardMode(mode) => {
                self.comp_config_xwayland_eavesdropping.keyboard = mode;
                if let Err(err) = self.comp_config.set(
                    "xwayland_eavesdropping",
                    self.comp_config_xwayland_eavesdropping,
                ) {
                    error!(?err, "Failed to set config 'xwayland_eavesdropping'");
                }
            }
            Message::SetXwaylandMouseButtonMode(mode) => {
                self.comp_config_xwayland_eavesdropping.pointer = mode;
                if let Err(err) = self.comp_config.set(
                    "xwayland_eavesdropping",
                    self.comp_config_xwayland_eavesdropping,
                ) {
                    error!(?err, "Failed to set config 'xwayland_eavesdropping'");
                }
            }
            Message::CompConfigUpdate(comp_config) => {
                self.comp_config_xwayland_ei_no_prompt = comp_config.xwayland_ei_no_prompt;
                self.comp_config_xwayland_ei_apps = comp_config.xwayland_ei_apps;
            }
            Message::SetXwaylandEiNoPrompt(no_prompt) => {
                self.comp_config_xwayland_ei_no_prompt = no_prompt;
                if let Err(err) = self.comp_config.set("xwayland_ei_no_prompt", no_prompt) {
                    error!(?err, "Failed to set config 'xwayland_ei_no_prompt'");
                }
            }
            Message::SetXwaylandEiDecision(app, decision) => {
                self.comp_config_xwayland_ei_apps.insert(app, decision);
                self.save_xwayland_ei_apps();
            }
            Message::RemoveXwaylandEiApp(app) => {
                self.comp_config_xwayland_ei_apps.remove(&app);
                self.save_xwayland_ei_apps();
            }
            Message::XwaylandEiSession(apps) => self.xwayland_ei_session = apps,
            Message::OpenXwaylandEiApps => {
                return cosmic::task::message(crate::app::Message::OpenContextDrawer(
                    self.entity,
                    None,
                ));
            }
            Message::RememberXwaylandEiSessionApp(app) => {
                if let Some(&allowed) = self.xwayland_ei_session.get(&app) {
                    let decision = if allowed {
                        XwaylandEiDecision::Allow
                    } else {
                        XwaylandEiDecision::Deny
                    };
                    self.comp_config_xwayland_ei_apps.insert(app, decision);
                    self.save_xwayland_ei_apps();
                }
            }
            Message::ForgetXwaylandEiSessionApp(app) => {
                return cosmic::Task::future(async move {
                    let result: zbus::Result<()> = async {
                        let conn = zbus::Connection::session().await?;
                        CompEiProxy::new(&conn)
                            .await?
                            .forget_xwayland_app(&app)
                            .await
                    }
                    .await;
                    if let Err(err) = result {
                        error!(?err, "Failed to forget X11 input emulation answer");
                    }
                })
                .discard();
            }
            Message::SetXwaylandPrimaryOutput(idx) => {
                let mut task = tokio::process::Command::new("cosmic-randr");
                task.arg("xwayland");
                if idx == 0 {
                    task.arg("--no-primary");
                } else if let Some(output) = self.output_options.get(idx) {
                    task.arg("--primary").arg(output);
                } else {
                    return Task::none();
                }

                return cosmic::task::future(async move {
                    tracing::debug!(?task, "executing");
                    crate::app::Message::PageMessage(crate::pages::Message::LegacyApplications(
                        Message::RandrResult(Arc::new(task.status().await)),
                    ))
                });
            }
            Message::Surface(a) => {
                return cosmic::task::message(crate::app::Message::Surface(a));
            }
        }

        Task::none()
    }
}

pub fn legacy_application_global_shortcuts() -> Section<crate::pages::Message> {
    crate::slab!(descriptions {
        desc = fl!("legacy-app-global-shortcuts", "desc");
        none = fl!("legacy-app-global-shortcuts", "none");
        modifiers = fl!("legacy-app-global-shortcuts", "modifiers");
        combination = fl!("legacy-app-global-shortcuts", "combination");
        all = fl!("legacy-app-global-shortcuts", "all");
        mouse = fl!("legacy-app-global-shortcuts", "mouse");
    });

    Section::default()
        .title(fl!("legacy-app-global-shortcuts"))
        .descriptions(descriptions)
        .view::<Page>(move |_binder, page, section| {
            let title = text::body(&section.title).font(cosmic::font::bold());
            let description = text::body(&section.descriptions[desc]);

            let content = settings::section::<'_, crate::pages::Message>()
                .add(settings::item::builder(&section.descriptions[none]).radio(
                    EavesdroppingKeyboardMode::None,
                    Some(page.comp_config_xwayland_eavesdropping.keyboard),
                    |t| Message::SetXwaylandKeyboardMode(t).into(),
                ))
                .add(
                    settings::item::builder(&section.descriptions[modifiers]).radio(
                        EavesdroppingKeyboardMode::Modifiers,
                        Some(page.comp_config_xwayland_eavesdropping.keyboard),
                        |t| Message::SetXwaylandKeyboardMode(t).into(),
                    ),
                )
                .add(
                    settings::item::builder(&section.descriptions[combination]).radio(
                        EavesdroppingKeyboardMode::Combinations,
                        Some(page.comp_config_xwayland_eavesdropping.keyboard),
                        |t| Message::SetXwaylandKeyboardMode(t).into(),
                    ),
                )
                .add(settings::item::builder(&section.descriptions[all]).radio(
                    EavesdroppingKeyboardMode::All,
                    Some(page.comp_config_xwayland_eavesdropping.keyboard),
                    |t| Message::SetXwaylandKeyboardMode(t).into(),
                ))
                .add(
                    settings::item::builder(&section.descriptions[mouse])
                        .toggler(page.comp_config_xwayland_eavesdropping.pointer, |t| {
                            Message::SetXwaylandMouseButtonMode(t).into()
                        }),
                );

            widget::column::with_capacity(3)
                .push(title)
                .push(description)
                .push(content)
                .spacing(cosmic::theme::spacing().space_xxs)
                .apply(cosmic::Element::from)
                .map(Into::into)
        })
}

pub fn legacy_application_input_emulation() -> Section<crate::pages::Message> {
    crate::slab!(descriptions {
        desc = fl!("legacy-app-input-emulation", "desc");
        allow_all = fl!("legacy-app-input-emulation", "allow-all");
        allow_all_desc = fl!("legacy-app-input-emulation", "allow-all-desc");
        apps = fl!("legacy-app-input-emulation", "apps");
    });

    Section::default()
        .title(fl!("legacy-app-input-emulation"))
        .descriptions(descriptions)
        .view::<Page>(move |_binder, page, section| {
            let descriptions = &section.descriptions;
            let title = text::body(&section.title).font(cosmic::font::bold());
            let description = text::body(&descriptions[desc]);

            let session_only = page
                .xwayland_ei_session
                .keys()
                .filter(|name| !page.comp_config_xwayland_ei_apps.contains_key(*name))
                .count();
            let count = page.comp_config_xwayland_ei_apps.len() + session_only;

            let content = settings::section()
                .add(
                    settings::item::builder(&descriptions[allow_all])
                        .description(&descriptions[allow_all_desc])
                        .toggler(
                            page.comp_config_xwayland_ei_no_prompt,
                            Message::SetXwaylandEiNoPrompt,
                        ),
                )
                .add(crate::widget::go_next_with_item(
                    &descriptions[apps],
                    text::body(fl!(
                        "legacy-app-input-emulation",
                        "apps-count",
                        count = count
                    )),
                    Message::OpenXwaylandEiApps,
                ));

            widget::column::with_capacity(3)
                .push(title)
                .push(description)
                .push(content)
                .spacing(cosmic::theme::spacing().space_xxs)
                .apply(Element::from)
                .map(crate::pages::Message::LegacyApplications)
        })
}

impl Page {
    fn xwayland_ei_apps_view(&self) -> Element<'_, Message> {
        let page = self;
        let spacing = cosmic::theme::spacing();
        let remembered = fl!("legacy-app-input-emulation", "remembered");
        let remembered_desc = fl!("legacy-app-input-emulation", "remembered-desc");
        let empty = fl!("legacy-app-input-emulation", "empty");
        let remove = fl!("legacy-app-input-emulation", "remove");
        let session = fl!("legacy-app-input-emulation", "session");
        let session_desc = fl!("legacy-app-input-emulation", "session-desc");
        let remember = fl!("legacy-app-input-emulation", "remember");

        let header = |title, caption| {
            widget::column::with_children(vec![
                text::heading(title).into(),
                text::caption(caption).into(),
            ])
            .spacing(spacing.space_xxxs)
        };
        let mut apps = settings::section().header(header(remembered, remembered_desc));
        if page.comp_config_xwayland_ei_apps.is_empty() {
            apps = apps.add(settings::item_row(vec![text::body(empty).into()]));
        }
        // Sorted, so rows don't move around when the compositor saves a new app
        let mut names: Vec<_> = page.comp_config_xwayland_ei_apps.iter().collect();
        names.sort_by_key(|(name, _)| *name);
        for (name, decision) in names {
            let selected = EI_DECISIONS.iter().position(|d| d == decision);
            let app = name.clone();
            let decision = dropdown::popup_dropdown(
                &page.xwayland_ei_decision_labels,
                selected,
                move |i| Message::SetXwaylandEiDecision(app.clone(), EI_DECISIONS[i]),
                cosmic::iced::window::Id::RESERVED,
                Message::Surface,
                |a| crate::app::Message::PageMessage(crate::pages::Message::LegacyApplications(a)),
            );
            let remove = widget::button::icon(widget::icon::from_name("edit-delete-symbolic"))
                .extra_small()
                .tooltip(remove.clone())
                .on_press(Message::RemoveXwaylandEiApp(name.clone()));
            let controls = widget::row::with_children(vec![decision.into(), remove.into()])
                .spacing(spacing.space_xs)
                .align_y(cosmic::iced::Alignment::Center);
            apps = apps.add(settings::item(name.as_str(), controls));
        }

        let mut session_apps = settings::section().header(header(session, session_desc));
        let mut names: Vec<_> = page.xwayland_ei_session.iter().collect();
        names.sort_by_key(|(name, _)| *name);
        for &(name, &allowed) in &names {
            let label = &page.xwayland_ei_decision_labels[usize::from(!allowed)];
            let remember = widget::button::text(remember.clone())
                .on_press(Message::RememberXwaylandEiSessionApp(name.clone()));
            let forget = widget::button::icon(widget::icon::from_name("edit-delete-symbolic"))
                .extra_small()
                .tooltip(remove.clone())
                .on_press(Message::ForgetXwaylandEiSessionApp(name.clone()));
            let controls = widget::row::with_children(vec![
                text::body(label).into(),
                remember.into(),
                forget.into(),
            ])
            .spacing(spacing.space_xs)
            .align_y(cosmic::iced::Alignment::Center);
            session_apps = session_apps.add(settings::item(name.as_str(), controls));
        }

        widget::column::with_capacity(2)
            .push(apps)
            .push_maybe((!names.is_empty()).then_some(session_apps))
            .spacing(spacing.space_m)
            .into()
    }
}

pub fn legacy_application_scaling() -> Section<crate::pages::Message> {
    crate::slab!(descriptions {
        gaming = fl!("legacy-app-scaling", "scaled-gaming");
        gaming_desc = fl!("legacy-app-scaling", "gaming-description");
        apps = fl!("legacy-app-scaling", "scaled-applications");
        apps_desc = fl!("legacy-app-scaling", "applications-description");
        compat = fl!("legacy-app-scaling", "scaled-compatibility");
        compat_desc = fl!("legacy-app-scaling", "compatibility-description");
        preferred_display = fl!("legacy-app-scaling", "preferred-display");

    });

    Section::default()
        .title(fl!("legacy-app-scaling"))
        .descriptions(descriptions)
        .view::<Page>(move |_binder, page, section| {
            let descriptions = &section.descriptions;
            widget::settings::section()
                .title(&section.title)
                .add(
                    widget::settings::item::builder(&descriptions[gaming])
                        .description(&descriptions[gaming_desc])
                        .radio(
                            XwaylandDescaling::Fractional,
                            Some(page.comp_config_descale_xwayland),
                            Message::SetXwaylandDescaling,
                        ),
                )
                .add(
                    widget::settings::item::builder(&descriptions[apps])
                        .description(&descriptions[apps_desc])
                        .radio(
                            XwaylandDescaling::Enabled,
                            Some(page.comp_config_descale_xwayland),
                            Message::SetXwaylandDescaling,
                        ),
                )
                .add(
                    widget::settings::item::builder(&descriptions[compat])
                        .description(&descriptions[compat_desc])
                        .radio(
                            XwaylandDescaling::Disabled,
                            Some(page.comp_config_descale_xwayland),
                            Message::SetXwaylandDescaling,
                        ),
                )
                .add(widget::settings::item(
                    &descriptions[preferred_display],
                    dropdown::popup_dropdown(
                        &page.output_options,
                        Some(page.output_options_selected),
                        Message::SetXwaylandPrimaryOutput,
                        cosmic::iced::window::Id::RESERVED,
                        Message::Surface,
                        |a| {
                            crate::app::Message::PageMessage(
                                crate::pages::Message::LegacyApplications(a),
                            )
                        },
                    ),
                ))
                .apply(Element::from)
                .map(crate::pages::Message::LegacyApplications)
        })
}
