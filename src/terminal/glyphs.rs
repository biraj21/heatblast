//! Box-drawing and block characters, drawn as shapes instead of from the
//! font.
//!
//! Programs build boxes, rules and pictures out of characters like `│`, `─`,
//! `█` and `▛`, and expect them to fill their cell exactly so neighbours
//! join up. Font glyphs don't: the terminal leaves space between lines, and
//! a fallback font may not match the grid at all. Claude Code's logo is made
//! of block characters on a black background, so with font glyphs the
//! background shows through as stripes. Like most terminals, Heatblast draws
//! these itself.
//!
//! [`shape`] says what a character is made of, in fractions of its cell;
//! [`layout`] turns that into rectangles and curves at a real size, snapped
//! to device pixels so neighbouring cells meet without seams or overlaps.

use gpui::{Bounds, Pixels, Point, Size, point, px};

/// The weight of a line: none, light or heavy.
type Weight = u8;
const LIGHT: Weight = 1;
const HEAVY: Weight = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Shape {
    /// Lines from the centre to the edges, as weights for up, right, down
    /// and left.
    Lines([Weight; 4]),
    /// A straight line broken into `dashes` pieces.
    Dashed {
        vertical: bool,
        weight: Weight,
        dashes: u8,
    },
    /// A light rounded corner joining the centres of two edges, given as
    /// which of up, right, down and left it joins.
    Arc([bool; 4]),
    /// A filled part of the cell, from `(x0, y0)` to `(x1, y1)` as fractions
    /// of its width and height, at `alpha` opacity for the shade characters.
    Block {
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        alpha: f32,
    },
    /// The quadrant characters: which of upper left, upper right, lower left
    /// and lower right are filled.
    Quadrants([bool; 4]),
}

/// Up, right, down, left for U+2500 to U+254B, read when compiling (see
/// [`weights`]). `-` marks the dashed lines, which are handled separately.
const LINES: [[Weight; 4]; 76] = weights(&LINE_CODES);
const LINE_CODES: [&str; 76] = [
    "0101", "0202", "1010", "2020", "-", "-", "-", "-", "-", "-", "-",
    "-", // ─━│┃┄┅┆┇┈┉┊┋
    "0110", "0210", "0120", "0220", "0011", "0012", "0021",
    "0022", // ┌┍┎┏┐┑┒┓
    "1100", "1200", "2100", "2200", "1001", "1002", "2001",
    "2002", // └┕┖┗┘┙┚┛
    "1110", "1210", "2110", "1120", "2120", "2210", "1220",
    "2220", // ├┝┞┟┠┡┢┣
    "1011", "1012", "2011", "1021", "2021", "2012", "1022",
    "2022", // ┤┥┦┧┨┩┪┫
    "0111", "0112", "0211", "0212", "0121", "0122", "0221",
    "0222", // ┬┭┮┯┰┱┲┳
    "1101", "1102", "1201", "1202", "2101", "2102", "2201",
    "2202", // ┴┵┶┷┸┹┺┻
    "1111", "1112", "1211", "1212", "2111", "1121", "2121",
    "2112", // ┼┽┾┿╀╁╂╃
    "2211", "1122", "1221", "2212", "1222", "2122", "2221",
    "2222", // ╄╅╆╇╈╉╊╋
];

/// Up, right, down, left for the half lines, U+2574 to U+257F.
const HALF_LINES: [[Weight; 4]; 12] = weights(&HALF_LINE_CODES);
const HALF_LINE_CODES: [&str; 12] = [
    "0001", "1000", "0100", "0010", "0002", "2000", "0200",
    "0020", // ╴╵╶╷╸╹╺╻
    "0201", "1020", "0102", "2010", // ╼╽╾╿
];

/// Each code's four digits as weights; `-` as no lines. It runs while
/// compiling, so a mistyped code fails the build, not a frame.
const fn weights<const N: usize>(codes: &[&str; N]) -> [[Weight; 4]; N] {
    let mut out = [[0; 4]; N];
    let mut ix = 0;
    while ix < N {
        let code = codes[ix].as_bytes();
        if code.len() == 4 {
            let mut arm = 0;
            while arm < 4 {
                assert!(
                    code[arm] >= b'0' && code[arm] <= b'2',
                    "a weight is 0, 1 or 2"
                );
                out[ix][arm] = code[arm] - b'0';
                arm += 1;
            }
        }
        ix += 1;
    }
    out
}

/// What `c` is made of, or `None` if the font should draw it. Double lines
/// and diagonals are left to the font, so a double box at least matches
/// itself.
pub fn shape(c: char) -> Option<Shape> {
    let code = c as u32;
    let block = |x0: f32, y0: f32, x1: f32, y1: f32| Shape::Block {
        x0,
        y0,
        x1,
        y1,
        alpha: 1.,
    };
    let eighths = |n: u32| n as f32 / 8.;
    Some(match code {
        0x2504..=0x250B => {
            let n = code - 0x2504;
            Shape::Dashed {
                vertical: n % 4 >= 2,
                weight: if n.is_multiple_of(2) { LIGHT } else { HEAVY },
                dashes: if n < 4 { 3 } else { 4 },
            }
        }
        0x2500..=0x254B => Shape::Lines(*LINES.get((code - 0x2500) as usize)?),
        0x254C..=0x254F => {
            let n = code - 0x254C;
            Shape::Dashed {
                vertical: n >= 2,
                weight: if n.is_multiple_of(2) { LIGHT } else { HEAVY },
                dashes: 2,
            }
        }
        0x256D => Shape::Arc([false, true, true, false]), // ╭
        0x256E => Shape::Arc([false, false, true, true]), // ╮
        0x256F => Shape::Arc([true, false, false, true]), // ╯
        0x2570 => Shape::Arc([true, true, false, false]), // ╰
        0x2574..=0x257F => Shape::Lines(*HALF_LINES.get((code - 0x2574) as usize)?),
        0x2580 => block(0., 0., 1., 0.5),
        0x2581..=0x2588 => block(0., 1. - eighths(code - 0x2580), 1., 1.),
        0x2589..=0x258F => block(0., 0., eighths(0x2590 - code), 1.),
        0x2590 => block(0.5, 0., 1., 1.),
        0x2591..=0x2593 => Shape::Block {
            x0: 0.,
            y0: 0.,
            x1: 1.,
            y1: 1.,
            alpha: (code - 0x2590) as f32 / 4.,
        },
        0x2594 => block(0., 0., 1., eighths(1)),
        0x2595 => block(eighths(7), 0., 1., 1.),
        0x2596..=0x259F => {
            // Upper left, upper right, lower left, lower right.
            const QUADRANTS: [u8; 10] = [
                0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111,
            ];
            let bits = QUADRANTS[(code - 0x2596) as usize];
            Shape::Quadrants([
                bits & 0b1000 != 0,
                bits & 0b0100 != 0,
                bits & 0b0010 != 0,
                bits & 0b0001 != 0,
            ])
        }
        _ => return None,
    })
}

/// Something to paint for a shape.
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Rect {
        bounds: Bounds<Pixels>,
        alpha: f32,
    },
    /// A stroked line from `start` through a curve, bending at `corner`,
    /// to `end`.
    Curve {
        start: Point<Pixels>,
        corner: Point<Pixels>,
        end: Point<Pixels>,
        width: Pixels,
    },
}

/// The pieces that draw `shape` in `cell`, on a display with
/// `scale_factor` device pixels per pixel.
pub fn layout(shape: Shape, cell: Bounds<Pixels>, scale_factor: f32) -> Vec<Piece> {
    let snap = |v: Pixels| px((f32::from(v) * scale_factor).round() / scale_factor);
    let device_px = px(1. / scale_factor);
    let (left, top) = (cell.origin.x, cell.origin.y);
    let (right, bottom) = (left + cell.size.width, top + cell.size.height);
    // A light line is about an eighth of the cell wide, and at least one
    // device pixel; heavy is twice that.
    let light = snap((cell.size.width / 8.).max(px(1.))).max(device_px);
    let thickness = |weight: Weight| if weight == HEAVY { light * 2. } else { light };
    // Where a line of this thickness starts, so it is centred and every cell
    // in a row or column puts it in the same place.
    let start_x = |t: Pixels| snap(left + (cell.size.width - t) / 2.);
    let start_y = |t: Pixels| snap(top + (cell.size.height - t) / 2.);
    let rect = |x0: Pixels, y0: Pixels, x1: Pixels, y1: Pixels| Piece::Rect {
        bounds: Bounds::from_corners(point(x0, y0), point(x1, y1)),
        alpha: 1.,
    };
    let mut pieces = Vec::new();

    match shape {
        Shape::Lines([up, right_w, down, left_w]) => {
            // Each arm runs from its edge to just past the centre, far
            // enough to cover the lines crossing it.
            let across_v = up.max(down);
            let across_h = right_w.max(left_w);
            for (weight, vertical, toward_start) in [
                (up, true, true),
                (down, true, false),
                (left_w, false, true),
                (right_w, false, false),
            ] {
                if weight == 0 {
                    continue;
                }
                let t = thickness(weight);
                if vertical {
                    let x = start_x(t);
                    let cross = thickness(across_h.min(HEAVY));
                    let (y0, y1) = if toward_start {
                        (top, start_y(cross) + if across_h > 0 { cross } else { t })
                    } else {
                        (start_y(if across_h > 0 { cross } else { t }), bottom)
                    };
                    pieces.push(rect(x, y0, x + t, y1));
                } else {
                    let y = start_y(t);
                    let cross = thickness(across_v.min(HEAVY));
                    let (x0, x1) = if toward_start {
                        (left, start_x(cross) + if across_v > 0 { cross } else { t })
                    } else {
                        (start_x(if across_v > 0 { cross } else { t }), right)
                    };
                    pieces.push(rect(x0, y, x1, y + t));
                }
            }
        }
        Shape::Dashed {
            vertical,
            weight,
            dashes,
        } => {
            let t = thickness(weight);
            let length = if vertical {
                cell.size.height
            } else {
                cell.size.width
            };
            let step = length / dashes as f32;
            let gap = (step * 0.25).max(device_px);
            for i in 0..dashes {
                let a = snap(step * i as f32 + gap / 2.);
                let b = snap(step * (i + 1) as f32 - gap / 2.);
                if vertical {
                    let x = start_x(t);
                    pieces.push(rect(x, top + a, x + t, top + b));
                } else {
                    let y = start_y(t);
                    pieces.push(rect(left + a, y, left + b, y + t));
                }
            }
        }
        Shape::Arc([_, right_side, down, _]) => {
            let t = light;
            // The centre of the lines it joins, exactly as `Lines` places them.
            let cx = start_x(t) + t / 2.;
            let cy = start_y(t) + t / 2.;
            let horizontal_end = if right_side { right } else { left };
            let vertical_end = if down { bottom } else { top };
            pieces.push(Piece::Curve {
                start: point(horizontal_end, cy),
                corner: point(cx, cy),
                end: point(cx, vertical_end),
                width: t,
            });
        }
        Shape::Block {
            x0,
            y0,
            x1,
            y1,
            alpha,
        } => {
            let x = |f: f32| snap(left + cell.size.width * f);
            let y = |f: f32| snap(top + cell.size.height * f);
            pieces.push(Piece::Rect {
                bounds: Bounds::from_corners(point(x(x0), y(y0)), point(x(x1), y(y1))),
                alpha,
            });
        }
        Shape::Quadrants(filled) => {
            let mid_x = snap(left + cell.size.width / 2.);
            let mid_y = snap(top + cell.size.height / 2.);
            let quadrants = [
                (left, top, mid_x, mid_y),
                (mid_x, top, right, mid_y),
                (left, mid_y, mid_x, bottom),
                (mid_x, mid_y, right, bottom),
            ];
            for (on, (x0, y0, x1, y1)) in filled.into_iter().zip(quadrants) {
                if on {
                    pieces.push(rect(x0, y0, x1, y1));
                }
            }
        }
    }
    pieces
}

/// A cell's bounds with its edges on device pixels, so a block filling it
/// meets the next cell's block exactly.
pub fn snapped_cell(
    origin: Point<Pixels>,
    cell: Size<Pixels>,
    row: usize,
    col: usize,
    cols: usize,
    scale_factor: f32,
) -> Bounds<Pixels> {
    let snap = |v: Pixels| px((f32::from(v) * scale_factor).round() / scale_factor);
    let x0 = snap(origin.x + cell.width * col as f32);
    let x1 = snap(origin.x + cell.width * (col + cols) as f32);
    let y0 = snap(origin.y + cell.height * row as f32);
    let y1 = snap(origin.y + cell.height * (row + 1) as f32);
    Bounds::from_corners(point(x0, y0), point(x1, y1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    fn rects(c: char, cell: Bounds<Pixels>) -> Vec<Bounds<Pixels>> {
        layout(shape(c).unwrap(), cell, 2.)
            .into_iter()
            .map(|piece| match piece {
                Piece::Rect { bounds, .. } => bounds,
                Piece::Curve { .. } => panic!("{c} is a curve"),
            })
            .collect()
    }

    #[test]
    fn knows_which_characters_it_draws() {
        assert_eq!(shape('─'), Some(Shape::Lines([0, 1, 0, 1])));
        assert_eq!(shape('┃'), Some(Shape::Lines([2, 0, 2, 0])));
        assert_eq!(shape('┼'), Some(Shape::Lines([1, 1, 1, 1])));
        assert_eq!(shape('┢'), Some(Shape::Lines([1, 2, 2, 0])));
        assert_eq!(shape('╋'), Some(Shape::Lines([2, 2, 2, 2])));
        assert_eq!(shape('╿'), Some(Shape::Lines([2, 0, 1, 0])));
        assert_eq!(
            shape('┆'),
            Some(Shape::Dashed {
                vertical: true,
                weight: 1,
                dashes: 3
            })
        );
        assert_eq!(
            shape('╍'),
            Some(Shape::Dashed {
                vertical: false,
                weight: 2,
                dashes: 2
            })
        );
        assert_eq!(shape('╭'), Some(Shape::Arc([false, true, true, false])));
        assert_eq!(
            shape('▄'),
            Some(Shape::Block {
                x0: 0.,
                y0: 0.5,
                x1: 1.,
                y1: 1.,
                alpha: 1.
            })
        );
        assert_eq!(
            shape('▎'),
            Some(Shape::Block {
                x0: 0.,
                y0: 0.,
                x1: 0.25,
                y1: 1.,
                alpha: 1.
            })
        );
        assert!(matches!(shape('▒'), Some(Shape::Block { alpha, .. }) if alpha == 0.5));
        assert_eq!(
            shape('▛'),
            Some(Shape::Quadrants([true, true, true, false]))
        );
        assert_eq!(
            shape('▟'),
            Some(Shape::Quadrants([false, true, true, true]))
        );
        assert_eq!(
            shape('▖'),
            Some(Shape::Quadrants([false, false, true, false]))
        );
        // Left to the font.
        assert_eq!(shape('a'), None);
        assert_eq!(shape('═'), None);
        assert_eq!(shape('╬'), None);
        assert_eq!(shape('╱'), None);
    }

    #[test]
    fn lines_meet_their_neighbours_and_fill_the_cell() {
        let cell =
            |col: usize| snapped_cell(point(px(8.), px(4.)), size(px(7.8), px(18.)), 2, col, 1, 2.);
        let (a, b) = (cell(0), cell(1));
        // Snapped cells share an edge exactly.
        assert_eq!(a.right(), b.left());

        // A horizontal line spans its cell, at the same height in every cell,
        // so it continues into the next one.
        let left_edge =
            |r: &[Bounds<Pixels>]| r.iter().map(|r| r.left()).fold(px(1e9), Pixels::min);
        let right_edge =
            |r: &[Bounds<Pixels>]| r.iter().map(|r| r.right()).fold(px(-1e9), Pixels::max);
        let (line_a, line_b) = (rects('─', a), rects('─', b));
        assert_eq!(
            (left_edge(&line_a), right_edge(&line_a)),
            (a.left(), a.right())
        );
        assert_eq!(left_edge(&line_b), right_edge(&line_a));
        assert_eq!(line_a[0].top(), line_b[0].top());

        // A vertical line runs from the top of the cell to the bottom.
        let column = rects('│', a);
        assert_eq!(
            column.iter().map(|r| r.top()).fold(px(1e9), Pixels::min),
            a.top()
        );
        assert_eq!(
            column
                .iter()
                .map(|r| r.bottom())
                .fold(px(-1e9), Pixels::max),
            a.bottom()
        );

        // A full block covers the cell exactly; quadrants split it in four.
        assert_eq!(rects('█', a), vec![a]);
        let quadrants = rects('▛', a);
        assert_eq!(quadrants.len(), 3);
        assert_eq!(quadrants[0].origin, a.origin);
    }

    #[test]
    fn crossings_are_joined_at_the_centre() {
        let cell = snapped_cell(point(px(0.), px(0.)), size(px(8.), px(18.)), 0, 0, 1, 2.);
        let cross = rects('┼', cell);
        assert_eq!(cross.len(), 4);
        let up = cross[0];
        let left = cross[2];
        // The arm from the top reaches past the horizontal line's middle.
        assert!(up.bottom() >= left.top() + left.size.height / 2.);
        // A heavy line is twice as thick as a light one.
        let heavy = rects('━', cell)[0];
        let light = rects('─', cell)[0];
        assert_eq!(heavy.size.height, light.size.height * 2.);
    }
}
