/// A straight path between two points, which `t` walks from 0 at `from` to 1 at `to`. A path whose
/// ends coincide is a single point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Segment {
    from: (f64, f64),
    to: (f64, f64),
}

/// A closed box, as `[x0, y0, x1, y1]`.
pub(crate) type Bounds = [f64; 4];

impl Segment {
    pub(crate) fn new(from: (f64, f64), to: (f64, f64)) -> Self {
        Self { from, to }
    }

    pub(crate) fn map(self, f: impl Fn((f64, f64)) -> (f64, f64)) -> Self {
        Self { from: f(self.from), to: f(self.to) }
    }

    /// The span of `t` over which the path lies inside the closed box, or `None` when it misses.
    pub(crate) fn clip(&self, [x0, y0, x1, y1]: Bounds) -> Option<(f64, f64)> {
        let (dx, dy) = (self.to.0 - self.from.0, self.to.1 - self.from.1);
        let (mut enter, mut leave) = (0.0_f64, 1.0_f64);
        for (p, q) in [(-dx, self.from.0 - x0), (dx, x1 - self.from.0), (-dy, self.from.1 - y0), (dy, y1 - self.from.1)]
        {
            if p == 0.0 {
                if q < 0.0 {
                    return None;
                }
                continue;
            }
            let r = q / p;
            if p < 0.0 {
                enter = enter.max(r);
            } else {
                leave = leave.min(r);
            }
            if enter > leave {
                return None;
            }
        }
        Some((enter, leave))
    }

    /// Whether the boxes together hold the whole stretch of the path from `span.0` to `span.1`.
    pub(crate) fn covered_by(&self, span: (f64, f64), boxes: impl IntoIterator<Item = Bounds>) -> bool {
        let mut pieces: Vec<(f64, f64)> = boxes.into_iter().filter_map(|bounds| self.clip(bounds)).collect();
        pieces.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut reached = span.0;
        for (enter, leave) in pieces {
            if enter > reached {
                break;
            }
            reached = reached.max(leave);
        }
        reached >= span.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_point_is_inside_a_closed_box_up_to_its_edges() {
        let inside = Segment::new((2.0, 3.0), (2.0, 3.0));
        assert_eq!(inside.clip([2.0, 3.0, 4.0, 5.0]), Some((0.0, 1.0)));
        assert_eq!(inside.clip([2.5, 0.0, 4.0, 5.0]), None);
    }

    #[test]
    fn a_path_through_a_box_reports_where_it_enters_and_leaves() {
        let path = Segment::new((0.0, 1.0), (10.0, 1.0));
        assert_eq!(path.clip([4.0, 0.0, 6.0, 2.0]), Some((0.4, 0.6)));
        assert_eq!(path.clip([4.0, 2.5, 6.0, 4.0]), None);
        let diagonal = Segment::new((0.0, 0.0), (10.0, 10.0));
        assert!(diagonal.clip([4.0, 4.0, 5.0, 5.0]).is_some());
        assert!(diagonal.clip([6.0, 0.0, 9.0, 3.0]).is_none());
    }

    #[test]
    fn coverage_needs_the_boxes_to_leave_no_gap() {
        let path = Segment::new((0.5, 0.5), (19.5, 0.5));
        assert!(path.covered_by((0.0, 1.0), [[0.0, 0.0, 10.0, 1.0], [10.0, 0.0, 20.0, 1.0]]));
        assert!(!path.covered_by((0.0, 1.0), [[0.0, 0.0, 9.0, 1.0], [10.0, 0.0, 20.0, 1.0]]));
        assert!(!path.covered_by((0.0, 1.0), [[0.0, 0.0, 10.0, 1.0]]));
        assert!(path.covered_by((0.0, 0.5), [[0.0, 0.0, 10.0, 1.0]]));
    }
}
