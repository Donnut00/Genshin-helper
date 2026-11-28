//! M-Map locate sanity guard: the player cannot move while the in-game map (`M`) is open, so a
//! position read from the map must agree with the last confident live-minimap fix. A locate that
//! contradicts it (other map, far away, other layer) is a false lock and must not replace the
//! tracker anchor or the web-map position.

use crate::locator::LocateResult;

/// Last confident live-minimap position (the player cannot move while the M-Map is open, so an
/// M-Map locate must agree with it).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiveMinimapFix {
    pub ts: f64,
    pub map_id: i32,
    pub world_x: f64,
    pub world_y: f64,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
}

/// A live fix older than this when the HUD is hidden (loading screen, long menu) is dropped.
pub const LIVE_FIX_MAX_PAUSE_S: f64 = 1.5;

/// Max world-unit distance between an M-Map locate and the live minimap fix to count as agreeing.
pub const MAP_M_LIVE_AGREE_DIST: f64 = 60.0;

/// Why an M-Map locate result contradicts the last confident live-minimap fix, if it does.
/// `None` when there is no live fix to compare with (minimap lost, relocating after a teleport,
/// cold start), in which case the M-Map locate stays the source of truth.
pub fn map_m_locate_conflict(live: Option<&LiveMinimapFix>, res: &LocateResult) -> Option<String> {
    let live = live?;
    let (Some(wx), Some(wy)) = (res.world_x, res.world_y) else {
        return None;
    };
    let mid = res.map_id.unwrap_or(2);
    if mid != live.map_id {
        return Some(format!("map {mid} vs live map {}", live.map_id));
    }
    let dist = (wx - live.world_x).hypot(wy - live.world_y);
    if dist > MAP_M_LIVE_AGREE_DIST {
        return Some(format!("{dist:.0}w from live minimap fix"));
    }
    if res.is_underground != live.is_underground
        || (live.is_underground && res.floor_id.is_some() && res.floor_id != live.floor_id)
    {
        return Some(format!(
            "layer ug={} floor={:?} vs live ug={} floor={:?}",
            res.is_underground, res.floor_id, live.is_underground, live.floor_id
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn res(map_id: i32, x: f64, y: f64, ug: bool, floor: Option<i32>) -> LocateResult {
        LocateResult {
            detected: true,
            has_world_coords: true,
            map_id: Some(map_id),
            map_name: None,
            area_id: None,
            area_name: None,
            world_x: Some(x),
            world_y: Some(y),
            lat: Some(y),
            lng: Some(x),
            pixel_x: 0.0,
            pixel_y: 0.0,
            heading: 0.0,
            scale: None,
            inliers_count: Some(4),
            rmse: None,
            is_underground: ug,
            in_game_is_underground: None,
            floor_idx: 0,
            total_floors: 1,
            active_floor_idx: 0,
            surface_idx: 0,
            floor_name: String::new(),
            floor_short: String::new(),
            hoyolab_floor_name: None,
            group_id: None,
            group_name: None,
            floor_id: floor,
            has_layers: ug,
            zoom_ratio_t: None,
            candidates: None,
            inliers: None,
            slider_res: None,
            region_text: None,
            target_map_id: None,
            target_area_id: None,
            slot_types: None,
            reason: None,
            debug_included: false,
        }
    }

    fn live(ug: bool, floor: Option<i32>) -> LiveMinimapFix {
        LiveMinimapFix {
            ts: 10.0,
            map_id: 2,
            world_x: 1000.0,
            world_y: -500.0,
            is_underground: ug,
            floor_id: floor,
        }
    }

    #[test]
    fn agreeing_locate_passes_and_no_live_fix_never_blocks() {
        assert_eq!(
            map_m_locate_conflict(
                Some(&live(false, None)),
                &res(2, 1030.0, -480.0, false, None)
            ),
            None
        );
        assert_eq!(
            map_m_locate_conflict(
                Some(&live(true, Some(7))),
                &res(2, 1000.0, -500.0, true, Some(7))
            ),
            None
        );
        // Floor unknown on the M-Map side is not a contradiction.
        assert_eq!(
            map_m_locate_conflict(
                Some(&live(true, Some(7))),
                &res(2, 1000.0, -500.0, true, None)
            ),
            None
        );
        // No live fix (lost / relocating after a teleport): the M-Map locate is trusted.
        assert_eq!(
            map_m_locate_conflict(None, &res(40, 9000.0, 9000.0, true, Some(1))),
            None
        );
    }

    #[test]
    fn false_locks_are_rejected() {
        let l = live(true, Some(7));
        assert!(
            map_m_locate_conflict(Some(&l), &res(40, 1000.0, -500.0, true, Some(7))).is_some(),
            "other map"
        );
        assert!(
            map_m_locate_conflict(Some(&l), &res(2, 1500.0, -500.0, true, Some(7))).is_some(),
            "far away"
        );
        assert!(
            map_m_locate_conflict(Some(&l), &res(2, 1000.0, -500.0, false, None)).is_some(),
            "surface vs cave"
        );
        assert!(
            map_m_locate_conflict(Some(&l), &res(2, 1000.0, -500.0, true, Some(8))).is_some(),
            "other floor"
        );
        assert!(
            map_m_locate_conflict(
                Some(&live(false, None)),
                &res(2, 1000.0, -500.0, true, Some(3))
            )
            .is_some()
        );
    }
}
