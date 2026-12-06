use std::sync::Mutex;

use super::sync::lock;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OsdOverlay {
    pub data: String,
    pub width: u32,
    pub height: u32,
}

/// Keeps only the newest overlay: the UI produces them faster than mpv parses
/// ASS, so a command queue would grow with every pump tick.
#[derive(Default)]
pub(super) struct OsdSlot {
    pending: Mutex<Option<Option<OsdOverlay>>>,
}

impl OsdSlot {
    pub(super) fn put(&self, overlay: Option<OsdOverlay>) {
        *lock(&self.pending) = Some(overlay);
    }

    pub(super) fn take(&self) -> Option<Option<OsdOverlay>> {
        lock(&self.pending).take()
    }
}

#[cfg(test)]
mod tests {
    use super::{OsdOverlay, OsdSlot};

    fn overlay(text: &str) -> Option<OsdOverlay> {
        Some(OsdOverlay {
            data: text.to_owned(),
            width: 1,
            height: 1,
        })
    }

    #[test]
    fn keeps_only_the_newest_overlay() {
        let slot = OsdSlot::default();
        slot.put(overlay("first"));
        slot.put(overlay("second"));
        assert_eq!(slot.take(), Some(overlay("second")));
        assert_eq!(slot.take(), None);
    }

    #[test]
    fn keeps_a_clear_request() {
        let slot = OsdSlot::default();
        slot.put(overlay("first"));
        slot.put(None);
        assert_eq!(slot.take(), Some(None));
        assert_eq!(slot.take(), None);
    }
}
