//! The directory tree used by the space map. Only directory metadata is read.

use std::cmp::Reverse;
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arke_core::dirsize::{Category, Usage, count_file_in};
use arke_core::{EntryKind, Fs};

pub(super) struct Node {
    pub(super) name: Arc<str>,
    pub(super) bytes: u64,
    pub(super) parent: usize,
    // Files live in the same arena as folders, without allocating a children list.
    pub(super) kind: Kind,
}

pub(super) enum Kind {
    Folder(Folder),
    File(Category),
}

#[derive(Default)]
pub(super) struct Folder {
    ranked: BTreeSet<(Reverse<u64>, usize)>,
    pub(super) nonempty: usize,
}

impl Folder {
    pub(super) fn ranked(&self) -> impl Iterator<Item = usize> + '_ {
        self.ranked.iter().map(|&(_, id)| id)
    }

    pub(super) fn len(&self) -> usize {
        self.ranked.len()
    }
}

pub(super) struct Tree {
    pub(super) nodes: Vec<Node>,
    pub(super) partial: bool,
    pub(super) folders_found: usize,
    pub(super) folders_read: usize,
}

impl Tree {
    pub(super) fn new(root: &Path) -> Self {
        Self {
            nodes: vec![Node {
                name: Arc::from(super::super::leaf(root)),
                bytes: 0,
                parent: 0,
                kind: Kind::Folder(Folder::default()),
            }],
            partial: false,
            folders_found: 1,
            folders_read: 0,
        }
    }

    pub(super) fn folder(&self, folder: usize) -> Option<&Folder> {
        match &self.nodes[folder].kind {
            Kind::Folder(folder) => Some(folder),
            Kind::File(_) => None,
        }
    }

    pub(super) fn path(&self, root: &Path, mut node: usize) -> PathBuf {
        let mut names = Vec::new();
        while node != 0 {
            let item = &self.nodes[node];
            names.push(item.name.as_ref());
            node = item.parent;
        }
        let mut path = root.to_path_buf();
        path.extend(names.into_iter().rev());
        path
    }

    pub(super) fn apply(&mut self, batch: Batch) {
        let Batch {
            parent,
            items,
            finished,
            partial,
        } = batch;
        self.partial |= partial;
        self.folders_read += usize::from(finished);
        let mut bytes_in_batch = 0u64;
        for item in items {
            let id = self.nodes.len();
            let kind = match item.category {
                Some(category) => Kind::File(category),
                None => {
                    self.folders_found += 1;
                    Kind::Folder(Folder::default())
                }
            };
            if let Kind::Folder(folder) = &mut self.nodes[parent].kind {
                folder.ranked.insert((Reverse(item.bytes), id));
                folder.nonempty += usize::from(item.bytes > 0);
            }
            bytes_in_batch = bytes_in_batch.saturating_add(item.bytes);
            self.nodes.push(Node {
                name: item.name,
                bytes: item.bytes,
                parent,
                kind,
            });
        }
        if bytes_in_batch > 0 {
            self.add_bytes(parent, bytes_in_batch);
        }
    }

    /// Update each ancestor once per batch so the visible rank and subtree sizes stay current.
    fn add_bytes(&mut self, mut id: usize, bytes: u64) {
        loop {
            let node = &mut self.nodes[id];
            let before = node.bytes;
            node.bytes = node.bytes.saturating_add(bytes);
            let (parent, after) = (node.parent, node.bytes);
            if id == 0 {
                break;
            }
            if let Kind::Folder(folder) = &mut self.nodes[parent].kind {
                folder.ranked.remove(&(Reverse(before), id));
                folder.ranked.insert((Reverse(after), id));
                folder.nonempty += usize::from(before == 0);
            }
            id = parent;
        }
    }
}

struct Item {
    name: Arc<str>,
    bytes: u64,
    category: Option<Category>,
}

#[derive(Default)]
pub(super) struct Batch {
    parent: usize,
    items: Vec<Item>,
    finished: bool,
    partial: bool,
}

impl Batch {
    pub(super) fn len(&self) -> usize {
        self.items.len()
    }
}

/// Walk breadth-first for an overview near the root first. Send discovered items in arena order,
/// including before starting another directory read that might block on disk or the network.
pub(super) fn scan(
    fs: &dyn Fs,
    root: &Path,
    cluster: u64,
    cancel: &AtomicBool,
    mut report: impl FnMut(Batch) -> bool,
) -> bool {
    let mut pending = VecDeque::from([(0, root.to_path_buf())]);
    let mut next_id = 1;
    while let Some((parent, path)) = pending.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let mut batch = Batch {
            parent,
            ..Batch::default()
        };
        let mut published = Instant::now();
        let Ok(entries) = fs.read_dir(&path) else {
            batch.partial = true;
            batch.finished = true;
            if !report(batch) {
                return false;
            }
            continue;
        };
        for entry in entries {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            let Ok(entry) = entry else {
                batch.partial = true;
                continue;
            };
            let (bytes, category) = match entry.kind {
                EntryKind::Dir => {
                    pending.push_back((next_id, path.join(&*entry.name)));
                    (0, None)
                }
                EntryKind::File => {
                    let mut usage = Usage::default();
                    count_file_in(&mut usage, &entry, &path, cluster);
                    (usage.on_disk, Some(Category::of(&entry)))
                }
                // A link's target could lie outside the hierarchy or point back to an ancestor.
                EntryKind::Link { .. } => continue,
            };
            batch.items.push(Item {
                name: entry.name,
                bytes,
                category,
            });
            next_id += 1;
            if batch.len() >= 512 || published.elapsed() >= Duration::from_millis(100) {
                published = Instant::now();
                if !report(std::mem::replace(
                    &mut batch,
                    Batch {
                        parent,
                        ..Batch::default()
                    },
                )) {
                    return false;
                }
            }
        }
        batch.finished = true;
        if !report(batch) {
            return false;
        }
    }
    !cancel.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use arke_core::Entry;
    use arke_core::fake::FakeFs;

    use super::*;

    #[test]
    fn the_tree_rolls_up_allocated_bytes_and_omits_link_targets() {
        let fs = FakeFs::new();
        let root = Path::new(r"C:\demo");
        let child = root.join("child");
        fs.insert_dir(
            &child,
            vec![Entry::new("b.bin", EntryKind::File, 5000, None, 0)],
        );
        fs.insert_dir(
            root,
            vec![
                Entry::new("a.txt", EntryKind::File, 1, None, 0),
                Entry::new("missing", EntryKind::Dir, 0, None, 0),
                Entry::new("link", EntryKind::Link { is_dir: true }, 0, None, 0),
            ],
        );
        fs.insert_link(root.join("link"), root);
        let cancel = AtomicBool::new(false);
        let mut tree = Tree::new(root);
        assert!(scan(&*fs, root, 4096, &cancel, |batch| {
            tree.apply(batch);
            true
        }));
        assert!(tree.partial);
        assert_eq!(tree.nodes[0].bytes, 12288);
        let root_items: Vec<_> = tree.folder(0).unwrap().ranked().collect();
        assert_eq!(root_items.len(), 3);
        assert_eq!(tree.nodes[root_items[0]].bytes, 8192);
        let b = tree.folder(root_items[0]).unwrap().ranked().next().unwrap();
        assert_eq!(tree.path(root, b), child.join("b.bin"));

        cancel.store(true, Ordering::Relaxed);
        assert!(!scan(&*fs, root, 4096, &cancel, |_| true));
    }
}
