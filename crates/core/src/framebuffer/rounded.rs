//! Geometry of rectangles with rounded corners.

use crate::color::Color;
use crate::geom::{BorderSpec, CornerSpec, Point, Rectangle, Vec2, surface_area};

/// A rectangle and the radius of each of its corners.
pub(super) struct RoundedRectangle {
    rect: Rectangle,
    north_west: i32,
    north_east: i32,
    south_east: i32,
    south_west: i32,
}

/// A rounded rectangle split by how much work its pixels need.
pub(super) struct Parts {
    /// Areas without any rounding.
    pub(super) straight: Vec<Rectangle>,
    /// Areas that contain the corners.
    pub(super) rounded: Vec<Rectangle>,
}

impl RoundedRectangle {
    pub(super) fn new(rect: &Rectangle, corners: &CornerSpec) -> RoundedRectangle {
        let (north_west, north_east, south_east, south_west) = match *corners {
            CornerSpec::Uniform(v) => (v, v, v, v),
            CornerSpec::North(v) => (v, v, 0, 0),
            CornerSpec::East(v) => (0, v, v, 0),
            CornerSpec::South(v) => (0, 0, v, v),
            CornerSpec::West(v) => (v, 0, 0, v),
            CornerSpec::Detailed {
                north_west,
                north_east,
                south_east,
                south_west,
            } => (north_west, north_east, south_east, south_west),
        };
        RoundedRectangle {
            rect: *rect,
            north_west,
            north_east,
            south_east,
            south_west,
        }
    }

    /// Splits off the areas that can be filled without looking at the corners.
    ///
    /// Corners that overlap leave no such area, and everything counts as
    /// rounded.
    pub(super) fn parts(&self) -> Parts {
        let Rectangle { min, max } = self.rect;
        let left = min.x + self.north_west.max(self.south_west);
        let right = max.x - self.north_east.max(self.south_east);
        let (left_top, left_bottom) = (min.y + self.north_west, max.y - self.south_west);
        let (right_top, right_bottom) = (min.y + self.north_east, max.y - self.south_east);

        if left > right || left_top > left_bottom || right_top > right_bottom {
            return Parts {
                straight: Vec::new(),
                rounded: vec![self.rect],
            };
        }

        let keep = |areas: Vec<Rectangle>| {
            areas
                .into_iter()
                .filter(|area| area.min.x < area.max.x && area.min.y < area.max.y)
                .collect()
        };
        Parts {
            straight: keep(vec![
                rect![left, min.y, right, max.y],
                rect![min.x, left_top, left, left_bottom],
                rect![right, right_top, max.x, right_bottom],
            ]),
            rounded: keep(vec![
                rect![min.x, min.y, left, left_top],
                rect![right, min.y, max.x, right_top],
                rect![right, right_bottom, max.x, max.y],
                rect![min.x, left_bottom, left, max.y],
            ]),
        }
    }

    /// The area that `border` surrounds, ignoring the corners.
    pub(super) fn inside_border(&self, border: &BorderSpec) -> Rectangle {
        let thickness = border.thickness as i32;
        Rectangle::new(self.rect.min + thickness, self.rect.max - thickness)
    }

    /// Center and radius of the corner that a pixel belongs to.
    fn corner(&self, x: i32, y: i32) -> Option<(Point, i32)> {
        let Rectangle { min, max } = self.rect;
        let north_west = min + self.north_west;
        let north_east = pt!(max.x - self.north_east, min.y + self.north_east);
        let south_east = max - self.south_east;
        let south_west = pt!(min.x + self.south_west, max.y - self.south_west);
        if x < north_west.x && y < north_west.y {
            Some((north_west, self.north_west))
        } else if x >= north_east.x && y < north_east.y {
            Some((north_east, self.north_east))
        } else if x >= south_east.x && y >= south_east.y {
            Some((south_east, self.south_east))
        } else if x < south_west.x && y >= south_west.y {
            Some((south_west, self.south_west))
        } else {
            None
        }
    }

    /// How much of a pixel lies within the shape.
    pub(super) fn coverage(&self, x: i32, y: i32) -> f32 {
        self.corner(x, y).map_or(1.0, |(center, radius)| {
            let v = from_center(x, y, center);
            surface_area(v.length() - radius as f32, v.angle())
        })
    }

    /// Color and opacity of a pixel of the shape filled with `fill`.
    pub(super) fn bordered_pixel(
        &self,
        x: i32,
        y: i32,
        border: &BorderSpec,
        fill: Color,
    ) -> (Color, f32) {
        let Some((center, radius)) = self.corner(x, y) else {
            let inside = self.inside_border(border).includes(pt!(x, y));
            return (if inside { fill } else { border.color }, 1.0);
        };

        let small_radius = radius - border.thickness as i32;
        let mid_radius = 0.5 * (radius as f32 + small_radius as f32);
        let v = from_center(x, y, center);
        let (angle, dist) = (v.angle(), v.length());
        if dist < mid_radius {
            let alpha = surface_area(small_radius as f32 - dist, angle);
            (fill.lerp(border.color, alpha), 1.0)
        } else {
            (border.color, surface_area(dist - radius as f32, angle))
        }
    }
}

fn from_center(x: i32, y: i32, center: Point) -> Vec2 {
    vec2!((x - center.x) as f32, (y - center.y) as f32) + 0.5
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::color::{BLACK, GRAY08, WHITE};
    use crate::framebuffer::{Framebuffer, Pixmap};

    const SHAPES: [CornerSpec; 7] = [
        CornerSpec::Uniform(0),
        CornerSpec::Uniform(9),
        CornerSpec::Uniform(15),
        CornerSpec::North(8),
        CornerSpec::South(8),
        CornerSpec::West(8),
        CornerSpec::Detailed {
            north_west: 3,
            north_east: 0,
            south_east: 12,
            south_west: 7,
        },
    ];

    /// A color source that hides that it is uniform, which selects the path
    /// that computes every pixel.
    fn per_pixel(color: Color) -> impl Fn(i32, i32) -> Color {
        move |_, _| color
    }

    #[test]
    fn filling_the_straight_parts_at_once_gives_the_same_picture() {
        let areas = [rect![3, 4, 53, 44], rect![5, 5, 34, 34], rect![2, 2, 12, 9]];
        for rect in areas {
            for corners in &SHAPES {
                for thickness in [0, 1, 3, 6] {
                    let border = BorderSpec {
                        thickness,
                        color: BLACK,
                    };
                    let mut fast = Pixmap::new(60, 50, 1);
                    fast.draw_rectangle(&rect![0, 0, 60, 50], GRAY08);
                    let mut slow = fast.clone();
                    fast.draw_rounded_rectangle_with_border(&rect, corners, &border, &WHITE);
                    slow.draw_rounded_rectangle_with_border(
                        &rect,
                        corners,
                        &border,
                        &per_pixel(WHITE),
                    );
                    assert!(
                        fast.data() == slow.data(),
                        "{rect:?} {corners:?} border {thickness}"
                    );
                }
            }
        }
    }

    #[test]
    fn borderless_shape_covers_the_same_pixels() {
        let rect = rect![3, 4, 53, 44];
        for corners in &SHAPES {
            let mut fast = Pixmap::new(60, 50, 1);
            let mut slow = fast.clone();
            fast.draw_rounded_rectangle(&rect, corners, BLACK);
            let shape = RoundedRectangle::new(&rect, corners);
            for (x, y) in rect.pixels() {
                slow.set_blended_pixel(x as u32, y as u32, BLACK, shape.coverage(x, y));
            }
            assert!(fast.data() == slow.data(), "{corners:?}");
        }
    }
}
