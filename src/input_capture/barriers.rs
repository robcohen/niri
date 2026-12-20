//! Barrier and zone geometry for the InputCapture session.

use smithay::utils::{Logical, Point};

use crate::backend::IpcOutputMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Zone {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BarrierSide {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PointerBarrier {
    pub(crate) id: u32,
    pub(crate) side: BarrierSide,
    pub(crate) x1: i32,
    pub(crate) y1: i32,
    pub(crate) x2: i32,
    pub(crate) y2: i32,
}

pub(super) fn zones_from_ipc_outputs(ipc_outputs: &IpcOutputMap) -> Vec<Zone> {
    let mut zones: Vec<Zone> = ipc_outputs
        .values()
        .filter_map(|output| {
            let logical = output.logical?;
            Some(Zone {
                x: logical.x,
                y: logical.y,
                width: logical.width as i32,
                height: logical.height as i32,
            })
        })
        .collect();
    zones.sort_by_key(|zone| (zone.y, zone.x));
    zones
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineAdjacency {
    None,
    Overlap,
    Contained,
    Partial,
}

fn barrier_adjacency(zone: Zone, x1: i32, y1: i32, x2: i32, y2: i32) -> LineAdjacency {
    let x_min = x1.min(x2);
    let x_max = x1.max(x2);
    let y_min = y1.min(y2);
    let y_max = y1.max(y2);

    if x1 == x2 {
        let x = x1;
        if x < zone.x || x > zone.x + zone.width {
            return LineAdjacency::None;
        }
        if y_max < zone.y || y_min >= zone.y + zone.height {
            return LineAdjacency::None;
        }
        if zone.x + zone.width == x || zone.x == x {
            if y_max > zone.y + zone.height || y_min < zone.y {
                LineAdjacency::Partial
            } else {
                LineAdjacency::Contained
            }
        } else {
            LineAdjacency::Overlap
        }
    } else if y1 == y2 {
        let y = y1;
        if y < zone.y || y > zone.y + zone.height {
            return LineAdjacency::None;
        }
        if x_max < zone.x || x_min >= zone.x + zone.width {
            return LineAdjacency::None;
        }
        if zone.y + zone.height == y || zone.y == y {
            if x_max > zone.x + zone.width || x_min < zone.x {
                LineAdjacency::Partial
            } else {
                LineAdjacency::Contained
            }
        } else {
            LineAdjacency::Overlap
        }
    } else {
        LineAdjacency::None
    }
}

pub(crate) fn check_barrier(
    zones: &[Zone],
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
) -> Result<BarrierSide, String> {
    if x1 != x2 && y1 != y2 {
        return Err("Barrier coordinates not axis aligned".to_owned());
    }
    if x1 == x2 && y1 == y2 {
        return Err("Barrier cannot be a singularity".to_owned());
    }

    let mut found: Option<(Zone, BarrierSide)> = None;
    for &zone in zones {
        match barrier_adjacency(zone, x1, y1, x2, y2) {
            LineAdjacency::None => {}
            LineAdjacency::Contained => {
                if found.is_some() {
                    return Err("Adjacent to multiple monitor edges".to_owned());
                }
                let side = if x1 == x2 {
                    if x1 == zone.x {
                        BarrierSide::Left
                    } else {
                        BarrierSide::Right
                    }
                } else if y1 == zone.y {
                    BarrierSide::Top
                } else {
                    BarrierSide::Bottom
                };
                found = Some((zone, side));
            }
            LineAdjacency::Overlap => {
                return Err("Line overlaps with monitor region".to_owned());
            }
            LineAdjacency::Partial => {
                return Err("Line partially with monitor region".to_owned());
            }
        }
    }

    found
        .map(|(_, side)| side)
        .ok_or_else(|| "Barrier is not adjacent to any monitor".to_owned())
}

pub(crate) fn barrier_hit(
    barrier: &PointerBarrier,
    old: Point<f64, Logical>,
    new: Point<f64, Logical>,
) -> bool {
    // Niri clamps the pointer to [x, x + width - 1], so a barrier on the
    // right/bottom edge lives one pixel outside the last addressable position.
    let (min_x, max_x) = (barrier.x1.min(barrier.x2), barrier.x1.max(barrier.x2));
    let (min_y, max_y) = (barrier.y1.min(barrier.y2), barrier.y1.max(barrier.y2));

    match barrier.side {
        BarrierSide::Left => {
            old.x >= barrier.x1 as f64
                && new.x < barrier.x1 as f64
                && old.y >= min_y as f64
                && old.y <= max_y as f64
        }
        BarrierSide::Right => {
            let max_inside = barrier.x1 as f64 - 1.0;
            old.x <= max_inside
                && new.x > max_inside
                && old.y >= min_y as f64
                && old.y <= max_y as f64
        }
        BarrierSide::Top => {
            old.y >= barrier.y1 as f64
                && new.y < barrier.y1 as f64
                && old.x >= min_x as f64
                && old.x <= max_x as f64
        }
        BarrierSide::Bottom => {
            let max_inside = barrier.y1 as f64 - 1.0;
            old.y <= max_inside
                && new.y > max_inside
                && old.x >= min_x as f64
                && old.x <= max_x as f64
        }
    }
}
