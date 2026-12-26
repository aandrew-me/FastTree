use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gpui_kit::{
    assets::IconName as AssetIcon,
    component::{
        ActiveTheme, Disableable, Icon, Selectable, Sizable, Theme, ThemeMode, WindowExt as _,
        button::{Button, ButtonGroup, ButtonVariant, ButtonVariants},
        input::{Input, InputEvent, InputState},
        menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
        progress::Progress,
        resizable::{ResizableState, h_resizable, resizable_panel},
        scroll::ScrollableElement,
        tooltip::Tooltip,
    },
    prelude::FluentBuilder,
    *,
};

use crate::scan::{self, FileType, Id, Tree};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Tree,
    Files,
    Types,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pane {
    Results,
    SpaceMap,
}

#[derive(Default)]
struct Layout {
    hidden: Option<Pane>,
    hide_summary: bool,
}

impl Layout {
    fn can_toggle(&self, pane: Pane) -> bool {
        self.hidden.is_none() || self.hidden == Some(pane)
    }

    fn toggle(&mut self, pane: Pane) {
        if self.can_toggle(pane) {
            self.hidden = self.hidden.is_none().then_some(pane);
        }
    }
}

enum SearchResults {
    Items(Vec<Id>),
    Types(Vec<FileType>),
}

pub(crate) struct Workspace {
    app_icon: Arc<Image>,
    path: Entity<InputState>,
    search: Entity<InputState>,
    tree: Option<Arc<Tree>>,
    folder: Id,
    map_size: [f32; 2],
    layout: Layout,
    split: Entity<ResizableState>,
    selected: Option<Id>,
    mode: ViewMode,
    selected_type: Option<usize>,
    file_busy: bool,
    allocated: bool,
    query: String,
    matches: Option<SearchResults>,
    expanded: HashSet<Id>,
    tree_rows: Vec<TreeRow>,
    scan_cancel: Option<Arc<AtomicBool>>,
    scan_progress: Option<Arc<scan::Progress>>,
    search_cancel: Option<Arc<AtomicBool>>,
    message: Option<String>,
    scroll: UniformListScrollHandle,
    list_focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        stop(&mut self.scan_cancel);
        stop(&mut self.search_cancel);
    }
}

impl Workspace {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let initial_path = std::env::var("SystemDrive")
            .map(|drive| format!("{drive}\\"))
            .unwrap_or_else(|_| "/".to_owned());
        let path = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(initial_path)
                .placeholder("Drive or folder path")
        });
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search names or *.zip"));
        let subscriptions = vec![
            cx.subscribe(&path, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.scan_input(cx);
                }
            }),
            cx.subscribe(&search, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value();
                    if this.query != value.trim() {
                        this.query = value.trim().to_owned();
                        this.update_results(cx);
                    }
                }
            }),
        ];
        Self {
            app_icon: Arc::new(Image::from_bytes(
                ImageFormat::Svg,
                include_bytes!("../assets/fasttree.svg").to_vec(),
            )),
            path,
            search,
            tree: None,
            folder: 0,
            map_size: [1., 1.],
            layout: Layout::default(),
            split: cx.new(|_| ResizableState::default()),
            selected: None,
            mode: ViewMode::Tree,
            selected_type: None,
            file_busy: false,
            allocated: false,
            query: String::new(),
            matches: None,
            expanded: HashSet::new(),
            tree_rows: Vec::new(),
            scan_cancel: None,
            scan_progress: None,
            search_cancel: None,
            message: None,
            scroll: UniformListScrollHandle::new(),
            list_focus: cx.focus_handle().tab_stop(true),
            _subscriptions: subscriptions,
        }
    }

    fn scan_input(&mut self, cx: &mut Context<Self>) {
        let value = self.path.read(cx).value();
        if self.scan_cancel.is_some() || self.file_busy {
            return;
        }
        let value = value.trim().trim_matches('"');
        if value.is_empty() {
            self.message = Some("Enter a drive or choose a folder.".into());
            cx.notify();
            return;
        }
        let path = if cfg!(windows) && value.len() == 2 && value.as_bytes()[1] == b':' {
            PathBuf::from(format!("{value}\\"))
        } else {
            PathBuf::from(value)
        };
        self.message = None;
        let cancel = Arc::new(AtomicBool::new(false));
        self.scan_cancel = Some(cancel.clone());
        let worker_cancel = cancel.clone();
        let progress = Arc::new(scan::Progress::new());
        self.scan_progress = Some(progress.clone());
        let worker_progress = progress.clone();
        let work = cx.background_spawn(async move {
            scan::scan(&path, &worker_cancel, false, &worker_progress).map(Arc::new)
        });
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            loop {
                executor.timer(Duration::from_millis(100)).await;
                if !matches!(
                    this.update(cx, |this, cx| {
                        if this
                            .scan_progress
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &progress))
                        {
                            cx.notify();
                            true
                        } else {
                            false
                        }
                    }),
                    Ok(true)
                ) {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                this.scan_cancel = None;
                this.scan_progress = None;
                match result {
                    Ok(tree) => {
                        this.allocated = tree.mft();
                        this.tree = Some(tree);
                        this.folder = 0;
                        this.expanded.clear();
                        this.tree_rows.clear();
                        this.update_results(cx);
                    }
                    Err(error) => {
                        this.message = Some(format!("Couldn’t scan this location. {error}"))
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose a folder to scan".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(result) = picker.await {
                let _ = this.update_in(cx, |this, window, cx| match result {
                    Ok(Some(paths)) => {
                        if let Some(path) = paths.first() {
                            this.path.update(cx, |input, cx| {
                                input.set_value(path.to_string_lossy().into_owned(), window, cx)
                            });
                            this.scan_input(cx);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        this.message = Some(format!("Couldn’t open the folder picker. {error}"));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn is_searching(&self) -> bool {
        !self.query.is_empty() || self.mode != ViewMode::Tree
    }

    fn update_results(&mut self, cx: &mut Context<Self>) {
        self.selected = None;
        self.folder = 0;
        self.scroll = UniformListScrollHandle::new();
        self.refresh_rows(cx);
    }

    fn refresh_rows(&mut self, cx: &mut Context<Self>) {
        stop(&mut self.search_cancel);
        self.matches = None;
        self.selected_type = None;
        if !self.is_searching() {
            self.rebuild_tree();
        }
        cx.notify();
        let Some(tree) = self.tree.clone().filter(|_| self.is_searching()) else {
            return;
        };
        let query = self.query.clone();
        let files_only = self.mode == ViewMode::Files;
        let show_types = self.mode == ViewMode::Types;
        let allocated = self.allocated;
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(cancel.clone());
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if !query.is_empty() {
                executor.timer(Duration::from_millis(115)).await;
            }
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let worker_cancel = cancel.clone();
            let rows = executor
                .spawn(async move {
                    if show_types {
                        SearchResults::Types(tree.file_types(allocated, &worker_cancel))
                    } else {
                        SearchResults::Items(tree.find(
                            &query,
                            files_only,
                            allocated,
                            &worker_cancel,
                        ))
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !cancel.load(Ordering::Relaxed) {
                    this.search_cancel = None;
                    this.matches = Some(rows);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn rebuild_tree(&mut self) {
        if let Some(tree) = &self.tree {
            populate_tree_rows(tree, self.allocated, &self.expanded, &mut self.tree_rows);
        }
    }

    fn row_count(&self) -> usize {
        if self.is_searching() {
            match &self.matches {
                Some(SearchResults::Items(rows)) => rows.len(),
                Some(SearchResults::Types(rows)) => rows.len(),
                None => 0,
            }
        } else {
            self.tree_rows.len()
        }
    }

    fn visible_row(&self, index: usize) -> Option<TreeRow> {
        if self.is_searching() {
            let SearchResults::Items(rows) = self.matches.as_ref()? else {
                return None;
            };
            rows.get(index).map(|&id| TreeRow { id, depth: 0 })
        } else {
            self.tree_rows.get(index).copied()
        }
    }

    fn row_position(&self, id: Id) -> Option<usize> {
        if self.is_searching() {
            let SearchResults::Items(rows) = self.matches.as_ref()? else {
                return None;
            };
            rows.iter().position(|&row| row == id)
        } else {
            self.tree_rows.iter().position(|row| row.id == id)
        }
    }

    fn select_entry(&mut self, id: Id, cx: &mut Context<Self>) {
        if let Some(tree) = &self.tree {
            self.selected = Some(id);
            self.folder = if tree.entry(id).is_dir() {
                id
            } else {
                tree.parent(id)
            };
            cx.notify();
        }
    }

    fn toggle_folder(&mut self, id: Id, cx: &mut Context<Self>) {
        let Some(tree) = &self.tree else { return };
        if tree.children(id, self.allocated).is_empty() {
            return;
        }
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        self.rebuild_tree();
        self.select_entry(id, cx);
    }

    fn navigate_map(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout.hidden != Some(Pane::Results) {
            self.show_in_tree(id, window, cx);
        } else if id == 0 {
            self.folder = 0;
            self.selected = None;
            cx.notify();
        } else {
            self.select_entry(id, cx);
        }
    }

    fn reveal_results(&mut self, cx: &mut Context<Self>) {
        if self.layout.hidden == Some(Pane::Results) {
            self.layout.hidden = None;
            cx.notify();
        }
    }

    fn show_in_tree(&mut self, id: Id, window: &mut Window, cx: &mut Context<Self>) {
        self.reveal_results(cx);
        let Some(tree) = &self.tree else { return };
        let mut ancestor = id;
        while ancestor != 0 {
            if !tree.children(ancestor, self.allocated).is_empty() {
                self.expanded.insert(ancestor);
            }
            ancestor = tree.parent(ancestor);
        }
        self.set_view(ViewMode::Tree, String::new(), window, cx);
        if id != 0 {
            self.select_entry(id, cx);
        }
        if let Some(index) = self.row_position(id) {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if cx.theme().is_dark() {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        Theme::change(next, Some(window), cx);
        Theme::update(cx, crate::apply_brand_colors);
    }

    fn copy_path(&mut self, path: &Path, cx: &mut Context<Self>) {
        let text = path.display().to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.message = Some(format!("Copied {text}"));
        cx.notify();
    }

    fn open_in_terminal(&mut self, path: &Path, is_dir: bool, cx: &mut Context<Self>) {
        let target = if is_dir { Some(path) } else { path.parent() };
        let Some(dir) = target else { return };
        #[cfg(windows)]
        let result = std::process::Command::new("cmd")
            .args(["/C", "start", "", "powershell", "-NoExit"])
            .current_dir(dir)
            .spawn();
        #[cfg(not(windows))]
        let result: io::Result<std::process::Child> = Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Open in Terminal is only implemented on Windows",
        ));
        if let Err(error) = result {
            self.message = Some(format!("Couldn’t open terminal. {error}"));
            cx.notify();
        }
    }

    fn run_file_op(
        &mut self,
        id: Id,
        path: PathBuf,
        pending: String,
        done: String,
        op: impl FnOnce(&Path) -> io::Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.file_busy
            || self.scan_cancel.is_some()
            || id == 0
            || !self
                .tree
                .as_ref()
                .is_some_and(|tree| tree.contains_path(id, &path))
        {
            self.message =
                Some("Wait for the current operation to finish and reselect the item.".into());
            cx.notify();
            return;
        }
        self.file_busy = true;
        self.message = Some(pending);
        cx.notify();
        let work = cx.background_spawn(async move { op(&path) });
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Err(error) = work.await {
                let _ = this.update(cx, |this, cx| {
                    this.file_busy = false;
                    this.message = Some(format!("Operation failed. {error}"));
                    cx.notify();
                });
                return;
            }
            // A background search may still own the snapshot. Let it release its
            // reference without cloning the tree or blocking the UI thread.
            while let Ok(false) = this.update(cx, |this, cx| {
                stop(&mut this.search_cancel);
                let Some(tree) = this.tree.as_mut().and_then(Arc::get_mut) else {
                    return false;
                };
                tree.remove(id);
                this.expanded
                    .retain(|&id| !tree.is_removed(id) && !tree.children(id, false).is_empty());
                if tree.is_removed(this.folder) {
                    this.folder = tree.parent(id);
                }
                if this.selected.is_some_and(|id| tree.is_removed(id)) {
                    this.selected = None;
                }
                this.file_busy = false;
                this.message = Some(done.clone());
                if let Some(SearchResults::Items(items)) = &mut this.matches {
                    // Names cannot change on deletion. Reuse the current matches.
                    items.retain(|&id| !tree.is_removed(id));
                    let size = |id: &Id| std::cmp::Reverse(tree.entry(*id).bytes(this.allocated));
                    if !items.is_sorted_by_key(size) {
                        items.sort_unstable_by_key(size);
                    }
                    cx.notify();
                } else {
                    this.refresh_rows(cx);
                }
                true
            }) {
                executor.timer(Duration::from_millis(16)).await;
            }
        })
        .detach();
    }

    fn trash_entry(&mut self, id: Id, path: PathBuf, name: String, cx: &mut Context<Self>) {
        let pending = format!("Moving {name} to Recycle Bin…");
        let done = format!("Moved {name} to Recycle Bin");
        self.run_file_op(id, path, pending, done, move_to_recycle_bin, cx);
    }

    fn confirm_delete(
        &mut self,
        id: Id,
        path: PathBuf,
        name: String,
        is_dir: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = cx.entity();
        let kind = if is_dir { "folder" } else { "file" };
        let title = format!("Permanently delete {name}?");
        let description = format!(
            "This will permanently delete this {kind} ({}) and cannot be undone.",
            path.display()
        );
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let view = view.clone();
            let path = path.clone();
            let name = name.clone();
            dialog
                .confirm()
                .title(title.clone())
                .description(description.clone())
                .ok_text("Delete permanently")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let path = path.clone();
                    let name = name.clone();
                    view.update(cx, |this, cx| {
                        let pending = format!("Deleting {name}…");
                        let done = format!("Deleted {name}");
                        this.run_file_op(
                            id,
                            path,
                            pending,
                            done,
                            move |path| {
                                if is_dir {
                                    fs::remove_dir_all(path)
                                } else {
                                    fs::remove_file(path)
                                }
                            },
                            cx,
                        );
                    });
                    true
                })
        });
    }

    fn layout_menu(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let view = cx.entity();
        Button::new("layout")
            .outline()
            .icon(AssetIcon::LayoutPanelLeft)
            .label("Layout")
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, cx| {
                let layout = &view.read(cx).layout;
                for (pane, label) in [(Pane::Results, "Results"), (Pane::SpaceMap, "Space map")] {
                    let view = view.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(layout.hidden != Some(pane))
                            .disabled(!layout.can_toggle(pane))
                            .on_click(move |_, _, cx| {
                                view.update(cx, |this, cx| {
                                    this.layout.toggle(pane);
                                    cx.notify();
                                });
                            }),
                    );
                }
                let summary = view.clone();
                let reset = view.clone();
                menu.item(
                    PopupMenuItem::new("Scan summary")
                        .checked(!layout.hide_summary)
                        .on_click(move |_, _, cx| {
                            summary.update(cx, |this, cx| {
                                this.layout.hide_summary = !this.layout.hide_summary;
                                cx.notify();
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Reset layout").on_click(move |_, _, cx| {
                        reset.update(cx, |this, cx| {
                            this.layout = Layout::default();
                            this.split
                                .update(cx, |state, _| *state = ResizableState::default());
                            cx.notify();
                        });
                    }),
                )
            })
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let running = self.scan_cancel.is_some();
        let dark = cx.theme().is_dark();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(img(self.app_icon.clone()).size_6().flex_none())
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .mr_2()
                    .child("FastTree"),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.path)
                        .prefix(Icon::new(AssetIcon::HardDrive).small())
                        .disabled(running || self.file_busy),
                ),
            )
            .child(
                Button::new("browse")
                    .icon(AssetIcon::FolderOpen)
                    .label("Browse")
                    .outline()
                    .disabled(running || self.file_busy)
                    .tooltip("Choose a folder and scan it")
                    .on_click(cx.listener(|this, _, window, cx| this.choose_folder(window, cx))),
            )
            .child(if running {
                Button::new("cancel")
                    .label("Cancel")
                    .outline()
                    .on_click(cx.listener(|this, _, _, cx| {
                        stop(&mut this.scan_cancel);
                        this.scan_progress = None;
                        this.message = Some("Scan canceled".into());
                        cx.notify();
                    }))
            } else {
                Button::new("scan")
                    .icon(AssetIcon::Scan)
                    .label("Scan")
                    .primary()
                    .disabled(self.file_busy)
                    .on_click(cx.listener(|this, _, _, cx| this.scan_input(cx)))
            })
            .when(self.tree.is_some(), |bar| bar.child(self.layout_menu(cx)))
            .child(
                Button::new("theme-toggle")
                    .ghost()
                    .icon(if dark {
                        AssetIcon::Sun
                    } else {
                        AssetIcon::Moon
                    })
                    .tooltip(if dark {
                        "Switch to light theme"
                    } else {
                        "Switch to dark theme"
                    })
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_theme(window, cx))),
            )
    }

    fn set_view(
        &mut self,
        mode: ViewMode,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mode = mode;
        self.query = query.clone();
        self.search
            .update(cx, |search, cx| search.set_value(query, window, cx));
        self.update_results(cx);
        self.list_focus.focus(window, cx);
    }

    fn results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let header = result_row()
            .h_8()
            .bg(theme.muted)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(if self.mode == ViewMode::Types {
                        "Extension"
                    } else {
                        "Name"
                    }),
            )
            .when(self.mode == ViewMode::Types, |head| {
                head.child(file_count_cell().child("Files"))
            })
            .child(div().w_24().text_right().child(if self.allocated {
                "Allocated"
            } else {
                "Size"
            }))
            .child(div().w_32().text_right().child(if self.is_searching() {
                "Share of scan"
            } else {
                "Share of parent"
            }));
        let row_count = self.row_count();
        let body = if row_count == 0 {
            let label = if self.search_cancel.is_some() {
                "Finding matches"
            } else if self.is_searching() {
                "No matching items"
            } else {
                "This folder is empty"
            };
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child(label)
                .into_any_element()
        } else {
            let view = cx.entity();
            uniform_list("results", row_count, move |range, _, cx| {
                let this = view.read(cx);
                let Some(tree) = &this.tree else {
                    return Vec::new();
                };
                range
                    .filter_map(|index| {
                        if let Some(SearchResults::Types(types)) = &this.matches {
                            let ty = types.get(index)?;
                            Some(this.type_row(ty, index, tree, &view, cx).into_any_element())
                        } else {
                            this.visible_row(index)
                                .map(|row| this.row(row, tree, &view, cx).into_any_element())
                        }
                    })
                    .collect()
            })
            .track_scroll(&self.scroll)
            .size_full()
            .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        ButtonGroup::new("result-views").small().outline().children(
                            [
                                (ViewMode::Tree, "Tree view", AssetIcon::ListTree),
                                (ViewMode::Files, "Largest files", AssetIcon::Files),
                                (ViewMode::Types, "File types", AssetIcon::ChartPie),
                            ]
                            .into_iter()
                            .map(|(mode, label, icon)| {
                                Button::new(label)
                                    .icon(icon)
                                    .label(label)
                                    .selected(self.mode == mode)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_view(mode, String::new(), window, cx);
                                    }))
                            }),
                        ),
                    )
                    .child(div().flex_1())
                    .child(div().text_xs().text_color(theme.muted_foreground).child(
                        if self.search_cancel.is_some() {
                            "Loading…".to_string()
                        } else if self.mode == ViewMode::Types {
                            format!("{} types", count(row_count))
                        } else {
                            format!("{} items", count(row_count))
                        },
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h_9()
                    .px_3()
                    .when(self.mode != ViewMode::Types, |line| {
                        line.child(
                            div().flex_1().min_w_0().child(
                                Input::new(&self.search)
                                    .small()
                                    .cleanable(true)
                                    .prefix(Icon::new(AssetIcon::Search).small()),
                            ),
                        )
                        .when(!self.is_searching(), |line| {
                            line.child(
                                Button::new("collapse-all")
                                    .icon(AssetIcon::ChevronsDownUp)
                                    .small()
                                    .ghost()
                                    .tooltip("Collapse all folders")
                                    .disabled(self.expanded.is_empty())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.expanded.clear();
                                        this.folder = 0;
                                        this.update_results(cx);
                                    })),
                            )
                        })
                    })
                    .when(self.mode == ViewMode::Types, |line| {
                        line.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Select an extension to see its largest files."),
                        )
                    }),
            )
            .child(header)
            .child(
                div()
                    .id("files-viewport")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .track_focus(&self.list_focus)
                    .focus_visible(|style| style.border_1().border_color(theme.ring))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        let Some(tree) = &this.tree else { return };
                        let row_count = this.row_count();
                        if row_count == 0 {
                            return;
                        }
                        let current = if this.mode == ViewMode::Types {
                            this.selected_type
                        } else {
                            this.selected.and_then(|id| this.row_position(id))
                        };
                        let index = match event.keystroke.key.as_str() {
                            "up" => current.map_or(0, |index| index.saturating_sub(1)),
                            "down" => current.map_or(0, |index| (index + 1).min(row_count - 1)),
                            "home" => 0,
                            "end" => row_count - 1,
                            "right" if !this.is_searching() => {
                                let Some(id) = this.selected else { return };
                                if !this.expanded.contains(&id) {
                                    this.toggle_folder(id, cx);
                                    return;
                                }
                                if tree.children(id, this.allocated).is_empty() {
                                    return;
                                }
                                current.map_or(0, |index| index + 1)
                            }
                            "left" if !this.is_searching() => {
                                let Some(id) = this.selected else { return };
                                if this.expanded.contains(&id) {
                                    this.toggle_folder(id, cx);
                                    return;
                                }
                                let Some(index) = this.row_position(tree.parent(id)) else {
                                    return;
                                };
                                index
                            }
                            "enter" => {
                                if let Some(SearchResults::Types(types)) = &this.matches
                                    && let Some(ty) = current.and_then(|index| types.get(index))
                                {
                                    let query = format!("*.{}", ty.extension);
                                    this.set_view(ViewMode::Files, query, window, cx);
                                    return;
                                }
                                if let Some(id) = this.selected {
                                    if this.is_searching() {
                                        this.show_in_tree(id, window, cx);
                                    } else {
                                        this.toggle_folder(id, cx);
                                    }
                                }
                                return;
                            }
                            _ => return,
                        };
                        if this.mode == ViewMode::Types {
                            this.selected_type = Some(index);
                            this.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
                            cx.notify();
                        } else if let Some(row) = this.visible_row(index) {
                            this.select_entry(row.id, cx);
                            this.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
                        }
                    }))
                    .child(body)
                    .when(row_count > 0, |list| list.vertical_scrollbar(&self.scroll)),
            )
    }

    fn type_row(
        &self,
        ty: &FileType,
        index: usize,
        tree: &Tree,
        view: &Entity<Self>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let view = view.clone();
        let query = format!("*.{}", ty.extension);
        let label = if ty.extension.is_empty() {
            "No extension".to_string()
        } else {
            format!(".{}", ty.extension)
        };
        let theme = cx.theme();
        let accent = theme.accent;
        let color = tile_color(index, theme);
        result_row()
            .id(("type", index))
            .h_8()
            .border_b_1()
            .border_color(theme.border.opacity(0.55))
            .text_sm()
            .cursor_pointer()
            .when(self.selected_type == Some(index), |row| {
                row.bg(theme.primary.opacity(0.18))
            })
            .when(self.selected_type != Some(index), |row| {
                row.hover(move |row| row.bg(accent))
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .child(Icon::new(AssetIcon::File).small().text_color(color))
                    .child(div().min_w_0().truncate().child(label)),
            )
            .child(file_count_cell().child(count(ty.files)))
            .child(div().w_24().text_right().child(format_bytes(ty.bytes)))
            .child(share_cell(
                ty.bytes,
                tree.entry(0).bytes(self.allocated),
                color,
                theme,
            ))
            .on_click(move |_, window, cx| {
                view.update(cx, |this, cx| {
                    this.set_view(ViewMode::Files, query.clone(), window, cx);
                })
            })
    }

    fn row(
        &self,
        row: TreeRow,
        tree: &Tree,
        view: &Entity<Self>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let id = row.id;
        let entry = tree.entry(id);
        let bytes = entry.bytes(self.allocated);
        let parent = tree.parent(id);
        let total = tree
            .entry(if self.is_searching() { 0 } else { parent })
            .bytes(self.allocated);
        let color = tree
            .children(parent, self.allocated)
            .iter()
            .take(12)
            .position(|&child| child == id)
            .map_or(theme.blue, |index| tile_color(index, theme));
        let foreground = theme.muted_foreground;
        let accent = theme.accent;
        let name = entry.name().to_string_lossy().into_owned();
        let expandable = !self.is_searching() && !tree.children(id, self.allocated).is_empty();
        let open = self.expanded.contains(&id);
        let is_dir = entry.is_dir();
        let path = tree.path(id);
        let is_searching = self.is_searching();
        let selected = self.selected == Some(id);
        let toggle_view = view.clone();
        let menu_view = view.clone();
        let menu_name = name.clone();
        let view = view.clone();
        result_row()
            .id(("entry", id as u64))
            .when(is_searching, |row| row.h_12())
            .when(!is_searching, |row| row.h_8())
            .border_b_1()
            .border_color(theme.border.opacity(0.55))
            .text_sm()
            .when(selected, |row| row.bg(theme.primary.opacity(0.18)))
            .when(!selected, |row| {
                row.hover(move |style| style.bg(accent.opacity(0.55)))
            })
            .on_click(move |event, window, cx| {
                view.update(cx, |this, cx| {
                    this.list_focus.focus(window, cx);
                    this.select_entry(id, cx);
                    if event.click_count() > 1 {
                        if this.is_searching() {
                            this.show_in_tree(id, window, cx);
                        } else {
                            this.toggle_folder(id, cx);
                        }
                    }
                });
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .pl(rems((row.depth as f32 * 0.9).min(9.)))
                    .when(!is_searching, |line| {
                        line.child(div().w_6().flex_shrink_0().when(expandable, |slot| {
                            let label = if open {
                                "Collapse folder"
                            } else {
                                "Expand folder"
                            };
                            slot.child(
                                Button::new(("toggle", id as u64))
                                    .ghost()
                                    .xsmall()
                                    .tab_stop(false)
                                    .icon(if open {
                                        gpui_kit::component::IconName::ChevronDown
                                    } else {
                                        gpui_kit::component::IconName::ChevronRight
                                    })
                                    .accessibility_label(format!("{label} {name}"))
                                    .tooltip(label)
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        toggle_view.update(cx, |this, cx| {
                                            this.list_focus.focus(window, cx);
                                            this.toggle_folder(id, cx);
                                        });
                                    }),
                            )
                        }))
                    })
                    .child(
                        Icon::new(if is_dir && open {
                            AssetIcon::FolderOpen
                        } else if is_dir {
                            AssetIcon::Folder
                        } else {
                            AssetIcon::File
                        })
                        .small()
                        .text_color(if is_dir {
                            color
                        } else {
                            foreground
                        }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(name))
                            .when(is_searching, |line| {
                                line.child(div().text_xs().text_color(foreground).truncate().child(
                                    path.parent().unwrap_or(tree.root()).display().to_string(),
                                ))
                            }),
                    ),
            )
            .child(div().w_24().text_right().child(format_bytes(bytes)))
            .child(share_cell(bytes, total, color, theme))
            .tooltip({
                let label = path.display().to_string();
                move |window, cx| Tooltip::new(label.clone()).build(window, cx)
            })
            .context_menu(move |menu, _, _| {
                build_entry_menu(
                    menu,
                    &menu_view,
                    id,
                    &menu_name,
                    &path,
                    is_dir,
                    expandable,
                    open,
                    is_searching,
                )
            })
    }

    fn details(&self, tree: &Tree, cx: &mut Context<Self>) -> impl IntoElement {
        let map = self.map(tree, cx);
        let theme = cx.theme();
        let id = self.selected.unwrap_or(self.folder);
        let entry = tree.entry(id);
        let path = tree.path(id);
        let reveal = path.clone();
        let parent = tree.parent(self.folder);
        let folder_path = tree.path(self.folder).display().to_string();
        let show_in_tree = self.is_searching() || self.layout.hidden == Some(Pane::Results);
        let tree_action = self.selected.filter(|&selected| {
            show_in_tree
                || (!self.expanded.contains(&selected)
                    && !tree.children(selected, self.allocated).is_empty())
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .size_full()
            .p_3()
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .bg(theme.sidebar)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Space map"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format_bytes(tree.entry(self.folder).bytes(self.allocated))),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new("root")
                            .small()
                            .ghost()
                            .icon(AssetIcon::HardDrive)
                            .tooltip("Return to scan root")
                            .disabled(self.folder == 0)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.navigate_map(0, window, cx);
                            })),
                    )
                    .child(
                        Button::new("up")
                            .small()
                            .ghost()
                            .icon(AssetIcon::ArrowUp)
                            .tooltip("Go to parent folder")
                            .disabled(self.folder == 0)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.navigate_map(parent, window, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("map-path")
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .min_w_0()
                            .truncate()
                            .child(folder_path.clone())
                            .tooltip(move |window, cx| {
                                Tooltip::new(folder_path.clone()).build(window, cx)
                            }),
                    ),
            )
            .child(map)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .child(
                                Icon::new(if entry.is_dir() {
                                    AssetIcon::Folder
                                } else {
                                    AssetIcon::File
                                })
                                .small(),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(entry.name().to_string_lossy().into_owned()),
                            )
                            .when(id != self.folder, |line| {
                                line.child(
                                    div()
                                        .text_xs()
                                        .child(format_bytes(entry.bytes(self.allocated))),
                                )
                            })
                            .when(entry.is_dir(), |line| {
                                line.child(
                                    div().text_xs().text_color(theme.muted_foreground).child(
                                        format!(
                                            "{} items",
                                            count(tree.children(id, self.allocated).len())
                                        ),
                                    ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                Button::new("reveal")
                                    .label("Show in Explorer")
                                    .small()
                                    .outline()
                                    .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                            )
                            .child({
                                let copy_target = path.clone();
                                Button::new("copy-path")
                                    .label("Copy path")
                                    .small()
                                    .outline()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_path(&copy_target, cx);
                                    }))
                            })
                            .when_some(tree_action, |line, id| {
                                line.child(
                                    Button::new("show-in-tree")
                                        .label(if show_in_tree {
                                            "Show in tree"
                                        } else {
                                            "Expand folder"
                                        })
                                        .small()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            if show_in_tree {
                                                this.show_in_tree(id, window, cx);
                                            } else {
                                                this.toggle_folder(id, cx);
                                            }
                                        })),
                                )
                            }),
                    ),
            )
    }

    fn map(&self, tree: &Tree, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let total = tree.entry(self.folder).bytes(self.allocated);
        let mut tiles = Vec::new();
        let mut shown = 0;
        for &id in tree.children(self.folder, self.allocated).iter().take(12) {
            let bytes = tree.entry(id).bytes(self.allocated);
            if bytes > 0 && bytes as f64 / total.max(1) as f64 >= 0.001 {
                tiles.push((Some(id), bytes));
                shown += bytes;
            }
        }
        if total > shown {
            tiles.push((None, total - shown));
            tiles.sort_by_key(|tile| std::cmp::Reverse(tile.1));
        }
        let [map_width, map_height] = self.map_size;
        let mut rectangles = Vec::new();
        layout_map(&tiles, [0., 0., map_width, map_height], &mut rectangles);
        let view = cx.entity();
        let weak = cx.weak_entity();
        let previous = self.map_size;
        let show_in_tree = self.is_searching() || self.layout.hidden == Some(Pane::Results);
        div()
            .relative()
            .flex_1()
            .min_h_32()
            .overflow_hidden()
            .rounded(theme.radius)
            .child(
                canvas(
                    move |bounds, window, _| {
                        let rem = window.rem_size();
                        let size = [bounds.size.width / rem, bounds.size.height / rem];
                        if size != previous && size.iter().all(|&n| n > 0.) {
                            window.on_next_frame(move |_, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.map_size = size;
                                    cx.notify();
                                });
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when(rectangles.is_empty(), |map| {
                map.child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("No space used"),
                )
            })
            .children(rectangles.into_iter().enumerate().map(
                |(index, (id, bytes, [x, y, width, height]))| {
                    let color = id.map_or(theme.muted_foreground, |id| {
                        let rank = tree
                            .children(self.folder, self.allocated)
                            .iter()
                            .take(12)
                            .position(|&child| child == id)
                            .unwrap_or(index);
                        tile_color(rank, theme)
                    });
                    let name = id.map_or_else(
                        || "Other items".into(),
                        |id| tree.entry(id).name().to_string_lossy().into_owned(),
                    );
                    let size = format_bytes(bytes);
                    let percent = 100. * bytes as f64 / total.max(1) as f64;
                    let share = if percent < 0.1 {
                        "<0.1%".to_owned()
                    } else {
                        format!("{percent:.1}%")
                    };
                    let hint = format!("{name}  ·  {size}  ·  {share}");
                    let selected = id.is_some() && self.selected == id;
                    let roomy = width >= 9. && height >= 7.;
                    let show_name = width >= 5. && height >= 2.;
                    let show_size = width >= 6.5 && height >= 3.25;
                    let compact = !show_name && width >= 3.5 && height >= 1.75;
                    let tile_info = id.map(|id| {
                        let entry = tree.entry(id);
                        (
                            id,
                            tree.path(id),
                            entry.is_dir(),
                            !show_in_tree && !tree.children(id, self.allocated).is_empty(),
                            self.expanded.contains(&id),
                            name.clone(),
                        )
                    });
                    div()
                        .absolute()
                        .left(relative(x / map_width))
                        .top(relative(y / map_height))
                        .w(relative(width / map_width))
                        .h(relative(height / map_height))
                        .when(width >= 1. && height >= 1., |tile| tile.p_0p5())
                        .child({
                            let tile = div()
                                .id(("tile", id.map_or(u64::MAX, u64::from)))
                                .size_full()
                                .overflow_hidden()
                                .rounded_sm()
                                .flex()
                                .flex_col()
                                .bg(color.opacity(if theme.is_dark() { 0.26 } else { 0.15 }))
                                .border_1()
                                .border_color(if selected {
                                    theme.foreground
                                } else {
                                    color.opacity(0.48)
                                })
                                .tooltip(move |window, cx| {
                                    Tooltip::new(hint.clone()).build(window, cx)
                                })
                                .text_xs()
                                .when(show_name, |tile| {
                                    tile.px_2()
                                        .py_1()
                                        .when(roomy, |tile| tile.p_3().gap_1())
                                        .child(
                                            div()
                                                .flex()
                                                .gap_1()
                                                .items_center()
                                                .when(roomy, |row| {
                                                    row.text_sm().child(
                                                        Icon::new(
                                                            if id.is_some_and(|id| {
                                                                tree.entry(id).is_dir()
                                                            }) {
                                                                AssetIcon::Folder
                                                            } else {
                                                                AssetIcon::File
                                                            },
                                                        )
                                                        .small(),
                                                    )
                                                })
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .truncate()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .child(name),
                                                ),
                                        )
                                        .when(show_size, |tile| {
                                            tile.child(
                                                div()
                                                    .text_color(theme.foreground.opacity(0.8))
                                                    .child(size),
                                            )
                                        })
                                })
                                .when(roomy || compact, |tile| {
                                    tile.when(compact, |tile| tile.items_center().justify_center())
                                        .child(
                                            div()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .when(roomy, |label| label.mt_auto().text_xl())
                                                .child(share),
                                        )
                                })
                                .when_some(id, |tile, id| {
                                    tile.cursor_pointer()
                                        .hover(move |style| {
                                            style.bg(color.opacity(0.38)).border_color(color)
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.navigate_map(id, window, cx)
                                        }))
                                });
                            if let Some((id, path, is_dir, expandable, open, name)) = tile_info {
                                let view = view.clone();
                                tile.context_menu(move |menu, _, _| {
                                    build_entry_menu(
                                        menu,
                                        &view,
                                        id,
                                        &name,
                                        &path,
                                        is_dir,
                                        expandable,
                                        open,
                                        show_in_tree,
                                    )
                                })
                                .into_any_element()
                            } else {
                                tile.into_any_element()
                            }
                        })
                },
            ))
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tree = self.tree.clone();
        let theme = cx.theme();
        let border = theme.border;
        let muted = theme.muted_foreground;
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .bg(theme.background)
            .text_color(theme.foreground)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.control
                    && event.keystroke.key == "f"
                    && this.tree.is_some()
                {
                    this.reveal_results(cx);
                    if this.mode == ViewMode::Types {
                        this.set_view(ViewMode::Tree, String::new(), window, cx);
                    }
                    this.search.read(cx).focus_handle(cx).focus(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(self.toolbar(cx))
            .when_some(self.scan_progress.as_ref(), |page, progress| {
                let fraction = progress.fraction();
                let label = match fraction {
                    Some(percent) => format!("{} · {percent:.0}%", progress.label()),
                    None => progress.label().to_owned(),
                };
                page.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            Progress::new("scan-progress")
                                .value(fraction.unwrap_or(0.0))
                                .loading(fraction.is_none())
                                .accessibility_label("Disk scan in progress"),
                        )
                        .child(div().text_xs().text_color(muted).child(label)),
                )
            })
            .when_some(tree, |page, tree| {
                let (files, folders) = tree.counts();
                page.when(!self.layout.hide_summary, |page| {
                    page.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(cx.theme().muted.opacity(0.55))
                            .child(metric(
                                AssetIcon::HardDrive,
                                if self.allocated {
                                    "Allocated"
                                } else {
                                    "Logical"
                                },
                                format_bytes(tree.entry(0).bytes(self.allocated)),
                                cx,
                            ))
                            .child(metric(AssetIcon::Files, "Files", count(files), cx))
                            .child(metric(AssetIcon::Folder, "Folders", count(folders), cx))
                            .child(metric(
                                AssetIcon::Clock,
                                "Scan",
                                format!("{:.2} s", tree.elapsed().as_secs_f64()),
                                cx,
                            ))
                            .when(tree.mft(), |line| {
                                line.child(
                                    Button::new("size-metric")
                                        .small()
                                        .outline()
                                        .label(if self.allocated {
                                            "Use logical size"
                                        } else {
                                            "Use allocated size"
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.allocated = !this.allocated;
                                            this.refresh_rows(cx);
                                        })),
                                )
                            }),
                    )
                })
                .child(
                    div().flex_1().min_h_0().child(
                        h_resizable("workspace-split")
                            .with_state(&self.split)
                            .child(
                                resizable_panel()
                                    .size_range(px(480.)..Pixels::MAX)
                                    .visible(self.layout.hidden != Some(Pane::Results))
                                    .when(self.layout.hidden.is_none(), |panel| panel.pr_1())
                                    .when(self.layout.hidden != Some(Pane::Results), |panel| {
                                        panel.child(self.results(cx))
                                    }),
                            )
                            .child(
                                resizable_panel()
                                    .size(window.viewport_size().width / 3.)
                                    .size_range(px(272.)..Pixels::MAX)
                                    .visible(self.layout.hidden != Some(Pane::SpaceMap))
                                    .when(self.layout.hidden.is_none(), |panel| panel.pl_1())
                                    .when(self.layout.hidden != Some(Pane::SpaceMap), |panel| {
                                        panel.child(self.details(&tree, cx))
                                    }),
                            ),
                    ),
                )
            })
            .when(self.tree.is_none(), |page| {
                page.child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .justify_center()
                        .items_center()
                        .border_1()
                        .border_color(border)
                        .rounded_lg()
                        .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(
                            if self.scan_cancel.is_some() {
                                "Scanning disk"
                            } else {
                                "Ready to scan"
                            },
                        ))
                        .child(div().text_sm().text_color(muted).child(
                            if self.scan_cancel.is_some() {
                                "Collecting file sizes and folders"
                            } else {
                                "Enter a path above or choose a folder to begin."
                            },
                        )),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h_5()
                    .text_xs()
                    .text_color(muted)
                    .when_some(self.tree.as_ref(), |line, tree| {
                        line.child(
                            div()
                                .max_w(relative(0.33))
                                .truncate()
                                .child(tree.root().display().to_string()),
                        )
                        .child("·")
                    })
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child(self.message.clone().unwrap_or_else(|| {
                                if self.scan_cancel.is_some() {
                                    return "Scan in progress".into();
                                }
                                self.tree
                                    .as_ref()
                                    .map(|tree| {
                                        let mut status = tree.method().to_owned();
                                        if tree.skipped() > 0 {
                                            status.push_str(&format!(
                                                " · {} skipped",
                                                tree.skipped()
                                            ));
                                        }
                                        if tree.estimated() > 0 {
                                            status.push_str(&format!(
                                                " · {} allocation estimates",
                                                tree.estimated()
                                            ));
                                        }
                                        status
                                    })
                                    .unwrap_or_default()
                            })),
                    )
                    .when(self.tree.is_some(), |line| line.child("Ctrl+F  Search")),
            )
    }
}

#[derive(Clone, Copy)]
struct TreeRow {
    id: Id,
    depth: usize,
}

fn populate_tree_rows(
    tree: &Tree,
    allocated: bool,
    expanded: &HashSet<Id>,
    rows: &mut Vec<TreeRow>,
) {
    rows.clear();
    let mut branches = vec![tree.children(0, allocated).iter()];
    while let Some(branch) = branches.last_mut() {
        let Some(&id) = branch.next() else {
            branches.pop();
            continue;
        };
        rows.push(TreeRow {
            id,
            depth: branches.len() - 1,
        });
        if expanded.contains(&id) {
            branches.push(tree.children(id, allocated).iter());
        }
    }
}

fn stop(slot: &mut Option<Arc<AtomicBool>>) {
    if let Some(cancel) = slot.take() {
        cancel.store(true, Ordering::Relaxed);
    }
}

fn result_row() -> Div {
    div().w_full().flex().items_center().px_4().gap_3()
}

fn file_count_cell() -> Div {
    div().w_20().flex_shrink_0().text_right()
}

fn tile_color(rank: usize, theme: &Theme) -> Hsla {
    let colors = [
        theme.blue,
        theme.cyan,
        theme.magenta,
        theme.green,
        theme.yellow,
    ];
    colors[rank % colors.len()]
}

fn share_cell(bytes: u64, total: u64, color: Hsla, theme: &Theme) -> impl IntoElement {
    let fraction = (bytes as f64 / total.max(1) as f64).min(1.);
    let label = if bytes > 0 && fraction < 0.001 {
        "<0.1%".into()
    } else {
        format!("{:.1}%", fraction * 100.)
    };
    div()
        .w_32()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_1()
                .h_1p5()
                .rounded_full()
                .overflow_hidden()
                .bg(theme.muted)
                .child(
                    div()
                        .h_full()
                        .rounded_full()
                        .bg(color)
                        .w(relative(fraction as f32)),
                ),
        )
        .child(
            div()
                .w(rems(3.5))
                .text_right()
                .text_color(theme.muted_foreground)
                .child(label),
        )
}

fn metric(icon: AssetIcon, label: &'static str, value: String, cx: &App) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    div()
        .flex()
        .items_center()
        .flex_1()
        .gap_2()
        .child(Icon::new(icon).small().text_color(muted))
        .child(div().text_xs().text_color(muted).child(label))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(value),
        )
}

type MapTile = (Option<Id>, u64, [f32; 4]);

fn layout_map(entries: &[(Option<Id>, u64)], bounds: [f32; 4], out: &mut Vec<MapTile>) {
    let [(first_id, first_bytes), rest @ ..] = entries else {
        return;
    };
    if rest.is_empty() {
        out.push((*first_id, *first_bytes, bounds));
        return;
    }
    let [x, y, width, height] = bounds;
    let total: u64 = entries.iter().map(|entry| entry.1).sum();
    let mut left = *first_bytes;
    let mut split = 1;
    while split < entries.len() - 1 && left < total / 2 {
        let next = entries[split].1;
        if (total / 2).abs_diff(left) < (total / 2).abs_diff(left + next) {
            break;
        }
        left += next;
        split += 1;
    }
    let ratio = left as f32 / total as f32;
    let (a, b) = if width >= height {
        let offset = width * ratio;
        (
            [x, y, offset, height],
            [x + offset, y, width - offset, height],
        )
    } else {
        let offset = height * ratio;
        (
            [x, y, width, offset],
            [x, y + offset, width, height - offset],
        )
    };
    layout_map(&entries[..split], a, out);
    layout_map(&entries[split..], b, out);
}

fn count(value: usize) -> String {
    let digits = value.to_string();
    let mut formatted = String::new();
    for (index, digit) in digits.bytes().enumerate() {
        if index != 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(char::from(digit));
    }
    formatted
}

fn format_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB", "TiB", "PiB"] {
        if value < 1024. || unit == "PiB" {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.;
    }
    unreachable!()
}

#[allow(clippy::too_many_arguments)]
fn build_entry_menu(
    mut menu: PopupMenu,
    view: &Entity<Workspace>,
    id: Id,
    name: &str,
    path: &Path,
    is_dir: bool,
    expandable: bool,
    is_expanded: bool,
    show_in_tree: bool,
) -> PopupMenu {
    if is_dir && id != 0 {
        if show_in_tree {
            let view = view.clone();
            menu = menu.item(
                PopupMenuItem::new("Show in tree")
                    .icon(AssetIcon::FolderTree)
                    .on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.show_in_tree(id, window, cx));
                    }),
            );
        } else if expandable {
            let view = view.clone();
            let label = if is_expanded {
                "Collapse folder"
            } else {
                "Expand folder"
            };
            menu = menu.item(
                PopupMenuItem::new(label)
                    .icon(if is_expanded {
                        AssetIcon::FolderOpen
                    } else {
                        AssetIcon::Folder
                    })
                    .on_click(move |_, _, cx| {
                        view.update(cx, |this, cx| this.toggle_folder(id, cx));
                    }),
            );
        }
    }

    let reveal_path = path.to_path_buf();
    let terminal_path = path.to_path_buf();
    let copy_path = path.to_path_buf();
    let trash_path = path.to_path_buf();
    let delete_path = path.to_path_buf();
    let trash_name = name.to_owned();
    let delete_name = name.to_owned();
    let terminal_view = view.clone();
    let copy_view = view.clone();
    let trash_view = view.clone();
    let delete_view = view.clone();
    let delete_label = if is_dir {
        "Delete folder permanently…"
    } else {
        "Delete file permanently…"
    };

    menu.item(
        PopupMenuItem::new("Show in Explorer")
            .icon(AssetIcon::FolderOpen)
            .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
    )
    .item(
        PopupMenuItem::new("Open in Terminal")
            .icon(AssetIcon::Terminal)
            .on_click(move |_, _, cx| {
                terminal_view.update(cx, |this, cx| {
                    this.open_in_terminal(&terminal_path, is_dir, cx)
                });
            }),
    )
    .item(
        PopupMenuItem::new("Copy path")
            .icon(AssetIcon::Copy)
            .on_click(move |_, _, cx| {
                copy_view.update(cx, |this, cx| this.copy_path(&copy_path, cx));
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new("Move to Recycle Bin")
            .icon(AssetIcon::Trash)
            .disabled(id == 0)
            .on_click(move |_, _, cx| {
                let path = trash_path.clone();
                let name = trash_name.clone();
                trash_view.update(cx, |this, cx| this.trash_entry(id, path, name, cx));
            }),
    )
    .item(
        PopupMenuItem::new(delete_label)
            .icon(AssetIcon::Trash)
            .danger()
            .disabled(id == 0)
            .on_click(move |_, window, cx| {
                let path = delete_path.clone();
                let name = delete_name.clone();
                delete_view.update(cx, |this, cx| {
                    this.confirm_delete(id, path, name, is_dir, window, cx)
                });
            }),
    )
}

fn wide_double_null(path: &Path) -> Vec<u16> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().chain([0, 0]).collect()
    }
    #[cfg(not(windows))]
    {
        path.to_string_lossy()
            .encode_utf16()
            .chain([0, 0])
            .collect()
    }
}

fn move_to_recycle_bin(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::{
            FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
            SHFILEOPSTRUCTW, SHFileOperationW,
        };
        let wide = wide_double_null(path);
        let mut op = SHFILEOPSTRUCTW {
            hwnd: std::ptr::null_mut(),
            wFunc: FO_DELETE,
            pFrom: wide.as_ptr(),
            pTo: std::ptr::null(),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT) as u16,
            fAnyOperationsAborted: 0,
            hNameMappings: std::ptr::null_mut(),
            lpszProgressTitle: std::ptr::null(),
        };
        let code = unsafe { SHFileOperationW(&mut op) };
        if code != 0 || op.fAnyOperationsAborted != 0 {
            return Err(io::Error::other(format!(
                "Shell file operation failed (code {code})"
            )));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Recycle Bin is only implemented on Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{Layout, Pane, layout_map, wide_double_null};
    use gpui_kit::{AssetSource, assets::IconName};
    use std::path::Path;

    #[core::prelude::v1::test]
    fn layout_keeps_one_pane_visible_and_restores_the_split() {
        for (hidden, visible) in [
            (Pane::SpaceMap, Pane::Results),
            (Pane::Results, Pane::SpaceMap),
        ] {
            let mut layout = Layout {
                hide_summary: true,
                ..Layout::default()
            };
            layout.toggle(hidden);
            assert!(!layout.can_toggle(visible));
            layout.toggle(visible);
            assert_eq!(layout.hidden, Some(hidden));
            layout.toggle(hidden);
            assert_eq!(layout.hidden, None);
            assert!(layout.hide_summary);
        }
    }

    #[core::prelude::v1::test]
    fn app_icons_outside_the_default_component_bundle_load() {
        for icon in [
            IconName::LayoutPanelLeft,
            IconName::Scan,
            IconName::ListTree,
            IconName::Files,
            IconName::FolderTree,
            IconName::ChevronsDownUp,
            IconName::Clock,
            IconName::Terminal,
            IconName::Trash,
        ] {
            let path = icon.path();
            let data = crate::AppAssets
                .load(&path)
                .unwrap()
                .expect("missing app icon");
            assert!(!data.is_empty(), "empty icon at {path}");
        }
    }

    #[core::prelude::v1::test]
    fn map_splits_along_the_longer_side_and_preserves_area() {
        let entries = [(Some(1), 60), (Some(2), 30), (None, 10)];
        for (width, height) in [(12., 30.), (30., 12.)] {
            let mut tiles = Vec::new();
            layout_map(&entries, [0., 0., width, height], &mut tiles);
            assert_eq!(tiles.len(), entries.len());
            let [_, _, w, h] = tiles[0].2;
            assert!(if width > height {
                h == height
            } else {
                w == width
            });
            for (id, bytes, [x, y, w, h]) in tiles {
                assert!(x >= 0. && y >= 0. && x + w <= width && y + h <= height);
                assert!((w * h / (width * height) - bytes as f32 / 100.).abs() < 1e-6);
                assert!(entries.contains(&(id, bytes)));
            }
        }
    }

    #[core::prelude::v1::test]
    fn wide_double_null_terminates_with_two_zeros() {
        let encoded = wide_double_null(Path::new(r"C:\Temp\Demo"));
        assert!(encoded.len() >= 2);
        assert_eq!(&encoded[encoded.len() - 2..], &[0, 0]);
        assert_ne!(encoded[encoded.len() - 3], 0);
    }
}
