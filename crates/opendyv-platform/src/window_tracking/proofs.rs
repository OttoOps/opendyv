use super::WindowRect;

fn any_rect() -> WindowRect {
    WindowRect { x: kani::any(), y: kani::any(), width: kani::any(), height: kani::any() }
}

#[kani::proof]
fn contains_half_open() {
    let rect = any_rect();
    let (x, y): (i32, i32) = (kani::any(), kani::any());
    let dx = i64::from(x) - i64::from(rect.x);
    let dy = i64::from(y) - i64::from(rect.y);
    let hit = rect.contains(x, y);
    assert_eq!(hit, (0..i64::from(rect.width)).contains(&dx) && (0..i64::from(rect.height)).contains(&dy));

    kani::cover!(hit && rect.x == i32::MIN && rect.y == i32::MAX, "extreme origin");
    kani::cover!(rect.width == 0 && rect.height > 0 && dx == 0 && dy == 0 && !hit, "zero width at origin");
    kani::cover!(
        dx == i64::from(u32::MAX) && rect.width == u32::MAX && dy == 0 && rect.height > 0 && !hit,
        "exclusive right edge"
    );
}

fn common_span(a: i32, a_len: u32, b: i32, b_len: u32) -> (i32, u32) {
    let (start, earlier_len, later_len) = if a <= b { (b, a_len, b_len) } else { (a, b_len, a_len) };
    let remaining = earlier_len.saturating_sub(a.abs_diff(b));
    (start, remaining.min(later_len))
}

#[kani::proof]
fn intersection_is_exact() {
    let (a, b) = (any_rect(), any_rect());
    let (x, width) = common_span(a.x, a.width, b.x, b.width);
    let (y, height) = common_span(a.y, a.height, b.y, b.height);
    let clipped = a.intersection(&b);
    let expected = (width != 0 && height != 0).then_some(WindowRect { x, y, width, height });
    assert_eq!(clipped, expected);

    kani::cover!(width == 1 && height == 1 && clipped.is_some(), "one pixel");
    kani::cover!(width == u32::MAX && height == u32::MAX && clipped.is_some(), "maximum extents");
    kani::cover!(
        a.width > 0
            && b.width > 0
            && i64::from(a.x) + i64::from(a.width) == i64::from(b.x)
            && height > 0
            && clipped.is_none(),
        "touching edges"
    );
}
