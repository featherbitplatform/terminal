//! Geometry and hit testing for the floating scrollback scrollbar.

use feathercritty::grid::Dimensions;
use iced::{Point, Rectangle, Size};

use crate::{TermMode, Terminal};

pub const WIDTH: f32 = 6.0;
pub const INSET: f32 = 2.0;
pub const MIN_THUMB: f32 = 24.0;
pub const HIT_SLOP: f32 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bar {
    pub track: Rectangle,
    pub thumb: Rectangle,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hit {
    Thumb { grab: f32 },
    Above,
    Below,
}

pub fn layout(size: Size, rows: usize, history: usize, offset: usize, margin: f32) -> Option<Bar> {
    if history == 0
        || rows == 0
        || !margin.is_finite()
        || margin < 0.0
        || !size.width.is_finite()
        || !size.height.is_finite()
    {
        return None;
    }
    let track_x = size.width - margin - WIDTH;
    let track_h = size.height - 2.0 * INSET;
    if track_x < 0.0 || track_h < MIN_THUMB {
        return None;
    }
    let track = Rectangle::new(Point::new(track_x, INSET), Size::new(WIDTH, track_h));
    let thumb_h = (track_h * rows as f32 / (rows as f32 + history as f32))
        .max(MIN_THUMB)
        .min(track_h);
    let travel = track_h - thumb_h;
    if travel <= 0.0 {
        return None;
    }
    let offset = offset.min(history);
    let thumb_y = track.y + travel * (1.0 - offset as f32 / history as f32);
    let thumb = Rectangle::new(Point::new(track_x, thumb_y), Size::new(WIDTH, thumb_h));
    Some(Bar { track, thumb })
}

impl Bar {
    pub fn hit(&self, pos: Point, pane: Size) -> Option<Hit> {
        if pos.x < 0.0
            || pos.x < self.track.x - HIT_SLOP
            || pos.x > pane.width
            || pos.y < 0.0
            || pos.y > pane.height
        {
            return None;
        }
        if pos.y >= self.thumb.y && pos.y <= self.thumb.y + self.thumb.height {
            Some(Hit::Thumb {
                grab: pos.y - self.thumb.y,
            })
        } else if pos.y < self.thumb.y {
            Some(Hit::Above)
        } else {
            Some(Hit::Below)
        }
    }

    pub fn offset_for(&self, thumb_top: f32, history: usize) -> usize {
        let travel = self.track.height - self.thumb.height;
        if travel <= 0.0 || history == 0 {
            return 0;
        }
        let thumb_top = thumb_top.clamp(self.track.y, self.track.y + travel);
        let offset = ((1.0 - (thumb_top - self.track.y) / travel) * history as f32).round();
        offset.clamp(0.0, history as f32) as usize
    }
}

pub(super) fn bar_for(term: &Terminal, size: Size, margin: Option<f32>) -> Option<Bar> {
    let margin = margin?;
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return None;
    }
    let grid = term.term().grid();
    let history = grid.history_size();
    if history == 0 {
        return None;
    }
    layout(
        size,
        grid.screen_lines(),
        history,
        grid.display_offset(),
        margin,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::GridSize;

    fn size() -> Size {
        Size::new(320.0, 384.0)
    }

    fn terminal() -> Terminal {
        let mut t = Terminal::new(
            GridSize {
                cols: 40,
                rows: 24,
                cell_width: 8.0,
                cell_height: 16.0,
                scale: 1.0,
            },
            1000,
        );
        for i in 0..200 {
            t.feed(format!("line {i}\r\n").as_bytes());
        }
        t
    }

    #[test]
    fn thumb_sits_at_the_bottom_at_offset_zero_and_at_the_top_at_full_offset() {
        let history = 176;
        let bottom = layout(size(), 24, history, 0, 2.0).unwrap();
        assert!(
            (bottom.thumb.y + bottom.thumb.height - bottom.track.y - bottom.track.height).abs()
                < 0.01
        );
        let top = layout(size(), 24, history, history, 2.0).unwrap();
        assert!((top.thumb.y - top.track.y).abs() < 0.01);
    }

    #[test]
    fn thumb_height_is_proportional_with_a_minimum() {
        let proportional = layout(size(), 24, 24, 0, 2.0).unwrap();
        let expected = proportional.track.height * 24.0 / 48.0;
        assert!((proportional.thumb.height - expected).abs() < 0.01);
        let minimum = layout(size(), 24, 1000, 0, 2.0).unwrap();
        assert_eq!(minimum.thumb.height, MIN_THUMB);
    }

    #[test]
    fn offset_for_inverts_layout() {
        let history = 100;
        for offset in [0, 1, 25, 50, 99, 100] {
            let bar = layout(size(), 24, history, offset, 2.0).unwrap();
            assert_eq!(bar.offset_for(bar.thumb.y, history), offset);
        }
        let bar = layout(size(), 24, history, 0, 2.0).unwrap();
        assert_eq!(bar.offset_for(bar.track.y - 100.0, history), history);
        assert_eq!(
            bar.offset_for(bar.track.y + bar.track.height + 100.0, history),
            0
        );
    }

    #[test]
    fn no_bar_without_history_or_room() {
        assert!(layout(size(), 24, 0, 0, 2.0).is_none());
        assert!(layout(Size::new(320.0, 20.0), 24, 100, 0, 2.0).is_none());
        assert!(layout(Size::new(5.0, 384.0), 24, 100, 0, 2.0).is_none());

        let t = terminal();
        let empty = Terminal::new(t.size(), 1000);
        assert!(bar_for(&empty, size(), Some(2.0)).is_none());
        assert!(bar_for(&t, size(), None).is_none());
        assert!(bar_for(&t, size(), Some(2.0)).is_some());
        let mut alternate = t;
        alternate.feed(b"\x1b[?1049h");
        assert!(bar_for(&alternate, size(), Some(2.0)).is_none());
    }
}
