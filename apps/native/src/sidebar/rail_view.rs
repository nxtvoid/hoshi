use super::*;

impl Sidebar {
    /// The signal border with this id, kept from the rail's last draw in `before` when it had
    /// one; `None` without signals.
    pub(super) fn border(
        &mut self,
        before: &mut HashMap<SharedString, Entity<SignalBorder>>,
        id: impl Into<SharedString>,
        signals: Vec<Signal>,
        cx: &mut App,
    ) -> Option<AnyElement> {
        if signals.is_empty() {
            return None;
        }
        let id: SharedString = id.into();
        let border = before.remove(&id).unwrap_or_else(|| {
            cx.new(|_| SignalBorder {
                signals: Vec::new(),
            })
        });
        border.update(cx, |border, _| border.signals = signals);
        self.borders.insert(id, border.clone());
        Some(border.into_any_element())
    }

    pub(super) fn icon(&mut self, project_id: &str, cx: &mut Context<Self>) -> Option<PathBuf> {
        if let Some(found) = self.icons.get(project_id) {
            return found.clone();
        }
        self.icons.insert(project_id.to_owned(), None);
        let engine = self.workspace.read(cx).engine.clone();
        let id = project_id.to_owned();
        cx.spawn(async move |this, cx| {
            let lookup = id.clone();
            let found = cx
                .background_spawn(async move { engine.project_icon_path(&lookup) })
                .await;
            if found.is_some() {
                this.update(cx, |this, cx| {
                    this.icons.insert(id, found);
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
        None
    }

    pub(super) fn shows_rail(&self, cx: &App) -> bool {
        let model = &self.workspace.read(cx).model;
        model.projects().next().is_some()
            || model.threads().any(|thread| thread.project_id.is_none())
    }

    pub(super) fn rail(&mut self, colors: &Colors, cx: &mut Context<Self>) -> AnyElement {
        let mut borders = std::mem::take(&mut self.borders);
        let projects = self.ordered_projects(cx);
        let workspace = self.workspace.read(cx);
        let threads: Vec<Thread> = workspace.listed_threads();
        let has_chats = threads.iter().any(|thread| thread.project_id.is_none());
        if projects.is_empty() && !has_chats {
            return div().into_any_element();
        }
        let unseen = workspace.unseen();
        let held = workspace.held(cx);
        let inbox = inbox_sections(
            sections::with_delegated_work(&threads),
            &workspace.pull_requests,
            &workspace.model,
            Utc::now(),
            Seen {
                unseen: &unseen,
                held: held.as_deref(),
            },
            &workspace.logins,
        );
        let inbox_count = sections::inbox_count(&inbox);
        let inbox_waiting = inbox
            .iter()
            .any(|section| section.id == SectionId::Attention);
        let open_project = self
            .shown_thread
            .as_deref()
            .and_then(|id| workspace.model.thread(id)?.project_id.clone());
        let view = self.prefs.view;
        let now = Utc::now();
        let awake: Vec<Thread> = threads
            .iter()
            .filter(|thread| !is_snoozed(&workspace.model, thread, now))
            .cloned()
            .collect();
        let working: HashSet<String> = workspace
            .model
            .threads()
            .filter(|thread| {
                thread.status == ThreadStatus::Working || workspace.awaits_background(&thread.id)
            })
            .map(|thread| thread.id.clone())
            .collect();

        let inbox_label = if inbox_count > 0 {
            m::inbox_waiting(inbox_count)
        } else {
            m::inbox()
        };
        let inbox_signal = (inbox_count > 0).then_some(if inbox_waiting {
            Signal::Waiting
        } else {
            Signal::Done
        });
        let inbox_border = self.border(
            &mut borders,
            "signal-inbox",
            inbox_signal.into_iter().collect(),
            cx,
        );
        let inbox_button = rail_button("rail-inbox", colors)
            .when(view == View::Inbox, |this| selected(this, colors))
            .when(inbox_border.is_some(), |this| {
                this.border_color(transparent_black())
            })
            .on_click(cx.listener(|this, _, _, cx| {
                let view = if this.prefs.view == View::Inbox {
                    View::Project
                } else {
                    View::Inbox
                };
                this.set_view(view, cx)
            }))
            .children(inbox_border)
            .child(Icon::new(IconName::Inbox).size_4())
            .when(inbox_count > 0, |this| {
                this.child(count_badge(inbox_count, colors))
            })
            .with_tooltip(rail_tooltip(Tooltip::new(inbox_label)));

        let mono = cx.theme().mono_font_family.clone();
        let mut signals = signals_by_project(&awake, &working, &unseen);
        let chats_signals = signals.remove(&None).unwrap_or_default();
        let chats_border = self.border(
            &mut borders,
            "signal-chats",
            chats_signals.iter().map(|(signal, _)| *signal).collect(),
            cx,
        );
        let chats_listed = listed_threads(chats_signals);
        let chats_mono = mono.clone();
        let chats_button = rail_button("rail-chats", colors)
            .when(view == View::Chats, |this| selected(this, colors))
            .when(chats_border.is_some(), |this| {
                this.border_color(transparent_black())
            })
            .children(chats_border)
            .on_click(cx.listener(|this, _, _, cx| {
                if this.prefs.view == View::Chats {
                    this.set_view(View::Project, cx)
                } else {
                    this.open_new_draft(None, cx)
                }
            }))
            .child(Icon::new(IconName::MessageCircle).size_4())
            .with_tooltip(rail_tooltip(
                Tooltip::element(move |_, cx| {
                    div()
                        .flex()
                        .flex_col()
                        .child(div().font_weight(FontWeight::MEDIUM).child(m::chats()))
                        .children(signal_list(
                            chats_listed.clone(),
                            chats_mono.clone(),
                            cx.hoshi(),
                        ))
                })
                .max_width(rems(22.)),
            ));

        let in_project = view == View::Project;
        let buttons: Vec<AnyElement> = projects
            .into_iter()
            .map(|project| {
                let signals = signals
                    .remove(&Some(project.id.clone()))
                    .unwrap_or_default();
                let border = self.border(
                    &mut borders,
                    format!("signal-{}", project.id),
                    signals.iter().map(|(signal, _)| *signal).collect(),
                    cx,
                );
                let listed = listed_threads(signals);
                let mono = mono.clone();
                let icon = self.icon(&project.id, cx);
                let chosen = in_project && self.project_id.as_deref() == Some(project.id.as_str());
                let holds_open =
                    !in_project && open_project.as_deref() == Some(project.id.as_str());
                let initials = initials(&project.title);
                let title = project.title.clone();
                let folder = parent_folder(
                    &project.workspace_root,
                    home_folder(),
                    std::path::MAIN_SEPARATOR,
                );
                let tooltip_mark = (icon.clone(), initials.clone());
                let id = project.id.clone();
                let drag = ProjectDrag {
                    id: project.id.clone(),
                    initials: initials.clone(),
                    icon: icon.clone(),
                };
                let (dropped_on, menu_for) = (project.id.clone(), project.id.clone());
                let selector = format!("rail-{}", project.id);
                rail_button(SharedString::from(selector.clone()), colors)
                    .debug_selector(move || selector.clone())
                    .text_size(rems(0.6875))
                    .font_weight(FontWeight::SEMIBOLD)
                    .when(chosen, |this| selected(this, colors))
                    .when(holds_open, |this| {
                        this.bg(colors.sidebar_accent.opacity(0.6))
                    })
                    .when(border.is_some(), |this| {
                        this.border_color(transparent_black())
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_project(id.clone(), window, cx)
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.open_menu(
                                MenuTarget::Project(menu_for.clone()),
                                event.position,
                                cx,
                            )
                        }),
                    )
                    .on_drag(drag, |drag, _, _, cx| cx.new(|_| drag.clone()))
                    .drag_over::<ProjectDrag>({
                        let ring = colors.sidebar_ring;
                        move |style, _, _, _| style.border_color(ring).bg(ring.opacity(0.25))
                    })
                    .on_drop(cx.listener(move |this, drag: &ProjectDrag, _, cx| {
                        this.move_project(&drag.id, &dropped_on, cx)
                    }))
                    .children(border)
                    .child(project_mark(icon, initials, px(20.), px(5.)))
                    .with_tooltip(rail_tooltip(
                        Tooltip::element(move |_, cx| {
                            project_tooltip(
                                project_mark(
                                    tooltip_mark.0.clone(),
                                    tooltip_mark.1.clone(),
                                    px(18.),
                                    px(4.),
                                ),
                                title.clone(),
                                folder.clone(),
                                listed.clone(),
                                mono.clone(),
                                cx.hoshi(),
                            )
                        })
                        .max_width(rems(22.)),
                    ))
                    .into_any_element()
            })
            .collect();
        let has_projects = !buttons.is_empty();

        div()
            .id("project-rail")
            .track_scroll(&self.rail_scroll)
            .w_12()
            .flex_none()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.))
            .py_2()
            .border_r_1()
            .border_color(colors.sidebar_border)
            .overflow_y_scroll()
            .child(inbox_button)
            .child(chats_button)
            .when(has_projects, |this| {
                this.child(
                    div()
                        .flex_none()
                        .my(px(2.))
                        .h_px()
                        .w_6()
                        .bg(colors.sidebar_border),
                )
            })
            .children(buttons)
            .into_any_element()
    }
}
