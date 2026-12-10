//! Folder drill-down and history within one Properties window.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{Context, Window};

use super::{Counting, HashState, Properties, leaf};
use crate::explorer::rebased_path;

impl Properties {
    pub(super) fn can_show_navigation(&self) -> bool {
        !self.back.is_empty()
            || !self.forward.is_empty()
            || self.targets.iter().any(|(_, dir)| *dir)
            || self.any_folder()
    }

    pub(super) fn open_space_folder(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let targets = vec![(path.to_path_buf(), true)];
        if self.targets == targets {
            return;
        }
        window.focus(&self.focus, cx);
        self.back
            .push(std::mem::replace(&mut self.targets, targets));
        self.forward.clear();
        self.load_current(cx);
    }

    pub(super) fn step_history(&mut self, back: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (source, destination) = if back {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        if let Some(targets) = source.pop() {
            // The pressed button can be disabled in the new page.
            window.focus(&self.focus, cx);
            destination.push(std::mem::replace(&mut self.targets, targets));
            self.load_current(cx);
        }
    }

    fn load_current(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::Relaxed);
        self.hash_cancel.store(true, Ordering::Relaxed);
        self.loaded = None;
        self.space = None;
        self.counting = Counting::Running;
        self.cancel = Arc::new(AtomicBool::new(false));
        self.hash = HashState::Idle;
        self.recursive = false;
        self.name_error = None;
        self.attr_error = None;
        self.app_error = None;
        self.native_error = None;
        self.action_error = None;
        self.unblock_error = None;
        self.name = match self.targets.as_slice() {
            [(path, _)] => leaf(path),
            _ => String::new(),
        };
        self.name_input
            .update(cx, |input, cx| input.set_text(self.name.clone(), cx));
        self.scroll.set_offset(gpui::Point::default());

        // Each visit has its own stream, so a late progress message cannot displace
        // the new visit's progress when the messages are coalesced.
        let (tx, rx) = flume::unbounded();
        self.tx = tx;
        self.visit += 1;
        self.watch_visit(rx, cx);
        self.start_loading();
        cx.notify();
    }

    pub(super) fn follow_rename(
        &mut self,
        from: &Path,
        to: &Path,
        name: &str,
        current: bool,
        cx: &mut Context<Self>,
    ) {
        for (path, _) in self.back.iter_mut().chain(&mut self.forward).flatten() {
            if let Some(moved) = rebased_path(path, from, to) {
                *path = moved;
            }
        }
        if current && matches!(self.targets.as_slice(), [(_, false)]) {
            self.renamed(to.to_path_buf(), name);
            return;
        }
        let mut moved_any = false;
        for (path, _) in &mut self.targets {
            if let Some(moved) = rebased_path(path, from, to) {
                *path = moved;
                moved_any = true;
            }
        }
        if moved_any {
            self.load_current(cx);
        }
    }
}
