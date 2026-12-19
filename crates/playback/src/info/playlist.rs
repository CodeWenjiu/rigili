use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{RecommendVideo, store};
use rigili_core::format_duration;
use rigili_core::scroll::reveal_list_item;
use rigili_core::video::video_title;
use serde::{Deserialize, Serialize};

use super::nav::{FocusNav, clamp_selection, stepped_selection};
use super::{InfoEvent, InfoPanel, InfoSelection, InfoTab, LIST_PADDING};
use crate::request::{PlaybackRequest, PlaybackSource};
use crate::shortcuts::PLAYLIST;

const PLAYLIST_OVERDRAW: Pixels = px(240.);
const PLAYLIST_VERSION: u32 = 1;
const MAX_NODES: usize = 500;
const ROW_HEIGHT: Rems = rems(2.25);
const LANE_WIDTH: Rems = rems(1.);
const LINE_WIDTH: Pixels = px(1.);

type NodeId = u64;

#[derive(Clone)]
pub(super) struct PlaylistEntry {
    pub(super) request: PlaybackRequest,
    pub(super) author: SharedString,
    pub(super) duration: SharedString,
}

impl PlaylistEntry {
    pub(super) fn new(
        request: PlaybackRequest,
        author: impl Into<SharedString>,
        duration: impl Into<SharedString>,
    ) -> Self {
        Self {
            request,
            author: author.into(),
            duration: duration.into(),
        }
    }

    pub(super) fn from_recommend(video: &RecommendVideo) -> Self {
        Self::new(
            PlaybackRequest::video(video.title.clone(), video.bvid.clone(), Some(video.cid)),
            video.owner.name.clone(),
            format_duration(video.duration),
        )
    }
}

#[derive(Clone)]
struct PlaylistNode {
    id: NodeId,
    entry: PlaylistEntry,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
}

#[derive(Clone)]
struct PlaylistStorage {
    dir: PathBuf,
    name: String,
}

#[derive(Serialize, Deserialize)]
struct StoredPlaylist {
    version: u32,
    root: NodeId,
    current: NodeId,
    next_id: NodeId,
    nodes: Vec<StoredNode>,
    expanded: Option<Vec<NodeId>>,
}

#[derive(Serialize, Deserialize)]
struct StoredNode {
    id: NodeId,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
    title: String,
    source: PlaybackSource,
    author: String,
    duration: String,
}

#[derive(Clone, Debug, Default)]
pub(super) struct GraphRow {
    pub(super) lane: usize,
    pub(super) through: Vec<usize>,
    pub(super) branches: Vec<usize>,
    pub(super) continues: bool,
    pub(super) has_parent: bool,
}

#[derive(Default)]
pub(super) struct Playlist {
    nodes: HashMap<NodeId, PlaylistNode>,
    root: Option<NodeId>,
    current: Option<NodeId>,
    preferred: HashMap<NodeId, NodeId>,
    expanded: HashSet<NodeId>,
    visible: Vec<NodeId>,
    graph: Vec<GraphRow>,
    lane_count: usize,
    next_id: NodeId,
    branch_target: Option<NodeId>,
    storage: Option<PlaylistStorage>,
}

impl Playlist {
    pub(super) fn new(entry: PlaylistEntry) -> Self {
        let mut playlist = Self::default();
        playlist.add_root(entry);
        playlist
    }

    pub(super) fn restore_or_new(entry: PlaylistEntry, dir: Option<&Path>) -> Self {
        let storage = dir.map(|dir| PlaylistStorage {
            dir: dir.to_owned(),
            name: storage_name(&entry.request.source),
        });
        let mut playlist = storage
            .as_ref()
            .and_then(Self::load)
            .unwrap_or_else(|| Self::new(entry.clone()));
        playlist.storage = storage;
        playlist.align(&entry);
        playlist
    }

    fn add_root(&mut self, entry: PlaylistEntry) {
        let id = 0;
        self.nodes.insert(
            id,
            PlaylistNode {
                id,
                entry,
                parent: None,
                children: Vec::new(),
            },
        );
        self.root = Some(id);
        self.current = Some(id);
        self.next_id = 1;
        self.rebuild_visible();
    }

    fn load(storage: &PlaylistStorage) -> Option<Self> {
        let stored = store::load_json::<StoredPlaylist>(&storage.dir, &storage.name)
            .ok()
            .flatten()?;
        if stored.version != PLAYLIST_VERSION || stored.nodes.is_empty() {
            return None;
        }

        let mut nodes = HashMap::new();
        for node in stored.nodes.into_iter().take(MAX_NODES) {
            if nodes.contains_key(&node.id) {
                return None;
            }
            nodes.insert(
                node.id,
                PlaylistNode {
                    id: node.id,
                    entry: PlaylistEntry::new(
                        PlaybackRequest {
                            title: node.title,
                            source: node.source,
                        },
                        node.author,
                        node.duration,
                    ),
                    parent: node.parent,
                    children: node.children,
                },
            );
        }

        if !nodes.contains_key(&stored.root) {
            return None;
        }
        for node in nodes.values() {
            for child in &node.children {
                let child = nodes.get(child)?;
                if child.parent != Some(node.id) {
                    return None;
                }
            }
            if let Some(parent) = node.parent {
                let parent = nodes.get(&parent)?;
                if !parent.children.contains(&node.id) {
                    return None;
                }
            }
        }

        let mut seen = HashSet::new();
        let mut stack = vec![stored.root];
        while let Some(id) = stack.pop() {
            if !seen.insert(id) {
                return None;
            }
            let node = nodes.get(&id)?;
            stack.extend(node.children.iter().copied());
        }
        if seen.len() != nodes.len() {
            return None;
        }

        let mut playlist = Self {
            nodes,
            root: Some(stored.root),
            current: None,
            preferred: HashMap::new(),
            expanded: HashSet::new(),
            visible: Vec::new(),
            graph: Vec::new(),
            lane_count: 1,
            next_id: stored.next_id.max(1),
            branch_target: None,
            storage: None,
        };
        for id in playlist.nodes.keys().copied().collect::<Vec<_>>() {
            if let Some(child) = playlist.nodes[&id].children.first().copied() {
                playlist.preferred.insert(id, child);
            }
            if playlist.nodes[&id].id >= playlist.next_id {
                playlist.next_id = playlist.nodes[&id].id + 1;
            }
        }
        match stored.expanded {
            Some(expanded) => {
                playlist.expanded = expanded
                    .into_iter()
                    .filter(|id| playlist.nodes.contains_key(id))
                    .collect();
            }
            None => {
                playlist.expanded = playlist
                    .nodes
                    .values()
                    .filter(|node| !node.children.is_empty())
                    .map(|node| node.id)
                    .collect();
            }
        }

        let current = if playlist.nodes.contains_key(&stored.current) {
            stored.current
        } else {
            stored.root
        };
        let mut cursor = Some(current);
        while let Some(id) = cursor {
            if let Some(parent) = playlist.nodes.get(&id).and_then(|node| node.parent) {
                playlist.preferred.insert(parent, id);
            }
            cursor = playlist.nodes.get(&id).and_then(|node| node.parent);
        }
        playlist.set_current(current, false);
        Some(playlist)
    }

    fn align(&mut self, entry: &PlaylistEntry) {
        let Some(root) = self.root else {
            return;
        };
        let target = self
            .nodes
            .values()
            .find(|node| same_video(&node.entry.request.source, &entry.request.source))
            .map(|node| node.id)
            .unwrap_or(root);
        if let Some(node) = self.nodes.get_mut(&target) {
            merge_source(&mut node.entry.request.source, &entry.request.source);
            if node.entry.request.title.is_empty() && !entry.request.title.is_empty() {
                node.entry.request.title = entry.request.title.clone();
            }
        }
        self.branch_target = None;
        self.set_current(target, false);
    }

    pub(super) fn save(&self) {
        let Some(storage) = &self.storage else {
            return;
        };
        let (Some(root), Some(current)) = (self.root, self.current) else {
            return;
        };
        let mut nodes = self
            .nodes
            .values()
            .map(|node| StoredNode {
                id: node.id,
                parent: node.parent,
                children: node.children.clone(),
                title: node.entry.request.title.clone(),
                source: node.entry.request.source.clone(),
                author: node.entry.author.to_string(),
                duration: node.entry.duration.to_string(),
            })
            .collect::<Vec<_>>();
        nodes.sort_by_key(|node| node.id);
        let mut expanded = self.expanded.iter().copied().collect::<Vec<_>>();
        expanded.sort_unstable();
        let stored = StoredPlaylist {
            version: PLAYLIST_VERSION,
            root,
            current,
            next_id: self.next_id,
            nodes,
            expanded: Some(expanded),
        };
        if let Err(error) = store::save_private(&storage.dir, &storage.name, &stored) {
            eprintln!("failed to save playlist: {error}");
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.current.is_none()
    }

    pub(super) fn len(&self) -> usize {
        self.visible.len()
    }

    pub(super) fn current_index(&self) -> usize {
        self.current
            .and_then(|id| self.visible.iter().position(|candidate| *candidate == id))
            .unwrap_or(0)
    }

    pub(super) fn current(&self) -> Option<&PlaylistEntry> {
        self.current
            .and_then(|id| self.nodes.get(&id))
            .map(|node| &node.entry)
    }

    pub(super) fn entry(&self, index: usize) -> Option<&PlaylistEntry> {
        self.node(index).map(|node| &node.entry)
    }

    fn node(&self, index: usize) -> Option<&PlaylistNode> {
        let id = self.visible.get(index)?;
        self.nodes.get(id)
    }

    pub(super) fn node_id(&self, index: usize) -> Option<NodeId> {
        self.visible.get(index).copied()
    }

    pub(super) fn graph_row(&self, index: usize) -> Option<&GraphRow> {
        self.graph.get(index)
    }

    pub(super) fn lane_count(&self) -> usize {
        self.lane_count.max(1)
    }

    pub(super) fn parent_index(&self, index: usize) -> Option<usize> {
        let id = self.node_id(index)?;
        let parent = self.nodes.get(&id)?.parent?;
        self.visible.iter().position(|candidate| *candidate == parent)
    }

    pub(super) fn first_child_index(&self, index: usize) -> Option<usize> {
        let id = self.node_id(index)?;
        let child = *self.nodes.get(&id)?.children.first()?;
        self.visible.iter().position(|candidate| *candidate == child)
    }

    pub(super) fn depth(&self, index: usize) -> usize {
        let Some(mut id) = self.node_id(index) else {
            return 0;
        };
        let mut depth = 0;
        while let Some(parent) = self.nodes.get(&id).and_then(|node| node.parent) {
            depth += 1;
            id = parent;
        }
        depth
    }

    pub(super) fn child_count(&self, index: usize) -> usize {
        self.node(index).map(|node| node.children.len()).unwrap_or(0)
    }

    pub(super) fn is_expanded(&self, index: usize) -> bool {
        self.node_id(index)
            .is_some_and(|id| self.expanded.contains(&id))
    }

    pub(super) fn is_current(&self, index: usize) -> bool {
        self.node_id(index) == self.current
    }

    pub(super) fn is_on_active_path(&self, index: usize) -> bool {
        let Some(id) = self.node_id(index) else {
            return false;
        };
        let Some(current) = self.current else {
            return false;
        };
        id == current || self.is_ancestor(id, current)
    }

    pub(super) fn is_removable(&self, index: usize) -> bool {
        let Some(id) = self.node_id(index) else {
            return false;
        };
        self.current != Some(id) && !self.current.is_some_and(|current| self.is_ancestor(id, current))
    }

    pub(super) fn is_branch_target(&self, index: usize) -> bool {
        self.node_id(index).is_some() && self.node_id(index) == self.branch_target
    }

    pub(super) fn branch_target_index(&self) -> Option<usize> {
        self.branch_target
            .and_then(|id| self.visible.iter().position(|candidate| *candidate == id))
    }

    pub(super) fn previous(&mut self) -> Option<PlaybackRequest> {
        let current = self.current?;
        let parent = self.nodes.get(&current)?.parent?;
        self.set_current(parent, false);
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn next(&mut self) -> Option<PlaybackRequest> {
        let current = self.current?;
        let child = self.active_child(current)?;
        self.set_current(child, false);
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn future_len(&self) -> usize {
        self.current
            .map(|id| self.descendants(id).len())
            .unwrap_or(0)
    }

    pub(super) fn upcoming_position(&self, source: &PlaybackSource) -> Option<usize> {
        let current = self.current?;
        self.descendants(current)
            .into_iter()
            .find(|id| same_video(&self.nodes[id].entry.request.source, source))
            .and_then(|id| self.visible.iter().position(|candidate| *candidate == id))
    }

    fn contains_upcoming(&self, source: &PlaybackSource) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        same_video(&self.nodes[&current].entry.request.source, source)
            || self
                .descendants(current)
                .into_iter()
                .any(|id| same_video(&self.nodes[&id].entry.request.source, source))
    }

    pub(super) fn play_now(&mut self, entry: PlaylistEntry) -> Option<PlaybackRequest> {
        if self.nodes.is_empty() {
            self.add_root(entry);
            return self.current().map(|entry| entry.request.clone());
        }
        if let Some(current) = self.current
            && same_video(&self.nodes[&current].entry.request.source, &entry.request.source)
        {
            let node = self.nodes.get_mut(&current)?;
            let changed = merge_source(&mut node.entry.request.source, &entry.request.source);
            if node.entry.request.title.is_empty() && !entry.request.title.is_empty() {
                node.entry.request.title = entry.request.title;
                return Some(node.entry.request.clone());
            }
            return changed.then(|| node.entry.request.clone());
        }
        if let Some(current) = self.current
            && let Some(id) = self
                .descendants(current)
                .into_iter()
                .find(|id| same_video(&self.nodes[id].entry.request.source, &entry.request.source))
        {
            if let Some(node) = self.nodes.get_mut(&id) {
                merge_source(&mut node.entry.request.source, &entry.request.source);
                if node.entry.request.title.is_empty() && !entry.request.title.is_empty() {
                    node.entry.request.title = entry.request.title.clone();
                }
            }
            self.branch_target = None;
            self.set_current(id, true);
            return self.current().map(|entry| entry.request.clone());
        }

        let current = self.current?;
        let parent = self
            .branch_target
            .take()
            .filter(|id| self.nodes.contains_key(id))
            .unwrap_or(current);
        self.add_child(parent, entry, true);
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn append(&mut self, entry: PlaylistEntry) -> bool {
        let Some(current) = self.current else {
            return false;
        };
        if self.contains_upcoming(&entry.request.source) {
            return false;
        }
        let tip = self.tip(current);
        self.add_child(tip, entry, false).is_some()
    }

    pub(super) fn jump_to(&mut self, index: usize) -> Option<PlaybackRequest> {
        let id = self.node_id(index)?;
        if self.current == Some(id) {
            return None;
        }
        self.set_current(id, true);
        self.current().map(|entry| entry.request.clone())
    }

    pub(super) fn remove_branch(&mut self, index: usize) -> Option<PlaylistEntry> {
        let id = self.node_id(index)?;
        if !self.is_removable(index) {
            return None;
        }
        let entry = self.nodes.get(&id)?.entry.clone();
        self.remove_subtree(id);
        self.rebuild_visible();
        Some(entry)
    }

    pub(super) fn clear_future(&mut self) {
        let Some(current) = self.current else {
            return;
        };
        let children = self.nodes[&current].children.clone();
        for child in children {
            self.remove_subtree(child);
        }
        self.preferred.remove(&current);
        self.rebuild_visible();
    }

    pub(super) fn remember_source(&mut self, source: PlaybackSource) {
        if let Some(node) = self.current_node_mut() {
            node.entry.request.source = source;
        }
    }

    pub(super) fn remember_cid(&mut self, cid: u64) {
        if let Some(PlaybackSource::Video {
            cid: current_cid, ..
        }) = self.current_node_mut().map(|node| &mut node.entry.request.source)
        {
            *current_cid = Some(cid);
        }
    }

    pub(super) fn remember_resolved(
        &mut self,
        source: PlaybackSource,
        title: &str,
        author: &str,
        duration: &str,
    ) {
        let Some(node) = self.current_node_mut() else {
            return;
        };
        node.entry.request.source = source;
        if !title.is_empty() {
            node.entry.request.title = title.to_owned();
        }
        if !author.is_empty() {
            node.entry.author = author.into();
        }
        if !duration.is_empty() {
            node.entry.duration = duration.into();
        }
    }

    pub(super) fn toggle_expanded(&mut self, index: usize) -> bool {
        let Some(id) = self.node_id(index) else {
            return false;
        };
        if self.nodes[&id].children.is_empty() {
            return false;
        }
        if self.expanded.contains(&id) {
            if self.current.is_some_and(|current| self.is_ancestor(id, current)) {
                return false;
            }
            self.expanded.remove(&id);
        } else {
            self.expanded.insert(id);
        }
        self.rebuild_visible();
        true
    }

    pub(super) fn set_branch_target(&mut self, index: usize) -> bool {
        let Some(id) = self.node_id(index) else {
            return false;
        };
        self.branch_target = Some(id);
        true
    }

    pub(super) fn clear_branch_target(&mut self) {
        self.branch_target = None;
    }

    fn current_node_mut(&mut self) -> Option<&mut PlaylistNode> {
        let current = self.current?;
        self.nodes.get_mut(&current)
    }

    fn add_child(&mut self, parent: NodeId, entry: PlaylistEntry, current: bool) -> Option<NodeId> {
        if !self.nodes.contains_key(&parent) {
            return None;
        }
        self.prune_for_capacity(parent);
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.nodes.get_mut(&parent)?.children.push(id);
        self.nodes.insert(
            id,
            PlaylistNode {
                id,
                entry,
                parent: Some(parent),
                children: Vec::new(),
            },
        );
        self.preferred.insert(parent, id);
        self.expanded.insert(parent);
        if current {
            self.set_current(id, true);
        } else {
            self.rebuild_visible();
        }
        Some(id)
    }

    fn prune_for_capacity(&mut self, parent: NodeId) {
        while self.nodes.len() >= MAX_NODES {
            let mut protected = self.ancestors(parent);
            protected.insert(parent);
            if let Some(current) = self.current {
                protected.insert(current);
                protected.extend(self.ancestors(current));
            }
            if let Some(target) = self.branch_target {
                protected.insert(target);
            }
            let root = self.root;
            let candidate = self
                .nodes
                .values()
                .filter(|node| {
                    Some(node.id) != root
                        && node.children.is_empty()
                        && !protected.contains(&node.id)
                })
                .min_by_key(|node| node.id)
                .map(|node| node.id);
            match candidate {
                Some(id) => self.remove_subtree(id),
                None if self.trim_root(parent) => {}
                None => break,
            }
        }
    }

    fn trim_root(&mut self, parent: NodeId) -> bool {
        let Some(root) = self.root else {
            return false;
        };
        if root == parent || self.current == Some(root) || self.branch_target == Some(root) {
            return false;
        }
        let Some(node) = self.nodes.get(&root) else {
            return false;
        };
        if node.children.len() != 1 || node.parent.is_some() {
            return false;
        }
        let child = node.children[0];
        if !self.nodes.contains_key(&child) {
            return false;
        }
        self.nodes.remove(&root);
        self.expanded.remove(&root);
        self.preferred.remove(&root);
        if let Some(node) = self.nodes.get_mut(&child) {
            node.parent = None;
        }
        self.root = Some(child);
        self.expanded.insert(child);
        true
    }

    fn remove_subtree(&mut self, id: NodeId) {
        let ids = self.subtree_ids(id);
        if let Some(parent) = self.nodes.get(&id).and_then(|node| node.parent) {
            if let Some(parent) = self.nodes.get_mut(&parent) {
                parent.children.retain(|child| *child != id);
            }
            if self.preferred.get(&parent) == Some(&id) {
                self.preferred.remove(&parent);
            }
        }
        for id in ids {
            self.nodes.remove(&id);
            self.expanded.remove(&id);
            self.preferred.remove(&id);
            if self.branch_target == Some(id) {
                self.branch_target = None;
            }
        }
    }

    fn subtree_ids(&self, id: NodeId) -> Vec<NodeId> {
        let mut ids = Vec::new();
        let mut stack = vec![id];
        while let Some(id) = stack.pop() {
            ids.push(id);
            if let Some(node) = self.nodes.get(&id) {
                stack.extend(node.children.iter().copied());
            }
        }
        ids
    }

    fn descendants(&self, id: NodeId) -> Vec<NodeId> {
        self.subtree_ids(id)
            .into_iter()
            .filter(|candidate| *candidate != id)
            .collect()
    }

    fn ancestors(&self, id: NodeId) -> HashSet<NodeId> {
        let mut ancestors = HashSet::new();
        let mut cursor = self.nodes.get(&id).and_then(|node| node.parent);
        while let Some(id) = cursor {
            ancestors.insert(id);
            cursor = self.nodes.get(&id).and_then(|node| node.parent);
        }
        ancestors
    }

    fn is_ancestor(&self, ancestor: NodeId, id: NodeId) -> bool {
        let mut cursor = self.nodes.get(&id).and_then(|node| node.parent);
        while let Some(id) = cursor {
            if id == ancestor {
                return true;
            }
            cursor = self.nodes.get(&id).and_then(|node| node.parent);
        }
        false
    }

    fn active_child(&self, id: NodeId) -> Option<NodeId> {
        self.preferred
            .get(&id)
            .copied()
            .filter(|child| self.nodes.get(child).is_some_and(|node| node.parent == Some(id)))
            .or_else(|| self.nodes.get(&id)?.children.first().copied())
    }

    fn tip(&self, id: NodeId) -> NodeId {
        let mut cursor = id;
        while let Some(child) = self.active_child(cursor) {
            cursor = child;
        }
        cursor
    }

    fn set_current(&mut self, id: NodeId, prefer: bool) {
        self.current = Some(id);
        if prefer
            && let Some(parent) = self.nodes.get(&id).and_then(|node| node.parent)
        {
            self.preferred.insert(parent, id);
        }
        self.expand_ancestors(id);
        self.rebuild_visible();
    }

    fn expand_ancestors(&mut self, id: NodeId) {
        let mut cursor = Some(id);
        while let Some(id) = cursor {
            self.expanded.insert(id);
            cursor = self.nodes.get(&id).and_then(|node| node.parent);
        }
    }

    fn rebuild_visible(&mut self) {
        self.visible.clear();
        if let Some(root) = self.root {
            self.push_visible(root);
        }
        self.rebuild_graph();
    }

    fn rebuild_graph(&mut self) {
        self.graph.clear();
        self.lane_count = 1;
        let Some(root) = self.root else {
            return;
        };
        let mut active = BTreeSet::from([0]);
        let max_lane = self.walk_graph(root, 0, &mut active);
        self.lane_count = max_lane + 1;
    }

    fn walk_graph(&mut self, id: NodeId, lane: usize, active: &mut BTreeSet<usize>) -> usize {
        let children = if self.expanded.contains(&id) {
            self.nodes
                .get(&id)
                .map(|node| node.children.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let through = active.iter().copied().collect::<Vec<_>>();
        let mut branches = Vec::new();
        let mut max_lane = lane;
        for _ in children.iter().skip(1) {
            let mut branch_lane = lane + 1;
            while active.contains(&branch_lane) {
                branch_lane += 1;
            }
            active.insert(branch_lane);
            max_lane = max_lane.max(branch_lane);
            branches.push(branch_lane);
        }
        let has_parent = self.nodes.get(&id).is_some_and(|node| node.parent.is_some());
        self.graph.push(GraphRow {
            lane,
            through,
            branches: branches.clone(),
            continues: !children.is_empty(),
            has_parent,
        });

        if let Some((first, rest)) = children.split_first() {
            max_lane = max_lane.max(self.walk_graph(*first, lane, active));
            for (child, branch_lane) in rest.iter().zip(branches) {
                max_lane = max_lane.max(self.walk_graph(*child, branch_lane, active));
            }
        }
        active.remove(&lane);
        max_lane
    }

    fn push_visible(&mut self, id: NodeId) {
        self.visible.push(id);
        if !self.expanded.contains(&id) {
            return;
        }
        let children = self
            .nodes
            .get(&id)
            .map(|node| node.children.clone())
            .unwrap_or_default();
        for child in children {
            self.push_visible(child);
        }
    }
}

fn storage_name(source: &PlaybackSource) -> String {
    let raw = match source {
        PlaybackSource::Video {
            bvid,
            episode: Some(episode),
            ..
        } => format!("pgc-{}-{}-{bvid}", episode.season_id, episode.ep_id),
        PlaybackSource::Video { bvid, .. } => format!("video-{bvid}"),
        PlaybackSource::Live { room_id } => format!("live-{room_id}"),
    };
    let safe = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("{safe}.json")
}

fn same_video(left: &PlaybackSource, right: &PlaybackSource) -> bool {
    match (left, right) {
        (
            PlaybackSource::Video { bvid: left, .. },
            PlaybackSource::Video { bvid: right, .. },
        ) => left == right,
        (
            PlaybackSource::Live { room_id: left },
            PlaybackSource::Live { room_id: right },
        ) => left == right,
        _ => false,
    }
}

fn merge_source(current: &mut PlaybackSource, incoming: &PlaybackSource) -> bool {
    match (current, incoming) {
        (
            PlaybackSource::Video {
                bvid: current_bvid,
                cid: current_cid,
                episode: current_episode,
            },
            PlaybackSource::Video {
                bvid,
                cid,
                episode,
            },
        ) if current_bvid == bvid => {
            let mut changed = false;
            if let Some(cid) = cid
                && current_cid.as_ref() != Some(cid)
            {
                *current_cid = Some(*cid);
                changed = true;
            }
            if let Some(episode) = episode
                && current_episode.as_ref() != Some(episode)
            {
                *current_episode = Some(*episode);
                changed = true;
            }
            changed
        }
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct GraphPalette {
    line: Hsla,
    path_line: Hsla,
    dot: Hsla,
    path_dot: Hsla,
    current: Hsla,
    selected: Hsla,
    branch: Hsla,
}

#[derive(Clone, Copy)]
struct GraphNodeState {
    on_path: bool,
    current: bool,
    selected: bool,
    branch_target: bool,
}

fn paint_playlist_graph(
    bounds: Bounds<Pixels>,
    row: &GraphRow,
    lane_width: Pixels,
    palette: GraphPalette,
    state: GraphNodeState,
    window: &mut Window,
) {
    let GraphNodeState {
        on_path,
        current,
        selected,
        branch_target,
    } = state;
    let top = bounds.origin.y;
    let bottom = top + bounds.size.height;
    let center = top + bounds.size.height / 2.;
    let lane_x = |lane: usize| bounds.origin.x + lane_width * (lane as f32 + 0.5);
    let line_color = if on_path || current {
        palette.path_line
    } else {
        palette.line
    };
    let vertical = |x: Pixels, start: Pixels, end: Pixels, color: Hsla, window: &mut Window| {
        if end <= start {
            return;
        }
        window.paint_quad(fill(
            Bounds::new(
                point(x - LINE_WIDTH / 2., start),
                size(LINE_WIDTH, end - start),
            ),
            color,
        ));
    };

    for lane in &row.through {
        let x = lane_x(*lane);
        if *lane == row.lane {
            if row.has_parent {
                vertical(x, top, center, line_color, window);
            }
        } else {
            vertical(x, top, bottom, palette.line, window);
        }
    }

    let node_x = lane_x(row.lane);
    if row.continues {
        vertical(node_x, center, bottom, line_color, window);
    }

    for lane in &row.branches {
        let x = lane_x(*lane);
        let (left, right) = if x < node_x { (x, node_x) } else { (node_x, x) };
        window.paint_quad(fill(
            Bounds::new(
                point(left, center - LINE_WIDTH / 2.),
                size(right - left, LINE_WIDTH),
            ),
            palette.line,
        ));
        vertical(x, center, bottom, palette.line, window);
    }

    let (radius, color) = if current {
        (lane_width * 0.24, palette.current)
    } else if on_path {
        (lane_width * 0.2, palette.path_dot)
    } else {
        (lane_width * 0.16, palette.dot)
    };
    if branch_target {
        let halo = lane_width * 0.42;
        window.paint_quad(
            fill(
                Bounds::new(
                    point(node_x - halo, center - halo),
                    size(halo * 2., halo * 2.),
                ),
                palette.branch,
            )
            .corner_radii(halo),
        );
    }
    if selected {
        let halo = lane_width * 0.34;
        window.paint_quad(
            fill(
                Bounds::new(
                    point(node_x - halo, center - halo),
                    size(halo * 2., halo * 2.),
                ),
                palette.selected,
            )
            .corner_radii(halo),
        );
    }
    window.paint_quad(
        fill(
            Bounds::new(
                point(node_x - radius, center - radius),
                size(radius * 2., radius * 2.),
            ),
            color,
        )
        .corner_radii(radius),
    );
}

pub(super) struct PlaylistView {
    playlist: Playlist,
    selection: Option<usize>,
    focus: FocusNav,
    list: ListState,
    store_dir: Option<PathBuf>,
}

impl PlaylistView {
    pub(super) fn new(cx: &mut Context<InfoPanel>) -> Self {
        Self {
            playlist: Playlist::default(),
            selection: None,
            focus: FocusNav::new(cx),
            list: ListState::new(1, ListAlignment::Top, PLAYLIST_OVERDRAW),
            store_dir: None,
        }
    }

    pub(super) fn sync(&mut self) {
        self.list.reset(self.playlist.len().max(1));
        self.selection = clamp_selection(self.selection, self.playlist.len());
    }

    fn focused(&self, window: &Window) -> bool {
        self.focus.focused(window)
    }
}

impl InfoPanel {
    pub(crate) fn future_len(&self) -> usize {
        self.playlist_view.playlist.future_len()
    }


    pub(crate) fn playlist_focused(&self, window: &Window) -> bool {
        self.tab == InfoTab::Playlist && self.playlist_view.focused(window)
    }

    pub(super) fn observe_playlist(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.playlist_view.focus.observe(window, cx);
        self.playlist_view.focus.apply_pending(window, cx);
    }

    pub(super) fn take_playlist_view(&mut self, cx: &mut Context<Self>) -> PlaylistView {
        std::mem::replace(&mut self.playlist_view, PlaylistView::new(cx))
    }

    pub(super) fn restore_playlist_view(&mut self, view: PlaylistView) {
        self.playlist_view = view;
        self.playlist_view.sync();
    }

    pub(crate) fn enable_playlist_persistence(&mut self) {
        self.playlist_view.store_dir = store::data_dir().map(|dir| dir.join("playlists"));
    }

    pub(crate) fn start_playlist(&mut self, request: PlaybackRequest, cx: &mut Context<Self>) {
        self.playlist_view.playlist = Playlist::restore_or_new(
            PlaylistEntry::new(request, "", ""),
            self.playlist_view.store_dir.as_deref(),
        );
        self.playlist_view.selection = Some(self.playlist_view.playlist.current_index());
        self.playlist_view.sync();
        self.save_playlist();
        cx.notify();
    }

    fn save_playlist(&self) {
        self.playlist_view.playlist.save();
    }

    pub(crate) fn play_now(
        &mut self,
        request: PlaybackRequest,
        cx: &mut Context<Self>,
    ) -> Option<PlaybackRequest> {
        let request = self
            .playlist_view
            .playlist
            .play_now(PlaylistEntry::new(request, "", ""))?;
        self.cursor_moved(cx);
        self.save_playlist();
        Some(request)
    }

    pub(crate) fn previous_video(&mut self, cx: &mut Context<Self>) -> Option<PlaybackRequest> {
        let request = self.playlist_view.playlist.previous()?;
        self.cursor_moved(cx);
        Some(request)
    }

    pub(crate) fn next_video(&mut self, cx: &mut Context<Self>) -> Option<PlaybackRequest> {
        let request = self.playlist_view.playlist.next()?;
        self.cursor_moved(cx);
        Some(request)
    }

    fn cursor_moved(&mut self, cx: &mut Context<Self>) {
        self.playlist_view.sync();
        self.save_playlist();
        if self.tab == InfoTab::Playlist {
            let current = self.playlist_view.playlist.current_index();
            self.playlist_view.selection = Some(current);
            reveal_list_item(&self.playlist_view.list, current, LIST_PADDING);
        }
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
    }

    pub(crate) fn playlist_position(&self, source: &PlaybackSource) -> Option<usize> {
        self.playlist_view.playlist.upcoming_position(source)
    }

    pub(crate) fn add_selected_related_to_playlist(&mut self, cx: &mut Context<Self>) -> bool {
        match self.info_selection {
            Some(InfoSelection::Related(index)) => {
                let Some(video) = self.related.get(index) else {
                    return false;
                };
                self.append_entry(PlaylistEntry::from_recommend(video), cx)
            }
            Some(InfoSelection::Season {
                episode: Some(index),
            }) => {
                let Some(details) = self.details.as_deref() else {
                    return false;
                };
                let Some(episode) = details
                    .ugc_season
                    .as_ref()
                    .and_then(|season| season.episodes().get(index).copied())
                else {
                    return false;
                };
                if episode.bvid.is_empty() {
                    return false;
                }
                let request = PlaybackRequest::video(
                    episode.display_title().to_owned(),
                    episode.bvid.clone(),
                    (episode.cid != 0).then_some(episode.cid),
                );
                let duration = format_duration(episode.duration());
                let author = details.owner.to_string();
                self.append_entry(PlaylistEntry::new(request, author, duration), cx)
            }
            _ => false,
        }
    }

    pub(crate) fn add_to_playlist(
        &mut self,
        request: PlaybackRequest,
        author: String,
        duration: String,
        cx: &mut Context<Self>,
    ) -> bool {
        self.append_entry(PlaylistEntry::new(request, author, duration), cx)
    }

    fn append_entry(&mut self, entry: PlaylistEntry, cx: &mut Context<Self>) -> bool {
        if !self.playlist_view.playlist.append(entry) {
            return false;
        }
        self.playlist_view.sync();
        self.save_playlist();
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
        true
    }

    pub(crate) fn remember_source(&mut self, source: PlaybackSource) {
        self.playlist_view.playlist.remember_source(source);
        self.save_playlist();
    }

    pub(crate) fn remember_cid(&mut self, cid: u64) {
        self.playlist_view.playlist.remember_cid(cid);
        self.save_playlist();
    }

    pub(crate) fn remember_resolved(
        &mut self,
        source: PlaybackSource,
        title: &str,
        author: &str,
        duration: &str,
        cx: &mut Context<Self>,
    ) {
        self.playlist_view
            .playlist
            .remember_resolved(source, title, author, duration);
        self.save_playlist();
        cx.notify();
    }

    pub(crate) fn focus_playlist(&mut self, cx: &mut Context<Self>) {
        if self.tab != InfoTab::Playlist || self.playlist_view.playlist.is_empty() {
            return;
        }
        let current = self.playlist_view.playlist.current_index();
        self.playlist_view.selection = Some(current);
        reveal_list_item(&self.playlist_view.list, current, LIST_PADDING);
        self.playlist_view.focus.request_focus();
        cx.notify();
    }

    pub(super) fn show_playlist(&mut self) {
        let current = self.playlist_view.playlist.current_index();
        self.playlist_view.selection = Some(current);
        reveal_list_item(&self.playlist_view.list, current, LIST_PADDING);
    }

    pub(crate) fn step_playlist_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = stepped_selection(
            self.playlist_view.selection,
            delta,
            self.playlist_view.playlist.len(),
        );
        if next == self.playlist_view.selection {
            return;
        }
        self.playlist_view.selection = next;
        if let Some(index) = next {
            reveal_list_item(&self.playlist_view.list, index, LIST_PADDING);
        }
        cx.notify();
    }

    pub(crate) fn step_playlist_parent(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.playlist_view.selection else {
            return;
        };
        if self.playlist_view.playlist.child_count(index) > 0
            && self.playlist_view.playlist.is_expanded(index)
        {
            self.toggle_playlist_expanded(index, cx);
            return;
        }
        if let Some(parent) = self.playlist_view.playlist.parent_index(index) {
            self.select_playlist_row(parent, cx);
        }
    }

    pub(crate) fn step_playlist_child(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.playlist_view.selection else {
            return;
        };
        if self.playlist_view.playlist.child_count(index) > 0
            && !self.playlist_view.playlist.is_expanded(index)
        {
            self.toggle_playlist_expanded(index, cx);
            return;
        }
        if let Some(child) = self.playlist_view.playlist.first_child_index(index) {
            self.select_playlist_row(child, cx);
        }
    }

    fn select_playlist_row(&mut self, index: usize, cx: &mut Context<Self>) {
        self.playlist_view.selection = Some(index);
        reveal_list_item(&self.playlist_view.list, index, LIST_PADDING);
        cx.notify();
    }

    pub(crate) fn play_selected_playlist(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.playlist_view.selection else {
            return;
        };
        let request = self.playlist_view.playlist.jump_to(index).or_else(|| {
            self.playlist_view
                .playlist
                .entry(index)
                .map(|entry| entry.request.clone())
        });
        if let Some(request) = request {
            self.cursor_moved(cx);
            cx.emit(InfoEvent::PlayPlaylistEntry(request));
        }
    }

    pub(crate) fn remove_selected_playlist(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self.playlist_view.selection else {
            return;
        };
        if self.playlist_view.playlist.remove_branch(index).is_none() {
            return;
        }
        self.playlist_view.sync();
        self.playlist_view.selection = Some(self.playlist_view.playlist.current_index());
        self.save_playlist();
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
    }

    fn clear_future(&mut self, cx: &mut Context<Self>) {
        self.playlist_view.playlist.clear_future();
        self.playlist_view.sync();
        self.save_playlist();
        cx.emit(InfoEvent::PlaylistChanged);
        cx.notify();
    }

    pub(crate) fn start_playlist_branch(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(index) = self.playlist_view.selection else {
            return false;
        };
        if !self.playlist_view.playlist.set_branch_target(index) {
            return false;
        }
        cx.notify();
        true
    }

    pub(crate) fn cancel_playlist_branch(&mut self, cx: &mut Context<Self>) {
        self.playlist_view.playlist.clear_branch_target();
        cx.notify();
    }

    pub(crate) fn toggle_playlist_expanded(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.playlist_view.playlist.toggle_expanded(index) {
            return;
        }
        self.playlist_view.sync();
        self.playlist_view.selection = Some(index);
        self.save_playlist();
        cx.notify();
    }

    pub(super) fn render_playlist_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        if self.playlist_view.playlist.is_empty() {
            return v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(IconName::ListVideo).size(px(28.)).text_color(muted))
                .child(div().text_sm().text_color(muted).child("播放列表为空"))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("在视频卡上按 N 加入"),
                )
                .into_any_element();
        }

        let future = self.future_len();
        let active = self.playlist_view.focus.focused(window);
        let branch_target = self.playlist_view.playlist.branch_target_index();
        let toolbar = (future > 0).then(|| {
            h_flex()
                .flex_shrink_0()
                .justify_end()
                .px_4()
                .py_2()
                .child(
                    Button::new("playlist-clear")
                        .ghost()
                        .small()
                        .label("清空后续")
                        .on_click(cx.listener(|this, _, _, cx| this.clear_future(cx))),
                )
        });
        let branch_banner = branch_target.map(|index| {
            let title = self
                .playlist_view
                .playlist
                .entry(index)
                .map(|entry| entry.request.title.clone())
                .unwrap_or_default();
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_2()
                .px_4()
                .py_2()
                .bg(theme.accent)
                .text_xs()
                .child(
                    Icon::new(IconName::GitBranch)
                        .size(px(13.))
                        .text_color(theme.primary),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(format!("下一个视频将加入「{title}」的分支")),
                )
                .child(
                    Button::new("playlist-cancel-branch")
                        .ghost()
                        .xsmall()
                        .label("取消")
                        .on_click(cx.listener(|this, _, _, cx| this.cancel_playlist_branch(cx))),
                )
        });
        let detail = self.render_playlist_detail(cx);
        v_flex()
            .flex_1()
            .min_h_0()
            .children(toolbar)
            .children(branch_banner)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .track_focus(self.playlist_view.focus.handle())
                    .when(active, |this| this.key_context(PLAYLIST))
                    .child(
                        list(
                            self.playlist_view.list.clone(),
                            cx.processor(Self::render_playlist_row),
                        )
                        .p_4()
                        .pb_4()
                        .size_full(),
                    )
                    .child(Scrollbar::vertical(&self.playlist_view.list)),
            )
            .children(detail)
            .into_any_element()
    }

    fn render_playlist_detail(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let index = self
            .playlist_view
            .selection
            .or_else(|| Some(self.playlist_view.playlist.current_index()))?;
        let entry = self.playlist_view.playlist.entry(index)?;
        let theme = cx.theme();
        let title = entry.request.title.clone();
        let author = entry.author.clone();
        let duration = entry.duration.clone();
        let depth = self.playlist_view.playlist.depth(index);
        let children = self.playlist_view.playlist.child_count(index);
        let current = self.playlist_view.playlist.is_current(index);
        let removable = self.playlist_view.playlist.is_removable(index);
        let branch_target = self.playlist_view.playlist.is_branch_target(index);
        let meta = match (author.is_empty(), duration.is_empty()) {
            (false, false) => format!("{author} · {duration}"),
            (false, true) => author.to_string(),
            (true, false) => duration.to_string(),
            (true, true) => String::new(),
        };
        let position = if depth == 0 {
            "起始视频".to_owned()
        } else {
            format!("第 {} 层", depth + 1)
        };
        let continuation = if children == 0 {
            "分支末尾".to_owned()
        } else {
            format!("{children} 个后续")
        };

        Some(
            v_flex()
                .flex_shrink_0()
                .w_full()
                .gap_2()
                .border_t_1()
                .border_color(theme.border)
                .px_4()
                .py_3()
                .child(
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(
                            Icon::new(if current {
                                IconName::Play
                            } else {
                                IconName::GitBranch
                            })
                            .size(px(14.))
                            .mt_1()
                            .text_color(if current {
                                theme.primary
                            } else {
                                theme.muted_foreground
                            }),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(video_title(("playlist-detail", index), title, 2, true))
                                .when(!meta.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(meta),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{position} · {continuation}")),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new(("playlist-detail-play", index))
                                .small()
                                .primary()
                                .label("播放")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.playlist_view.selection = Some(index);
                                    this.play_selected_playlist(cx);
                                })),
                        )
                        .child(
                            Button::new(("playlist-detail-branch", index))
                                .small()
                                .ghost()
                                .label(if branch_target {
                                    "取消分支"
                                } else {
                                    "从此处开分支"
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.playlist_view.selection = Some(index);
                                    if branch_target {
                                        this.cancel_playlist_branch(cx);
                                    } else {
                                        this.start_playlist_branch(cx);
                                    }
                                })),
                        )
                        .when(removable, |this| {
                            this.child(
                                Button::new(("playlist-detail-remove", index))
                                    .small()
                                    .danger()
                                    .label("删除分支")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.playlist_view.selection = Some(index);
                                        this.remove_selected_playlist(cx);
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_playlist_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let accent = theme.accent;
        let muted = theme.muted_foreground;
        let primary = theme.primary;
        let radius = theme.radius;
        let Some(entry) = self.playlist_view.playlist.entry(index) else {
            return div().into_any_element();
        };
        let children = self.playlist_view.playlist.child_count(index);
        let expanded = self.playlist_view.playlist.is_expanded(index);
        let current = self.playlist_view.playlist.is_current(index);
        let on_path = self.playlist_view.playlist.is_on_active_path(index);
        let branch_target = self.playlist_view.playlist.is_branch_target(index);
        let selected = self.playlist_view.selection == Some(index);
        let active = self.playlist_view.focus.focused(window);
        let lane_width = LANE_WIDTH.to_pixels(window.rem_size());
        let row_height = ROW_HEIGHT.to_pixels(window.rem_size());
        let gutter = lane_width * self.playlist_view.playlist.lane_count() as f32;
        let graph = self.playlist_view.playlist.graph_row(index).cloned();
        let palette = GraphPalette {
            line: muted.opacity(0.35),
            path_line: primary.opacity(0.55),
            dot: muted,
            path_dot: primary.opacity(0.8),
            current: primary,
            selected: primary.opacity(0.25),
            branch: theme.warning.opacity(0.4),
        };
        let title = entry.request.title.clone();
        let title_color = if current {
            theme.foreground
        } else if on_path {
            muted
        } else {
            theme.foreground.opacity(0.82)
        };

        h_flex()
            .id(("playlist-row", index))
            .relative()
            .w_full()
            .h(row_height)
            .items_center()
            .gap_1()
            .pl_1()
            .pr_2()
            .rounded(radius)
            .cursor_pointer()
            .hover(move |this| this.bg(accent))
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.playlist_view.selection = Some(index);
                this.playlist_view.focus.request_focus();
                reveal_list_item(&this.playlist_view.list, index, LIST_PADDING);
                if event.click_count() >= 2
                    && let Some(request) = this.playlist_view.playlist.jump_to(index)
                {
                    this.cursor_moved(cx);
                    cx.emit(InfoEvent::PlayPlaylistEntry(request));
                } else {
                    cx.notify();
                }
            }))
            .child(match graph {
                Some(row) => canvas(
                    |bounds, _, _| bounds,
                    move |_, bounds: Bounds<Pixels>, window, _| {
                        paint_playlist_graph(
                            bounds,
                            &row,
                            lane_width,
                            palette,
                            GraphNodeState {
                                on_path,
                                current,
                                selected,
                                branch_target,
                            },
                            window,
                        );
                    },
                )
                .w(gutter)
                .h(row_height)
                .flex_shrink_0()
                .into_any_element(),
                None => div()
                    .w(gutter)
                    .h(row_height)
                    .flex_shrink_0()
                    .into_any_element(),
            })
            .child(if children > 0 {
                Button::new(("playlist-toggle", index))
                    .ghost()
                    .xsmall()
                    .p_0()
                    .w(px(18.))
                    .h(px(18.))
                    .icon(if expanded {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .accessibility_label(if expanded {
                        "收起分支"
                    } else {
                        "展开分支"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_playlist_expanded(index, cx);
                    }))
                    .into_any_element()
            } else {
                div().w(px(18.)).flex_shrink_0().into_any_element()
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(video_title(("playlist-title", index), title, 1, true).text_color(title_color)),
            )
            .when(selected, |this| {
                let color = if active {
                    primary
                } else {
                    primary.opacity(0.4)
                };
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded(radius)
                        .border_2()
                        .border_color(color),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf, sync::Arc};

    use gpui_kit::{
        AppContext, Bounds, Entity, TestAppContext, WindowBounds, WindowOptions, px, size,
    };
    use rigili_bilibili::EpisodeId;

    use super::{MAX_NODES, Playlist, PlaylistEntry};
    use crate::info::{InfoPanel, InfoSelections, InfoTab, VideoDetails};
    use crate::request::{PlaybackRequest, PlaybackSource};

    fn entry(bvid: &str) -> PlaylistEntry {
        PlaylistEntry::new(
            PlaybackRequest::video(bvid.into(), bvid.into(), Some(1)),
            "up",
            "01:00",
        )
    }

    fn source(bvid: &str) -> PlaybackSource {
        PlaybackSource::Video {
            bvid: bvid.into(),
            cid: Some(1),
            episode: None,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rigili-playlist-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn open_panel(cx: &mut TestAppContext) -> (gpui_kit::AnyWindowHandle, Entity<InfoPanel>) {
        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(500.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|cx| {
                        let mut panel = InfoPanel::new(selections, cx);
                        panel.details = Some(Arc::new(VideoDetails::new(Default::default())));
                        panel.tab = InfoTab::Playlist;
                        panel
                    })
                },
            )
            .expect("open info panel window")
        })
    }

    #[test]
    fn play_now_branches_from_the_current_entry() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        playlist.play_now(entry("BV3"));
        assert_eq!(playlist.len(), 3);
        assert_eq!(playlist.current_index(), 2);

        playlist.previous().expect("previous");
        assert_eq!(playlist.current_index(), 1);
        playlist.play_now(entry("BV4"));
        assert_eq!(playlist.len(), 4);
        assert_eq!(playlist.current_index(), 3);
        assert_eq!(
            playlist.entry(2).map(|entry| &entry.request.source),
            Some(&source("BV3"))
        );
    }

    #[test]
    fn play_now_reuses_a_node_in_the_current_branch() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.append(entry("BV2"));
        playlist.play_now(entry("BV2"));
        assert_eq!(playlist.len(), 2);
        assert_eq!(playlist.current_index(), 1);
    }

    #[test]
    fn playing_from_an_intermediate_node_creates_a_sibling_branch() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        playlist.previous().expect("back to the root");

        playlist.play_now(entry("BV3"));
        let root = playlist.root.expect("root");
        assert_eq!(playlist.nodes[&root].children.len(), 2);
        assert_eq!(playlist.len(), 3);
        assert_eq!(
            playlist.current().map(|entry| entry.request.source.clone()),
            Some(source("BV3"))
        );
    }

    #[test]
    fn a_branch_target_decides_where_the_next_video_lands() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        playlist.play_now(entry("BV3"));
        assert!(playlist.set_branch_target(0));

        playlist.play_now(entry("BV4"));
        assert_eq!(playlist.branch_target, None);
        let root = playlist.root.expect("root");
        assert_eq!(playlist.nodes[&root].children.len(), 2);
        assert_eq!(
            playlist.current().map(|entry| entry.request.source.clone()),
            Some(source("BV4"))
        );
    }

    #[test]
    fn a_branch_tip_stops_instead_of_jumping_to_a_sibling() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        playlist.previous().expect("back to the root");
        playlist.play_now(entry("BV3"));
        assert!(playlist.next().is_none());
    }

    #[test]
    fn reopening_the_current_video_merges_the_page() {
        let mut playlist = Playlist::new(entry("BV1"));
        let request = PlaybackRequest::video("Title".into(), "BV1".into(), Some(7));
        let started = playlist
            .play_now(PlaylistEntry::new(request, "", ""))
            .expect("the page should be loaded");
        assert!(matches!(
            started.source,
            PlaybackSource::Video { cid: Some(7), .. }
        ));
        assert_eq!(playlist.len(), 1);
        assert_eq!(playlist.current_index(), 0);
    }

    #[test]
    fn appending_only_deduplicates_the_current_and_future() {
        let mut playlist = Playlist::new(entry("BV1"));
        assert!(playlist.append(entry("BV2")));
        assert!(!playlist.append(entry("BV2")));
        assert!(!playlist.append(entry("BV1")));

        playlist.next().expect("next");
        assert!(playlist.append(entry("BV1")));
        assert_eq!(playlist.len(), 3);
    }

    #[test]
    fn only_off_path_entries_can_be_removed() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        assert!(playlist.remove_branch(0).is_none());
        assert!(playlist.remove_branch(1).is_none());

        playlist.previous().expect("back to the root");
        assert!(playlist.remove_branch(1).is_some());
        assert_eq!(playlist.len(), 1);
        assert!(playlist.remove_branch(1).is_none());
    }

    #[test]
    fn clearing_future_keeps_past_and_current() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.append(entry("BV2"));
        playlist.append(entry("BV3"));
        playlist.clear_future();
        assert_eq!(playlist.len(), 1);
        assert_eq!(playlist.current_index(), 0);
    }

    #[test]
    fn walking_back_keeps_the_future_intact() {
        let mut playlist = Playlist::new(entry("BV1"));
        playlist.play_now(entry("BV2"));
        playlist.play_now(entry("BV3"));
        assert!(playlist.next().is_none());
        assert_eq!(
            playlist.previous().map(|request| request.source),
            Some(source("BV2"))
        );
        assert_eq!(
            playlist.next().map(|request| request.source),
            Some(source("BV3"))
        );
    }

    #[test]
    fn resolved_metadata_and_pages_update_the_current_entry() {
        let mut playlist = Playlist::new(entry("BV1"));
        let episode = PlaybackSource::Video {
            bvid: "BV1".into(),
            cid: Some(9),
            episode: Some(EpisodeId {
                ep_id: 2,
                season_id: 1,
            }),
        };
        playlist.remember_cid(7);
        playlist.remember_resolved(episode.clone(), "Title", "Author", "03:00");

        let current = playlist.current().expect("current");
        assert_eq!(current.request.source, episode);
        assert_eq!(current.request.title, "Title");
        assert_eq!(current.author, "Author");
        assert_eq!(current.duration, "03:00");
    }

    #[test]
    fn trims_the_oldest_history_at_capacity() {
        let mut playlist = Playlist::new(entry("BV0"));
        for index in 1..MAX_NODES + 20 {
            playlist.play_now(entry(&format!("BV{index}")));
        }
        assert_eq!(playlist.nodes.len(), MAX_NODES);
        assert_eq!(playlist.current_index(), MAX_NODES - 1);
        assert_eq!(
            playlist.current().map(|entry| entry.request.source.clone()),
            Some(source(&format!("BV{}", MAX_NODES + 19)))
        );
        assert_eq!(
            playlist.entry(0).map(|entry| entry.request.source.clone()),
            Some(source("BV20"))
        );
    }

    #[test]
    fn restores_a_saved_tree() {
        let dir = temp_dir("roundtrip");
        let mut playlist = Playlist::restore_or_new(entry("BV1"), Some(&dir));
        playlist.play_now(entry("BV2"));
        playlist.play_now(entry("BV3"));
        playlist.previous().expect("back to BV2");
        playlist.play_now(entry("BV4"));
        playlist.save();

        let mut restored = Playlist::restore_or_new(entry("BV1"), Some(&dir));
        assert_eq!(restored.nodes.len(), 4);
        assert_eq!(restored.len(), 4);
        assert_eq!(
            restored.current().map(|entry| entry.request.source.clone()),
            Some(source("BV1"))
        );
        assert_eq!(
            restored.next().map(|request| request.source),
            Some(source("BV2"))
        );
        assert_eq!(
            restored.next().map(|request| request.source),
            Some(source("BV4"))
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn falls_back_to_a_new_tree_when_the_save_is_unreadable() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join("video-BV1.json"), "{").expect("write corrupt save");

        let playlist = Playlist::restore_or_new(entry("BV1"), Some(&dir));
        assert_eq!(playlist.nodes.len(), 1);
        assert_eq!(
            playlist.current().map(|entry| entry.request.source.clone()),
            Some(source("BV1"))
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn graph_rows_track_branches_and_lanes() {
        let mut playlist = Playlist::new(entry("A"));
        playlist.play_now(entry("B"));
        playlist.play_now(entry("D"));
        playlist.previous().expect("back to B");
        playlist.play_now(entry("E"));
        playlist.previous().expect("back to B");
        playlist.previous().expect("back to A");
        playlist.play_now(entry("C"));

        assert_eq!(playlist.visible.len(), 5);
        assert_eq!(playlist.lane_count(), 3);
        let graph = &playlist.graph;
        assert_eq!(graph[0].through, vec![0]);
        assert_eq!(graph[0].branches, vec![1]);
        assert!(graph[0].continues);
        assert_eq!(graph[1].through, vec![0, 1]);
        assert_eq!(graph[1].branches, vec![2]);
        assert_eq!(graph[2].through, vec![0, 1, 2]);
        assert_eq!(graph[3].lane, 2);
        assert_eq!(graph[3].through, vec![1, 2]);
        assert_eq!(graph[4].lane, 1);
        assert_eq!(graph[4].through, vec![1]);
    }

    #[test]
    fn collapsing_a_branch_compacts_the_graph() {
        let mut playlist = Playlist::new(entry("A"));
        playlist.play_now(entry("B"));
        playlist.play_now(entry("D"));
        playlist.previous().expect("back to B");
        playlist.play_now(entry("E"));
        playlist.previous().expect("back to B");
        playlist.previous().expect("back to A");
        playlist.play_now(entry("C"));

        assert!(playlist.toggle_expanded(1));
        assert_eq!(playlist.visible.len(), 3);
        assert_eq!(playlist.lane_count(), 2);
        assert_eq!(playlist.graph[1].lane, 0);
        assert_eq!(playlist.graph[2].lane, 1);

        assert!(playlist.toggle_expanded(1));
        assert_eq!(playlist.visible.len(), 5);
        assert_eq!(playlist.lane_count(), 3);
    }

    #[test]
    fn tree_navigation_follows_parent_and_first_child() {
        let mut playlist = Playlist::new(entry("A"));
        playlist.play_now(entry("B"));
        playlist.play_now(entry("D"));

        assert_eq!(playlist.parent_index(0), None);
        assert_eq!(playlist.first_child_index(0), Some(1));
        assert_eq!(playlist.parent_index(1), Some(0));
        assert_eq!(playlist.first_child_index(1), Some(2));
        assert_eq!(playlist.parent_index(2), Some(1));
        assert_eq!(playlist.first_child_index(2), None);
    }

    #[gpui_kit::test]
    fn clearing_a_video_keeps_the_playlist(cx: &mut TestAppContext) {
        let (_, panel) = open_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.start_playlist(
                PlaybackRequest::video("A".into(), "BV1".into(), Some(1)),
                cx,
            );
            panel.add_to_playlist(
                PlaybackRequest::video("B".into(), "BV2".into(), Some(1)),
                "up".into(),
                "01:00".into(),
                cx,
            );
        });

        panel.update(cx, |panel, cx| panel.clear(cx));

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.playlist_view.playlist.len(), 2);
            assert_eq!(panel.playlist_view.playlist.current_index(), 0);
        });
    }

    #[gpui_kit::test]
    fn adds_a_card_to_the_playlist(cx: &mut TestAppContext) {
        let (_, panel) = open_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.start_playlist(
                PlaybackRequest::video("A".into(), "BV1".into(), Some(1)),
                cx,
            );
            let request = PlaybackRequest::video("B".into(), "BV2".into(), Some(1));
            assert!(panel.add_to_playlist(request.clone(), "up".into(), "01:00".into(), cx));
            assert!(!panel.add_to_playlist(request, "up".into(), "01:00".into(), cx));
        });

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.playlist_view.playlist.len(), 2);
            assert_eq!(panel.future_len(), 1);
        });
    }

    #[gpui_kit::test]
    fn renders_the_playlist_tab(cx: &mut TestAppContext) {
        let (window, panel) = open_panel(cx);
        panel.update(cx, |panel, cx| {
            panel.start_playlist(
                PlaybackRequest::video("A".into(), "BV1".into(), Some(1)),
                cx,
            );
            panel.add_to_playlist(
                PlaybackRequest::video("B".into(), "BV2".into(), Some(1)),
                "up".into(),
                "01:00".into(),
                cx,
            );
            panel.play_now(
                PlaybackRequest::video("C".into(), "BV3".into(), Some(1)),
                cx,
            );
        });

        cx.update_window(window, |_, window, cx| {
            window.draw(cx).clear(cx);
        })
        .expect("draw playlist tab");
        cx.run_until_parked();

        panel.read_with(cx, |panel, _| {
            assert_eq!(panel.tab, InfoTab::Playlist);
            assert_eq!(panel.playlist_view.playlist.len(), 3);
            assert_eq!(panel.playlist_view.playlist.lane_count(), 2);
        });
    }
}
