//! Tracking of which parts of the screen contain colour.

use crate::geom::Rectangle;

/// Side of a tile, in pixels.
const TILE: i32 = 64;

/// A coarse map of the regions that may show something other than gray.
///
/// On a colour e-ink panel every update runs through colour filter processing
/// unless the driver is told to skip it, which is only right when the updated
/// region is gray. Reading the framebuffer back to find out is slow, so this
/// map is maintained while drawing instead.
///
/// The map errs towards colour: a tile is considered gray only once gray
/// content has been drawn over all of it. A new map is entirely coloured
/// because the current content of the screen is unknown.
#[derive(Debug, Clone)]
pub struct ColorTiles {
    bounds: Rectangle,
    columns: i32,
    colored: Vec<bool>,
}

impl ColorTiles {
    pub fn new(width: u32, height: u32) -> Self {
        let columns = (width as i32 + TILE - 1) / TILE;
        let rows = (height as i32 + TILE - 1) / TILE;
        ColorTiles {
            bounds: rect![0, 0, width as i32, height as i32],
            columns,
            colored: vec![true; (columns * rows) as usize],
        }
    }

    /// Splits `rect` along tile boundaries.
    pub fn cells(rect: &Rectangle) -> impl Iterator<Item = Rectangle> + use<> {
        let rect = *rect;
        let columns = rect.min.x.div_euclid(TILE)..(rect.max.x + TILE - 1).div_euclid(TILE);
        let rows = rect.min.y.div_euclid(TILE)..(rect.max.y + TILE - 1).div_euclid(TILE);
        rows.flat_map(move |row| {
            columns.clone().map(move |column| {
                rect![
                    (column * TILE).max(rect.min.x),
                    (row * TILE).max(rect.min.y),
                    ((column + 1) * TILE).min(rect.max.x),
                    ((row + 1) * TILE).min(rect.max.y)
                ]
            })
        })
    }

    #[inline]
    fn index(&self, cell: &Rectangle) -> usize {
        (cell.min.y / TILE * self.columns + cell.min.x / TILE) as usize
    }

    fn covers_tile(&self, cell: &Rectangle) -> bool {
        cell.min.x % TILE == 0
            && cell.min.y % TILE == 0
            && (cell.max.x % TILE == 0 || cell.max.x == self.bounds.max.x)
            && (cell.max.y % TILE == 0 || cell.max.y == self.bounds.max.y)
    }

    /// Records that `rect` was entirely redrawn, with or without colour.
    pub fn set(&mut self, rect: &Rectangle, colored: bool) {
        let Some(rect) = self.bounds.intersection(rect) else {
            return;
        };
        for cell in Self::cells(&rect) {
            if colored || self.covers_tile(&cell) {
                let index = self.index(&cell);
                self.colored[index] = colored;
            }
        }
    }

    /// Records a coloured pixel. Positions outside the screen are ignored.
    #[inline]
    pub fn mark(&mut self, x: u32, y: u32) {
        let index = (y as i32 / TILE * self.columns + x as i32 / TILE) as usize;
        if let Some(tile) = self.colored.get_mut(index) {
            *tile = true;
        }
    }

    /// Reports whether `rect` may contain colour.
    pub fn any(&self, rect: &Rectangle) -> bool {
        self.bounds
            .intersection(rect)
            .is_some_and(|rect| Self::cells(&rect).any(|cell| self.colored[self.index(&cell)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_content_counts_as_colored() {
        assert!(ColorTiles::new(100, 100).any(&rect![0, 0, 1, 1]));
    }

    #[test]
    fn gray_clears_only_fully_covered_tiles() {
        let mut tiles = ColorTiles::new(200, 100);
        tiles.set(&rect![0, 0, 100, 64], false);
        assert!(!tiles.any(&rect![0, 0, 64, 64]));
        assert!(tiles.any(&rect![64, 0, 100, 64]));

        tiles.set(&rect![0, 0, 200, 100], false);
        assert!(!tiles.any(&rect![0, 0, 200, 100]));
    }

    #[test]
    fn color_marks_every_touched_tile() {
        let mut tiles = ColorTiles::new(200, 100);
        tiles.set(&rect![0, 0, 200, 100], false);
        tiles.set(&rect![60, 60, 70, 70], true);
        for corner in [rect![0, 0, 1, 1], rect![64, 64, 65, 65]] {
            assert!(tiles.any(&corner));
        }
        assert!(!tiles.any(&rect![128, 0, 200, 100]));

        tiles.mark(199, 99);
        assert!(tiles.any(&rect![192, 64, 200, 100]));
    }
}
