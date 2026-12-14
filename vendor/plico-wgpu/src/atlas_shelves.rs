//! Shelf placement for small renderer atlas tiles.

#[derive(Default)]
pub(crate) struct AtlasShelves {
    rows: Vec<Shelf>,
    pub(crate) reserved: u32,
}

struct Shelf {
    y: u32,
    height: u32,
    x: u32,
}

impl AtlasShelves {
    // MyGO internal/scene/atlas.go (MIT, 2b2ff53d). See licenses/mygo-MIT.txt.
    pub(crate) fn place(
        &mut self,
        [width, height]: [u32; 2],
        [atlas_width, atlas_height]: [u32; 2],
        free: u32,
        bottom_up: bool,
    ) -> Option<[u32; 2]> {
        let index = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                row.x + width <= atlas_width
                    && (height..=height + height / 4 + 2).contains(&row.height)
            })
            .min_by_key(|(_, row)| row.height)
            .map(|(index, _)| index);
        let row = if let Some(index) = index {
            &mut self.rows[index]
        } else {
            if height > free {
                return None;
            }
            let step = (height / 8).max(4);
            let height = (height.div_ceil(step) * step).min(free);
            let y = if bottom_up {
                atlas_height - self.reserved - height
            } else {
                self.reserved
            };
            self.reserved += height;
            self.rows.push(Shelf { y, height, x: 0 });
            self.rows.last_mut().unwrap()
        };
        let origin = [row.x, row.y];
        row.x += width;
        Some(origin)
    }
}

impl AtlasShelves {
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.reserved = 0;
    }
}
