pub(super) const ATLAS_WIDTH: u32 = 2048;
pub(super) const INITIAL_ATLAS_HEIGHT: u32 = 512;
pub(super) const MAX_ATLAS_HEIGHT: u32 = 2048;
const MAX_SHELF_SLACK: u32 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AtlasRect {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    padded_width: u32,
}

struct Shelf {
    y: u32,
    height: u32,
    free: Vec<(u32, u32)>,
    live: u32,
}

pub(super) struct ShelfAtlas {
    width: u32,
    height: u32,
    max_height: u32,
    next_y: u32,
    shelves: Vec<Shelf>,
}

impl ShelfAtlas {
    pub(super) fn new() -> Self {
        Self::with_bounds(ATLAS_WIDTH, INITIAL_ATLAS_HEIGHT, MAX_ATLAS_HEIGHT)
    }

    fn with_bounds(width: u32, height: u32, max_height: u32) -> Self {
        Self {
            width,
            height,
            max_height,
            next_y: 0,
            shelves: Vec::new(),
        }
    }

    pub(super) fn width(&self) -> u32 {
        self.width
    }

    pub(super) fn height(&self) -> u32 {
        self.height
    }

    pub(super) fn reset(&mut self) {
        self.next_y = 0;
        self.shelves.clear();
    }

    pub(super) fn allocate(&mut self, width: u32, height: u32) -> Option<AtlasRect> {
        if width == 0 || height == 0 || width > self.width || height > self.max_height {
            return None;
        }
        let padded_width = (width + 1).min(self.width);
        let padded_height = (height + 1).min(self.max_height);

        for shelf in &mut self.shelves {
            if shelf.height < padded_height || shelf.height > padded_height + MAX_SHELF_SLACK {
                continue;
            }
            if let Some(index) = shelf
                .free
                .iter()
                .position(|(_, span)| *span >= padded_width)
            {
                let (x, span) = shelf.free[index];
                if span == padded_width {
                    shelf.free.remove(index);
                } else {
                    shelf.free[index] = (x + padded_width, span - padded_width);
                }
                shelf.live += 1;
                return Some(AtlasRect {
                    x,
                    y: shelf.y,
                    width,
                    height,
                    padded_width,
                });
            }
        }

        if self.next_y + padded_height > self.height {
            if self.next_y + padded_height <= self.max_height {
                self.height = (self.next_y + padded_height)
                    .next_power_of_two()
                    .min(self.max_height);
            } else {
                return None;
            }
        }

        let y = self.next_y;
        self.next_y += padded_height;
        let mut free = Vec::new();
        if padded_width < self.width {
            free.push((padded_width, self.width - padded_width));
        }
        self.shelves.push(Shelf {
            y,
            height: padded_height,
            free,
            live: 1,
        });
        Some(AtlasRect {
            x: 0,
            y,
            width,
            height,
            padded_width,
        })
    }

    pub(super) fn free(&mut self, rect: AtlasRect) {
        let Ok(index) = self.shelves.binary_search_by_key(&rect.y, |shelf| shelf.y) else {
            return;
        };
        let shelf = &mut self.shelves[index];
        shelf.live = shelf.live.saturating_sub(1);

        let pos = shelf.free.partition_point(|(start, _)| *start < rect.x);
        shelf.free.insert(pos, (rect.x, rect.padded_width));

        if pos + 1 < shelf.free.len() {
            let (curr_x, curr_w) = shelf.free[pos];
            let (next_x, next_w) = shelf.free[pos + 1];
            if curr_x + curr_w == next_x {
                shelf.free[pos] = (curr_x, curr_w + next_w);
                shelf.free.remove(pos + 1);
            }
        }
        if pos > 0 {
            let (prev_x, prev_w) = shelf.free[pos - 1];
            let (curr_x, curr_w) = shelf.free[pos];
            if prev_x + prev_w == curr_x {
                shelf.free[pos - 1] = (prev_x, prev_w + curr_w);
                shelf.free.remove(pos);
            }
        }

        while self.shelves.last().is_some_and(|shelf| shelf.live == 0) {
            if let Some(removed) = self.shelves.pop() {
                self.next_y = removed.y;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ShelfAtlas;

    #[test]
    fn reuses_coalesced_spans_on_the_same_shelf() {
        let mut atlas = ShelfAtlas::with_bounds(256, 128, 256);
        let a = atlas.allocate(100, 30).expect("a");
        let b = atlas.allocate(100, 30).expect("b");
        assert_eq!(a.y, 0);
        assert_eq!(b.y, 0);
        assert_eq!(b.x, 101);

        atlas.free(a);
        atlas.free(b);
        let wide = atlas.allocate(220, 30).expect("reused whole shelf");
        assert_eq!((wide.x, wide.y), (0, 0));
    }

    #[test]
    fn grows_up_to_max_height_and_reports_full() {
        let mut atlas = ShelfAtlas::with_bounds(128, 64, 128);
        let a = atlas.allocate(120, 50).expect("first");
        let b = atlas.allocate(120, 50).expect("grows height");
        assert_eq!(atlas.height(), 128);
        assert_eq!(a.y, 0);
        assert_eq!(b.y, 51);
        assert!(atlas.allocate(120, 50).is_none());

        atlas.free(b);
        atlas.free(a);
        assert!(atlas.allocate(120, 50).is_some());
    }
}
