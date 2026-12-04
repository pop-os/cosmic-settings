// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cosmic::cosmic_config::{self, ConfigGet, ConfigSet};
use cosmic::iced::stream;
use cosmic::widget::{self, dropdown, settings, text};
use cosmic::{Apply, Element, Task, surface};
use cosmic_comp_config::{EavesdroppingKeyboardMode, XwaylandDescaling, XwaylandEavesdropping};
use cosmic_randr_shell::List;
use cosmic_settings_page::{self as page, Section, section};
use futures::SinkExt;
use slotmap::SlotMap;
use tokio::sync::oneshot;
use tracing::error;

#[derive(Clone, Debug)]
pub enum Message {
    RandrUpdate(Arc<Result<List, cosmic_randr_shell::Error>>),
    RandrResult(Arc<std::io::Result<ExitStatus>>),
    SetXwaylandDescaling(XwaylandDescaling),
    SetXwaylandKeyboardMode(EavesdroppingKeyboardMode),
    SetXwaylandMouseButtonMode(bool),
    SetXwaylandPrimaryOutput(usize),
    Surface(surface::Action<crate::app::Message>),
}

impl From<Message> for crate::pages::Message {
    fn from(message: Message) -> Self {
        crate::pages::Message::LegacyApplications(message)
    }
}

pub struct Page {
    refresh_pending: Arc<AtomicBool>,
    randr_handle: Option<(oneshot::Sender<()>, cosmic::iced::task::Handle)>,
    output_options: Vec<String>,
    output_options_selected: usize,
    comp_config: cosmic_config::Config,
    comp_config_descale_xwayland: XwaylandDescaling,
    comp_config_xwayland_eavesdropping: XwaylandEavesdropping,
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
        Self {
            refresh_pending: Arc::new(AtomicBool::new(false)),
            randr_handle: None,
            output_options: vec![no_display],
            output_options_selected: 0,
            comp_config,
            comp_config_descale_xwayland,
            comp_config_xwayland_eavesdropping,
        }
    }
}

impl page::Page<crate::pages::Message> for Page {
    fn content(
        &self,
        sections: &mut SlotMap<section::Entity, Section<crate::pages::Message>>,
    ) -> Option<page::Content> {
        Some(vec![
            sections.insert(legacy_application_global_shortcuts()),
            sections.insert(legacy_application_scaling()),
        ])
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
