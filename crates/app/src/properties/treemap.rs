//! On-demand space map. Keep one scan for the window so drilling in is immediate.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arke_core::Fs;
use arke_core::format::{format_count, format_size};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, DisplayId, FocusHandle, Render,
    ScrollHandle, TitlebarOptions, Window, WindowBounds, WindowControlArea, WindowOptions, div,
    prelude::*, relative, size, svg,
};
use rust_i18n::t;

use super::cards::{button, category_color};
use super::{CONTEXT, CloseProperties, NextControl, PrevControl};
use crate::a11y::A11yExt as _;
use crate::assets::Icon;
use crate::components::{IconButton, IconButtonSize};
use crate::explorer::{caption_buttons, spawn_thread};
use crate::keynav::KeyStop as _;
use crate::theme::{self, UiFont as _};
use crate::workspace::TooltipBelowExt as _;

mod layout;
mod tree;

use tree::{Batch, Kind, Tree};

const PAGE_SIZE: usize = 60;
const SIDEBAR: f32 = 272.;
const MAX_DEPTH: usize = 5;
const MAX_TILES: usize = 500;

enum ScanUpdate {
    Progress(Batch),
    Finished,
}

#[derive(PartialEq, Eq)]
enum ScanState {
    Scanning,
    Finished,
    Failed,
}

pub(super) fn open(
    fs: Arc<dyn Fs>,
    root: PathBuf,
    cluster: u64,
    display: Option<DisplayId>,
    cx: &mut App,
) {
    let visible = display
        .and_then(|id| cx.find_display(id))
        .or_else(|| cx.primary_display())
        .map(|d| d.visible_bounds().size);
    let window_size = size(theme::scaled_px(1040.), theme::scaled_px(660.));
    let window_size = visible.map_or(window_size, |v| {
        size(
            window_size.width.min(v.width),
            window_size.height.min(v.height),
        )
    });
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            display,
            window_size,
            cx,
        ))),
        display_id: display,
        titlebar: Some(TitlebarOptions {
            title: Some(t!("treemap.title").into_owned().into()),
            appears_transparent: true,
            ..Default::default()
        }),
        focus: true,
        window_min_size: Some(size(theme::scaled_px(620.), theme::scaled_px(360.))),
        ..Default::default()
    };
    if let Err(err) = cx.open_window(options, move |window, cx| {
        if let Some(hwnd) = crate::shell::window_ref(window) {
            crate::platform::sys::label_app_window(hwnd);
        }
        cx.new(|cx| SpaceMap::new(fs, root, cluster, window, cx))
    }) {
        log::error!("cannot open the space map: {err:#}");
    }
}

struct SpaceMap {
    root: PathBuf,
    tree: Tree,
    scan: ScanState,
    cancel: Arc<AtomicBool>,
    current: usize,
    selected: Option<usize>,
    page: usize,
    show_list: bool,
    list_scroll: ScrollHandle,
    focus: FocusHandle,
    _theme: gpui::Subscription,
}

impl Drop for SpaceMap {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl SpaceMap {
    fn new(
        fs: Arc<dyn Fs>,
        root: PathBuf,
        cluster: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::workspace::apply_theme(window, cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let _theme = cx.observe_window_appearance(window, |_, window, cx| {
            crate::workspace::apply_theme(window, cx);
            window.refresh();
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let path = root.clone();
        let (tx, rx) = flume::bounded(64);
        spawn_thread("properties-space-map", move || {
            if tree::scan(&*fs, &path, cluster, &stop, |batch| {
                tx.send(ScanUpdate::Progress(batch)).is_ok()
            }) {
                let _ = tx.send(ScanUpdate::Finished);
            }
        });
        cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv_async().await {
                let updates = pending_updates(&rx, first);
                let scanning = this.update(cx, |this, cx| {
                    for update in updates {
                        match update {
                            ScanUpdate::Progress(batch) => this.tree.apply(batch),
                            ScanUpdate::Finished => this.scan = ScanState::Finished,
                        }
                    }
                    cx.notify();
                    this.scan == ScanState::Scanning
                });
                if !matches!(scanning, Ok(true)) {
                    return;
                }
                // Yield between batches so mouse input and paint can run during a fast scan.
                cx.background_executor()
                    .timer(Duration::from_millis(33))
                    .await;
            }
            let _ = this.update(cx, |this, cx| {
                this.scan = ScanState::Failed;
                cx.notify();
            });
        })
        .detach();
        Self {
            tree: Tree::new(&root),
            root,
            scan: ScanState::Scanning,
            cancel,
            current: 0,
            selected: None,
            page: 0,
            show_list: false,
            list_scroll: ScrollHandle::new(),
            focus,
            _theme,
        }
    }

    fn open_item(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        match self.tree.nodes[id].kind {
            Kind::Folder(_) => self.show_folder(id, window, cx),
            Kind::File(_) => {
                self.selected = Some(id);
                cx.notify();
            }
        }
    }

    fn show_other(
        &mut self,
        folder: usize,
        page: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.current != folder {
            self.show_folder(folder, window, cx);
        }
        self.show_list = true;
        self.show_page(page, window, cx);
    }

    fn show_folder(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.current = id;
        self.selected = None;
        self.show_page(0, window, cx);
    }

    fn show_page(&mut self, page: usize, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.page = page;
        self.list_scroll.set_offset(gpui::Point::default());
        cx.notify();
    }

    fn top_bar(&self, window: &Window) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .h(theme::scaled_px(42.))
            .child(
                div()
                    .id("space-map-title")
                    .window_control_area(WindowControlArea::Drag)
                    .flex_1()
                    .h_full()
                    .px(theme::s_16())
                    .flex()
                    .items_center()
                    .text_color(theme::text_muted())
                    .child(t!("treemap.title").into_owned()),
            )
            .child(div().pr(theme::s_8()).child(caption_buttons(window)))
    }

    fn heading(&self, tree: &Tree, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = &tree.nodes[self.current];
        let path = tree.path(&self.root, self.current).display().to_string();
        let up = t!("treemap.up").into_owned();
        let parent = folder.parent;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(theme::s_12())
            .child(
                IconButton::new("space-map-up", Icon::ArrowUp, up.clone())
                    .disabled(self.current == 0)
                    .key_stop()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.show_folder(parent, window, cx);
                    }))
                    .into_div()
                    .tooltip_below(up),
            )
            .child(
                div().flex_1().min_w_0().child(
                    div()
                        .id("space-map-path")
                        .truncate()
                        .text_size(theme::fs_15())
                        .font_weight(theme::FW_STRONG)
                        .child(path.clone())
                        .tooltip_below(path),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(theme::text_muted())
                    .child(format!(
                        "{} · {}",
                        t!("props.size_on_disk"),
                        format_size(folder.bytes)
                    )),
            )
            .child({
                let label = t!("treemap.list").into_owned();
                IconButton::new("space-map-toggle-list", Icon::ViewList, label.clone())
                    .selected(self.show_list)
                    .expanded(self.show_list)
                    .key_stop()
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        window.focus(&this.focus, cx);
                        this.show_list = !this.show_list;
                        cx.notify();
                    }))
                    .into_div()
                    .tooltip_below(label)
            })
    }

    fn map(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        if self.tree.nodes[self.current].bytes == 0 {
            return centered(match self.scan {
                ScanState::Scanning => {
                    t!("treemap.scanning", path = self.root.display()).into_owned()
                }
                ScanState::Finished => t!("treemap.empty").into_owned(),
                ScanState::Failed => t!("treemap.failed").into_owned(),
            });
        }
        let viewport = window.viewport_size();
        let side = if self.show_list { SIDEBAR + 12. } else { 0. };
        let width = (f32::from(viewport.width) - f32::from(theme::scaled_px(side + 40.))).max(1.);
        let height = (f32::from(viewport.height) - f32::from(theme::scaled_px(156.))).max(1.);
        let mut remaining = MAX_TILES;
        self.map_layer(
            Layer {
                folder: self.current,
                width,
                height,
                depth: 0,
            },
            &mut remaining,
            cx,
        )
    }

    fn map_layer(&self, layer: Layer, remaining: &mut usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(folder) = self.tree.folder(layer.folder) else {
            return div().into_any_element();
        };
        let limit = if layer.depth == 0 { PAGE_SIZE } else { 24 };
        let visible = folder.nonempty.min(limit).min(remaining.saturating_sub(1));
        let mut ids: Vec<_> = folder.ranked().take(visible).map(Some).collect();
        let mut weights: Vec<_> = folder
            .ranked()
            .take(visible)
            .map(|id| self.tree.nodes[id].bytes)
            .collect();
        if visible < folder.nonempty {
            let shown = weights
                .iter()
                .fold(0u64, |sum, bytes| sum.saturating_add(*bytes));
            weights.push(self.tree.nodes[layer.folder].bytes.saturating_sub(shown));
            ids.push(None);
        }
        *remaining = remaining.saturating_sub(ids.len());
        let mut map = div()
            .id(("space-map-level", layer.folder))
            .relative()
            .size_full()
            .overflow_hidden();
        for ((rect, bytes), id) in layout::rectangles(&weights, layer.width, layer.height)
            .into_iter()
            .zip(weights)
            .zip(ids)
        {
            let tile = Tile {
                id,
                bytes,
                rect,
                hidden: folder.nonempty - visible,
                offset: visible,
            };
            map = map.child(self.map_tile(layer, tile, remaining, cx));
        }
        map.into_any_element()
    }

    fn map_tile(
        &self,
        layer: Layer,
        tile: Tile,
        remaining: &mut usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Tile {
            id,
            bytes,
            rect,
            hidden,
            offset,
        } = tile;
        let (name, color, folder) = id.map_or_else(
            || {
                (
                    t!("treemap.other", count = format_count(hidden)).into_owned(),
                    theme::text_subtle(),
                    false,
                )
            },
            |id| {
                let node = &self.tree.nodes[id];
                let (color, folder) = match node.kind {
                    Kind::Folder(_) => (theme::signal(), true),
                    Kind::File(category) => (category_color(category), false),
                };
                (node.name.to_string(), color, folder)
            },
        );
        let byte_label = format_size(bytes);
        let label = format!("{name} · {byte_label}");
        let header = f32::from(theme::scaled_px(23.));
        let nested = id
            .filter(|_| {
                folder
                    && layer.depth + 1 < MAX_DEPTH
                    && *remaining >= 2
                    && rect.w >= header * 4.
                    && rect.h >= header * 3.
            })
            .map(|id| {
                self.map_layer(
                    Layer {
                        folder: id,
                        width: rect.w - 4.,
                        height: rect.h - header,
                        depth: layer.depth + 1,
                    },
                    remaining,
                    cx,
                )
            });
        let is_nested = nested.is_some();
        div()
            .id(id.map_or(("space-map-other", layer.folder), |id| {
                ("space-map-tile", id)
            }))
            .debug_selector(|| format!("space-map-tile:{name}"))
            .a11y_button(label.clone())
            .key_stop()
            .absolute()
            .left(relative(rect.x / layer.width))
            .top(relative(rect.y / layer.height))
            .w(relative(rect.w / layer.width))
            .h(relative(rect.h / layer.height))
            .flex()
            .flex_col()
            .border_1()
            .border_color(theme::line())
            .bg(color.opacity(if folder { 0.24 } else { 0.30 }))
            .hover(move |style| style.bg(color.opacity(0.43)))
            .when(id.is_some() && id == self.selected, |el| {
                el.border_color(theme::signal())
            })
            .cursor_pointer()
            .overflow_hidden()
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if let Some(id) = id {
                    this.open_item(id, window, cx);
                } else {
                    this.show_other(layer.folder, offset / PAGE_SIZE, window, cx);
                }
            }))
            .when(rect.w >= header * 2. && rect.h >= header, |el| {
                el.child(
                    div()
                        .id(("space-map-label", id.unwrap_or(layer.folder)))
                        .debug_selector(|| format!("space-map-label:{name}"))
                        .flex_none()
                        .px(theme::s_4())
                        .h(theme::scaled_px(21.))
                        .text_size(theme::fs_12())
                        .font_weight(theme::FW_STRONG)
                        .truncate()
                        .when(is_nested, |label| label.bg(color.opacity(0.14)))
                        .child(label.clone()),
                )
            })
            .children(nested.map(|map| div().flex_1().min_h_0().overflow_hidden().child(map)))
            .tooltip_below(label)
            .into_any_element()
    }

    fn list(&self, tree: &Tree, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = tree.folder(self.current);
        let total = folder.map_or(0, tree::Folder::len);
        let start = self.page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(total);
        let item = |id: usize| {
            let node = &tree.nodes[id];
            let icon = if matches!(node.kind, Kind::Folder(_)) {
                Icon::Folder
            } else {
                Icon::PageLine
            };
            let bytes = format_size(node.bytes);
            div()
                .id(("space-map-row", id))
                .a11y_button(format!("{} · {bytes}", node.name))
                .key_stop()
                .flex()
                .items_center()
                .gap(theme::s_6())
                .px(theme::s_8())
                .py(theme::s_6())
                .rounded(theme::r_4())
                .cursor_pointer()
                .when(self.selected == Some(id), |el| el.bg(theme::selection()))
                .hover(|style| style.bg(theme::wash()))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.open_item(id, window, cx);
                }))
                .child(
                    svg()
                        .path(icon.path())
                        .size(theme::icon())
                        .flex_none()
                        .text_color(theme::text_muted()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(node.name.to_string()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_color(theme::text_muted())
                        .child(bytes),
                )
                .tooltip_below(node.name.to_string())
        };
        div()
            .w(theme::scaled_px(SIDEBAR))
            .flex_none()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .justify_between()
                    .px(theme::s_8())
                    .text_color(theme::text_muted())
                    .child(t!("col.name").into_owned())
                    .child(t!("props.size_on_disk").into_owned()),
            )
            .child(
                div()
                    .id("space-map-list")
                    .debug_selector(|| "space-map-list".to_owned())
                    .min_h_0()
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll)
                    .children(
                        folder
                            .into_iter()
                            .flat_map(tree::Folder::ranked)
                            .skip(start)
                            .take(PAGE_SIZE)
                            .map(item),
                    ),
            )
            .when(total > PAGE_SIZE, |el| {
                let prev = t!("preview.prev_page").into_owned();
                let next = t!("preview.next_page").into_owned();
                el.child(
                    div()
                        .flex()
                        .flex_none()
                        .justify_between()
                        .items_center()
                        .child(
                            IconButton::new("space-map-prev", Icon::ArrowLeft, prev.clone())
                                .size(IconButtonSize::Medium)
                                .disabled(start == 0)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.show_page(this.page.saturating_sub(1), window, cx);
                                }))
                                .into_div()
                                .tooltip_below(prev),
                        )
                        .child(format!("{} / {}", self.page + 1, total.div_ceil(PAGE_SIZE)))
                        .child(
                            IconButton::new("space-map-next", Icon::ArrowRight, next.clone())
                                .size(IconButtonSize::Medium)
                                .disabled(end == total)
                                .key_stop()
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.show_page(this.page + 1, window, cx);
                                }))
                                .into_div()
                                .tooltip_below(next),
                        ),
                )
            })
    }

    fn details(&self, tree: &Tree) -> impl IntoElement {
        let id = self.selected.unwrap_or(self.current);
        let path = tree.path(&self.root, id).display().to_string();
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(theme::s_8())
            .child(
                div()
                    .id("space-map-selection")
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(theme::text_muted())
                    .child(path.clone())
                    .tooltip_below(path.clone()),
            )
            .when(self.selected.is_some(), |el| {
                el.child(
                    div()
                        .flex_none()
                        .child(super::Properties::size_text(tree.nodes[id].bytes)),
                )
            })
            .child(button(
                "space-map-copy",
                t!("menu.copy_path"),
                move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                },
            ))
    }

    fn status(&self) -> impl IntoElement {
        let (selector, message) = match self.scan {
            ScanState::Scanning => (
                "space-map-scanning",
                t!(
                    "treemap.progress",
                    done = format_count(self.tree.folders_read),
                    found = format_count(self.tree.folders_found)
                )
                .into_owned(),
            ),
            ScanState::Finished => ("space-map-finished", t!("treemap.finished").into_owned()),
            ScanState::Failed => ("space-map-failed", t!("treemap.failed").into_owned()),
        };
        div()
            .id(selector)
            .debug_selector(move || selector.to_owned())
            .flex_none()
            .flex()
            .flex_wrap()
            .gap(theme::s_8())
            .border_t_1()
            .border_color(theme::line())
            .pt(theme::s_6())
            .text_size(theme::fs_12())
            .text_color(theme::text_muted())
            .child(message)
            .when(self.tree.partial, |el| {
                el.child(t!("treemap.partial").into_owned())
            })
    }

    fn content(&self, tree: &Tree, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .p(theme::s_12())
            .child(self.heading(tree, cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .gap(theme::s_12())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .rounded(theme::r_8())
                            .bg(theme::card())
                            .overflow_hidden()
                            .child(self.map(window, cx)),
                    )
                    .when(self.show_list, |el| el.child(self.list(tree, cx))),
            )
            .child(self.details(tree))
            .child(self.status())
            .into_any_element()
    }
}

#[derive(Clone, Copy)]
struct Layer {
    folder: usize,
    width: f32,
    height: f32,
    depth: usize,
}

struct Tile {
    id: Option<usize>,
    bytes: u64,
    rect: layout::Rect,
    hidden: usize,
    offset: usize,
}

fn pending_updates(rx: &flume::Receiver<ScanUpdate>, first: ScanUpdate) -> Vec<ScanUpdate> {
    let mut updates = vec![first];
    let mut entries = 0;
    while updates.len() < 128 && entries < 4096 {
        let Ok(update) = rx.try_recv() else { break };
        if let ScanUpdate::Progress(batch) = &update {
            entries += batch.len();
        }
        updates.push(update);
    }
    updates
}

fn centered(text: String) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(theme::text_muted())
        .child(text)
        .into_any_element()
}

impl Render for SpaceMap {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::a11y::sync(window);
        let content = self.content(&self.tree, window, cx);
        div()
            .id("space-map")
            .track_focus(&self.focus)
            .key_context(CONTEXT)
            .on_action(|_: &CloseProperties, window, _| window.remove_window())
            .on_action(|_: &NextControl, window, cx| window.focus_next(cx))
            .on_action(|_: &PrevControl, window, cx| window.focus_prev(cx))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::frame())
            .ui_font()
            .text_size(theme::fs_13())
            .text_color(theme::text())
            .child(self.top_bar(window))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .mx(theme::s_8())
                    .mb(theme::s_8())
                    .rounded(theme::r_12())
                    .bg(theme::paper())
                    .overflow_hidden()
                    .child(content),
            )
    }
}
