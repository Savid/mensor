//! Rectangles of pixels, and screen units: the pixels of a screenshot of the whole screen, whose longer edge is at
//! most `MAX_EDGE`. Every coordinate a caller gives or is told is in screen units.

/// The longest edge of a screenshot of the whole screen, and so of the screen in screen units.
pub const MAX_EDGE: u32 = 1568;

/// A rectangle of pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    /// Pixels from the left.
    pub x: u32,
    /// Pixels from the top.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Rect {
    /// The rectangle at `x`, `y` of `width` by `height`.
    pub fn of(x: u32, y: u32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// Its centre.
    pub fn centre(self) -> (u32, u32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    /// The part of it inside a `width` by `height` screen.
    #[must_use]
    pub fn within(self, width: u32, height: u32) -> Rect {
        let x = self.x.min(width.saturating_sub(1));
        let y = self.y.min(height.saturating_sub(1));
        Rect {
            x,
            y,
            width: self.width.min(width - x),
            height: self.height.min(height - y),
        }
    }
}

/// Screen units for a screen of a size: pixels shrunk so the longer edge is at most `MAX_EDGE`, in whole numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Units {
    native: (u32, u32),
}

impl Units {
    /// Units for a screen of `size` pixels, width then height.
    pub fn new(size: (u32, u32)) -> Units {
        Units { native: size }
    }

    fn long(self) -> u64 {
        u64::from(self.native.0.max(self.native.1))
    }

    fn scaled(value: u32, by: u64, of: u64) -> u32 {
        u32::try_from((u64::from(value) * by + of / 2) / of).unwrap_or(u32::MAX)
    }

    /// The screen's size in units.
    pub fn size(self) -> (u32, u32) {
        self.from_native(self.native)
    }

    /// A point in pixels, in units.
    pub fn from_native(self, (x, y): (u32, u32)) -> (u32, u32) {
        let long = self.long();
        if long <= u64::from(MAX_EDGE) {
            return (x, y);
        }
        (
            Units::scaled(x, MAX_EDGE.into(), long),
            Units::scaled(y, MAX_EDGE.into(), long),
        )
    }

    /// A point in units, in pixels, kept on the screen.
    pub fn to_native(self, point: (u32, u32)) -> (u32, u32) {
        let (x, y) = self.to_edge(point);
        (
            x.min(self.native.0.saturating_sub(1)),
            y.min(self.native.1.saturating_sub(1)),
        )
    }

    /// An edge in units, such as a region's right or bottom, in pixels: it may lie past the last pixel, as far as
    /// the screen's edge.
    pub fn to_edge(self, (x, y): (u32, u32)) -> (u32, u32) {
        let long = self.long();
        let (x, y) = if long <= u64::from(MAX_EDGE) {
            (x, y)
        } else {
            (
                Units::scaled(x, long, MAX_EDGE.into()),
                Units::scaled(y, long, MAX_EDGE.into()),
            )
        };
        (x.min(self.native.0), y.min(self.native.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_shrink_the_long_edge_to_the_limit_and_back() {
        let units = Units::new((1440, 3040));
        assert_eq!(units.size(), (743, 1568));
        assert_eq!(units.from_native((1440, 3040)), (743, 1568));
        assert_eq!(units.to_native((743, 1568)), (1439, 3039));
        assert_eq!(units.to_edge((743, 1568)), (1440, 3040));
        assert_eq!(units.to_native((371, 784)), (719, 1520));
        // A small screen is its own units.
        let small = Units::new((800, 600));
        assert_eq!(small.size(), (800, 600));
        assert_eq!(small.to_native((5000, 5)), (799, 5));
    }

    #[test]
    fn a_rect_is_kept_on_the_screen() {
        assert_eq!(
            Rect::of(1400, 3000, 100, 100).within(1440, 3040),
            Rect::of(1400, 3000, 40, 40)
        );
        assert_eq!(Rect::of(5000, 0, 9, 9).within(10, 10), Rect::of(9, 0, 1, 9));
        assert_eq!(Rect::of(10, 20, 30, 40).centre(), (25, 40));
    }
}
