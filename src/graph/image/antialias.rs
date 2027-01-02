use image::{Rgba, RgbaImage};
use rustc_hash::FxHashMap;

use crate::graph::{
    geometry::Point,
    image::{
        curve_pieces, curved_connection_points, diagonal_connection, edge_connections,
        merge_center, merge_node_contains, near_piece, Chevron, CommitNode, ConnectionKey,
        DrawingPixels, GraphStyle, ImageParams, Pixels,
    },
    Edge, EdgeType,
};

const SAMPLE_GRID: usize = 4;
const SAMPLE_COUNT: usize = SAMPLE_GRID * SAMPLE_GRID;
const FULL_COVERAGE: u16 = u16::MAX;

// Keep sample positions, rather than just their count, so overlapping pieces
// of a connection and adjacent fill/outline regions can be combined exactly.
type Coverage = FxHashMap<(i32, i32), u16>;

#[derive(Debug)]
pub struct Masks {
    circle: Coverage,
    circle_edge: Coverage,
    merge_nodes: FxHashMap<Chevron, Coverage>,
    corners: [Coverage; 4],
    diagonal_connections: FxHashMap<ConnectionKey, Coverage>,
    curved_connections: FxHashMap<ConnectionKey, Coverage>,
}

impl Masks {
    pub fn new(params: &ImageParams) -> Self {
        let center = merge_center(params);
        let bounds = [
            Point::new(0.0, 0.0),
            Point::new(f64::from(params.width), f64::from(params.height)),
        ];
        let mut circle = Coverage::default();
        let mut outer = Coverage::default();
        for (radius, mask) in [
            (params.circle_inner_radius, &mut circle),
            (params.circle_outer_radius, &mut outer),
        ] {
            let radius = f64::from(radius) + 0.5;
            sample_shape(mask, bounds, |p| {
                (p - center).dot(p - center) <= radius * radius
            });
        }
        for (pos, mask) in &mut outer {
            *mask &= !circle.get(pos).copied().unwrap_or_default();
        }
        outer.retain(|_, mask| *mask != 0);
        let hole = f64::from(params.circle_hole_radius) + 0.5;
        let mut circle = Coverage::default();
        sample_shape(&mut circle, bounds, |p| {
            let distance = (p - center).length();
            hole < distance && distance <= f64::from(params.circle_inner_radius) + 0.5
        });
        let corners = [
            EdgeType::RightTop,
            EdgeType::LeftTop,
            EdgeType::RightBottom,
            EdgeType::LeftBottom,
        ]
        .map(|edge_type| {
            let mut mask = Coverage::default();
            sample_shape(&mut mask, bounds, |p| {
                rounded_corner_contains(p, edge_type, params)
            });
            mask
        });
        let merge_nodes = Chevron::ALL
            .into_iter()
            .map(|chevron| {
                let mut mask = Coverage::default();
                sample_shape(&mut mask, bounds, |p| {
                    merge_node_contains(p, params, chevron)
                });
                (chevron, mask)
            })
            .collect();
        Self {
            circle,
            circle_edge: outer,
            merge_nodes,
            corners,
            diagonal_connections: FxHashMap::default(),
            curved_connections: FxHashMap::default(),
        }
    }

    fn connection_coverage(
        &mut self,
        side: &Edge,
        corner: &Edge,
        params: &ImageParams,
        style: GraphStyle,
    ) -> &Coverage {
        let key = ConnectionKey::new(side, corner);
        let (cache, coverage): (_, fn(&Edge, &Edge, &ImageParams) -> Coverage) = match style {
            GraphStyle::Angular => (&mut self.diagonal_connections, diagonal_coverage),
            GraphStyle::Curved => (&mut self.curved_connections, curved_coverage),
            GraphStyle::Rounded => unreachable!("rounded corners are drawn as masks of their own"),
        };
        cache.entry(key).or_insert_with(|| {
            let (side, corner) = key.normalized_edges();
            coverage(&side, &corner, params)
        })
    }
}

fn rounded_corner_contains(p: Point, edge_type: EdgeType, params: &ImageParams) -> bool {
    let offset = f64::from(params.line_width % 2) / 2.0;
    let center = Point::new(
        f64::from(params.width / 2) + offset,
        f64::from(params.height / 2) + offset,
    );
    let radius = f64::from(params.corner_radius());
    let half_width = f64::from(params.line_width) / 2.0;
    let right = matches!(edge_type, EdgeType::RightTop | EdgeType::RightBottom);
    let bottom = matches!(edge_type, EdgeType::RightBottom | EdgeType::LeftBottom);
    let corner_center = Point::new(
        center.x + if right { -radius } else { radius },
        center.y + if bottom { -radius } else { radius },
    );
    let in_x = if right {
        p.x >= corner_center.x
    } else {
        p.x <= corner_center.x
    };
    let in_y = if bottom {
        p.y >= corner_center.y
    } else {
        p.y <= corner_center.y
    };
    if !in_x {
        return (p.y - center.y).abs() <= half_width;
    }
    if !in_y {
        return (p.x - center.x).abs() <= half_width;
    }
    let distance = (p - corner_center).length();
    (radius - half_width).max(0.0) <= distance && distance <= radius + half_width
}

pub fn render(
    commit: CommitNode,
    cell_count: usize,
    edges: &[Edge],
    branch_colors: &[Rgba<u8>],
    params: &ImageParams,
    pixels: &mut DrawingPixels,
    style: GraphStyle,
) -> RgbaImage {
    let background = if params.background_color[3] == 0 {
        Rgba([0; 4])
    } else {
        params.background_color
    };
    let mut image = SampledImage::new(
        (cell_count * params.width as usize) as u32,
        u32::from(params.height),
        background,
    );
    let masks = (pixels.antialias.as_mut()).expect("masks made for antialiased params");
    let chevron = (commit.merge).map(|fold| Chevron::of(fold, edges, commit.pos_x));
    let offset = (commit.pos_x * params.width as usize) as i32;
    let color = branch_colors[commit.branch];
    if chevron.is_none() {
        image.paint(&masks.circle, offset, color);
        image.paint(&masks.circle_edge, offset, params.circle_edge_color);
    }
    for branch_edges in edges.chunk_by(|a, b| a.branch == b.branch) {
        let color = branch_colors[branch_edges[0].branch];
        for edge in branch_edges {
            if style != GraphStyle::Rounded && !edge.edge_type.is_vertically_related() {
                continue;
            }
            let offset = (edge.pos_x * params.width as usize) as i32;
            match edge.edge_type {
                EdgeType::RightTop => image.paint(&masks.corners[0], offset, color),
                EdgeType::LeftTop => image.paint(&masks.corners[1], offset, color),
                EdgeType::RightBottom => image.paint(&masks.corners[2], offset, color),
                EdgeType::LeftBottom => image.paint(&masks.corners[3], offset, color),
                t => image.paint_pixels(
                    match t {
                        EdgeType::Vertical => &pixels.vertical_edge,
                        EdgeType::Horizontal => &pixels.horizontal_edge,
                        EdgeType::Up => &pixels.up_edge,
                        EdgeType::Down => &pixels.down_edge,
                        EdgeType::Left => &pixels.left_edge,
                        EdgeType::Right => &pixels.right_edge,
                        _ => unreachable!(),
                    },
                    offset,
                    color,
                ),
            }
        }
        if style != GraphStyle::Rounded {
            for (side, corner) in edge_connections(branch_edges) {
                let offset = (side.pos_x.min(corner.pos_x) * params.width as usize) as i32;
                let coverage = masks.connection_coverage(side, corner, params, style);
                image.paint(coverage, offset, color);
            }
        }
    }
    // over the lines, which end under it, clear of its chevron
    if let Some(chevron) = chevron {
        image.paint(&masks.merge_nodes[&chevron], offset, color);
    }
    image.resolve()
}

fn diagonal_coverage(side: &Edge, corner: &Edge, params: &ImageParams) -> Coverage {
    let (vertices, ys, x_start) = diagonal_connection(side, corner, params);
    let bounds = [
        Point::new(
            vertices.iter().map(|p| p.x).fold(f64::INFINITY, f64::min),
            vertices.iter().map(|p| p.y).fold(f64::INFINITY, f64::min),
        ),
        Point::new(
            vertices
                .iter()
                .map(|p| p.x)
                .fold(f64::NEG_INFINITY, f64::max),
            vertices
                .iter()
                .map(|p| p.y)
                .fold(f64::NEG_INFINITY, f64::max),
        ),
    ];
    let mut coverage = Coverage::default();
    sample_shape(&mut coverage, bounds, |p| p.is_inside_polygon(&vertices));
    for y in ys {
        for x in x_start..x_start + i32::from(params.line_width) {
            coverage.insert((x, y as i32), FULL_COVERAGE);
        }
    }
    coverage
}

fn curved_coverage(side: &Edge, corner: &Edge, params: &ImageParams) -> Coverage {
    let points = curved_connection_points(side, corner, params);
    let radius = f64::from(params.line_width) / 2.0;
    let direction = (points[3].x - points[0].x).signum();
    let boundary_y = if points[3].y == 0.0 {
        0
    } else {
        i32::from(params.height) - 1
    };
    let mut coverage = Coverage::default();
    for piece @ (start, end) in curve_pieces(points) {
        let bounds = [
            Point::new(
                (start.x.min(end.x) - radius).max(0.0),
                (start.y.min(end.y) - radius).max(0.0),
            ),
            Point::new(
                end.x.max(start.x) + radius,
                (end.y.max(start.y) + radius).min(f64::from(params.height)),
            ),
        ];
        sample_shape(&mut coverage, bounds, |p| {
            p.y.floor() as i32 != boundary_y
                && (p.x - points[0].x) * direction >= 0.0
                && near_piece(p, piece, radius)
        });
    }
    // Preserve the straight-edge mask at the boundary shared with the next row.
    let x_start = (points[3].x - radius) as i32;
    for x in x_start..x_start + i32::from(params.line_width) {
        coverage.insert((x, boundary_y), FULL_COVERAGE);
    }
    coverage
}

fn sample_shape(coverage: &mut Coverage, bounds: [Point; 2], contains: impl Fn(Point) -> bool) {
    for y in bounds[0].y.floor() as i32..bounds[1].y.ceil() as i32 {
        for x in bounds[0].x.floor() as i32..bounds[1].x.ceil() as i32 {
            // what an overlapping piece covers already isn't sampled again
            let covered = coverage.get(&(x, y)).copied().unwrap_or_default();
            if covered == FULL_COVERAGE {
                continue;
            }
            let mut mask = covered;
            for sy in 0..SAMPLE_GRID {
                for sx in 0..SAMPLE_GRID {
                    let bit = 1 << (sy * SAMPLE_GRID + sx);
                    if covered & bit != 0 {
                        continue;
                    }
                    let p = Point::new(
                        f64::from(x) + (sx as f64 + 0.5) / SAMPLE_GRID as f64,
                        f64::from(y) + (sy as f64 + 0.5) / SAMPLE_GRID as f64,
                    );
                    if contains(p) {
                        mask |= bit;
                    }
                }
            }
            if mask != covered {
                coverage.insert((x, y), mask);
            }
        }
    }
}

// The samples of the pixels partly covered only, along the edges of the lines: nearly all the others
// are of one color, and sampling every pixel took most of the time of drawing a row.
struct SampledImage {
    image: RgbaImage,
    mixed: FxHashMap<(u32, u32), [Rgba<u8>; SAMPLE_COUNT]>,
}

impl SampledImage {
    fn new(width: u32, height: u32, background: Rgba<u8>) -> Self {
        Self {
            image: RgbaImage::from_pixel(width, height, background),
            mixed: FxHashMap::default(),
        }
    }

    fn paint_pixels(&mut self, pixels: &Pixels, x_offset: i32, color: Rgba<u8>) {
        for &(x, y) in pixels {
            self.paint_pixel((x + x_offset, y), FULL_COVERAGE, color);
        }
    }

    fn paint(&mut self, coverage: &Coverage, x_offset: i32, color: Rgba<u8>) {
        for (&(x, y), &mask) in coverage {
            self.paint_pixel((x + x_offset, y), mask, color);
        }
    }

    // Replaces the samples of `mask` rather than blending over them, like the plain drawing, also
    // when a configured color is translucent.
    fn paint_pixel(&mut self, (x, y): (i32, i32), mask: u16, color: Rgba<u8>) {
        if x < 0 || y < 0 || x >= self.image.width() as i32 || y >= self.image.height() as i32 {
            return;
        }
        let pos = (x as u32, y as u32);
        let pixel = self.image.get_pixel_mut(pos.0, pos.1);
        if mask == FULL_COVERAGE {
            *pixel = color;
            self.mixed.remove(&pos);
            return;
        }
        let samples = self.mixed.entry(pos).or_insert([*pixel; SAMPLE_COUNT]);
        for (i, sample) in samples.iter_mut().enumerate() {
            if mask & (1 << i) != 0 {
                *sample = color;
            }
        }
    }

    fn resolve(mut self) -> RgbaImage {
        for ((x, y), samples) in self.mixed {
            self.image.put_pixel(x, y, average(&samples));
        }
        self.image
    }
}

fn average(samples: &[Rgba<u8>; SAMPLE_COUNT]) -> Rgba<u8> {
    if samples.iter().all(|p| p == &samples[0]) {
        return samples[0];
    }
    let alpha: u32 = samples.iter().map(|p| u32::from(p[3])).sum();
    if alpha == 0 {
        return Rgba([0; 4]);
    }
    let mut color = [0; 4];
    // Average premultiplied colors, then return straight RGBA for PNG.
    for channel in 0..3 {
        let sum: u32 = samples
            .iter()
            .map(|p| u32::from(p[channel]) * u32::from(p[3]))
            .sum();
        color[channel] = ((sum + alpha / 2) / alpha) as u8;
    }
    color[3] = ((alpha + SAMPLE_COUNT as u32 / 2) / SAMPLE_COUNT as u32) as u8;
    Rgba(color)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::{color::GraphColorSet, config::GraphColorConfig, graph::image::CellWidthType};

    #[rstest]
    fn connection_masks_cache_shapes(
        #[values(CellWidthType::Double, CellWidthType::Single)] cell_width_type: CellWidthType,
    ) {
        let colors = GraphColorSet::new(&GraphColorConfig::default());
        let params = ImageParams::new(&colors, cell_width_type, true);
        let mut masks = Masks::new(&params);
        assert!(masks.diagonal_connections.is_empty());
        assert!(masks.curved_connections.is_empty());

        for style in [GraphStyle::Angular, GraphStyle::Curved] {
            for corner_type in [
                EdgeType::RightTop,
                EdgeType::RightBottom,
                EdgeType::LeftTop,
                EdgeType::LeftBottom,
            ] {
                for distance in [1, 2, 6] {
                    for offset in [0, 1, 3, 64] {
                        let (side_type, side_x, corner_x) = match corner_type {
                            EdgeType::RightTop | EdgeType::RightBottom => {
                                (EdgeType::Right, offset, offset + distance)
                            }
                            _ => (EdgeType::Left, offset + distance, offset),
                        };
                        let side = Edge::new(side_type, side_x, offset + 1);
                        let corner = Edge::new(corner_type, corner_x, offset + 1);
                        let cached = masks.connection_coverage(&side, &corner, &params, style);
                        let translated: Coverage = cached
                            .iter()
                            .map(|(&(x, y), &mask)| {
                                ((x + (offset * params.width as usize) as i32, y), mask)
                            })
                            .collect();
                        let direct = match style {
                            GraphStyle::Angular => diagonal_coverage(&side, &corner, &params),
                            GraphStyle::Curved => curved_coverage(&side, &corner, &params),
                            GraphStyle::Rounded => unreachable!(),
                        };
                        assert_eq!(translated, direct);
                    }
                }
            }
        }
        assert_eq!(masks.diagonal_connections.len(), 12);
        assert_eq!(masks.curved_connections.len(), 12);
    }

    #[test]
    fn coverage_preserves_color_and_combines_overlapping_samples() {
        let mut mask = Coverage::default();
        let bounds = [Point::new(0.0, 0.0), Point::new(1.0, 1.0)];
        sample_shape(&mut mask, bounds, |p| p.x < 0.5);
        let color = Rgba([200, 80, 40, 128]);
        let mut image = SampledImage::new(1, 1, Rgba([0; 4]));
        image.paint(&mask, 0, color);
        image.paint(&mask, 0, color);
        assert_eq!(*image.resolve().get_pixel(0, 0), Rgba([200, 80, 40, 64]));

        sample_shape(&mut mask, bounds, |p| p.x >= 0.5);
        assert_eq!(mask[&(0, 0)], FULL_COVERAGE);
        let mut image = SampledImage::new(1, 1, Rgba([0, 255, 0, 112]));
        image.paint(&mask, 0, color);
        assert_eq!(*image.resolve().get_pixel(0, 0), color);
    }

    #[test]
    fn adjacent_fill_and_outline_do_not_leave_a_transparent_seam() {
        let mut fill = Coverage::default();
        let bounds = [Point::new(0.0, 0.0), Point::new(1.0, 1.0)];
        sample_shape(&mut fill, bounds, |p| p.x < 0.5);
        let outline = Coverage::from_iter([((0, 0), FULL_COVERAGE & !fill[&(0, 0)])]);
        let mut image = SampledImage::new(1, 1, Rgba([0; 4]));
        image.paint(&fill, 0, Rgba([255, 0, 0, 255]));
        image.paint(&outline, 0, Rgba([255; 4]));
        assert_eq!(*image.resolve().get_pixel(0, 0), Rgba([255, 128, 128, 255]));
    }
}
