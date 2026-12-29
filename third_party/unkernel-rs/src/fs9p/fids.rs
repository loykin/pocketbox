//! The files a mount of the guest knows. Its kernel keeps those it saw in its cache, so there can
//! be as many as the folder has.

use super::FidState;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

/// For all mounts of a VM together. A guest runs out of memory at about as many; more would only
/// cost ours.
pub(super) const MAX_FIDS: usize = 1 << 20;

const MAX_CACHED_DIR_FIDS: usize = 8;

#[derive(Default)]
pub(super) struct Fids {
    all: HashMap<u32, FidState>,
    /// In the order of paths, where what is in a folder comes right after it.
    places: BTreeSet<(Arc<Path>, u32)>,
    /// Those that may have a list of a folder.
    listed: Vec<u32>,
}

impl Fids {
    pub(super) fn get(&self, fid: &u32) -> Option<&FidState> {
        self.all.get(fid)
    }

    /// Its path is changed with [`Self::set_path`] only.
    pub(super) fn get_mut(&mut self, fid: &u32) -> Option<&mut FidState> {
        self.all.get_mut(fid)
    }

    pub(super) fn contains_key(&self, fid: &u32) -> bool {
        self.all.contains_key(fid)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&u32, &FidState)> {
        self.all.iter()
    }

    pub(super) fn insert(&mut self, fid: u32, state: FidState) {
        self.remove(&fid);
        self.places.insert((state.rel_path.clone(), fid));
        self.all.insert(fid, state);
    }

    pub(super) fn remove(&mut self, fid: &u32) -> Option<FidState> {
        let state = self.all.remove(fid)?;
        self.places.remove(&(state.rel_path.clone(), *fid));
        Some(state)
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Those of `path` and what is below it.
    pub(super) fn under(&self, path: &Path) -> Vec<u32> {
        self.places
            .range((Arc::from(path), 0)..)
            .take_while(|(place, _)| place.starts_with(path))
            .map(|(_, fid)| *fid)
            .collect()
    }

    pub(super) fn set_path(&mut self, fid: u32, path: &Path) {
        if let Some(state) = self.all.get_mut(&fid) {
            let path: Arc<Path> = path.into();
            self.places.remove(&(state.rel_path.clone(), fid));
            self.places.insert((path.clone(), fid));
            state.rel_path = path;
        }
    }

    /// `fid` is about to get a list of its folder: if many have one, they lose it.
    pub(super) fn make_room_for_list(&mut self, fid: u32) {
        let all = &mut self.all;
        self.listed.retain(|other| {
            *other != fid && all.get(other).is_some_and(|f| f.dir_entries.is_some())
        });
        if self.listed.len() >= MAX_CACHED_DIR_FIDS {
            for other in self.listed.drain(..) {
                if let Some(state) = all.get_mut(&other) {
                    state.dir_entries = None;
                }
            }
        }
        self.listed.push(fid);
    }
}
