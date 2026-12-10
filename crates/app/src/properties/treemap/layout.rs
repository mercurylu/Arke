//! Split rectangles along their longer edge, keeping tile areas proportional to their sizes.

#[derive(Clone, Copy)]
pub(super) struct Rect {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) w: f32,
    pub(super) h: f32,
}

pub(super) fn rectangles(weights: &[u64], width: f32, height: f32) -> Vec<Rect> {
    let mut output = Vec::with_capacity(weights.len());
    if !weights.is_empty() {
        split(
            weights,
            Rect {
                x: 0.,
                y: 0.,
                w: width,
                h: height,
            },
            &mut output,
        );
    }
    output
}

fn split(weights: &[u64], area: Rect, output: &mut Vec<Rect>) {
    if weights.len() == 1 {
        output.push(area);
        return;
    }
    let total: f64 = weights.iter().map(|&bytes| bytes as f64).sum();
    let mut first = weights[0] as f64;
    let mut at = 1;
    while at < weights.len() - 1 {
        let next = first + weights[at] as f64;
        if (total / 2. - next).abs() >= (total / 2. - first).abs() {
            break;
        }
        first = next;
        at += 1;
    }
    let share = (first / total) as f32;
    let (left, right) = if area.w >= area.h {
        let w = area.w * share;
        (
            Rect { w, ..area },
            Rect {
                x: area.x + w,
                w: area.w - w,
                ..area
            },
        )
    } else {
        let h = area.h * share;
        (
            Rect { h, ..area },
            Rect {
                y: area.y + h,
                h: area.h - h,
                ..area
            },
        )
    };
    split(&weights[..at], left, output);
    split(&weights[at..], right, output);
}

#[cfg(test)]
mod tests {
    use super::rectangles;

    #[test]
    fn rectangle_area_matches_space_used() {
        let map = rectangles(&[72, 12, 9, 7], 800., 450.);
        assert_eq!(map.len(), 4);
        for (tile, expected) in map.iter().zip([0.72, 0.12, 0.09, 0.07]) {
            assert!((tile.w * tile.h / (800. * 450.) - expected).abs() < 0.00001);
            assert!(tile.x >= 0. && tile.x + tile.w <= 800.01);
            assert!(tile.y >= 0. && tile.y + tile.h <= 450.01);
        }
        assert!(rectangles(&[], 800., 450.).is_empty());
    }
}
