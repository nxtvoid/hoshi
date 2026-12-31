use super::*;
use rows::icon_button;

impl ThreadDetails {
    /// The folder the thread works in, with the editor that opens it at the end.
    pub(super) fn folder_row(
        &self,
        path: &str,
        badge: Option<String>,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let folder = path
            .split(['\\', '/'])
            .rfind(|part| !part.is_empty())
            .unwrap_or(path)
            .to_owned();
        let reveal = PathBuf::from(path);
        let base = div()
            .id("details-folder")
            .flex()
            .flex_none()
            .h_8()
            .min_w_0()
            .items_center()
            .gap(px(10.))
            .rounded_lg()
            .pr_1()
            .pl(px(10.))
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.foreground.opacity(0.8))
            .child(icon(IconName::Folder, colors))
            .child(
                div()
                    .id("details-folder-name")
                    .min_w_0()
                    .truncate()
                    .child(folder)
                    .with_tooltip(Tooltip::new(path.to_owned())),
            )
            .when_some(badge, |this, badge| {
                this.child(
                    div()
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(colors.border)
                        .px(px(6.))
                        .text_size(rems(0.625))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(colors.muted_foreground)
                        .child(badge),
                )
            });
        let Some(editor) = self.open_target() else {
            return base
                .child(
                    icon_button(
                        "details-reveal",
                        icon(IconName::FolderOpen, colors),
                        false,
                        colors,
                    )
                    .ml_auto()
                    .on_click(move |_, _, cx| cx.reveal_path(&reveal))
                    .with_tooltip(Tooltip::new(m::show_in_folder())),
                )
                .into_any_element();
        };
        let installed = self.editors.clone().unwrap_or_default();
        let this = cx.weak_entity();
        let arrow_colors = colors.clone();
        let menu_colors = colors.clone();
        let menu = Popover::new("details-editor-menu")
            .anchor(self.editor_anchor.clone())
            .align(Align::End)
            .match_trigger_width()
            .trigger(move |open| {
                icon_button(
                    "details-editor-arrow",
                    icon(IconName::ChevronDown, &arrow_colors),
                    open,
                    &arrow_colors,
                )
                .debug_selector(|| "details-editor-arrow".into())
            })
            .menu(move |menu, _, _| {
                let reveal = reveal.clone();
                menu.items(installed.into_iter().enumerate().map(|(index, choice)| {
                    let this = this.clone();
                    MenuOption::new(("details-editor", index), editor_label(choice))
                        .leading(div().mr_1().child(editor_icon(choice, &menu_colors)))
                        .when(choice == editor, |option| option.shortcut(open_shortcut()))
                        .on_select(move |_, cx| {
                            this.update(cx, |this, cx| this.open_in(choice, cx)).ok();
                        })
                }))
                .separator()
                .item(
                    MenuOption::new("details-reveal", m::show_in_folder())
                        .icon(IconName::FolderOpen)
                        .on_select(move |_, cx| cx.reveal_path(&reveal)),
                )
            });
        base.debug_selector(|| "details-editor-row".into())
            .child(
                icon_button(
                    "details-open-editor",
                    editor_icon(editor, colors),
                    false,
                    colors,
                )
                .ml_auto()
                .on_click(cx.listener(move |this, _, _, cx| this.open_in(editor, cx)))
                .with_tooltip(Tooltip::new(m::open_in_editor(editor_label(editor)))),
            )
            .child(menu)
            .child(self.editor_anchor.area())
            .into_any_element()
    }

    /// The branch the thread works on, whether its checkout is clean, and `actions` at the end.
    pub(super) fn branch_row(
        &self,
        branch: String,
        thread: &Thread,
        total: Option<AnyElement>,
        actions: Option<AnyElement>,
        removed: bool,
        colors: &Colors,
    ) -> AnyElement {
        let anchored = actions.is_some();
        let selector = if removed {
            "details-branch-removed-row"
        } else {
            "details-branch-row"
        };
        row_static("details-branch", colors)
            .debug_selector(move || selector.into())
            .relative()
            .when(anchored, |this| this.pr_1())
            .when(removed, |this| this.opacity(0.55))
            .child(icon(
                if thread.worktree_path.is_some() {
                    IconName::GitFork
                } else {
                    IconName::GitBranch
                },
                colors,
            ))
            .child(
                div().flex().flex_1().min_w_0().child(
                    div()
                        .id("details-branch-name")
                        .debug_selector(|| "details-branch-name".into())
                        .min_w_0()
                        .truncate()
                        .child(branch.clone())
                        .with_tooltip(Tooltip::when_truncated(branch).side_offset(px(8.))),
                ),
            )
            .children(total)
            .children(actions)
            .when(anchored, |this| this.child(self.branch_anchor.area()))
            .into_any_element()
    }

    /// What the branch's commits add up to, which opens their diff.
    pub(super) fn branch_total(
        &self,
        changes: &BranchChanges,
        colors: &Colors,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ChangesSummary {
            files,
            additions,
            deletions,
        } = changes.summary;
        let base = changes.base.clone();
        let hover = colors.foreground.opacity(0.05);
        let tooltip_colors = colors.clone();
        div()
            .id("details-branch-total")
            .debug_selector(|| "details-branch-total".into())
            .flex()
            .flex_none()
            .items_center()
            .h_6()
            .ml(px(-6.))
            .mr(px(-8.))
            .px_1()
            .rounded_md()
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(if files == 0 {
                rows::no_diff_count(colors)
            } else {
                diff_count(additions, deletions, colors)
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.show(Surface::Diff(DiffScope::Branch), cx);
            }))
            .with_tooltip(
                Tooltip::element(move |_, _| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(m::changed_files_against(
                            &base,
                            rows::exact_changed_files(files),
                        ))
                        .when(files > 0, |this| {
                            this.child(exact_diff_count(additions, deletions, &tooltip_colors))
                        })
                })
                .side_offset(px(8.)),
            )
            .into_any_element()
    }
}

/// Stands for the total of a branch with nothing to compare it with.
pub(super) fn clean_label(colors: &Colors) -> AnyElement {
    div()
        .flex_none()
        .text_xs()
        .font_weight(FontWeight::NORMAL)
        .text_color(colors.muted_foreground)
        .child(m::checkout_clean())
        .into_any_element()
}

/// What the branch still has to give: nothing once a pull request merged the commit it is at,
/// even squashed, which git alone can't tell.
pub(super) fn still_to_merge(
    changes: &BranchChanges,
    pull_request: Option<&PullRequest>,
) -> BranchChanges {
    let merged = pull_request.is_some_and(|pull_request| {
        pull_request.state == PullRequestState::Merged
            && pull_request.head_sha.as_deref() == Some(changes.head.as_str())
    });
    let mut changes = changes.clone();
    if merged {
        changes.summary = ChangesSummary {
            files: 0,
            additions: 0,
            deletions: 0,
        };
    }
    changes
}
