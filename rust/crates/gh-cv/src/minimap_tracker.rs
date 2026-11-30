//! Hybrid minimap local tracker, 4-state FSM, 2-zoom/floor hysteresis, Paimon auto-bootstrap,
//! Follow-View `-theta_mm_to_ref`, bounded `phaseCorrelate`, and daemon worker (`src/minimap_tracker.py`).

use crate::global_relocator::{TeyvatGlobalRelocator, VoteBins};
use crate::heading360::{
    CONE_STATIC_SECTOR_TOP3_THRESH, CameraHeadingFuser, CircularAngleSmoother, FuserSource,
    InnerConeSectorGrid, extract_camera_view_cone_with_prior, extract_player_arrow_360,
    has_non_opaque_alpha, inner_cone_sector_profile, inner_cone_sector_top3_diff,
    shortest_angle_delta, wrap_angle_360,
};
use crate::image_io::DecodedImage;
use crate::ops::color::{bgr_px_to_gray, bgr_to_gray, bgr_to_hsv, frame_view_to_array3};
use crate::ops::filters::clahe_u8;
use crate::ops::flann::{bf_knn_match_l2, lowe_ratio_filter};
use crate::ops::morph::{
    draw_filled_circle_f32, draw_filled_ellipse_sector_f32, draw_filled_ellipse_sector_u8,
};
use crate::ops::ncc::{
    fft2d_c64, match_template_f32, match_template_masked_f32, match_template_masked_u8,
    min_max_loc_f32, next_smooth_fft_len, plan_fft_pair_f64,
};
use crate::ops::orb::{OrbExtractor, OrbParams, bf_knn_match_hamming};
use crate::ops::phase_correlate::create_hanning_window;
use crate::ops::ransac_similarity::estimate_affine_partial_2d_ransac;
use crate::ops::resize::{resize_f32, resize_u8, resize_u8_hwc};
use crate::ops::sift::SiftExtractor;
use rayon::prelude::*;
use crate::ops::sobel::sobel_magnitude_u8_f32;
use crate::ops::warp::{get_rotation_matrix_2d, invert_affine_transform, warp_affine_u8};
use crate::ops::{BorderMode, CvError, CvResult, Interpolation, KeyPoint, TemplateMatchMode};
use crate::tile_cache::{
    LruTerrainTileCache, OverlayBounds, extract_underground_patch_gray, overlay_bytes_to_gray,
};
use gh_core::frame::{FrameView, PixelFormat, RectI32};
use gh_core::multimap::{FloorOverlayRecord, MultimapDb};
use gh_core::npz::{NpyArray, NpyData, NpzArchive};
use gh_core::traits::UndergroundOverlaySource;
use gh_core::ui_layout::{
    PAIMON_RECT_DESKTOP_1080P, PAIMON_RECT_GAMEPAD_1080P, UiLayout, compute_ui_layout,
    detect_hdr_clipping,
};
use ndarray::{Array2, Array3, ArrayView2, ArrayView3, s};
use rustfft::num_complex::Complex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const STATE_LOST: &str = "LOST";
pub const STATE_ACQUIRING: &str = "ACQUIRING";
pub const STATE_TRACKING: &str = "TRACKING";
pub const STATE_RELOCATING: &str = "RELOCATING";

pub const MODE_LOCK_DIRECTION: &str = "lock_direction";
pub const MODE_FOLLOW_VIEW: &str = "follow_view";

pub const ZOOM_OPEN_WORLD: &str = "open_world";
pub const ZOOM_CITY: &str = "city";

/// Measured Genshin cyan player-arrow rotation pivot in 1920x1080 Unity CanvasScaler
/// continuous pixel-edge coordinates (calibrated across 427 real 1440p frames at 0.31 px
/// median residual plus 5 Natlan 1440p captures). `MINIMAP_RECT_DESKTOP_1080P` center is
/// `(168.0, 124.0)`, while the true arrow pivot sits at `(168.0, 124.70)`; integer rect
/// rounding at 1440p shifts the crop center an additional `+0.50 px` in X.
pub const MINIMAP_PIVOT_DESKTOP_1080P: (f64, f64) = (168.0, 124.70);
/// Consecutive layout detections needed before flipping the HUD layout (avoids flicker).
const GAMEPAD_LAYOUT_VOTES_TO_SWITCH: u8 = 3;
/// The controller HUD draws Paimon and the minimap ~16.5% smaller than keyboard/mouse
/// (minimap 182 vs 218 px @1080p), so the Paimon template must also be matched at this scale.
const GAMEPAD_HUD_SCALE: f64 = 182.0 / 218.0;
/// Paimon search height (canvas px @1080p). `paimon_maybe_rect` (10% = 108 px) barely reaches the
/// controller Paimon (bottom edge ≈ 106 px), leaving no room for the scaled template or drift.
const PAIMON_SEARCH_H_1080: f64 = 132.0;
/// Underground teleport waypoints tested per tracking step while relocating.
const UG_WAYPOINT_PROBES_PER_STEP: usize = 4;
/// Underground teleport waypoints tested per step on a cold start (no position to protect and
/// no ranking hint, so the whole list should be covered within a few seconds).
const UG_WAYPOINT_PROBES_PER_STEP_COLD: usize = 16;
/// SIFT inliers needed for an underground-waypoint hit (confirmed on a second frame).
const UG_WAYPOINT_MIN_INLIERS: usize = 12;
/// Candidates scored per step while verifying a hit against every underground waypoint.
const UG_WAYPOINT_SCAN_PER_STEP: usize = 24;
/// A verified hit must beat the best disagreeing candidate by this ratio and margin (floors with
/// similar layouts in other regions, e.g. two "L5" mansion floors, must not be confused).
const UG_WAYPOINT_MIN_RATIO: f64 = 1.6;
const UG_WAYPOINT_MIN_MARGIN: usize = 6;
/// Search radius (world units) around an underground waypoint: teleports land next to it.
const UG_WAYPOINT_MAX_DIST: f64 = 90.0;
/// Max consecutive retry ticks with zero newly downloaded overlays before concluding missing
/// overlays are genuinely unavailable (offline / HTTP 404).
const UG_WAYPOINT_PENDING_MAX_STALL: usize = 8;
/// Higher inlier floor required if any rival overlay remained uncached after retries.
const UG_WAYPOINT_UNVERIFIED_MIN_INLIERS: usize = 24;
/// Paimon score above which the other HUD scale is not tried.
const PAIMON_CONFIDENT_SCORE: f64 = 0.80;
/// Minimum circular-border score gap between the two HUD layouts for a layout decision.
const LAYOUT_BORDER_MARGIN: f64 = 0.12;
/// Seconds with the minimap clearly visible but the Paimon template never matching before the
/// template is treated as stale/corrupt, discarded and re-bootstrapped.
const PAIMON_STALE_TEMPLATE_SECS: f64 = 10.0;
pub const MINIMAP_PIVOT_GAMEPAD_1080P: (f64, f64) = (208.0, 136.0);

/// Dual-space phase-correlate keyframe promotion threshold (in phase-grid pixels).
/// Smaller shifts keep correlating against the locked keyframe to prevent cumulative
/// frame-to-frame sub-pixel rounding drift across water/desert stretches.
const PHASE_KEYFRAME_STEP_PX: f64 = 2.5;
const PHASE_KEYFRAME_MIN_PROMOTE_RESP: f64 = 0.22;
const PHASE_KEYFRAME_MIN_PROMOTE_PSR: f64 = 6.0;
const PHASE_KEYFRAME_MIN_PROMOTE_RATIO: f64 = 1.60;
const PHASE_MIN_PATCH_STD: f64 = 1.5;
const PHASE_PEAK_MIN_PSR: f64 = 4.8;
const PHASE_PEAK_MIN_RATIO: f64 = 1.35;
const PHASE_PEAK_EXCLUSION_RADIUS: usize = 5;

#[derive(Debug, Clone, Copy)]
struct PhaseCorrelatePeak {
    dx: f64,
    dy: f64,
    response: f64,
    psr: f64,
    peak_to_second_ratio: f64,
}

#[derive(Debug, Clone, Copy)]
struct PhaseFallbackEstimate {
    world_x: f64,
    world_y: f64,
    confidence: f64,
    should_promote: bool,
}

fn patch_mean_std_f32(patch: ArrayView2<'_, f32>) -> Option<(f64, f64)> {
    let n = patch.len();
    if n == 0 {
        return None;
    }
    let mut sum = 0.0f64;
    let mut sq_sum = 0.0f64;
    for &v in patch.iter() {
        let x = v as f64;
        if !x.is_finite() {
            return None;
        }
        sum += x;
        sq_sum += x * x;
    }
    let nf = n as f64;
    let mean = sum / nf;
    let var = (sq_sum / nf - mean * mean).max(0.0);
    Some((mean, var.sqrt()))
}

/// Zero-mean windowed 2D FFT phase correlation with peak sharpness metrics (PSR + 2x2
/// peak-to-second-peak ratio) so flat, noisy, periodic, or multi-modal shifts are vetoed.
fn phase_correlate_with_peak_quality(
    src1: ArrayView2<'_, f32>,
    src2: ArrayView2<'_, f32>,
    window: Option<ArrayView2<'_, f32>>,
) -> Option<PhaseCorrelatePeak> {
    let (h, w) = src1.dim();
    if h < 16 || w < 16 || src2.dim() != (h, w) {
        return None;
    }
    if let Some(win) = window
        && win.dim() != (h, w)
    {
        return None;
    }
    let (m1, std1) = patch_mean_std_f32(src1)?;
    let (m2, std2) = patch_mean_std_f32(src2)?;
    if std1 < PHASE_MIN_PATCH_STD || std2 < PHASE_MIN_PATCH_STD {
        return None;
    }

    let fh = next_smooth_fft_len(h);
    let fw = next_smooth_fft_len(w);
    let (row_fwd, row_inv) = plan_fft_pair_f64(fw);
    let (col_fwd, col_inv) = plan_fft_pair_f64(fh);

    let mut fa = vec![Complex::new(0.0, 0.0); fh * fw];
    let mut fb = vec![Complex::new(0.0, 0.0); fh * fw];
    for y in 0..h {
        let fa_r = &mut fa[y * fw..y * fw + w];
        let fb_r = &mut fb[y * fw..y * fw + w];
        for x in 0..w {
            let wt = window.map_or(1.0, |win| win[[y, x]] as f64);
            fa_r[x].re = (src1[[y, x]] as f64 - m1) * wt;
            fb_r[x].re = (src2[[y, x]] as f64 - m2) * wt;
        }
    }

    fft2d_c64(&mut fa, fh, fw, &row_fwd, &col_fwd);
    fft2d_c64(&mut fb, fh, fw, &row_fwd, &col_fwd);

    let mut max_mag = 0.0f64;
    let mut mag_sq_sum = 0.0f64;
    for (va, vb) in fa.iter_mut().zip(fb.iter()) {
        let p = *vb * va.conj();
        let mag = p.norm();
        if !mag.is_finite() {
            return None;
        }
        *va = p;
        if mag > max_mag {
            max_mag = mag;
        }
        mag_sq_sum += mag * mag;
    }
    if max_mag <= 1e-15 {
        return None;
    }
    // Wiener-regularized phase whitening (`GCC-PHAT` with RMS spectral floor): preserves sharp
    // broadband correlation peaks on real terrain while preventing tiny Hann-window spectral
    // leakage tails (~1e-4..1e-6 * max) between discrete harmonics of periodic patterns from
    // being amplified to unit magnitude and fabricating a false unique peak.
    let rms_mag = (mag_sq_sum / ((fh * fw) as f64)).sqrt();
    let reg = (0.10 * rms_mag).max(1e-15);
    let mut weight_sum = 0.0f64;
    for va in &mut fa {
        let mag = va.norm();
        if mag > 1e-15 {
            let denom = mag + reg;
            *va /= denom;
            weight_sum += mag / denom;
        } else {
            *va = Complex::new(0.0, 0.0);
        }
    }
    if !weight_sum.is_finite() || weight_sum <= 1.0 {
        return None;
    }

    fft2d_c64(&mut fa, fh, fw, &row_inv, &col_inv);

    // Normalize by active spectral weight so true in-band phase coherence stays on the [0, 1]
    // scale for both smooth and broadband terrain while keeping PSR and peak_to_second_ratio
    // exact for periodic-pattern ambiguity vetoing.
    let norm = 1.0 / (weight_sum + 16.0);
    let hy = fh / 2;
    let hx = fw / 2;
    let mut shifted = vec![0.0f64; fh * fw];
    let mut max_val = f64::NEG_INFINITY;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..fh {
        let sy = (y + hy) % fh;
        for x in 0..fw {
            let sx = (x + hx) % fw;
            let v = fa[y * fw + x].re * norm;
            if !v.is_finite() {
                return None;
            }
            shifted[sy * fw + sx] = v;
            if v > max_val {
                max_val = v;
                max_x = sx;
                max_y = sy;
            }
        }
    }
    if !max_val.is_finite() || max_val <= 0.0 {
        return None;
    }

    let x0 = max_x.saturating_sub(2);
    let x1 = (max_x + 2).min(fw - 1);
    let y0 = max_y.saturating_sub(2);
    let y1 = (max_y + 2).min(fh - 1);
    let mut m00 = 0.0f64;
    let mut m10 = 0.0f64;
    let mut m01 = 0.0f64;
    for y in y0..=y1 {
        for x in x0..=x1 {
            let v = shifted[y * fw + x];
            m00 += v;
            m10 += (x as f64) * v;
            m01 += (y as f64) * v;
        }
    }
    if !m00.is_finite() || m00 <= 1e-12 {
        return None;
    }
    let dx = m10 / m00 - hx as f64;
    let dy = m01 / m00 - hy as f64;
    if !dx.is_finite() || !dy.is_finite() {
        return None;
    }

    let box2x2 = |bx: usize, by: usize| -> f64 {
        let bx1 = (bx + 1) % fw;
        let by1 = (by + 1) % fh;
        shifted[by * fw + bx]
            + shifted[by * fw + bx1]
            + shifted[by1 * fw + bx]
            + shifted[by1 * fw + bx1]
    };
    let mx_prev = (max_x + fw - 1) % fw;
    let my_prev = (max_y + fh - 1) % fh;
    let main_2x2 = box2x2(mx_prev, my_prev)
        .max(box2x2(max_x, my_prev))
        .max(box2x2(mx_prev, max_y))
        .max(box2x2(max_x, max_y));

    let mut side_sum = 0.0f64;
    let mut side_sq = 0.0f64;
    let mut side_cnt = 0usize;
    let mut second_2x2 = f64::NEG_INFINITY;
    for y in 0..fh {
        let dy_lin = y.abs_diff(max_y);
        let dy_tor = dy_lin.min(fh - dy_lin);
        for x in 0..fw {
            let dx_lin = x.abs_diff(max_x);
            let dx_tor = dx_lin.min(fw - dx_lin);
            if dx_tor <= PHASE_PEAK_EXCLUSION_RADIUS && dy_tor <= PHASE_PEAK_EXCLUSION_RADIUS {
                continue;
            }
            let v = shifted[y * fw + x];
            side_sum += v;
            side_sq += v * v;
            side_cnt += 1;
            let b2 = box2x2(x, y);
            if b2 > second_2x2 {
                second_2x2 = b2;
            }
        }
    }
    if side_cnt < 16 {
        return None;
    }
    let side_n = side_cnt as f64;
    let mu_side = side_sum / side_n;
    let sigma_side = (side_sq / side_n - mu_side * mu_side).max(0.0).sqrt();
    let psr = if sigma_side > 1e-12 {
        (max_val - mu_side) / sigma_side
    } else {
        f64::INFINITY
    };
    let peak_to_second_ratio = if second_2x2 > 1e-12 {
        main_2x2 / second_2x2
    } else if main_2x2 > 1e-12 {
        f64::INFINITY
    } else {
        0.0
    };

    Some(PhaseCorrelatePeak {
        dx,
        dy,
        response: m00,
        psr,
        peak_to_second_ratio,
    })
}

pub type GlobalLocatorFn =
    Box<dyn Fn(ArrayView3<'_, u8>, Option<i32>) -> Option<(i32, f64, f64, f64)> + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TrackerState {
    #[default]
    Lost,
    Acquiring,
    Tracking,
    Relocating,
}

impl TrackerState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lost => STATE_LOST,
            Self::Acquiring => STATE_ACQUIRING,
            Self::Tracking => STATE_TRACKING,
            Self::Relocating => STATE_RELOCATING,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum MinimapMode {
    #[default]
    LockDirection,
    FollowView,
}

impl MinimapMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LockDirection => MODE_LOCK_DIRECTION,
            Self::FollowView => MODE_FOLLOW_VIEW,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ZoomRegime {
    #[default]
    OpenWorld,
    City,
}

impl ZoomRegime {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenWorld => ZOOM_OPEN_WORLD,
            Self::City => ZOOM_CITY,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MinimapTrackerConfig {
    pub min_confidence: f64,
    pub acquire_hits: usize,
    pub relocate_hits: usize,
    pub candidate_radius_world: f64,
    pub max_speed_world_per_second: f64,
    pub jump_margin_world: f64,
    pub smoothing_alpha: f64,
    pub lost_timeout_seconds: f64,

    pub open_world_span_world: float_or_f64!(),
    pub city_span_world: f64,
    pub open_world_patch_px_per_unit: f64,
    pub city_patch_px_per_unit: f64,
    pub search_radius_open_world: f64,
    pub search_radius_city: f64,
    pub match_downscale: f64,

    pub annulus_inner_ratio: f64,
    pub annulus_outer_ratio: f64,

    pub zoom_switch_min_corr: f64,
    pub zoom_switch_margin: f64,
    pub zoom_switch_consecutive_wins: usize,

    pub follow_view_cam_pin_deg: f64,
    pub follow_view_unlock_deg: f64,
    pub follow_view_min_map_rot_deg: f64,
    pub follow_view_min_inliers: usize,

    pub template_min_corr: f64,
    pub phase_min_response: f64,
    pub phase_max_shift_frac: f64,
    pub max_phase_fallback_frames: usize,

    pub floor_switch_margin: f64,
    pub floor_switch_min_score: f64,
    pub floor_switch_consecutive_wins: usize,

    pub gate_min_std: f64,
    pub gate_stationary_diff: f64,
    pub gate_cone_change_diff: f64,
    pub gate_border_coherence: f64,

    pub sift_min_inliers: usize,
    pub sobel_min_corr: f64,
    pub paimon_thresh: f64,
    pub broadcast_min_sift_inliers: usize,
    pub broadcast_min_sobel_corr: f64,
    pub enable_z0_city: bool,
    pub enable_auto_layer: bool,
    pub enable_relocating_guard: bool,
    pub enable_interframe_sobel: bool,
    pub interframe_sobel_k: usize,
    pub interframe_sobel_min_corr: f64,
    pub enable_global_relocate: bool,
    pub hold_on_phase_exhausted: bool,
    pub arrow_gate_change_diff: f64,
    pub enable_kalman_filter: bool,
    pub enable_coarse_to_fine_sobel: bool,
    pub enable_stationary_settle: bool,
    pub enable_subpixel_pivot: bool,
}

macro_rules! float_or_f64 {
    () => {
        f64
    };
}
use float_or_f64;

impl Default for MinimapTrackerConfig {
    fn default() -> Self {
        Self {
            min_confidence: 0.45,
            acquire_hits: 2,
            relocate_hits: 3,
            candidate_radius_world: 35.0,
            max_speed_world_per_second: 120.0,
            jump_margin_world: 25.0,
            smoothing_alpha: 0.4,
            lost_timeout_seconds: 1.5,

            open_world_span_world: 360.0,
            city_span_world: 120.0,
            open_world_patch_px_per_unit: 0.5,
            city_patch_px_per_unit: 1.0,
            search_radius_open_world: 96.0,
            search_radius_city: 48.0,
            match_downscale: 0.5,

            annulus_inner_ratio: 0.20,
            annulus_outer_ratio: 0.85,

            zoom_switch_min_corr: 0.72,
            zoom_switch_margin: 0.08,
            zoom_switch_consecutive_wins: 2,

            follow_view_cam_pin_deg: 12.0,
            follow_view_unlock_deg: 16.0,
            follow_view_min_map_rot_deg: 8.0,
            follow_view_min_inliers: 8,

            template_min_corr: 0.45,
            phase_min_response: 0.15,
            phase_max_shift_frac: 0.25,
            max_phase_fallback_frames: 5,

            floor_switch_margin: 0.08,
            floor_switch_min_score: 0.25,
            floor_switch_consecutive_wins: 3,

            gate_min_std: 12.0,
            gate_stationary_diff: 1.2,
            gate_cone_change_diff: 0.15,
            gate_border_coherence: 0.42,

            sift_min_inliers: 6,
            sobel_min_corr: 0.34,
            paimon_thresh: 0.56,
            broadcast_min_sift_inliers: 6,
            broadcast_min_sobel_corr: 0.38,
            enable_z0_city: true,
            enable_auto_layer: true,
            enable_relocating_guard: true,
            enable_interframe_sobel: true,
            interframe_sobel_k: 3,
            interframe_sobel_min_corr: 0.38,
            enable_global_relocate: true,
            hold_on_phase_exhausted: false,
            arrow_gate_change_diff: 1.8,
            enable_kalman_filter: false,
            enable_coarse_to_fine_sobel: true,
            enable_stationary_settle: false,
            enable_subpixel_pivot: false,
        }
    }
}

impl MinimapTrackerConfig {
    pub fn production_defaults() -> Self {
        Self {
            gate_border_coherence: 0.22,
            template_min_corr: 0.34,
            min_confidence: 0.34,
            relocate_hits: 2,
            candidate_radius_world: 40.0,
            lost_timeout_seconds: 12.0,
            max_phase_fallback_frames: 12,
            max_speed_world_per_second: 135.0,
            jump_margin_world: 30.0,
            smoothing_alpha: 0.55,
            open_world_span_world: 363.6,
            hold_on_phase_exhausted: true,
            enable_kalman_filter: false,
            enable_coarse_to_fine_sobel: false,
            enable_stationary_settle: false,
            enable_subpixel_pivot: true,
            ..Self::default()
        }
    }

    pub fn validate(&self) -> CvResult<()> {
        if !(self.smoothing_alpha > 0.0 && self.smoothing_alpha <= 1.0) {
            return Err(CvError::InvalidArgument(format!(
                "smoothing_alpha must be in (0, 1], got {}",
                self.smoothing_alpha
            )));
        }
        if self.acquire_hits < 1 || self.relocate_hits < 1 {
            return Err(CvError::InvalidArgument(
                "acquire_hits and relocate_hits must be >= 1".into(),
            ));
        }
        if self.lost_timeout_seconds <= 0.0 || !self.lost_timeout_seconds.is_finite() {
            return Err(CvError::InvalidArgument(
                "lost_timeout_seconds must be > 0".into(),
            ));
        }
        if self.max_phase_fallback_frames < 1 {
            return Err(CvError::InvalidArgument(
                "max_phase_fallback_frames must be >= 1".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MinimapGateResult {
    pub valid: bool,
    pub stationary: bool,
    pub frame_diff: f64,
    pub alpha_diff: f64,
    pub center_diff: f64,
    pub inner_std: f64,
    pub border_coherence: f64,
    pub hdr_clipped: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoseMeasurement {
    pub found: bool,
    pub map_id: Option<i32>,
    pub world_x: Option<f64>,
    pub world_y: Option<f64>,
    pub confidence: f64,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub floor_name: String,
    pub match_method: String,
    pub reason: Option<String>,
}

impl Default for PoseMeasurement {
    fn default() -> Self {
        Self {
            found: false,
            map_id: None,
            world_x: None,
            world_y: None,
            confidence: 0.0,
            is_underground: false,
            floor_id: None,
            floor_name: "G".to_owned(),
            match_method: "none".to_owned(),
            reason: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MinimapPose {
    pub state: TrackerState,
    pub map_id: Option<i32>,
    pub world_x: Option<f64>,
    pub world_y: Option<f64>,
    pub lat: Option<f64>,
    pub lng: Option<f64>,
    pub camera_heading: Option<f64>,
    pub body_heading: Option<f64>,
    pub view_heading: Option<f64>,
    pub minimap_mode: MinimapMode,
    pub zoom_regime: ZoomRegime,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub confidence: f64,
    pub timestamp: f64,
    pub hdr_clipped: bool,
    pub floor_name: String,
    pub stationary: bool,
    pub match_method: String,
    pub map_rotation_deg: f64,
    pub reason: Option<String>,
    pub should_broadcast_web: bool,
    pub span_world: f64,
    pub paimon_score: float_or_f64!(),
    pub sift_inliers: usize,
    pub zoom_tier: i32,
    pub cal_dx_px: i32,
    pub cal_dy_px: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FloorCompareResult {
    pub surface_score: f64,
    pub underground_score: f64,
    pub margin: f64,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub floor_name: String,
    pub streak: usize,
    pub switched: bool,
}

pub struct UndergroundOverlayInput<'a> {
    pub image: &'a DecodedImage,
    pub bounds: OverlayBounds,
    pub floor_id: Option<i32>,
    pub floor_name: &'a str,
}

fn mean_f64_u8(vals: &[u8]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let sum: u64 = vals.iter().map(|&v| v as u64).sum();
    sum as f64 / vals.len() as f64
}

fn std_f64_u8(vals: &[u8]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = 0u64;
    let mut s2 = 0u64;
    for &v in vals {
        let x = v as u64;
        s += x;
        s2 += x * x;
    }
    let n = vals.len() as f64;
    let m = s as f64 / n;
    (s2 as f64 / n - m * m).max(0.0).sqrt()
}

/// Integer `(sum, sum_of_squares, count)` over the first `take` channels of every `step`-th pixel
/// of every `step`-th row. Integer sums are order independent, so the result equals what
/// `mean_f64_u8` / `std_f64_u8` would see on the collected sample vector.
fn strided_u8_sums(
    data: &[u8],
    stride: usize,
    w: usize,
    h: usize,
    ch: usize,
    take: usize,
    step: usize,
) -> (u64, u64, usize) {
    let (mut s, mut s2, mut n) = (0u64, 0u64, 0usize);
    for y in (0..h).step_by(step) {
        let row = &data[y * stride..];
        for x in (0..w).step_by(step) {
            for &v in &row[x * ch..x * ch + take] {
                let x = v as u64;
                s += x;
                s2 += x * x;
            }
            n += take;
        }
    }
    (s, s2, n)
}

/// `(mean, std)` from integer sums with exactly the expressions of `mean_f64_u8` / `std_f64_u8`.
fn mean_std_from_sums(s: u64, s2: u64, n: usize) -> (f64, f64) {
    if n == 0 {
        return (0.0, 0.0);
    }
    let nf = n as f64;
    let mean = s as f64 / nf;
    let std = (s2 as f64 / nf - mean * mean).max(0.0).sqrt();
    (mean, std)
}

/// `true` when the heading-only fast path should proceed (not blank / not a flash).
fn headings_gate_passes(s: u64, s2: u64, n: usize) -> bool {
    let (mean, std) = mean_std_from_sums(s, s2, n);
    !(std < 8.0 || !(20.0..=240.0).contains(&mean))
}

fn std_f64_f32(vals: &[f32]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = 0.0f64;
    let mut s2 = 0.0f64;
    for &v in vals {
        let x = v as f64;
        s += x;
        s2 += x * x;
    }
    let n = vals.len() as f64;
    let m = s / n;
    (s2 / n - m * m).max(0.0).sqrt()
}

fn mean_abs_diff_u8(a: &[u8], b: &[u8]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 255.0;
    }
    let mut sum = 0u64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        sum += x.abs_diff(y) as u64;
    }
    sum as f64 / a.len() as f64
}

fn median_i32_rounded(vals: &[i32]) -> i32 {
    if vals.is_empty() {
        return 0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    if n % 2 == 1 {
        sorted[n / 2]
    } else {
        let avg = (sorted[n / 2 - 1] as f64 + sorted[n / 2] as f64) * 0.5;
        avg.round_ties_even() as i32
    }
}

fn round_usize_even(val: f64) -> usize {
    (val.round_ties_even() as isize).max(0) as usize
}

/// A teleport waypoint located on an underground floor (relocation candidate after teleports).
#[derive(Debug, Clone)]
struct UgWaypointCandidate {
    wx: f64,
    wy: f64,
    floor_id: i32,
    floor_name: String,
}

/// Reference cell (CLAHE SIFT + Sobel) for a terrain/overlay patch; pure so it can run in parallel.
fn build_ref_cell_record(
    sift: &SiftExtractor,
    patch: ArrayView2<'_, u8>,
    meta: &crate::tile_cache::PatchMeta,
    dl_seq: u64,
) -> Option<RefCellRecord> {
    if std_f64_u8(patch.as_standard_layout().as_slice().unwrap()) < 4.0 {
        return None;
    }
    let eq = clahe_u8(patch, 2.0, (8, 8)).ok()?;
    let (kp, des) = sift.detect_and_compute(eq.view(), None).ok()?;
    let sobel = sobel_magnitude_u8_f32(patch).ok()?;
    Some(RefCellRecord {
        sobel,
        sobel_half: None,
        kp,
        des,
        ox: meta.origin_wx,
        oy: meta.origin_wy,
        ppu: meta.px_per_unit,
        dl_seq,
    })
}

/// Verification of an underground-waypoint hit: the minimap descriptors of the frame that
/// produced it are scored against every candidate before the hit is accepted.
#[derive(Debug, Clone)]
struct UgWaypointScan {
    kp: Vec<KeyPoint>,
    des: Vec<[f32; 128]>,
    mm_sz: usize,
    map_id: i32,
    /// Reference tier matching the hit's zoom (city-zoomed floors need z0).
    tier: i32,
    next: usize,
    best_idx: usize,
    best: (f64, f64, usize, f64, f64),
    /// Most inliers of any candidate that disagrees with `best` (other floor or > 40 w away).
    rival_inliers: usize,
    /// Candidates whose overlay PNG was still downloading on the first pass.
    pending_indices: Vec<usize>,
    /// Consecutive pending-retry rounds where no new overlays became available.
    stalled_rounds: usize,
}

#[derive(Debug, Clone, Copy)]
struct TieredSiftHit {
    hit: (f64, f64, usize, f64, f64),
    tier: i32,
}

#[derive(Debug, Clone)]
struct UgWaypointFix {
    wx: f64,
    wy: f64,
    ninl: usize,
    span_w: f64,
    theta_map: f64,
    floor_id: i32,
    floor_name: String,
    zoom_tier: i32,
}

pub struct MinimapGate {
    pub min_std: f64,
    pub stationary_diff: f64,
    pub border_coherence: f64,
    pub require_circular_border: bool,
    disk_indices: Vec<usize>,
    center_indices: Vec<usize>,
    annulus_indices: Vec<usize>,
    annulus_angles_deg: Vec<f32>,
    ring_indices: Vec<usize>,
    keyframe_annulus: Option<Vec<u8>>,
    keyframe_alpha: Option<Vec<u8>>,
    keyframe_center: Option<Vec<u8>>,
    keyframe_cam_deg: Option<f64>,
    last_annulus: Option<Vec<u8>>,
}

impl Default for MinimapGate {
    fn default() -> Self {
        Self::new(12.0, 1.2, 0.42, true)
    }
}

impl MinimapGate {
    const SZ: usize = 64;

    pub fn new(
        min_std: f64,
        stationary_diff: f64,
        border_coherence: f64,
        require_circular_border: bool,
    ) -> Self {
        let sz = Self::SZ;
        let c = (sz - 1) as f64 * 0.5;
        let r_max = sz as f64 * 0.5;
        let mut disk_indices = Vec::new();
        let mut center_indices = Vec::new();
        let mut annulus_indices = Vec::new();
        let mut annulus_angles_deg = Vec::new();

        for y in 0..sz {
            let dy = y as f64 - c;
            for x in 0..sz {
                let dx = x as f64 - c;
                let rr = dx.hypot(dy);
                let idx = y * sz + x;
                if rr <= 0.85 * r_max {
                    disk_indices.push(idx);
                }
                if rr <= 0.24 * r_max {
                    center_indices.push(idx);
                }
                if rr > 0.20 * r_max && rr <= 0.85 * r_max {
                    annulus_indices.push(idx);
                    let ang = dx.atan2(-dy).to_degrees().rem_euclid(360.0) as f32;
                    annulus_angles_deg.push(ang);
                }
            }
        }

        let mut ring_indices = Vec::with_capacity(64 * 13);
        let r0 = 0.75 * r_max;
        let r1 = 0.99 * r_max;
        for t_idx in 0..64 {
            let theta = 2.0 * std::f64::consts::PI * (t_idx as f64) / 64.0;
            let ct = theta.cos();
            let st = theta.sin();
            for r_idx in 0..13 {
                let r = r0 + (r1 - r0) * (r_idx as f64) / 12.0;
                let rx = ((c + ct * r).round_ties_even() as isize).clamp(0, (sz - 1) as isize)
                    as usize;
                let ry = ((c + st * r).round_ties_even() as isize).clamp(0, (sz - 1) as isize)
                    as usize;
                ring_indices.push(ry * sz + rx);
            }
        }

        Self {
            min_std,
            stationary_diff,
            border_coherence,
            require_circular_border,
            disk_indices,
            center_indices,
            annulus_indices,
            annulus_angles_deg,
            ring_indices,
            keyframe_annulus: None,
            keyframe_alpha: None,
            keyframe_center: None,
            keyframe_cam_deg: None,
            last_annulus: None,
        }
    }

    pub fn reset_keyframe(&mut self) {
        self.keyframe_annulus = None;
        self.keyframe_alpha = None;
        self.keyframe_center = None;
        self.keyframe_cam_deg = None;
        self.last_annulus = None;
    }

    fn downscale_64_array3(img: ArrayView3<'_, u8>) -> Option<(Array2<u8>, Option<Array2<u8>>)> {
        let (h, w, c) = img.dim();
        if h == 0 || w == 0 {
            return None;
        }
        let sz = Self::SZ;
        if c == 1 {
            let gray = resize_u8(img.slice(s![.., .., 0]), sz, sz, Interpolation::Linear).ok()?;
            return Some((gray, None));
        }
        if c == 3 || c == 4 {
            let small = resize_u8_hwc(img, sz, sz, Interpolation::Linear).ok()?;
            let gray = bgr_to_gray(small.view()).ok()?;
            let alpha = if c == 4 {
                Some(small.slice(s![.., .., 3]).to_owned())
            } else {
                None
            };
            return Some((gray, alpha));
        }
        None
    }

    fn downscale_64_frame(view: FrameView<'_>) -> Option<(Array2<u8>, Option<Array2<u8>>)> {
        let w = view.width as usize;
        let h = view.height as usize;
        if w == 0 || h == 0 {
            return None;
        }
        let sz = Self::SZ;
        match view.format {
            PixelFormat::Gray8 => {
                let mut g = Array2::<u8>::zeros((h, w));
                for y in 0..h {
                    let row = &view.data[y * view.stride..y * view.stride + w];
                    g.row_mut(y).as_slice_mut().unwrap().copy_from_slice(row);
                }
                let gray = resize_u8(g.view(), sz, sz, Interpolation::Linear).ok()?;
                Some((gray, None))
            }
            PixelFormat::Bgr8 | PixelFormat::Bgra8 => {
                let arr = frame_view_to_array3(view).ok()?;
                Self::downscale_64_array3(arr.view())
            }
            PixelFormat::Rgba8 => {
                let arr = frame_view_to_array3(view).ok()?;
                let small = resize_u8_hwc(arr.view(), sz, sz, Interpolation::Linear).ok()?;
                let mut gray = Array2::<u8>::zeros((sz, sz));
                let mut alpha = Array2::<u8>::zeros((sz, sz));
                for y in 0..sz {
                    for x in 0..sz {
                        gray[[y, x]] =
                            bgr_px_to_gray(small[[y, x, 2]], small[[y, x, 1]], small[[y, x, 0]]);
                        alpha[[y, x]] = small[[y, x, 3]];
                    }
                }
                Some((gray, Some(alpha)))
            }
        }
    }

    fn downscale_64_gray(img: ArrayView2<'_, u8>) -> Option<(Array2<u8>, Option<Array2<u8>>)> {
        let (h, w) = img.dim();
        if h == 0 || w == 0 {
            return None;
        }
        let gray = resize_u8(img, Self::SZ, Self::SZ, Interpolation::Linear).ok()?;
        Some((gray, None))
    }

    /// Stateless circular minimap-border score of a crop (never touches keyframes), used to tell
    /// the keyboard/mouse and controller HUD layouts apart.
    pub fn border_score_gray(&self, img: ArrayView2<'_, u8>) -> f64 {
        let (h, w) = img.dim();
        if h.min(w) < 40 {
            return 0.0;
        }
        let Some((g64, _)) = Self::downscale_64_gray(img) else {
            return 0.0;
        };
        let gs = g64.as_slice().expect("contiguous gray64");
        let inner_vals: Vec<u8> = self.disk_indices.iter().map(|&i| gs[i]).collect();
        let inner_std = std_f64_u8(&inner_vals);
        if inner_std < self.min_std {
            return 0.0;
        }
        self.circular_border_coherence(gs, inner_std)
    }

    fn circular_border_coherence(&self, gray64: &[u8], inner_std: f64) -> f64 {
        let thresh = 10.0f64.max(0.35 * inner_std) as f32;
        let mut pos_counts = [0usize; 11];
        let mut neg_counts = [0usize; 11];
        for t in 0..64 {
            let base = t * 13;
            for r in 0..11 {
                let v0 = gray64[self.ring_indices[base + r]] as f32;
                let v2 = gray64[self.ring_indices[base + r + 2]] as f32;
                let d = v2 - v0;
                if d >= thresh {
                    pos_counts[r] += 1;
                } else if d <= -thresh {
                    neg_counts[r] += 1;
                }
            }
        }
        let mut max_net = 0.0f64;
        for r in 0..11 {
            let p = pos_counts[r] as f64 / 64.0;
            let n = neg_counts[r] as f64 / 64.0;
            max_net = max_net.max((p - n).abs());
        }
        max_net
    }

    fn check_downscaled(
        &mut self,
        h: usize,
        w: usize,
        gray64: Array2<u8>,
        alpha64: Option<Array2<u8>>,
        update_keyframe: bool,
    ) -> MinimapGateResult {
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            self.reset_keyframe();
            return MinimapGateResult {
                valid: false,
                stationary: false,
                frame_diff: 255.0,
                alpha_diff: 255.0,
                center_diff: 255.0,
                inner_std: 0.0,
                border_coherence: 0.0,
                hdr_clipped: false,
                reason: Some("invalid_dimensions".to_owned()),
            };
        }

        let g_slice = gray64.as_slice().expect("contiguous gray64");
        let hdr_rep = detect_hdr_clipping(FrameView {
            width: Self::SZ as u32,
            height: Self::SZ as u32,
            stride: Self::SZ,
            format: PixelFormat::Gray8,
            data: g_slice,
        });

        let full_std = std_f64_u8(g_slice);
        let inner_vals: Vec<u8> = self.disk_indices.iter().map(|&i| g_slice[i]).collect();
        let inner_std = std_f64_u8(&inner_vals);
        let inner_mean = mean_f64_u8(&inner_vals);

        if full_std < self.min_std
            || inner_std < self.min_std
            || !(6.0..=249.0).contains(&inner_mean)
        {
            self.reset_keyframe();
            return MinimapGateResult {
                valid: false,
                stationary: false,
                frame_diff: 255.0,
                alpha_diff: 255.0,
                center_diff: 255.0,
                inner_std,
                border_coherence: 0.0,
                hdr_clipped: hdr_rep.clipped,
                reason: Some("blank_or_flash_frame".to_owned()),
            };
        }

        let coherence = self.circular_border_coherence(g_slice, inner_std);
        if self.require_circular_border && coherence < self.border_coherence {
            self.reset_keyframe();
            return MinimapGateResult {
                valid: false,
                stationary: false,
                frame_diff: 255.0,
                alpha_diff: 255.0,
                center_diff: 255.0,
                inner_std,
                border_coherence: coherence,
                hdr_clipped: hdr_rep.clipped,
                reason: Some("no_circular_minimap_border".to_owned()),
            };
        }

        let curr_annulus: Vec<u8> = self.annulus_indices.iter().map(|&i| g_slice[i]).collect();
        let frame_diff = match &self.keyframe_annulus {
            Some(kf) if kf.len() == curr_annulus.len() => mean_abs_diff_u8(&curr_annulus, kf),
            _ => 255.0,
        };
        self.last_annulus = Some(curr_annulus.clone());

        let curr_center: Vec<u8> = self.center_indices.iter().map(|&i| g_slice[i]).collect();
        let center_diff = match &self.keyframe_center {
            Some(kc) if kc.len() == curr_center.len() => mean_abs_diff_u8(&curr_center, kc),
            _ => 255.0,
        };

        let curr_alpha: Option<Vec<u8>> = alpha64.as_ref().map(|a| {
            let a_slice = a.as_slice().expect("contiguous alpha64");
            self.annulus_indices.iter().map(|&i| a_slice[i]).collect()
        });
        let alpha_diff = match (&curr_alpha, &self.keyframe_alpha) {
            (Some(ca), Some(ka)) if ca.len() == ka.len() => mean_abs_diff_u8(ca, ka),
            (Some(_), None) | (None, Some(_)) => 255.0,
            _ => 0.0,
        };

        let stationary = frame_diff < self.stationary_diff;
        if update_keyframe && !stationary {
            self.keyframe_annulus = Some(curr_annulus);
            self.keyframe_center = Some(curr_center);
            self.keyframe_alpha = curr_alpha;
        }

        MinimapGateResult {
            valid: true,
            stationary,
            frame_diff,
            alpha_diff,
            center_diff,
            inner_std,
            border_coherence: coherence,
            hdr_clipped: hdr_rep.clipped,
            reason: None,
        }
    }

    fn reject_empty(&mut self, reason: &str) -> MinimapGateResult {
        self.reset_keyframe();
        MinimapGateResult {
            valid: false,
            stationary: false,
            frame_diff: 255.0,
            alpha_diff: 255.0,
            center_diff: 255.0,
            inner_std: 0.0,
            border_coherence: 0.0,
            hdr_clipped: false,
            reason: Some(reason.to_owned()),
        }
    }

    pub fn check(&mut self, frame: Option<FrameView<'_>>, update_keyframe: bool) -> MinimapGateResult {
        let Some(view) = frame else {
            return self.reject_empty("empty_frame");
        };
        let (h, w) = (view.height as usize, view.width as usize);
        if h == 0 || w == 0 {
            return self.reject_empty("empty_frame");
        }
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            return self.reject_empty("invalid_dimensions");
        }
        let Some((g64, a64)) = Self::downscale_64_frame(view) else {
            return self.reject_empty("invalid_channels");
        };
        self.check_downscaled(h, w, g64, a64, update_keyframe)
    }

    pub fn check_array3(
        &mut self,
        minimap_img: Option<ArrayView3<'_, u8>>,
        update_keyframe: bool,
    ) -> MinimapGateResult {
        let Some(img) = minimap_img else {
            return self.reject_empty("empty_frame");
        };
        let (h, w, _) = img.dim();
        if img.is_empty() {
            return self.reject_empty("empty_frame");
        }
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            return self.reject_empty("invalid_dimensions");
        }
        let Some((g64, a64)) = Self::downscale_64_array3(img) else {
            return self.reject_empty("invalid_channels");
        };
        self.check_downscaled(h, w, g64, a64, update_keyframe)
    }

    pub fn check_gray(
        &mut self,
        minimap_gray: Option<ArrayView2<'_, u8>>,
        update_keyframe: bool,
    ) -> MinimapGateResult {
        let Some(img) = minimap_gray else {
            return self.reject_empty("empty_frame");
        };
        let (h, w) = img.dim();
        if img.is_empty() {
            return self.reject_empty("empty_frame");
        }
        if h.min(w) < 40 || !(0.75..=1.33).contains(&(w as f64 / h as f64)) {
            return self.reject_empty("invalid_dimensions");
        }
        let Some((g64, a64)) = Self::downscale_64_gray(img) else {
            return self.reject_empty("invalid_channels");
        };
        self.check_downscaled(h, w, g64, a64, update_keyframe)
    }

    pub fn commit_keyframe_array3(&mut self, img: ArrayView3<'_, u8>, cam_deg: Option<f64>) {
        let Some((g64, a64)) = Self::downscale_64_array3(img) else {
            self.reset_keyframe();
            return;
        };
        self.commit_downscaled(g64, a64, cam_deg);
    }

    pub fn commit_keyframe_gray(&mut self, img: ArrayView2<'_, u8>, cam_deg: Option<f64>) {
        let Some((g64, a64)) = Self::downscale_64_gray(img) else {
            self.reset_keyframe();
            return;
        };
        self.commit_downscaled(g64, a64, cam_deg);
    }

    fn commit_downscaled(
        &mut self,
        g64: Array2<u8>,
        a64: Option<Array2<u8>>,
        cam_deg: Option<f64>,
    ) {
        let gs = g64.as_slice().expect("contiguous");
        self.keyframe_annulus = Some(self.annulus_indices.iter().map(|&i| gs[i]).collect());
        self.keyframe_center = Some(self.center_indices.iter().map(|&i| gs[i]).collect());
        self.keyframe_alpha = a64.map(|a| {
            let as_ = a.as_slice().expect("contiguous");
            self.annulus_indices.iter().map(|&i| as_[i]).collect()
        });
        self.keyframe_cam_deg = cam_deg.map(wrap_angle_360);
    }

    pub fn commit_heading_keyframe_array3(&mut self, img: ArrayView3<'_, u8>) {
        let Some((g64, a64)) = Self::downscale_64_array3(img) else {
            return;
        };
        let gs = g64.as_slice().expect("contiguous");
        self.keyframe_center = Some(self.center_indices.iter().map(|&i| gs[i]).collect());
        if let Some(a) = a64 {
            let as_ = a.as_slice().expect("contiguous");
            self.keyframe_alpha = Some(self.annulus_indices.iter().map(|&i| as_[i]).collect());
        }
    }

    pub fn commit_heading_keyframe_gray(&mut self, img: ArrayView2<'_, u8>) {
        let Some((g64, _)) = Self::downscale_64_gray(img) else {
            return;
        };
        let gs = g64.as_slice().expect("contiguous");
        self.keyframe_center = Some(self.center_indices.iter().map(|&i| gs[i]).collect());
    }

    pub fn is_terrain_stationary_excluding_cones(
        &self,
        curr_cam_deg: Option<f64>,
        half_fov_deg: f64,
        diff_thresh: Option<f64>,
    ) -> bool {
        let (Some(kf), Some(last)) = (&self.keyframe_annulus, &self.last_annulus) else {
            return false;
        };
        if kf.len() != last.len() || kf.len() != self.annulus_angles_deg.len() {
            return false;
        }
        let n_ann = self.annulus_angles_deg.len();
        let mut sum_diff = 0u64;
        let mut keep_cnt = 0usize;
        for i in 0..n_ann {
            let ang_px = self.annulus_angles_deg[i] as f64;
            let mut keep = true;
            if let Some(c) = curr_cam_deg
                && shortest_angle_delta(c, ang_px).abs() <= half_fov_deg
            {
                keep = false;
            }
            if keep
                && let Some(k) = self.keyframe_cam_deg
                && shortest_angle_delta(k, ang_px).abs() <= half_fov_deg
            {
                keep = false;
            }
            if keep {
                sum_diff += last[i].abs_diff(kf[i]) as u64;
                keep_cnt += 1;
            }
        }
        let min_keep = 64usize.max((0.22 * n_ann as f64) as usize);
        if keep_cnt < min_keep {
            return false;
        }
        let mean_diff = sum_diff as f64 / keep_cnt as f64;
        let lim = diff_thresh.unwrap_or_else(|| 1.6f64.max(self.stationary_diff * 1.4));
        mean_diff < lim
    }
}

pub struct TrackerFSM {
    pub config: MinimapTrackerConfig,
    pub state: TrackerState,
    pub map_id: Option<i32>,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub is_underground: bool,
    pub floor_id: Option<i32>,
    pub floor_name: String,
    pub confidence: f64,
    pub last_timestamp: Option<f64>,
    pub last_accepted_timestamp: Option<f64>,
    pub last_absolute_fix_timestamp: Option<f64>,

    candidate_x: Option<f64>,
    candidate_y: Option<f64>,
    candidate_map_id: Option<i32>,
    candidate_is_underground: bool,
    candidate_floor_id: Option<i32>,
    candidate_floor_name: String,
    candidate_confidence: f64,
    candidate_match_method: String,
    candidate_hits: usize,

    vx: f64,
    vy: f64,
    kf_p00: f64,
    kf_p01: f64,
    kf_p11: f64,
}

impl TrackerFSM {
    pub fn new(config: MinimapTrackerConfig) -> CvResult<Self> {
        config.validate()?;
        Ok(Self {
            config,
            state: TrackerState::Lost,
            map_id: None,
            x: None,
            y: None,
            is_underground: false,
            floor_id: None,
            floor_name: "G".to_owned(),
            confidence: 0.0,
            last_timestamp: None,
            last_accepted_timestamp: None,
            last_absolute_fix_timestamp: None,
            candidate_x: None,
            candidate_y: None,
            candidate_map_id: None,
            candidate_is_underground: false,
            candidate_floor_id: None,
            candidate_floor_name: "G".to_owned(),
            candidate_confidence: 0.0,
            candidate_match_method: "none".to_owned(),
            candidate_hits: 0,
            vx: 0.0,
            vy: 0.0,
            kf_p00: 4.0,
            kf_p01: 0.0,
            kf_p11: 25.0,
        })
    }

    #[inline]
    pub fn velocity(&self) -> (f64, f64) {
        (self.vx, self.vy)
    }

    #[inline]
    fn reset_kalman(&mut self, p00: f64, p11: f64) {
        self.vx = 0.0;
        self.vy = 0.0;
        self.kf_p00 = p00;
        self.kf_p01 = 0.0;
        self.kf_p11 = p11;
    }

    fn clear_candidate(&mut self) {
        self.candidate_x = None;
        self.candidate_y = None;
        self.candidate_map_id = None;
        self.candidate_is_underground = false;
        self.candidate_floor_id = None;
        self.candidate_floor_name = "G".to_owned();
        self.candidate_confidence = 0.0;
        self.candidate_match_method = "none".to_owned();
        self.candidate_hits = 0;
    }

    fn valid(&self, m: &PoseMeasurement) -> bool {
        if !(m.found && m.map_id.is_some() && m.world_x.is_some() && m.world_y.is_some()) {
            return false;
        }
        if m.match_method == "motion" {
            m.confidence >= 0.30
        } else {
            m.confidence >= self.config.min_confidence
        }
    }

    fn set_candidate(&mut self, m: &PoseMeasurement) {
        self.candidate_x = m.world_x;
        self.candidate_y = m.world_y;
        self.candidate_map_id = m.map_id;
        self.candidate_is_underground = m.is_underground;
        self.candidate_floor_id = m.floor_id;
        self.candidate_floor_name = if m.floor_name.is_empty() {
            if m.is_underground { "B1" } else { "G" }.to_owned()
        } else {
            m.floor_name.clone()
        };
        self.candidate_confidence = m.confidence;
        self.candidate_match_method = m.match_method.clone();
        self.candidate_hits = 1;
    }

    fn update_candidate(&mut self, m: &PoseMeasurement) -> bool {
        let (Some(x), Some(y), Some(mid)) = (m.world_x, m.world_y, m.map_id) else {
            return false;
        };
        let (Some(cx), Some(cy)) = (self.candidate_x, self.candidate_y) else {
            self.set_candidate(m);
            return false;
        };
        if Some(mid) != self.candidate_map_id
            || m.is_underground != self.candidate_is_underground
            || m.floor_id != self.candidate_floor_id
            || (x - cx).hypot(y - cy) > self.config.candidate_radius_world
        {
            self.set_candidate(m);
            return false;
        }
        let count = self.candidate_hits + 1;
        self.candidate_x = Some(cx + (x - cx) / (count as f64));
        self.candidate_y = Some(cy + (y - cy) / (count as f64));
        self.candidate_confidence = m.confidence;
        self.candidate_match_method = m.match_method.clone();
        self.candidate_hits = count;
        true
    }

    fn accept_candidate(&mut self, timestamp: f64) {
        self.x = self.candidate_x;
        self.y = self.candidate_y;
        self.map_id = self.candidate_map_id;
        self.is_underground = self.candidate_is_underground;
        self.floor_id = self.candidate_floor_id;
        self.floor_name = self.candidate_floor_name.clone();
        self.confidence = self.candidate_confidence;
        self.last_accepted_timestamp = Some(timestamp);
        if self.candidate_match_method != "motion" {
            self.last_absolute_fix_timestamp = Some(timestamp);
        }
        self.clear_candidate();
        self.reset_kalman(0.5, 16.0);
        self.state = TrackerState::Tracking;
    }

    fn check_monotonic(&self, ts: f64) -> CvResult<()> {
        if let Some(prev) = self.last_timestamp
            && ts < prev
        {
            return Err(CvError::InvalidArgument(
                "Tracker timestamps must be monotonic".into(),
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_anchor(
        &mut self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        timestamp: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
    ) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        self.last_accepted_timestamp = Some(timestamp);
        self.last_absolute_fix_timestamp = Some(timestamp);
        self.map_id = Some(map_id);
        self.x = Some(world_x);
        self.y = Some(world_y);
        self.is_underground = is_underground;
        self.floor_id = floor_id;
        self.floor_name = if floor_name.is_empty() {
            if is_underground { "B1" } else { "G" }.to_owned()
        } else {
            floor_name.to_owned()
        };
        self.confidence = 1.0;
        self.clear_candidate();
        self.reset_kalman(0.5, 16.0);
        self.state = TrackerState::Tracking;
        Ok(())
    }

    pub fn set_floor(&mut self, is_underground: bool, floor_id: Option<i32>, floor_name: &str) {
        self.is_underground = is_underground;
        self.floor_id = floor_id;
        self.floor_name = if floor_name.is_empty() {
            if is_underground { "B1" } else { "G" }.to_owned()
        } else {
            floor_name.to_owned()
        };
    }

    pub fn force_lost(&mut self, timestamp: f64) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        self.last_accepted_timestamp = None;
        self.state = TrackerState::Lost;
        self.x = None;
        self.y = None;
        self.confidence = 0.0;
        self.clear_candidate();
        self.reset_kalman(4.0, 25.0);
        Ok(())
    }

    pub fn touch_stationary(&mut self, timestamp: f64) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        if self.state == TrackerState::Tracking && self.x.is_some() && self.y.is_some() {
            self.last_accepted_timestamp = Some(timestamp);
            self.vx = 0.0;
            self.vy = 0.0;
            self.kf_p01 = 0.0;
            self.kf_p11 = self.kf_p11.max(16.0);
        }
        Ok(())
    }

    /// Snaps the tracked position to a settled static match and zeroes Kalman velocity.
    pub fn settle_position(
        &mut self,
        world_x: f64,
        world_y: f64,
        confidence: f64,
        timestamp: f64,
    ) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        self.last_timestamp = Some(timestamp);
        if self.state == TrackerState::Tracking && world_x.is_finite() && world_y.is_finite() {
            self.x = Some(world_x);
            self.y = Some(world_y);
            self.confidence = confidence.clamp(0.0, 1.0);
            self.last_accepted_timestamp = Some(timestamp);
            self.last_absolute_fix_timestamp = Some(timestamp);
            self.reset_kalman(0.25, 4.0);
        }
        Ok(())
    }

    pub fn pause(&mut self, timestamp: f64) -> CvResult<()> {
        self.check_monotonic(timestamp)?;
        if let (Some(lt), Some(lat)) = (self.last_timestamp, self.last_accepted_timestamp) {
            self.last_accepted_timestamp = Some(lat + (timestamp - lt));
        }
        self.last_timestamp = Some(timestamp);
        self.vx = 0.0;
        self.vy = 0.0;
        self.kf_p01 = 0.0;
        self.kf_p11 = self.kf_p11.max(16.0);
        Ok(())
    }

    pub fn update(
        &mut self,
        m: &PoseMeasurement,
        timestamp: f64,
    ) -> CvResult<(bool, bool, Option<String>)> {
        self.check_monotonic(timestamp)?;
        let delta = self.last_timestamp.map_or(0.0, |lt| timestamp - lt);
        self.last_timestamp = Some(timestamp);

        if !self.valid(m) {
            let expired = self
                .last_accepted_timestamp
                .is_none_or(|lat| (timestamp - lat) > self.config.lost_timeout_seconds);
            if expired {
                self.state = TrackerState::Lost;
                self.x = None;
                self.y = None;
                self.confidence = 0.0;
                self.clear_candidate();
            } else if matches!(self.state, TrackerState::Acquiring | TrackerState::Relocating) {
                self.state = TrackerState::Tracking;
            }
            let reason = m
                .reason
                .clone()
                .or_else(|| Some("localization_below_threshold".to_owned()));
            return Ok((false, !expired, reason));
        }

        let x = m.world_x.unwrap();
        let y = m.world_y.unwrap();
        let mid = m.map_id.unwrap();

        if self.state == TrackerState::Lost {
            self.set_candidate(m);
            if self.config.acquire_hits <= 1 {
                self.accept_candidate(timestamp);
                return Ok((true, false, None));
            }
            self.state = TrackerState::Acquiring;
            return Ok((false, false, Some("awaiting_confirmation".to_owned())));
        }

        if self.state == TrackerState::Acquiring {
            self.update_candidate(m);
            if self.candidate_hits >= self.config.acquire_hits {
                self.accept_candidate(timestamp);
                return Ok((true, false, None));
            }
            return Ok((false, false, Some("awaiting_confirmation".to_owned())));
        }

        let (Some(cur_x), Some(cur_y)) = (self.x, self.y) else {
            self.set_candidate(m);
            self.state = TrackerState::Acquiring;
            return Ok((false, false, Some("awaiting_confirmation".to_owned())));
        };

        let allowed_distance =
            self.config.max_speed_world_per_second * delta + self.config.jump_margin_world;
        let distance_from_track = (x - cur_x).hypot(y - cur_y);
        let same_layer = Some(mid) == self.map_id
            && m.is_underground == self.is_underground
            && m.floor_id == self.floor_id;

        if same_layer && distance_from_track <= allowed_distance {
            if self.config.enable_kalman_filter {
                let dt_kf = self
                    .last_accepted_timestamp
                    .map_or(0.0, |t0| (timestamp - t0).clamp(0.0, 0.5));
                if dt_kf <= 1e-4 {
                    let a = self.config.smoothing_alpha.max(0.65);
                    self.x = Some(cur_x + a * (x - cur_x));
                    self.y = Some(cur_y + a * (y - cur_y));
                } else {
                    // Decoupled 2D constant-velocity Kalman filter: pure constant-velocity
                    // during live ticks (zero steady-state lag), damping only across long gaps.
                    let damp = if dt_kf > 0.20 {
                        (-(dt_kf - 0.20) / 0.30).exp()
                    } else {
                        1.0
                    };
                    let mut step_x = self.vx * dt_kf;
                    let mut step_y = self.vy * dt_kf;
                    let step_mag = step_x.hypot(step_y);
                    let max_pred = self.config.max_speed_world_per_second * dt_kf;
                    if step_mag > max_pred && step_mag > 1e-9 {
                        let sc = max_pred / step_mag;
                        step_x *= sc;
                        step_y *= sc;
                    }
                    let px = cur_x + step_x;
                    let py = cur_y + step_y;
                    let pvx = self.vx * damp;
                    let pvy = self.vy * damp;

                    let q_accel = 400.0;
                    let dt2 = dt_kf * dt_kf;
                    let dt3 = dt2 * dt_kf;
                    let dt4 = dt2 * dt2;
                    let p00 = self.kf_p00
                        + 2.0 * dt_kf * self.kf_p01
                        + dt2 * self.kf_p11
                        + 0.25 * dt4 * q_accel;
                    let p01 = damp * (self.kf_p01 + dt_kf * self.kf_p11) + 0.5 * dt3 * q_accel;
                    let p11 = damp * damp * self.kf_p11 + dt2 * q_accel;

                    let conf_c = m.confidence.clamp(0.35, 0.98);
                    let conf_scale = (0.85 / conf_c).powi(2);
                    let r_meas = match m.match_method.as_str() {
                        "motion" => 2.5,
                        "hd_sift" | "hd_sobel_fast" | "hd_sobel" | "hd_sobel_resume" => {
                            0.55 * conf_scale
                        }
                        _ => 1.4 * conf_scale,
                    };
                    let s_inn = p00 + r_meas;
                    let k0 = (p00 / s_inn).clamp(0.25, 0.92);
                    let k1 = p01 / s_inn;
                    let ix = x - px;
                    let iy = y - py;
                    let nx = px + k0 * ix;
                    let ny = py + k0 * iy;
                    let mut nvx = pvx + k1 * ix;
                    let mut nvy = pvy + k1 * iy;
                    let spd = nvx.hypot(nvy);
                    if spd > self.config.max_speed_world_per_second && spd > 1e-9 {
                        let sc = self.config.max_speed_world_per_second / spd;
                        nvx *= sc;
                        nvy *= sc;
                    }
                    if nx.is_finite() && ny.is_finite() && nvx.is_finite() && nvy.is_finite() {
                        self.x = Some(nx);
                        self.y = Some(ny);
                        self.vx = nvx;
                        self.vy = nvy;
                        self.kf_p00 = ((1.0 - k0) * p00).max(0.05);
                        self.kf_p01 = (1.0 - k0) * p01;
                        self.kf_p11 = (p11 - k1 * p01).clamp(1.0, 2500.0);
                    } else {
                        self.x = Some(x);
                        self.y = Some(y);
                        self.reset_kalman(0.5, 16.0);
                    }
                }
            } else {
                let alpha = self.config.smoothing_alpha;
                self.x = Some(cur_x + alpha * (x - cur_x));
                self.y = Some(cur_y + alpha * (y - cur_y));
            }
            self.last_accepted_timestamp = Some(timestamp);
            self.clear_candidate();
            self.state = TrackerState::Tracking;
            self.confidence = m.confidence;
            if m.match_method != "motion" {
                self.last_absolute_fix_timestamp = Some(timestamp);
            }
            return Ok((true, false, None));
        }

        if self.state != TrackerState::Relocating {
            self.set_candidate(m);
            self.state = TrackerState::Relocating;
        } else {
            self.update_candidate(m);
        }

        if self.candidate_hits >= self.config.relocate_hits {
            self.accept_candidate(timestamp);
            return Ok((true, false, Some("relocation_confirmed".to_owned())));
        }
        Ok((false, true, Some("possible_relocation".to_owned())))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RefCellKey {
    map_id: i32,
    is_underground: bool,
    floor_id: Option<i32>,
    zoom_tier: i32,
    cx: i64,
    cy: i64,
}

struct RefCellRecord {
    sobel: Array2<f32>,
    sobel_half: Option<Array2<f32>>,
    kp: Vec<KeyPoint>,
    des: Vec<[f32; 128]>,
    ox: f64,
    oy: f64,
    ppu: f64,
    dl_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct UgOverlayKey {
    map_id: i32,
    group_id: i32,
    floor_id: i32,
}

struct CachedUgOverlay {
    gray: Array2<u8>,
    bounds: OverlayBounds,
}

pub struct HybridMinimapTracker {
    pub config: MinimapTrackerConfig,
    pub tile_cache: Arc<LruTerrainTileCache>,
    pub gate: MinimapGate,
    pub fsm: TrackerFSM,

    multimap_db: Option<Arc<MultimapDb>>,
    ug_provider: Option<Arc<dyn UndergroundOverlaySource>>,
    global_relocator: Option<Arc<TeyvatGlobalRelocator>>,
    global_locator: Option<GlobalLocatorFn>,

    camera_heading: Option<f64>,
    body_heading: Option<f64>,
    view_heading: Option<f64>,
    camera_conf: f64,
    body_conf: f64,
    body_smoother: CircularAngleSmoother,
    camera_smoother: CircularAngleSmoother,
    camera_fuser: CameraHeadingFuser,
    camera_method: FuserSource,
    cone_raw_heading: Option<f64>,
    cone_sector_ref: Option<InnerConeSectorGrid>,
    cone_sector_prev: Option<InnerConeSectorGrid>,
    cone_static_streak: usize,
    pending_body_heading: Option<(f64, f64)>,

    minimap_mode: MinimapMode,
    map_rotation_deg: f64,

    zoom_regime: ZoomRegime,
    zoom_alt_streak: usize,
    confirmed_span_world: f64,
    span_confirmed: bool,
    last_zoom_tier: i32,

    floor_switch_streak: usize,
    floor_switch_candidate_id: Option<i32>,
    layer_probe_tick: usize,
    pending_layer_key: Option<(bool, Option<i32>, String)>,
    /// Teleport waypoints that sit on an underground floor of `ug_wp_candidates_map`, grouped by
    /// floor (nearest floor first) so consecutive probes reuse the same decoded overlay.
    ug_wp_candidates: Vec<UgWaypointCandidate>,
    ug_wp_candidates_map: Option<i32>,
    ug_wp_cursor: usize,
    /// In-progress verification of an underground-waypoint hit against every candidate.
    ug_wp_scan: Option<UgWaypointScan>,
    pending_layer_score: usize,

    pause_start_ts: Option<f64>,
    long_pause_pending: bool,
    just_resumed_from_pause: bool,
    resume_frames_left: usize,
    relocate_tier2_left: usize,
    consecutive_sift_misses: usize,
    sift_interframe_budget: usize,
    global_vote_bins: VoteBins,
    global_query_count: usize,
    last_sift_inliers: usize,

    paimon_cache_path: Option<PathBuf>,
    has_paimon_tpl: bool,
    paimon_tpl: Option<Array2<u8>>,
    paimon_mask: Option<Array2<u8>>,
    paimon_mask_indices: Vec<usize>,
    paimon_t_zm: Vec<f32>,
    paimon_t_norm: f32,
    paimon_tpl_half: Option<Array2<u8>>,
    paimon_mask_half: Option<Array2<u8>>,
    paimon_last_xy_1080: Option<(i32, i32)>,
    /// Last Paimon match position at the controller HUD scale (scaled canvas px).
    paimon_last_xy_gp: Option<(i32, i32)>,
    /// Whether the last successful Paimon match used the controller HUD scale.
    paimon_last_match_gp: bool,
    /// Since when the minimap is visible but the Paimon template keeps missing.
    paimon_miss_since: Option<f64>,
    paimon_check_tick: usize,
    paimon_bootstrap_streak: usize,
    layout_cache: HashMap<(u32, u32, bool), UiLayout>,
    hud_frame_size: Option<(u32, u32, bool)>,
    /// Auto-detected Genshin HUD layout (`true` = controller safe-area layout). Genshin moves the
    /// minimap + Paimon when the last input device is a gamepad.
    gamepad_layout: bool,
    gamepad_layout_votes: u8,
    cal_offset_samples: Vec<(i32, i32)>,
    cal_dx_px: i32,
    cal_dy_px: i32,
    cal_locked: bool,
    pivot_offset_frac: (f64, f64),
    stationary_settled: bool,

    phase_size: usize,
    hann_window: Array2<f32>,
    prev_phase_gray: Option<Array2<f32>>,
    phase_keyframe_gray: Option<Array2<f32>>,
    phase_keyframe_anchor: Option<(f64, f64)>,
    phase_keyframe_scale: f64,
    prev_mm_gray_for_phase: Option<Array2<u8>>,
    prev_cone_excl_for_phase: Option<f64>,
    motion_fallback_frames: usize,

    annulus_masks: HashMap<usize, Array2<u8>>,
    sift_mm: SiftExtractor,
    sift_ref: SiftExtractor,
    cell_cache: VecDeque<(RefCellKey, RefCellRecord)>,
    max_cells: usize,
    ug_overlay_cache: VecDeque<(UgOverlayKey, CachedUgOverlay)>,
    max_ug_overlays: usize,
    orb: OrbExtractor,

    matcher_calls: u64,
    stationary_skips: u64,
    last_match_ms: f64,
    last_hdr_clipped: bool,
    last_timestamp: f64,
    start_instant: Instant,
}

impl HybridMinimapTracker {
    pub fn new(
        tile_cache: impl Into<Arc<LruTerrainTileCache>>,
        config: MinimapTrackerConfig,
    ) -> CvResult<Self> {
        let fsm = TrackerFSM::new(config.clone())?;
        let gate = MinimapGate::new(
            config.gate_min_std,
            config.gate_stationary_diff,
            config.gate_border_coherence,
            true,
        );
        let phase_size = 96usize;
        let hann_window = create_hanning_window(phase_size, phase_size)?;
        let confirmed_span = config.open_world_span_world;

        Ok(Self {
            config,
            tile_cache: tile_cache.into(),
            gate,
            fsm,
            multimap_db: None,
            ug_provider: None,
            global_relocator: None,
            global_locator: None,
            camera_heading: None,
            body_heading: None,
            view_heading: None,
            camera_conf: 0.0,
            body_conf: 0.0,
            body_smoother: CircularAngleSmoother::new(0.75, 0.6)?,
            camera_smoother: CircularAngleSmoother::new(0.82, 0.5)?,
            camera_fuser: CameraHeadingFuser::default(),
            camera_method: FuserSource::None,
            cone_raw_heading: None,
            cone_sector_ref: None,
            cone_sector_prev: None,
            cone_static_streak: 0,
            pending_body_heading: None,
            minimap_mode: MinimapMode::LockDirection,
            map_rotation_deg: 0.0,
            zoom_regime: ZoomRegime::OpenWorld,
            zoom_alt_streak: 0,
            confirmed_span_world: confirmed_span,
            span_confirmed: false,
            last_zoom_tier: -1,
            floor_switch_streak: 0,
            floor_switch_candidate_id: None,
            layer_probe_tick: 0,
            pending_layer_key: None,
            ug_wp_candidates: Vec::new(),
            ug_wp_candidates_map: None,
            ug_wp_cursor: 0,
            ug_wp_scan: None,
            pending_layer_score: 0,
            pause_start_ts: None,
            long_pause_pending: false,
            just_resumed_from_pause: false,
            resume_frames_left: 0,
            relocate_tier2_left: 0,
            consecutive_sift_misses: 0,
            sift_interframe_budget: 0,
            global_vote_bins: VoteBins::new(),
            global_query_count: 0,
            last_sift_inliers: 0,
            paimon_cache_path: None,
            has_paimon_tpl: false,
            paimon_tpl: None,
            paimon_mask: None,
            paimon_mask_indices: Vec::new(),
            paimon_t_zm: Vec::new(),
            paimon_t_norm: 1.0,
            paimon_tpl_half: None,
            paimon_mask_half: None,
            paimon_last_xy_1080: None,
            paimon_last_xy_gp: None,
            paimon_last_match_gp: false,
            paimon_miss_since: None,
            paimon_check_tick: 0,
            paimon_bootstrap_streak: 0,
            layout_cache: HashMap::new(),
            hud_frame_size: None,
            gamepad_layout: false,
            gamepad_layout_votes: 0,
            cal_offset_samples: Vec::new(),
            cal_dx_px: 0,
            cal_dy_px: 0,
            cal_locked: false,
            pivot_offset_frac: (0.0, 0.0),
            stationary_settled: true,
            phase_size,
            hann_window,
            prev_phase_gray: None,
            phase_keyframe_gray: None,
            phase_keyframe_anchor: None,
            phase_keyframe_scale: (0.60 * confirmed_span) / (phase_size as f64),
            prev_mm_gray_for_phase: None,
            prev_cone_excl_for_phase: None,
            motion_fallback_frames: 0,
            annulus_masks: HashMap::new(),
            sift_mm: SiftExtractor::new(300, 0.012, 15.0),
            sift_ref: SiftExtractor::new(950, 0.011, 15.0),
            cell_cache: VecDeque::with_capacity(36),
            max_cells: 36,
            ug_overlay_cache: VecDeque::with_capacity(32),
            max_ug_overlays: 32,
            orb: OrbExtractor::new(OrbParams {
                nfeatures: 800,
                scale_factor: 1.15,
                nlevels: 6,
                edge_threshold: 11,
                patch_size: 15,
                fast_threshold: 7,
            }),
            matcher_calls: 0,
            stationary_skips: 0,
            last_match_ms: 0.0,
            last_hdr_clipped: false,
            last_timestamp: 0.0,
            start_instant: Instant::now(),
        })
    }

    pub fn with_gate(mut self, gate: MinimapGate) -> Self {
        self.gate = gate;
        self
    }

    pub fn with_multimap_db(mut self, db: Arc<MultimapDb>) -> Self {
        self.multimap_db = Some(db);
        self
    }

    pub fn with_ug_provider(mut self, ug: Arc<dyn UndergroundOverlaySource>) -> Self {
        self.ug_provider = Some(ug);
        self
    }

    pub fn with_global_relocator(mut self, reloc: Arc<TeyvatGlobalRelocator>) -> Self {
        self.global_relocator = Some(reloc);
        self
    }

    pub fn with_global_locator(mut self, loc: GlobalLocatorFn) -> Self {
        self.global_locator = Some(loc);
        self
    }

    pub fn with_paimon_cache_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.paimon_cache_path = Some(path.into());
        if !self.has_paimon_tpl {
            self.try_load_cached_paimon();
        }
        self
    }

    pub fn with_paimon_template(
        mut self,
        tpl_bgr_or_gray: ArrayView3<'_, u8>,
        mask: ArrayView2<'_, u8>,
    ) -> Self {
        let (_, _, c) = tpl_bgr_or_gray.dim();
        let gray = if c == 1 {
            Some(tpl_bgr_or_gray.slice(s![.., .., 0]).to_owned())
        } else if c >= 3 {
            bgr_to_gray(tpl_bgr_or_gray).ok()
        } else {
            None
        };
        if let Some(g) = gray {
            self.init_paimon_matcher(g.view(), mask);
        }
        self
    }

    pub fn with_paimon_template_gray(
        mut self,
        tpl_gray: ArrayView2<'_, u8>,
        mask: ArrayView2<'_, u8>,
    ) -> Self {
        self.init_paimon_matcher(tpl_gray, mask);
        self
    }

    #[inline]
    pub fn state(&self) -> TrackerState {
        self.fsm.state
    }

    #[inline]
    pub fn zoom_regime(&self) -> ZoomRegime {
        self.zoom_regime
    }

    #[inline]
    pub fn minimap_mode(&self) -> MinimapMode {
        self.minimap_mode
    }

    #[inline]
    pub fn calibrated_offset_px(&self) -> (i32, i32) {
        (self.cal_dx_px, self.cal_dy_px)
    }

    #[inline]
    fn apply_pivot_offset(
        &self,
        wx_crop: f64,
        wy_crop: f64,
        span_world: f64,
        map_rotation_deg: f64,
    ) -> (f64, f64) {
        if !self.config.enable_subpixel_pivot {
            return (wx_crop, wy_crop);
        }
        let (fx, fy) = self.pivot_offset_frac;
        if fx.abs() <= 1e-9 && fy.abs() <= 1e-9 {
            return (wx_crop, wy_crop);
        }
        let dmx = fx * span_world;
        let dmy = fy * span_world;
        if map_rotation_deg.abs() > 0.5 {
            let rad = (-map_rotation_deg).to_radians();
            let (s, c) = rad.sin_cos();
            (wx_crop + c * dmx - s * dmy, wy_crop + s * dmx + c * dmy)
        } else {
            (wx_crop + dmx, wy_crop + dmy)
        }
    }

    #[inline]
    pub fn has_paimon_tpl(&self) -> bool {
        self.has_paimon_tpl
    }

    #[inline]
    pub fn camera_method(&self) -> FuserSource {
        self.camera_method
    }

    #[inline]
    pub fn cone_raw_heading(&self) -> Option<f64> {
        self.cone_raw_heading
    }

    #[inline]
    pub fn matcher_calls(&self) -> u64 {
        self.matcher_calls
    }

    #[inline]
    pub fn stationary_skips(&self) -> u64 {
        self.stationary_skips
    }

    #[inline]
    pub fn last_match_ms(&self) -> f64 {
        self.last_match_ms
    }

    #[inline]
    pub fn global_relocator_ready(&self) -> bool {
        self.global_relocator
            .as_ref()
            .is_some_and(|r| r.is_ready())
    }

    fn init_paimon_matcher(&mut self, tpl_gray: ArrayView2<'_, u8>, tpl_mask: ArrayView2<'_, u8>) {
        let (ht, wt) = tpl_gray.dim();
        if ht == 0 || wt == 0 || tpl_mask.dim() != (ht, wt) {
            self.has_paimon_tpl = false;
            return;
        }
        let g = tpl_gray.as_standard_layout().into_owned();
        let m = tpl_mask.mapv(|v| if v > 0 { 255u8 } else { 0u8 });

        let g_slice = g.as_slice().expect("contiguous");
        let m_slice = m.as_slice().expect("contiguous");
        let mut indices = Vec::new();
        let mut t_vals = Vec::new();
        for (idx, (&mv, &gv)) in m_slice.iter().zip(g_slice.iter()).enumerate() {
            if mv > 0 {
                indices.push(idx);
                t_vals.push(gv as f32);
            }
        }
        if indices.is_empty() {
            self.has_paimon_tpl = false;
            return;
        }
        let t_mean = t_vals.iter().map(|&v| v as f64).sum::<f64>() / (t_vals.len() as f64);
        let mut t_zm = Vec::with_capacity(t_vals.len());
        let mut sq_sum = 0.0f64;
        for v in t_vals {
            let d = v - (t_mean as f32);
            sq_sum += (d as f64) * (d as f64);
            t_zm.push(d);
        }
        let t_norm = (sq_sum.sqrt() as f32) + 1e-6;

        let hw_h = (wt / 2).max(12);
        let hh_h = (ht / 2).max(12);
        let Ok(tpl_half) = resize_u8(g.view(), hw_h, hh_h, Interpolation::Area) else {
            self.has_paimon_tpl = false;
            return;
        };
        let Ok(mask_half_raw) = resize_u8(m.view(), hw_h, hh_h, Interpolation::Nearest) else {
            self.has_paimon_tpl = false;
            return;
        };
        let mask_half = mask_half_raw.mapv(|v| if v > 0 { 255u8 } else { 0u8 });

        self.paimon_tpl = Some(g);
        self.paimon_mask = Some(m);
        self.paimon_mask_indices = indices;
        self.paimon_t_zm = t_zm;
        self.paimon_t_norm = t_norm;
        self.paimon_tpl_half = Some(tpl_half);
        self.paimon_mask_half = Some(mask_half);
        self.has_paimon_tpl = true;
    }

    fn try_load_cached_paimon(&mut self) {
        let Some(p) = self.paimon_cache_path.as_ref() else {
            return;
        };
        if !p.is_file() {
            return;
        }
        let Ok(archive) = NpzArchive::read_file(p) else {
            return;
        };
        let (Some(tpl_arr), Some(mask_arr)) = (archive.get("tpl_gray"), archive.get("mask")) else {
            return;
        };
        if tpl_arr.shape.len() != 2 || mask_arr.shape != tpl_arr.shape {
            return;
        }
        let (NpyData::U8(tpl_bytes), NpyData::U8(mask_bytes)) = (&tpl_arr.data, &mask_arr.data)
        else {
            return;
        };
        let (h, w) = (tpl_arr.shape[0], tpl_arr.shape[1]);
        let (Ok(tpl), Ok(mask)) = (
            Array2::from_shape_vec((h, w), tpl_bytes.clone()),
            Array2::from_shape_vec((h, w), mask_bytes.clone()),
        ) else {
            return;
        };
        self.init_paimon_matcher(tpl.view(), mask.view());
    }

    fn try_bootstrap_paimon(&mut self, hud_tl_gray: ArrayView2<'_, u8>, lay: &UiLayout) {
        if self.has_paimon_tpl || self.paimon_cache_path.is_none() {
            return;
        }
        let (hh, hw) = hud_tl_gray.dim();
        let px = lay.paimon_rect.x.max(0) as usize;
        let py = lay.paimon_rect.y.max(0) as usize;
        let pw = lay.paimon_rect.width.max(0) as usize;
        let ph = lay.paimon_rect.height.max(0) as usize;
        let x1 = hw.min(px + pw);
        let y1 = hh.min(py + ph);
        if x1.saturating_sub(px) < 16 || y1.saturating_sub(py) < 16 {
            return;
        }
        let crop = hud_tl_gray.slice(s![py..y1, px..x1]);
        let crop_owned = crop.as_standard_layout().into_owned();
        if std_f64_u8(crop_owned.as_slice().unwrap()) < 12.0 {
            return;
        }
        let (ch, cw) = crop_owned.dim();
        let tpl_gray = if (ch, cw) == (77, 68) {
            crop_owned
        } else {
            let interp = if cw > 68 {
                Interpolation::Area
            } else {
                Interpolation::Linear
            };
            let Ok(r) = resize_u8(crop_owned.view(), 68, 77, interp) else {
                return;
            };
            r
        };
        let mut tpl_mask = Array2::<u8>::zeros((77, 68));
        for y in 0..77 {
            let dy = (y as f64 - 38.0) / 35.0;
            for x in 0..68 {
                let dx = (x as f64 - 33.5) / 30.0;
                if dx * dx + dy * dy <= 1.0 {
                    tpl_mask[[y, x]] = 255;
                }
            }
        }
        if let Some(cache_path) = &self.paimon_cache_path {
            let mut archive = NpzArchive::new();
            if let (Ok(a_tpl), Ok(a_mask)) = (
                NpyArray::from_u8(vec![77, 68], tpl_gray.iter().copied().collect()),
                NpyArray::from_u8(vec![77, 68], tpl_mask.iter().copied().collect()),
            ) {
                archive.insert("tpl_gray", a_tpl);
                archive.insert("mask", a_mask);
                let _ = archive.write_file_atomic(cache_path);
            }
        }
        self.init_paimon_matcher(tpl_gray.view(), tpl_mask.view());
    }

    fn check_paimon(&mut self, paimon_maybe_gray: Option<ArrayView2<'_, u8>>, ui_scale: f64) -> f64 {
        let prefer_gp = self.gamepad_layout;
        self.check_paimon_multi(paimon_maybe_gray, ui_scale, prefer_gp).0
    }

    /// Matches Paimon at the preferred HUD scale first and, if that misses, at the other one.
    /// Returns the best score and whether it came from the controller-scale match.
    fn check_paimon_multi(
        &mut self,
        paimon_maybe_gray: Option<ArrayView2<'_, u8>>,
        ui_scale: f64,
        prefer_gp: bool,
    ) -> (f64, bool) {
        let scale_for = |gp: bool| if gp { ui_scale * GAMEPAD_HUD_SCALE } else { ui_scale };
        let s_pref = self.check_paimon_at(paimon_maybe_gray, scale_for(prefer_gp), prefer_gp);
        // A wrong-scale match still scores ~0.57 (just over the 0.56 threshold), so only a
        // confident match skips the other scale.
        if !self.has_paimon_tpl || s_pref >= PAIMON_CONFIDENT_SCORE {
            if self.has_paimon_tpl {
                self.paimon_last_match_gp = prefer_gp;
            }
            return (s_pref, prefer_gp);
        }
        let s_alt = self.check_paimon_at(paimon_maybe_gray, scale_for(!prefer_gp), !prefer_gp);
        if s_alt > s_pref {
            if s_alt >= self.config.paimon_thresh {
                self.paimon_last_match_gp = !prefer_gp;
            }
            (s_alt, !prefer_gp)
        } else {
            if s_pref >= self.config.paimon_thresh {
                self.paimon_last_match_gp = prefer_gp;
            }
            (s_pref, prefer_gp)
        }
    }

    fn check_paimon_at(
        &mut self,
        paimon_maybe_gray: Option<ArrayView2<'_, u8>>,
        ui_scale: f64,
        gp_slot: bool,
    ) -> f64 {
        if !self.has_paimon_tpl {
            return 1.0;
        }
        let (
            Some(paimon_tpl),
            Some(paimon_mask),
            Some(paimon_tpl_half),
            Some(paimon_mask_half),
            Some(pm),
        ) = (
            self.paimon_tpl.as_ref(),
            self.paimon_mask.as_ref(),
            self.paimon_tpl_half.as_ref(),
            self.paimon_mask_half.as_ref(),
            paimon_maybe_gray,
        )
        else {
            return 1.0;
        };
        let (mh, mw) = pm.dim();
        if mh == 0 || mw == 0 {
            return 1.0;
        }
        let (th, tw) = paimon_tpl.dim();
        let sc = ui_scale.max(1e-6);
        let inv_s = 1.0 / sc;
        let rw = tw.max((mw as f64 * inv_s).round_ties_even() as usize);
        let rh = th.max((mh as f64 * inv_s).round_ties_even() as usize);

        let last_xy = if gp_slot {
            self.paimon_last_xy_gp
        } else {
            self.paimon_last_xy_1080
        };
        if let Some((lx, ly)) = last_xy
            && lx >= 0
            && ly >= 0
            && (lx as usize + tw) <= rw
            && (ly as usize + th) <= rh
        {
            let px0 = ((lx as f64 * sc).round_ties_even() as isize).clamp(0, mw as isize - 1)
                as usize;
            let py0 = ((ly as f64 * sc).round_ties_even() as isize).clamp(0, mh as isize - 1)
                as usize;
            let px1 = mw.min((px0 + 1).max(((lx + tw as i32) as f64 * sc).round_ties_even() as usize));
            let py1 = mh.min((py0 + 1).max(((ly + th as i32) as f64 * sc).round_ties_even() as usize));
            let sub = pm.slice(s![py0..py1, px0..px1]);
            let g_sub = if sub.dim() == (th, tw) {
                sub.as_standard_layout().into_owned()
            } else {
                let interp = if sub.dim().1 > tw {
                    Interpolation::Area
                } else {
                    Interpolation::Linear
                };
                match resize_u8(sub, tw, th, interp) {
                    Ok(r) => r,
                    Err(_) => return 1.0,
                }
            };
            let gs = g_sub.as_slice().expect("contiguous");
            let mut sum_g = 0.0f64;
            for &idx in &self.paimon_mask_indices {
                sum_g += gs[idx] as f64;
            }
            let mean_g = (sum_g / (self.paimon_mask_indices.len() as f64)) as f32;
            let mut dot = 0.0f64;
            let mut sq_g = 0.0f64;
            for (&idx, &tv) in self.paimon_mask_indices.iter().zip(self.paimon_t_zm.iter()) {
                let dv = (gs[idx] as f32 - mean_g) as f64;
                dot += dv * (tv as f64);
                sq_g += dv * dv;
            }
            let g_norm = sq_g.sqrt() + 1e-6;
            let ncc = dot / (g_norm * self.paimon_t_norm as f64);
            if ncc.is_finite() && ncc >= self.config.paimon_thresh {
                self.paimon_check_tick += 1;
                return ncc;
            }
        }

        self.paimon_check_tick += 1;
        let (ht_h, wt_h) = paimon_tpl_half.dim();
        let rw_h = wt_h.max(rw / 2);
        let rh_h = ht_h.max(rh / 2);
        let Ok(gray_h) = resize_u8(pm, rw_h, rh_h, Interpolation::Area) else {
            return 0.0;
        };
        let Ok(res_h) = match_template_masked_u8(
            gray_h.view(),
            paimon_tpl_half.view(),
            paimon_mask_half.view(),
            TemplateMatchMode::CcoeffNormed,
        ) else {
            return 0.0;
        };
        let Ok((_, mv_h_raw, _, ml_h)) = min_max_loc_f32(res_h.view()) else {
            return 0.0;
        };
        let mv_h = mv_h_raw as f64;
        if mv_h < self.config.paimon_thresh - 0.12 {
            return mv_h.max(0.0);
        }

        let cx_1080 = (ml_h.0 * 2) as isize;
        let cy_1080 = (ml_h.1 * 2) as isize;
        let x0 = (cx_1080 - 4).max(0) as usize;
        let y0 = (cy_1080 - 4).max(0) as usize;
        let x1 = rw.min(x0 + tw + 8);
        let y1 = rh.min(y0 + th + 8);
        let tw_1080 = x1.saturating_sub(x0);
        let th_1080 = y1.saturating_sub(y0);
        if tw_1080 >= tw && th_1080 >= th {
            let px0 = ((x0 as f64 * sc).round_ties_even() as isize).clamp(0, mw as isize - 1)
                as usize;
            let py0 = ((y0 as f64 * sc).round_ties_even() as isize).clamp(0, mh as isize - 1)
                as usize;
            let px1 = mw.min((px0 + 1).max((x1 as f64 * sc).round_ties_even() as usize));
            let py1 = mh.min((py0 + 1).max((y1 as f64 * sc).round_ties_even() as usize));
            let sub = pm.slice(s![py0..py1, px0..px1]);
            let gray_sub = if sub.dim() == (th_1080, tw_1080) {
                sub.as_standard_layout().into_owned()
            } else {
                let interp = if sub.dim().1 > tw_1080 {
                    Interpolation::Area
                } else {
                    Interpolation::Linear
                };
                match resize_u8(sub, tw_1080, th_1080, interp) {
                    Ok(r) => r,
                    Err(_) => return mv_h.max(0.0),
                }
            };
            if let Ok(res) = match_template_masked_u8(
                gray_sub.view(),
                paimon_tpl.view(),
                paimon_mask.view(),
                TemplateMatchMode::CcoeffNormed,
            ) && let Ok((_, mv_raw, _, ml)) = min_max_loc_f32(res.view())
            {
                let mv = mv_raw as f64;
                if mv >= self.config.paimon_thresh {
                    let xy = Some(((x0 + ml.0) as i32, (y0 + ml.1) as i32));
                    if gp_slot {
                        self.paimon_last_xy_gp = xy;
                    } else {
                        self.paimon_last_xy_1080 = xy;
                    }
                }
                return mv;
            }
        }
        mv_h.max(0.0)
    }

    fn reset_hud_calibration_if_changed(&mut self, fsize: (u32, u32, bool)) {
        if self.hud_frame_size != Some(fsize) {
            self.hud_frame_size = Some(fsize);
            self.cal_offset_samples.clear();
            self.cal_dx_px = 0;
            self.cal_dy_px = 0;
            self.cal_locked = false;
            self.paimon_last_xy_1080 = None;
            self.paimon_last_xy_gp = None;
        }
    }

    /// Classifies the last matched Paimon position (canvas px) as desktop (`Some(false)`) or
    /// controller (`Some(true)`) HUD layout by nearest expected anchor.
    fn paimon_suggests_gamepad_layout(&self) -> Option<bool> {
        let (lx, ly) = self.paimon_canvas_xy()?;
        let d = |r: RectI32| {
            let dx = lx - r.x as f64;
            let dy = ly - r.y as f64;
            dx * dx + dy * dy
        };
        Some(d(PAIMON_RECT_GAMEPAD_1080P) < d(PAIMON_RECT_DESKTOP_1080P))
    }

    /// Top-left of the last Paimon match in canvas px @1080p, whichever HUD scale matched.
    fn paimon_canvas_xy(&self) -> Option<(f64, f64)> {
        if self.paimon_last_match_gp {
            self.paimon_last_xy_gp
                .map(|(x, y)| (x as f64 * GAMEPAD_HUD_SCALE, y as f64 * GAMEPAD_HUD_SCALE))
        } else {
            self.paimon_last_xy_1080.map(|(x, y)| (x as f64, y as f64))
        }
    }

    /// Circular-border scores of the keyboard/mouse and controller minimap rects in `hud`.
    fn hud_layout_border_scores(
        &mut self,
        hud: FrameView<'_>,
        frame_w: u32,
        frame_h: u32,
    ) -> CvResult<(f64, f64)> {
        let score = |lay: UiLayout, gate: &MinimapGate| {
            let r = lay.minimap_rect;
            crop_frame_view_gray(
                hud,
                r.x.max(0) as usize,
                r.y.max(0) as usize,
                r.width.max(0) as usize,
                r.height.max(0) as usize,
            )
            .map_or(0.0, |g| gate.border_score_gray(g.view()))
        };
        let lay_kb = self.get_layout(frame_w, frame_h, false)?;
        let lay_gp = self.get_layout(frame_w, frame_h, true)?;
        let kb = score(lay_kb, &self.gate);
        let gp = score(lay_gp, &self.gate);
        Ok((kb, gp))
    }

    /// Layout decision from the two border scores (`None` when not decisive).
    fn border_layout_vote(&self, kb: f64, gp: f64) -> Option<bool> {
        let thr = self.gate.border_coherence;
        if gp >= thr && gp - kb >= LAYOUT_BORDER_MARGIN {
            Some(true)
        } else if kb >= thr && kb - gp >= LAYOUT_BORDER_MARGIN {
            Some(false)
        } else {
            None
        }
    }

    /// Drops a stale/corrupt Paimon template (and its cache) so it is re-bootstrapped.
    fn discard_paimon_template(&mut self) {
        self.has_paimon_tpl = false;
        self.paimon_tpl = None;
        self.paimon_mask = None;
        self.paimon_mask_indices.clear();
        self.paimon_t_zm.clear();
        self.paimon_tpl_half = None;
        self.paimon_mask_half = None;
        self.paimon_last_xy_1080 = None;
        self.paimon_last_xy_gp = None;
        self.paimon_last_match_gp = false;
        self.paimon_miss_since = None;
        self.paimon_bootstrap_streak = 0;
        if let Some(p) = self.paimon_cache_path.as_ref() {
            let _ = std::fs::remove_file(p);
        }
    }

    /// `true` once the controller HUD layout was auto-detected.
    pub fn gamepad_layout(&self) -> bool {
        self.gamepad_layout
    }

    fn get_layout(&mut self, frame_w: u32, frame_h: u32, gamepad_mode: bool) -> CvResult<UiLayout> {
        let key = (frame_w, frame_h, gamepad_mode);
        if let Some(&lay) = self.layout_cache.get(&key) {
            return Ok(lay);
        }
        let lay = compute_ui_layout(frame_w, frame_h, gamepad_mode)?;
        self.layout_cache.insert(key, lay);
        Ok(lay)
    }

    fn resolve_timestamp(&self, now: Option<f64>) -> f64 {
        if let Some(t) = now {
            return t;
        }
        let ts = self.start_instant.elapsed().as_secs_f64();
        if let Some(prev) = self.fsm.last_timestamp
            && ts < prev
        {
            return prev;
        }
        ts
    }

    fn get_annulus_mask(&mut self, size: usize) -> &Array2<u8> {
        if !self.annulus_masks.contains_key(&size) {
            let mut mask = Array2::<u8>::zeros((size, size));
            let c = (size.saturating_sub(1)) as f64 * 0.5;
            let r_max = size as f64 * 0.5;
            let inner_r = self.config.annulus_inner_ratio * r_max;
            let outer_r = self.config.annulus_outer_ratio * r_max;
            for y in 0..size {
                let dy = y as f64 - c;
                for x in 0..size {
                    let dx = x as f64 - c;
                    let rr = dx.hypot(dy);
                    if rr > inner_r && rr <= outer_r {
                        mask[[y, x]] = 255;
                    }
                }
            }
            self.annulus_masks.insert(size, mask);
        }
        self.annulus_masks.get(&size).unwrap()
    }

    fn span_for_regime(&self, regime: ZoomRegime) -> f64 {
        match regime {
            ZoomRegime::City => self.config.city_span_world,
            ZoomRegime::OpenWorld => self.config.open_world_span_world,
        }
    }

    fn patch_params_for_regime(&self, regime: ZoomRegime) -> (f64, f64, f64) {
        match regime {
            ZoomRegime::City => (
                self.config.city_span_world,
                self.config.search_radius_city,
                self.config.city_patch_px_per_unit,
            ),
            ZoomRegime::OpenWorld => (
                self.config.open_world_span_world,
                self.config.search_radius_open_world,
                self.config.open_world_patch_px_per_unit,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_pose(
        &self,
        timestamp: f64,
        stationary: bool,
        match_method: &str,
        reason: Option<String>,
        should_broadcast_web: bool,
        paimon_score: f64,
        sift_inliers: usize,
    ) -> MinimapPose {
        MinimapPose {
            state: self.fsm.state,
            map_id: self.fsm.map_id,
            world_x: self.fsm.x,
            world_y: self.fsm.y,
            lat: self.fsm.y,
            lng: self.fsm.x,
            camera_heading: self.camera_heading,
            body_heading: self.body_heading,
            view_heading: self.view_heading,
            minimap_mode: self.minimap_mode,
            zoom_regime: self.zoom_regime,
            is_underground: self.fsm.is_underground,
            floor_id: self.fsm.floor_id,
            confidence: self.fsm.confidence,
            timestamp,
            hdr_clipped: self.last_hdr_clipped,
            floor_name: self.fsm.floor_name.clone(),
            stationary,
            match_method: match_method.to_owned(),
            map_rotation_deg: self.map_rotation_deg,
            reason,
            should_broadcast_web,
            span_world: self.confirmed_span_world,
            paimon_score,
            sift_inliers,
            zoom_tier: self.last_zoom_tier,
            cal_dx_px: self.cal_dx_px,
            cal_dy_px: self.cal_dy_px,
        }
    }

    pub fn minimap_capture_rect(
        &mut self,
        frame_w: u32,
        frame_h: u32,
        gamepad_mode: bool,
    ) -> CvResult<RectI32> {
        let lay = self.get_layout(frame_w, frame_h, gamepad_mode || self.gamepad_layout)?;
        Ok(RectI32 {
            x: (lay.minimap_rect.x + self.cal_dx_px).max(0),
            y: (lay.minimap_rect.y + self.cal_dy_px).max(0),
            width: lay.minimap_rect.width,
            height: lay.minimap_rect.height,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_map_m_anchor(
        &mut self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
        timestamp: Option<f64>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(timestamp);
        self.last_timestamp = ts;
        self.fsm.set_anchor(
            map_id,
            world_x,
            world_y,
            ts,
            is_underground,
            floor_id,
            floor_name,
        )?;
        self.motion_fallback_frames = 0;
        self.clear_phase_keyframe();
        self.zoom_regime = ZoomRegime::OpenWorld;
        self.zoom_alt_streak = 0;
        self.confirmed_span_world = self.config.open_world_span_world;
        self.span_confirmed = false;
        self.last_zoom_tier = -1;
        self.floor_switch_streak = 0;
        self.floor_switch_candidate_id = None;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.ug_wp_scan = None;
        self.pause_start_ts = None;
        self.long_pause_pending = false;
        self.just_resumed_from_pause = false;
        self.resume_frames_left = 0;
        self.relocate_tier2_left = 0;
        self.consecutive_sift_misses = 0;
        self.sift_interframe_budget = 0;
        self.global_vote_bins.clear();
        self.global_query_count = 0;
        self.last_sift_inliers = 0;
        self.stationary_settled = true;
        self.cone_sector_ref = None;
        self.cone_sector_prev = None;
        self.cone_static_streak = 0;
        self.pending_body_heading = None;
        self.gate.reset_keyframe();
        Ok(self.build_pose(ts, false, "map_m_anchor", None, true, 1.0, 0))
    }

    pub fn pause(
        &mut self,
        now: Option<f64>,
        reason: &str,
        paimon_score: f64,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.fsm.pause(ts)?;
        if self.pause_start_ts.is_none() {
            self.pause_start_ts = Some(ts);
            self.global_vote_bins.clear();
            self.global_query_count = 0;
        }
        if let Some(ps) = self.pause_start_ts
            && (ts - ps) >= 1.2
        {
            self.long_pause_pending = true;
            self.relocate_tier2_left = 2;
        }
        self.just_resumed_from_pause = true;
        self.resume_frames_left = 8;
        self.sift_interframe_budget = 0;
        self.stationary_settled = true;
        self.cone_sector_ref = None;
        self.cone_sector_prev = None;
        self.cone_static_streak = 0;
        self.pending_body_heading = None;
        self.clear_phase_keyframe();
        self.gate.reset_keyframe();
        let method = if reason.contains("paimon") {
            "paimon_pause"
        } else {
            "paused"
        };
        Ok(self.build_pose(
            ts,
            false,
            method,
            Some(reason.to_owned()),
            false,
            paimon_score,
            0,
        ))
    }

    pub fn on_loading_screen(&mut self, now: Option<f64>) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        if self.pause_start_ts.is_none() {
            self.pause_start_ts = Some(ts);
        }
        self.long_pause_pending = true;
        self.relocate_tier2_left = 2;
        self.just_resumed_from_pause = true;
        self.resume_frames_left = 10;
        self.sift_interframe_budget = 0;
        self.stationary_settled = true;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.global_vote_bins.clear();
        self.global_query_count = 0;
        self.cone_sector_ref = None;
        self.cone_sector_prev = None;
        self.cone_static_streak = 0;
        self.pending_body_heading = None;
        self.clear_phase_keyframe();
        self.gate.reset_keyframe();
        self.fsm.pause(ts)?;
        Ok(self.build_pose(
            ts,
            false,
            "loading_pause",
            Some("loading_screen".to_owned()),
            false,
            0.0,
            0,
        ))
    }

    pub fn ingest_measurement(
        &mut self,
        measurement: PoseMeasurement,
        now: Option<f64>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        let (acc, _, reason) = self.fsm.update(&measurement, ts)?;
        if measurement.found && measurement.match_method != "motion" {
            self.motion_fallback_frames = 0;
        }
        Ok(self.build_pose(
            ts,
            false,
            &measurement.match_method,
            reason,
            acc,
            1.0,
            0,
        ))
    }

    #[inline]
    fn parabolic_peak_offset(v_prev: f64, v_curr: f64, v_next: f64) -> f64 {
        let denom = v_prev - 2.0 * v_curr + v_next;
        if denom.abs() > 1e-6 {
            (0.5 * (v_prev - v_next) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        }
    }

    fn get_cone_masked_annulus(
        &mut self,
        size: usize,
        exclude_cone_cw_deg: Option<f64>,
        half_fov_deg: f64,
    ) -> Array2<u8> {
        let mut mask = self.get_annulus_mask(size).clone();
        if let Some(ang) = exclude_cone_cw_deg
            && ang.is_finite()
        {
            let c = (size / 2) as f64;
            let cv_ang = wrap_angle_360(ang) - 90.0;
            let sz_f = size as f64;
            draw_filled_ellipse_sector_u8(
                &mut mask,
                c,
                c,
                sz_f,
                sz_f,
                cv_ang - half_fov_deg,
                cv_ang + half_fov_deg,
                0,
            );
        }
        mask
    }

    #[allow(clippy::too_many_arguments)]
    fn match_annulus_template(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        regime: ZoomRegime,
        pre_rotate_cw_deg: f64,
        exclude_cone_cw_deg: Option<f64>,
    ) -> Option<(f64, f64, f64)> {
        let (span_world, search_rad, target_ppu) = self.patch_params_for_regime(regime);
        let half_extent = 0.5 * span_world + search_rad;
        let (ref_patch_opt, meta) =
            self.tile_cache
                .extract_local_patch(map_id, anchor_x, anchor_y, half_extent, target_ppu);
        let ref_patch = ref_patch_opt?;
        if ref_patch.is_empty() || std_f64_u8(ref_patch.as_slice().unwrap()) < 3.0 {
            return None;
        }

        let ds = self.config.match_downscale;
        let (ref_h, ref_w) = ref_patch.dim();
        let ds_w = round_usize_even(ref_w as f64 * ds).max(24);
        let ds_h = round_usize_even(ref_h as f64 * ds).max(24);
        let eff_ppu_x = meta.px_per_unit * (ds_w as f64 / ref_w as f64);
        let eff_ppu_y = meta.px_per_unit * (ds_h as f64 / ref_h as f64);
        let ref_ds = resize_u8(ref_patch.view(), ds_w, ds_h, Interpolation::Area).ok()?;

        let mm_rot_owned;
        let mm_work = if pre_rotate_cw_deg.abs() > 0.25 {
            let (mh, mw) = minimap_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -pre_rotate_cw_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                minimap_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .ok()?;
            mm_rot_owned.view()
        } else {
            minimap_gray
        };

        let tpl_sz = round_usize_even(span_world * eff_ppu_x).max(20);
        if tpl_sz >= ds_w.saturating_sub(2) || tpl_sz >= ds_h.saturating_sub(2) {
            return None;
        }
        let tpl_ds = resize_u8(mm_work, tpl_sz, tpl_sz, Interpolation::Area).ok()?;
        let eff_cone = exclude_cone_cw_deg.map(|c| wrap_angle_360(c + pre_rotate_cw_deg));
        let mut mask = self.get_cone_masked_annulus(tpl_sz, eff_cone, 52.0);

        let mut base_cnt = 0usize;
        let mut non_bright_cnt = 0usize;
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    base_cnt += 1;
                    if tpl_ds[[y, x]] < 235 {
                        non_bright_cnt += 1;
                    }
                }
            }
        }
        if non_bright_cnt >= (0.65 * base_cnt.max(1) as f64) as usize {
            for y in 0..tpl_sz {
                for x in 0..tpl_sz {
                    if tpl_ds[[y, x]] >= 235 {
                        mask[[y, x]] = 0;
                    }
                }
            }
        }

        let mut active_vals = Vec::with_capacity(tpl_sz * tpl_sz);
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    active_vals.push(tpl_ds[[y, x]]);
                }
            }
        }
        if std_f64_u8(&active_vals) < 3.0 {
            return None;
        }

        let res = match_template_masked_u8(
            ref_ds.view(),
            tpl_ds.view(),
            mask.view(),
            TemplateMatchMode::CcoeffNormed,
        )
        .ok()?;
        let (_, max_val, _, (mx, my)) = min_max_loc_f32(res.view()).ok()?;
        let corr = max_val as f64;
        if !corr.is_finite() {
            return None;
        }

        let (rh, rw) = res.dim();
        let sx_off = if mx > 0 && mx + 1 < rw {
            Self::parabolic_peak_offset(
                res[[my, mx - 1]] as f64,
                res[[my, mx]] as f64,
                res[[my, mx + 1]] as f64,
            )
        } else {
            0.0
        };
        let sy_off = if my > 0 && my + 1 < rh {
            Self::parabolic_peak_offset(
                res[[my - 1, mx]] as f64,
                res[[my, mx]] as f64,
                res[[my + 1, mx]] as f64,
            )
        } else {
            0.0
        };

        let pred_wx_crop = meta.origin_wx + (mx as f64 + sx_off + 0.5 * tpl_sz as f64) / eff_ppu_x;
        let pred_wy_crop = meta.origin_wy + (my as f64 + sy_off + 0.5 * tpl_sz as f64) / eff_ppu_y;
        let (pred_wx, pred_wy) =
            self.apply_pivot_offset(pred_wx_crop, pred_wy_crop, span_world, -pre_rotate_cw_deg);
        Some((pred_wx, pred_wy, corr))
    }

    fn estimate_follow_view_orb(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        regime: ZoomRegime,
    ) -> Option<(f64, f64, f64, f64, usize)> {
        let (mh, mw) = minimap_gray.dim();
        let mm_sz = mh.min(mw);
        let span_world = self.span_for_regime(regime);
        let search_rad = match regime {
            ZoomRegime::City => self.config.search_radius_city,
            ZoomRegime::OpenWorld => self.config.search_radius_open_world,
        };
        let ppu = mm_sz as f64 / span_world;
        let half_extent = 0.5 * span_world + search_rad;
        let (ref_patch_opt, meta) =
            self.tile_cache
                .extract_local_patch(map_id, anchor_x, anchor_y, half_extent, ppu);
        let ref_patch = ref_patch_opt?;
        if ref_patch.is_empty() || std_f64_u8(ref_patch.as_slice().unwrap()) < 5.0 {
            return None;
        }

        let ref_eq = clahe_u8(ref_patch.view(), 2.0, (8, 8)).ok()?;
        let mm_sq = if mh == mw {
            minimap_gray.to_owned()
        } else {
            resize_u8(minimap_gray, mm_sz, mm_sz, Interpolation::Area).ok()?
        };
        let mm_eq = clahe_u8(mm_sq.view(), 2.0, (8, 8)).ok()?;
        let mm_mask = self.get_annulus_mask(mm_sz).clone();

        let (kp_r, des_r) = self.orb.detect_and_compute(ref_eq.view(), None).ok()?;
        let (kp_m, des_m) = self
            .orb
            .detect_and_compute(mm_eq.view(), Some(mm_mask.view()))
            .ok()?;
        if kp_r.len() < 8 || kp_m.len() < 8 {
            return None;
        }

        let raw_matches = bf_knn_match_hamming(&des_r, &des_m, 2);
        let mut pts_r = Vec::new();
        let mut pts_m = Vec::new();
        for pair in raw_matches {
            if pair.len() == 2 && pair[0].distance < 0.78 * pair[1].distance {
                let kr = kp_r[pair[0].query_idx];
                let km = kp_m[pair[0].train_idx];
                pts_r.push([kr.x, kr.y]);
                pts_m.push([km.x, km.y]);
            }
        }
        let n_good = pts_r.len();
        if n_good < 4usize.max(self.config.follow_view_min_inliers) {
            return None;
        }

        let (m, inliers) = estimate_affine_partial_2d_ransac(&pts_r, &pts_m, 4.0, 2000, 0.99)?;
        let inlier_count: usize = inliers.iter().map(|&v| if v > 0 { 1 } else { 0 }).sum();
        if inlier_count < self.config.follow_view_min_inliers {
            return None;
        }

        let scale_est = m[0].hypot(m[3]);
        if !(0.72..=1.38).contains(&scale_est) {
            return None;
        }
        let theta_map_deg = m[3].atan2(m[0]).to_degrees();
        let m_inv = invert_affine_transform(&m)?;
        let mm_cx = (mm_sz - 1) as f64 * 0.5;
        let mm_cy = (mm_sz - 1) as f64 * 0.5;
        let ref_cx = m_inv[0] * mm_cx + m_inv[1] * mm_cy + m_inv[2];
        let ref_cy = m_inv[3] * mm_cx + m_inv[4] * mm_cy + m_inv[5];
        let pred_wx_crop = meta.origin_wx + (ref_cx + 0.5) / meta.px_per_unit;
        let pred_wy_crop = meta.origin_wy + (ref_cy + 0.5) / meta.px_per_unit;
        let (pred_wx, pred_wy) =
            self.apply_pivot_offset(pred_wx_crop, pred_wy_crop, span_world, theta_map_deg);

        let inlier_ratio = inlier_count as f64 / (n_good.max(1) as f64);
        let orb_conf = (0.45 + 0.35 * (inlier_count as f64 / 40.0).min(1.0) + 0.15 * inlier_ratio)
            .clamp(0.50, 0.95);
        Some((pred_wx, pred_wy, theta_map_deg, orb_conf, inlier_count))
    }

    fn prepare_phase_patch(
        &self,
        minimap_gray: ArrayView2<'_, u8>,
        exclude_cone_cw_deg: Option<f64>,
    ) -> Option<Array2<f32>> {
        let (h, w) = minimap_gray.dim();
        let y0 = round_usize_even(0.20 * h as f64).min(h.saturating_sub(1));
        let y1 = round_usize_even(0.80 * h as f64).clamp(y0 + 1, h);
        let x0 = round_usize_even(0.20 * w as f64).min(w.saturating_sub(1));
        let x1 = round_usize_even(0.80 * w as f64).clamp(x0 + 1, w);
        let crop = minimap_gray.slice(s![y0..y1, x0..x1]);
        let resized_u8 =
            resize_u8(crop, self.phase_size, self.phase_size, Interpolation::Area).ok()?;
        let mut resized = resized_u8.mapv(|v| v as f32);
        let mean_val =
            (resized.iter().map(|&v| v as f64).sum::<f64>() / (resized.len().max(1) as f64)) as f32;
        let c = (self.phase_size / 2) as i32;
        let rad = round_usize_even(0.26 * c as f64) as i32;
        draw_filled_circle_f32(&mut resized, c, c, rad, mean_val);
        if let Some(ang) = exclude_cone_cw_deg
            && ang.is_finite()
        {
            let cv_ang = wrap_angle_360(ang) - 90.0;
            let sz_f = self.phase_size as f64;
            draw_filled_ellipse_sector_f32(
                &mut resized,
                c as f64,
                c as f64,
                sz_f,
                sz_f,
                cv_ang - 48.0,
                cv_ang + 48.0,
                mean_val,
            );
        }
        Some(resized)
    }

    #[inline]
    fn current_phase_world_per_px(&self) -> f64 {
        let span_world = if self.span_confirmed {
            self.confirmed_span_world
        } else {
            self.span_for_regime(self.zoom_regime)
        };
        (0.60 * span_world) / (self.phase_size as f64)
    }

    fn clear_phase_keyframe(&mut self) {
        self.prev_phase_gray = None;
        self.phase_keyframe_gray = None;
        self.phase_keyframe_anchor = None;
        self.phase_keyframe_scale = self.current_phase_world_per_px();
        self.prev_mm_gray_for_phase = None;
        self.prev_cone_excl_for_phase = None;
    }

    fn seed_phase_keyframe_lazy(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        cone_excl: f64,
        anchor_xy: Option<(f64, f64)>,
    ) {
        self.prev_mm_gray_for_phase = Some(mm_gray.to_owned());
        self.prev_cone_excl_for_phase = Some(cone_excl);
        self.prev_phase_gray = None;
        self.phase_keyframe_gray = None;
        self.phase_keyframe_anchor = anchor_xy.or_else(|| self.fsm.x.zip(self.fsm.y));
        self.phase_keyframe_scale = self.current_phase_world_per_px();
    }

    fn ensure_phase_keyframe_ready(&mut self) {
        if self.phase_keyframe_gray.is_some() {
            if self.phase_keyframe_anchor.is_none() {
                self.phase_keyframe_anchor = self.fsm.x.zip(self.fsm.y);
                self.phase_keyframe_scale = self.current_phase_world_per_px();
            }
            return;
        }
        if let Some(prev) = self.prev_phase_gray.clone() {
            self.phase_keyframe_gray = Some(prev);
            if self.phase_keyframe_anchor.is_none() {
                self.phase_keyframe_anchor = self.fsm.x.zip(self.fsm.y);
            }
            self.phase_keyframe_scale = self.current_phase_world_per_px();
            return;
        }
        if let Some(prev_mm) = self.prev_mm_gray_for_phase.take() {
            let kf = self.prepare_phase_patch(prev_mm.view(), self.prev_cone_excl_for_phase);
            self.phase_keyframe_gray = kf.clone();
            self.prev_phase_gray = kf;
            if self.phase_keyframe_anchor.is_none() {
                self.phase_keyframe_anchor = self.fsm.x.zip(self.fsm.y);
            }
            self.phase_keyframe_scale = self.current_phase_world_per_px();
        }
    }

    fn promote_phase_keyframe(
        &mut self,
        curr_phase: Array2<f32>,
        anchor_wx: f64,
        anchor_wy: f64,
    ) {
        self.phase_keyframe_gray = Some(curr_phase.clone());
        self.prev_phase_gray = Some(curr_phase);
        self.phase_keyframe_anchor = Some((anchor_wx, anchor_wy));
        self.phase_keyframe_scale = self.current_phase_world_per_px();
    }

    fn run_phase_correlate_fallback(
        &self,
        curr_phase: ArrayView2<'_, f32>,
    ) -> Option<PhaseFallbackEstimate> {
        let keyframe = self
            .phase_keyframe_gray
            .as_ref()
            .or(self.prev_phase_gray.as_ref())?;
        let (ax, ay) = self
            .phase_keyframe_anchor
            .or_else(|| self.fsm.x.zip(self.fsm.y))?;
        if curr_phase.dim() != keyframe.dim() {
            return None;
        }
        let peak = phase_correlate_with_peak_quality(
            keyframe.view(),
            curr_phase,
            Some(self.hann_window.view()),
        )?;
        if !peak.dx.is_finite() || !peak.dy.is_finite() || !peak.response.is_finite() {
            return None;
        }
        if peak.response < self.config.phase_min_response {
            return None;
        }
        if peak.psr.is_nan()
            || peak.psr < PHASE_PEAK_MIN_PSR
            || peak.peak_to_second_ratio.is_nan()
            || peak.peak_to_second_ratio < PHASE_PEAK_MIN_RATIO
        {
            return None;
        }
        let shift_mag = peak.dx.hypot(peak.dy);
        if !shift_mag.is_finite()
            || shift_mag > self.config.phase_max_shift_frac * (self.phase_size as f64)
        {
            return None;
        }
        let world_units_per_phase_px =
            if self.phase_keyframe_scale.is_finite() && self.phase_keyframe_scale > 0.0 {
                self.phase_keyframe_scale
            } else {
                self.current_phase_world_per_px()
            };
        let step_mx = -peak.dx * world_units_per_phase_px;
        let step_my = -peak.dy * world_units_per_phase_px;
        let (step_wx, step_wy) =
            if self.minimap_mode == MinimapMode::FollowView && self.map_rotation_deg.abs() > 0.5 {
                let rad = (-self.map_rotation_deg).to_radians();
                let (s, c) = rad.sin_cos();
                (c * step_mx - s * step_my, s * step_mx + c * step_my)
            } else {
                (step_mx, step_my)
            };
        let world_x = ax + step_wx;
        let world_y = ay + step_wy;
        if !world_x.is_finite() || !world_y.is_finite() {
            return None;
        }
        let conf = (0.34 + 0.30 * peak.response).clamp(0.36, 0.58);
        let min_promote_resp = self
            .config
            .phase_min_response
            .max(PHASE_KEYFRAME_MIN_PROMOTE_RESP);
        let should_promote = shift_mag >= PHASE_KEYFRAME_STEP_PX
            && peak.response >= min_promote_resp
            && peak.psr >= PHASE_KEYFRAME_MIN_PROMOTE_PSR
            && peak.peak_to_second_ratio >= PHASE_KEYFRAME_MIN_PROMOTE_RATIO;
        Some(PhaseFallbackEstimate {
            world_x,
            world_y,
            confidence: conf,
            should_promote,
        })
    }

    #[inline]
    fn cone_mask_heading(&self) -> Option<f64> {
        self.cone_raw_heading.or(self.camera_heading)
    }

    fn update_headings_from_color(
        &mut self,
        minimap_bgr_or_bgra: Option<ArrayView3<'_, u8>>,
        frame_diff: f64,
        alpha_diff: f64,
        center_diff: f64,
        ts: f64,
    ) -> (Option<f64>, Option<f64>) {
        const BODY_MIN_CONF: f64 = 0.45;
        const BODY_GLITCH_JUMP_DEG: f64 = 65.0;
        const BODY_GLITCH_HIGH_CONF: f64 = 0.72;

        let arrow_diff_thresh = if self.body_heading.is_some() {
            self.config.arrow_gate_change_diff
        } else {
            self.config.gate_cone_change_diff
        };
        let arrow_may_have_changed =
            self.body_heading.is_none() || center_diff >= arrow_diff_thresh;
        if arrow_may_have_changed && let Some(mm) = minimap_bgr_or_bgra {
            let det = extract_player_arrow_360(mm);
            if let Some(deg) = det.heading_deg
                && det.confidence >= BODY_MIN_CONF
            {
                let accept_body = if let Some(prev_b) = self.body_heading {
                    let jump = shortest_angle_delta(prev_b, deg).abs();
                    if jump > BODY_GLITCH_JUMP_DEG && det.confidence < BODY_GLITCH_HIGH_CONF {
                        let confirmed = self.pending_body_heading.is_some_and(|(pa, pt)| {
                            let dt = ts - pt;
                            (0.0..=0.18).contains(&dt)
                                && shortest_angle_delta(pa, deg).abs() <= 35.0
                        });
                        if confirmed {
                            self.pending_body_heading = None;
                            true
                        } else {
                            self.pending_body_heading = Some((deg, ts));
                            false
                        }
                    } else {
                        self.pending_body_heading = None;
                        true
                    }
                } else {
                    self.pending_body_heading = None;
                    true
                };
                if accept_body {
                    self.body_heading = self.body_smoother.update(Some(deg));
                    self.body_conf = det.confidence;
                }
            }
        }

        // Inner-cone 64-sector snow/blizzard stability gate: runs on BOTH 60 Hz fast-heading
        // ticks and 20 Hz full ticks (whenever not using live Tier-1 BGRA alpha).
        // Standing still in heavy Snezhnaya snow + pulsing rim icons produces top-3 sector diff
        // ~1.3..2.1, whereas even a tiny 1-5 deg real camera turn jumps to 9.4..34.2.
        let has_live_alpha = minimap_bgr_or_bgra.is_some_and(has_non_opaque_alpha);
        let curr_cone_sectors = if !has_live_alpha {
            minimap_bgr_or_bgra.and_then(inner_cone_sector_profile)
        } else {
            None
        };
        let prev_source = self.camera_fuser.source();
        let sector_static = !has_live_alpha
            && self.camera_heading.is_some()
            && prev_source != FuserSource::Body
            && curr_cone_sectors
                .as_ref()
                .zip(self.cone_sector_ref.as_ref())
                .is_some_and(|(cur, rf)| {
                    inner_cone_sector_top3_diff(cur, rf) < CONE_STATIC_SECTOR_TOP3_THRESH
                });

        let cone_may_have_changed = !sector_static
            && (self.camera_heading.is_none()
                || frame_diff >= self.config.gate_cone_change_diff
                || alpha_diff >= self.config.gate_cone_change_diff);
        let mut cam_deg = None;
        let mut cam_conf = 0.0;
        let mut cam_method = crate::heading360::ConeMethod::None;
        if cone_may_have_changed && let Some(mm) = minimap_bgr_or_bgra {
            let cone_prior = if self.camera_fuser.is_trusted_fresh(ts) {
                self.camera_fuser.estimate()
            } else {
                None
            };
            let det = extract_camera_view_cone_with_prior(mm, cone_prior);
            if let Some(deg) = det.heading_deg
                && det.confidence > 0.0
            {
                self.cone_raw_heading = Some(deg);
            }
            cam_deg = det.heading_deg;
            cam_conf = det.confidence;
            cam_method = det.method;
        }

        let fused = if !cone_may_have_changed
            && self.camera_heading.is_some()
            && prev_source != FuserSource::Body
        {
            self.camera_fuser.touch(ts);
            self.camera_fuser.estimate()
        } else {
            self.camera_fuser.update(
                if cone_may_have_changed { cam_deg } else { None },
                cam_conf,
                cam_method,
                self.body_heading,
                self.body_conf,
                ts,
            )
        };
        if let Some(cur_sec) = curr_cone_sectors {
            if cone_may_have_changed {
                if cam_deg.is_some() && cam_method.is_trusted() {
                    self.cone_sector_ref = Some(cur_sec);
                    self.cone_static_streak = 0;
                } else if self.camera_heading.is_some()
                    && self.camera_fuser.source() != FuserSource::Body
                {
                    let adj_still = self
                        .cone_sector_prev
                        .as_ref()
                        .is_some_and(|p| inner_cone_sector_top3_diff(&cur_sec, p) < 2.0);
                    if adj_still {
                        self.cone_static_streak += 1;
                        if self.cone_static_streak >= 3 {
                            self.cone_sector_ref = Some(cur_sec);
                            self.cone_static_streak = 0;
                        }
                    } else {
                        self.cone_static_streak = 0;
                    }
                } else {
                    self.cone_static_streak = 0;
                }
            } else {
                self.cone_static_streak = 0;
            }
            self.cone_sector_prev = Some(cur_sec);
        }
        if let Some(f_deg) = fused {
            let changed = self
                .camera_heading
                .is_none_or(|ch| shortest_angle_delta(ch, f_deg).abs() > 0.05);
            if changed || self.camera_fuser.source() != prev_source {
                if self.camera_fuser.source() == FuserSource::Body && prev_source != FuserSource::Body
                {
                    self.camera_smoother.reset();
                }
                self.camera_heading = self.camera_smoother.update(Some(f_deg));
                self.camera_conf = self.camera_fuser.confidence();
                self.camera_method = self.camera_fuser.source();
            }
        }

        if self.minimap_mode == MinimapMode::FollowView {
            if let Some(cam) = self.camera_heading
                && self.camera_conf >= 0.45
                && shortest_angle_delta(0.0, cam).abs() >= self.config.follow_view_unlock_deg
            {
                self.minimap_mode = MinimapMode::LockDirection;
                self.map_rotation_deg = 0.0;
                self.view_heading = self.camera_heading;
            } else {
                self.view_heading = Some(wrap_angle_360(-self.map_rotation_deg));
            }
        } else if self.camera_heading.is_some() && self.camera_conf > 0.0 {
            self.view_heading = self.camera_heading;
        } else if self.body_heading.is_some() && self.body_conf > 0.0 {
            self.view_heading = self.body_heading;
        }

        (self.camera_heading, self.body_heading)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_surface_vs_underground(
        &mut self,
        minimap: FrameView<'_>,
        surface_patch: Option<ArrayView2<'_, u8>>,
        underground_patch: Option<ArrayView2<'_, u8>>,
        candidate_floor_id: Option<i32>,
        candidate_floor_name: &str,
        patch_px_per_unit: Option<f64>,
        apply_hysteresis: bool,
    ) -> FloorCompareResult {
        let Ok(mm_gray_raw) = frame_view_to_gray_or_bgr_gray(minimap) else {
            return FloorCompareResult {
                surface_score: 0.0,
                underground_score: 0.0,
                margin: 0.0,
                is_underground: self.fsm.is_underground,
                floor_id: self.fsm.floor_id,
                floor_name: self.fsm.floor_name.clone(),
                streak: self.floor_switch_streak,
                switched: false,
            };
        };
        self.compare_surface_vs_underground_gray(
            mm_gray_raw.view(),
            surface_patch,
            underground_patch,
            candidate_floor_id,
            candidate_floor_name,
            patch_px_per_unit,
            apply_hysteresis,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn compare_surface_vs_underground_gray(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        surface_patch: Option<ArrayView2<'_, u8>>,
        underground_patch: Option<ArrayView2<'_, u8>>,
        candidate_floor_id: Option<i32>,
        candidate_floor_name: &str,
        patch_px_per_unit: Option<f64>,
        apply_hysteresis: bool,
    ) -> FloorCompareResult {
        if minimap_gray.is_empty() {
            return FloorCompareResult {
                surface_score: 0.0,
                underground_score: 0.0,
                margin: 0.0,
                is_underground: self.fsm.is_underground,
                floor_id: self.fsm.floor_id,
                floor_name: self.fsm.floor_name.clone(),
                streak: self.floor_switch_streak,
                switched: false,
            };
        }

        let mm_rot_owned;
        let mm_gray = if self.minimap_mode == MinimapMode::FollowView
            && self.map_rotation_deg.abs() > 0.5
        {
            let (mh, mw) = minimap_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -self.map_rotation_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                minimap_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .unwrap_or_else(|_| minimap_gray.to_owned());
            mm_rot_owned.view()
        } else {
            minimap_gray
        };

        let span = self.span_for_regime(self.zoom_regime);
        let surf_score = self.score_layer_patch(mm_gray, surface_patch, span, patch_px_per_unit);
        let ug_score = self.score_layer_patch(mm_gray, underground_patch, span, patch_px_per_unit);

        let mut switched = false;
        if apply_hysteresis {
            let margin_req = self.config.floor_switch_margin;
            let min_score = self.config.floor_switch_min_score;
            let wins_req = self.config.floor_switch_consecutive_wins;

            if !self.fsm.is_underground {
                if ug_score >= min_score && (ug_score - surf_score) >= margin_req {
                    if candidate_floor_id == self.floor_switch_candidate_id {
                        self.floor_switch_streak += 1;
                    } else {
                        self.floor_switch_candidate_id = candidate_floor_id;
                        self.floor_switch_streak = 1;
                    }
                    if self.floor_switch_streak >= wins_req {
                        self.fsm
                            .set_floor(true, candidate_floor_id, candidate_floor_name);
                        self.floor_switch_streak = 0;
                        self.floor_switch_candidate_id = None;
                        switched = true;
                    }
                } else {
                    self.floor_switch_streak = 0;
                    self.floor_switch_candidate_id = None;
                }
            } else if surf_score >= min_score && (surf_score - ug_score) >= margin_req {
                self.floor_switch_streak += 1;
                if self.floor_switch_streak >= wins_req {
                    self.fsm.set_floor(false, None, "G");
                    self.floor_switch_streak = 0;
                    self.floor_switch_candidate_id = None;
                    switched = true;
                }
            } else {
                self.floor_switch_streak = 0;
            }
        }

        FloorCompareResult {
            surface_score: surf_score,
            underground_score: ug_score,
            margin: ug_score - surf_score,
            is_underground: self.fsm.is_underground,
            floor_id: self.fsm.floor_id,
            floor_name: self.fsm.floor_name.clone(),
            streak: self.floor_switch_streak,
            switched,
        }
    }

    fn score_layer_patch(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        patch: Option<ArrayView2<'_, u8>>,
        span_world: f64,
        patch_px_per_unit: Option<f64>,
    ) -> f64 {
        let Some(p_gray) = patch else {
            return 0.0;
        };
        let (ph, pw) = p_gray.dim();
        if ph.min(pw) < 20 {
            return 0.0;
        }
        let p_owned = p_gray.as_standard_layout().into_owned();
        if std_f64_u8(p_owned.as_slice().unwrap()) < 3.0 {
            return 0.0;
        }

        let (mh, mw) = mm_gray.dim();
        let tpl_sz = if let Some(ppu) = patch_px_per_unit
            && ppu > 0.0
        {
            round_usize_even(span_world * ppu).max(20).min(ph.min(pw))
        } else {
            ph.min(pw).min(mh.min(mw))
        }
        .max(20);

        let Ok(mm_tpl) = resize_u8(mm_gray, tpl_sz, tpl_sz, Interpolation::Area) else {
            return 0.0;
        };
        let mask = self.get_annulus_mask(tpl_sz).clone();
        let Ok(mm_edge) = sobel_magnitude_u8_f32(mm_tpl.view()) else {
            return 0.0;
        };
        let Ok(p_edge) = sobel_magnitude_u8_f32(p_gray) else {
            return 0.0;
        };

        let mut mm_act = Vec::new();
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    mm_act.push(mm_edge[[y, x]]);
                }
            }
        }
        if std_f64_f32(&mm_act) < 1e-3 {
            return 0.0;
        }
        if ph == tpl_sz && pw == tpl_sz {
            let mut p_act = Vec::new();
            for y in 0..tpl_sz {
                for x in 0..tpl_sz {
                    if mask[[y, x]] > 0 {
                        p_act.push(p_edge[[y, x]]);
                    }
                }
            }
            if std_f64_f32(&p_act) < 1e-3 {
                return 0.0;
            }
        }

        let Ok(res) = match_template_masked_f32(
            p_edge.view(),
            mm_edge.view(),
            mask.view(),
            TemplateMatchMode::CcoeffNormed,
        ) else {
            return 0.0;
        };
        let Ok((_, max_val, _, _)) = min_max_loc_f32(res.view()) else {
            return 0.0;
        };
        if !max_val.is_finite() {
            return 0.0;
        }
        (max_val as f64).clamp(0.0, 1.0)
    }

    fn extract_ug_patch_from_provider(
        &mut self,
        map_id: i32,
        floor_id: i32,
        cx_cell: f64,
        cy_cell: f64,
        half_ext: f64,
        ppu: f64,
    ) -> (Option<Array2<u8>>, crate::tile_cache::PatchMeta) {
        let default_meta = crate::tile_cache::PatchMeta {
            origin_wx: cx_cell,
            origin_wy: cy_cell,
            px_per_unit: ppu,
        };
        let (Some(db), Some(ug)) = (self.multimap_db.as_ref(), self.ug_provider.as_ref()) else {
            return (None, default_meta);
        };
        let Some(rec) = db.get_floor_overlay(map_id, floor_id, None) else {
            return (None, default_meta);
        };
        let okey = UgOverlayKey {
            map_id,
            group_id: rec.group_id,
            floor_id: rec.floor_id,
        };

        if let Some(pos) = self.ug_overlay_cache.iter().position(|(k, _)| *k == okey) {
            let entry = self.ug_overlay_cache.remove(pos).unwrap();
            let res = extract_underground_patch_gray(
                entry.1.gray.view(),
                &entry.1.bounds,
                cx_cell,
                cy_cell,
                half_ext,
                ppu,
                None,
            );
            self.ug_overlay_cache.push_back(entry);
            return res;
        }

        let floor_key = format!("{}:{}", rec.group_id, rec.floor_id);
        let bytes = ug
            .get_overlay_bytes(map_id, &floor_key, true)
            .or_else(|| ug.get_overlay_bytes(map_id, &rec.floor_id.to_string(), true));
        let Some(png_bytes) = bytes else {
            return (None, default_meta);
        };
        let Ok(gray) = overlay_bytes_to_gray(&png_bytes) else {
            return (None, default_meta);
        };
        let bounds = OverlayBounds::from_floor_overlay_meta(&rec.overlay);
        let res = extract_underground_patch_gray(
            gray.view(),
            &bounds,
            cx_cell,
            cy_cell,
            half_ext,
            ppu,
            None,
        );
        self.ug_overlay_cache
            .push_back((okey, CachedUgOverlay { gray, bounds }));
        while self.ug_overlay_cache.len() > self.max_ug_overlays {
            self.ug_overlay_cache.pop_front();
        }
        res
    }

    fn get_or_build_ref_cell(
        &mut self,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        zoom_tier: i32,
    ) -> Option<usize> {
        // z0 (1 px/unit) also for underground floors: HoYoLAB floor overlays are drawn at
        // ~1 px/unit, and city-zoomed floors (e.g. Novokitezhgrad) leave too little detail at z-1.
        let z_eff = if zoom_tier == 0 { 0 } else { -1 };
        let (step_w, ppu, half_ext) = if z_eff == 0 {
            (96.0, 1.0, 176.0)
        } else {
            (128.0, 0.5, 280.0)
        };
        let cx_cell = (anchor_x / step_w).round_ties_even() * step_w;
        let cy_cell = (anchor_y / step_w).round_ties_even() * step_w;
        let fid_key = if is_underground { floor_id } else { None };
        let ckey = RefCellKey {
            map_id,
            is_underground,
            floor_id: fid_key,
            zoom_tier: z_eff,
            cx: cx_cell as i64,
            cy: cy_cell as i64,
        };
        let dl_seq = self.tile_cache.provider_load_seq();

        if let Some(pos) = self.cell_cache.iter().position(|(k, _)| *k == ckey) {
            if self.cell_cache[pos].1.dl_seq == dl_seq {
                let entry = self.cell_cache.remove(pos).unwrap();
                self.cell_cache.push_back(entry);
                return Some(self.cell_cache.len() - 1);
            }
            self.cell_cache.remove(pos);
        }

        let (patch_opt, meta) = if is_underground {
            let fid = floor_id?;
            self.extract_ug_patch_from_provider(map_id, fid, cx_cell, cy_cell, half_ext, ppu)
        } else {
            self.tile_cache
                .extract_local_patch(map_id, cx_cell, cy_cell, half_ext, ppu)
        };
        let patch = patch_opt?;
        let rec = build_ref_cell_record(&self.sift_ref, patch.view(), &meta, dl_seq)?;
        self.cell_cache.push_back((ckey, rec));
        while self.cell_cache.len() > self.max_cells {
            self.cell_cache.pop_front();
        }
        Some(self.cell_cache.len() - 1)
    }

    fn extract_mm_sift(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        sz: usize,
    ) -> (Vec<KeyPoint>, Vec<[f32; 128]>, usize) {
        let (h, w) = mm_gray.dim();
        let use_sz = sz.min(h.min(w));
        if use_sz < 16 {
            return (Vec::new(), Vec::new(), use_sz);
        }
        let sq_g = if h == use_sz && w == use_sz {
            mm_gray.to_owned()
        } else {
            let Ok(r) = resize_u8(mm_gray, use_sz, use_sz, Interpolation::Area) else {
                return (Vec::new(), Vec::new(), use_sz);
            };
            r
        };
        let mut mask = self.get_annulus_mask(use_sz).clone();
        if let Some(bgr_view) = mm_bgr {
            let (bh, bw, bc) = bgr_view.dim();
            if bc >= 3 {
                let bgr3 = bgr_view.slice(s![.., .., 0..3]);
                if let Ok(sq_bgr) = if bh == use_sz && bw == use_sz {
                    Ok(bgr3.to_owned())
                } else {
                    resize_u8_hwc(bgr3, use_sz, use_sz, Interpolation::Area)
                } && let Ok(hsv) = bgr_to_hsv(sq_bgr.view())
                {
                    let mut active_px = 0usize;
                    let mut white_in_mask = 0usize;
                    let mut flags = vec![false; use_sz * use_sz];
                    for y in 0..use_sz {
                        for x in 0..use_sz {
                            if mask[[y, x]] > 0 {
                                active_px += 1;
                                if sq_g[[y, x]] >= 238 && hsv[[y, x, 1]] <= 38 {
                                    white_in_mask += 1;
                                    flags[y * use_sz + x] = true;
                                }
                            }
                        }
                    }
                    if active_px > 0
                        && (active_px - white_in_mask) as f64 >= 0.4 * active_px as f64
                    {
                        for y in 0..use_sz {
                            for x in 0..use_sz {
                                if flags[y * use_sz + x] {
                                    mask[[y, x]] = 0;
                                }
                            }
                        }
                    }
                }
            }
        }
        let Ok(eq) = clahe_u8(sq_g.view(), 2.0, (8, 8)) else {
            return (Vec::new(), Vec::new(), use_sz);
        };
        match self.sift_mm.detect_and_compute(eq.view(), Some(mask.view())) {
            Ok((kp, des)) => (kp, des, use_sz),
            Err(_) => (Vec::new(), Vec::new(), use_sz),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn match_sift_feats(
        &self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        sz: usize,
        cell_idx: usize,
        anchor_x: f64,
        anchor_y: f64,
        max_dist_w: f64,
    ) -> Option<(f64, f64, usize, f64, f64)> {
        let cell = &self.cell_cache[cell_idx].1;
        self.match_sift_feats_rec(kp_m, des_m, sz, cell, anchor_x, anchor_y, max_dist_w)
    }

    /// [`Self::match_sift_feats`] against a reference cell that is not (or not yet) cached.
    #[allow(clippy::too_many_arguments)]
    fn match_sift_feats_rec(
        &self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        sz: usize,
        cell: &RefCellRecord,
        anchor_x: f64,
        anchor_y: f64,
        max_dist_w: f64,
    ) -> Option<(f64, f64, usize, f64, f64)> {
        let min_inl = self.config.sift_min_inliers;
        if cell.kp.len() < 10 || cell.des.is_empty() || kp_m.len() < min_inl || des_m.is_empty() {
            return None;
        }
        let pairs = bf_knn_match_l2(des_m, &cell.des, 2);
        let good = lowe_ratio_filter(&pairs, 0.78);
        if good.len() < min_inl {
            return None;
        }
        let pts_m: Vec<[f32; 2]> = good
            .iter()
            .map(|m| [kp_m[m.query_idx].x, kp_m[m.query_idx].y])
            .collect();
        let pts_r: Vec<[f32; 2]> = good
            .iter()
            .map(|m| [cell.kp[m.train_idx].x, cell.kp[m.train_idx].y])
            .collect();
        let (m, inl) = estimate_affine_partial_2d_ransac(&pts_m, &pts_r, 3.5, 1200, 0.99)?;
        let ninl: usize = inl.iter().map(|&v| if v > 0 { 1 } else { 0 }).sum();
        if ninl < min_inl {
            return None;
        }
        let sc = m[0].hypot(m[3]);
        let theta_mm_to_ref = m[3].atan2(m[0]).to_degrees();
        let theta_map_deg = ((-theta_mm_to_ref) + 180.0).rem_euclid(360.0) - 180.0;
        let span_w = (sz as f64 * sc) / cell.ppu;
        if !(95.0..=430.0).contains(&span_w) {
            return None;
        }
        let c = (sz - 1) as f64 * 0.5;
        let rx = m[0] * c + m[1] * c + m[2];
        let ry = m[3] * c + m[4] * c + m[5];
        let wx_crop = cell.ox + (rx + 0.5) / cell.ppu;
        let wy_crop = cell.oy + (ry + 0.5) / cell.ppu;
        let (wx, wy) = self.apply_pivot_offset(wx_crop, wy_crop, span_w, theta_map_deg);
        if (wx - anchor_x).hypot(wy - anchor_y) > max_dist_w {
            return None;
        }
        Some((wx, wy, ninl, span_w, theta_map_deg))
    }

    #[allow(clippy::too_many_arguments)]
    fn run_sobel_stage(
        &mut self,
        mm_work: ArrayView2<'_, u8>,
        cell_idx: usize,
        use_half: bool,
        anchor_x: f64,
        anchor_y: f64,
        span_world: f64,
        search_rad_w: f64,
        eff_cone: Option<f64>,
    ) -> Option<(f64, f64, f64)> {
        let (cell_ox, cell_oy, eff_ppu, tpl_sz, x0, y0, roi_edge) = {
            let cell = &mut self.cell_cache[cell_idx].1;
            let ppu = cell.ppu;
            let (full_h, full_w) = cell.sobel.dim();
            let (s_ref_view, e_ppu) = if use_half {
                if cell.sobel_half.is_none() {
                    let hw = (full_w / 2).max(16);
                    let hh = (full_h / 2).max(16);
                    cell.sobel_half =
                        resize_f32(cell.sobel.view(), hw, hh, Interpolation::Area).ok();
                }
                let sh = cell.sobel_half.as_ref()?;
                let ep = ppu * (sh.dim().1 as f64 / full_w as f64);
                (sh.view(), ep)
            } else {
                (cell.sobel.view(), ppu)
            };

            let tpl_sz = round_usize_even(span_world * e_ppu).max(24);
            let ax_px = (anchor_x - cell.ox) * e_ppu;
            let ay_px = (anchor_y - cell.oy) * e_ppu;
            let half_need = round_usize_even(0.5 * tpl_sz as f64 + search_rad_w * e_ppu) + 2;
            let (s_h, s_w) = s_ref_view.dim();
            let x0 = ((ax_px - half_need as f64).floor() as isize).max(0) as usize;
            let y0 = ((ay_px - half_need as f64).floor() as isize).max(0) as usize;
            let x1 = s_w.min(((ax_px + half_need as f64).ceil() as isize).max(0) as usize);
            let y1 = s_h.min(((ay_px + half_need as f64).ceil() as isize).max(0) as usize);
            if x1.saturating_sub(x0) <= tpl_sz + 2 || y1.saturating_sub(y0) <= tpl_sz + 2 {
                return None;
            }
            let roi_owned = s_ref_view.slice(s![y0..y1, x0..x1]).to_owned();
            (cell.ox, cell.oy, e_ppu, tpl_sz, x0, y0, roi_owned)
        };

        let tpl_mm = if mm_work.dim() == (tpl_sz, tpl_sz) {
            mm_work.to_owned()
        } else {
            resize_u8(mm_work, tpl_sz, tpl_sz, Interpolation::Area).ok()?
        };
        let tpl_edge = sobel_magnitude_u8_f32(tpl_mm.view()).ok()?;

        let mut mask = self.get_cone_masked_annulus(tpl_sz, eff_cone, 50.0);
        let mut base_cnt = 0usize;
        let mut non_bright_cnt = 0usize;
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    base_cnt += 1;
                    if tpl_mm[[y, x]] < 236 {
                        non_bright_cnt += 1;
                    }
                }
            }
        }
        if non_bright_cnt >= (0.55 * base_cnt.max(1) as f64) as usize {
            for y in 0..tpl_sz {
                for x in 0..tpl_sz {
                    if tpl_mm[[y, x]] >= 236 {
                        mask[[y, x]] = 0;
                    }
                }
            }
        }

        let mut act_vals = Vec::with_capacity(tpl_sz * tpl_sz);
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    act_vals.push(tpl_edge[[y, x]]);
                }
            }
        }
        let acnt = act_vals.len();
        if acnt < 16 || std_f64_f32(&act_vals) < 1.0 {
            return None;
        }
        let mean_e = (act_vals.iter().map(|&v| v as f64).sum::<f64>() / acnt as f64) as f32;
        let mut tpl_zm = Array2::<f32>::zeros((tpl_sz, tpl_sz));
        for y in 0..tpl_sz {
            for x in 0..tpl_sz {
                if mask[[y, x]] > 0 {
                    tpl_zm[[y, x]] = tpl_edge[[y, x]] - mean_e;
                }
            }
        }

        let res =
            match_template_f32(roi_edge.view(), tpl_zm.view(), TemplateMatchMode::CcoeffNormed)
                .ok()?;
        let (_, raw_mv_f32, _, (mx, my)) = min_max_loc_f32(res.view()).ok()?;
        let raw_mv = raw_mv_f32 as f64;
        if !raw_mv.is_finite() {
            return None;
        }
        let scale_c = (acnt as f64 / (tpl_sz * tpl_sz) as f64).sqrt();
        let corr = (raw_mv / scale_c.max(0.25)).min(1.0);
        let (rh, rw) = res.dim();
        let sub_x = if mx > 0 && mx + 1 < rw {
            Self::parabolic_peak_offset(
                res[[my, mx - 1]] as f64,
                raw_mv,
                res[[my, mx + 1]] as f64,
            )
        } else {
            0.0
        };
        let sub_y = if my > 0 && my + 1 < rh {
            Self::parabolic_peak_offset(
                res[[my - 1, mx]] as f64,
                raw_mv,
                res[[my + 1, mx]] as f64,
            )
        } else {
            0.0
        };

        let wx = cell_ox + (x0 as f64 + mx as f64 + sub_x + 0.5 * tpl_sz as f64) / eff_ppu;
        let wy = cell_oy + (y0 as f64 + my as f64 + sub_y + 0.5 * tpl_sz as f64) / eff_ppu;
        Some((wx, wy, corr))
    }

    #[allow(clippy::too_many_arguments)]
    fn match_sobel_fast(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        cell_idx: usize,
        anchor_x: f64,
        anchor_y: f64,
        span_world: f64,
        search_rad_w: f64,
        pre_rotate_cw_deg: f64,
        exclude_cone_cw_deg: Option<f64>,
    ) -> Option<(f64, f64, f64)> {
        let ppu = self.cell_cache[cell_idx].1.ppu;
        let tpl_sz_native = round_usize_even(span_world * ppu).max(24);
        let use_half = tpl_sz_native > 96;

        let mm_rot_owned;
        let mm_work = if pre_rotate_cw_deg.abs() > 0.25 {
            let (mh, mw) = mm_gray.dim();
            let m_rot = get_rotation_matrix_2d(
                ((mw - 1) as f64 * 0.5, (mh - 1) as f64 * 0.5),
                -pre_rotate_cw_deg,
                1.0,
            );
            mm_rot_owned = warp_affine_u8(
                mm_gray,
                &m_rot,
                mw,
                mh,
                Interpolation::Linear,
                false,
                BorderMode::Replicate,
            )
            .ok()?;
            mm_rot_owned.view()
        } else {
            mm_gray
        };

        let eff_cone = exclude_cone_cw_deg.map(|c| wrap_angle_360(c + pre_rotate_cw_deg));
        let (mut best_wx, mut best_wy, mut best_corr) = self.run_sobel_stage(
            mm_work,
            cell_idx,
            use_half,
            anchor_x,
            anchor_y,
            span_world,
            search_rad_w,
            eff_cone,
        )?;

        // Stage 2: Coarse-to-fine refinement directly on native `cell.sobel` (0.50 ppu in open
        // world, already cached in RAM) inside a tight +-5 px window around the coarse peak.
        if use_half && self.config.enable_coarse_to_fine_sobel && best_corr >= 0.22 {
            let fine_rad_w = 5.0 / ppu.max(0.1);
            if let Some((fwx, fwy, fcorr)) = self.run_sobel_stage(
                mm_work,
                cell_idx,
                false,
                best_wx,
                best_wy,
                span_world,
                fine_rad_w,
                eff_cone,
            ) && (fwx - best_wx).hypot(fwy - best_wy) <= (6.0 / ppu.max(0.1))
                && fcorr >= best_corr * 0.75
            {
                best_wx = fwx;
                best_wy = fwy;
                best_corr = fcorr;
            }
        }

        let (wx, wy) =
            self.apply_pivot_offset(best_wx, best_wy, span_world, -pre_rotate_cw_deg);
        Some((wx, wy, best_corr))
    }

    fn apply_rotation_mode(&mut self, theta_map_deg: f64, ninl: usize) {
        if theta_map_deg.abs() <= self.config.follow_view_min_map_rot_deg.max(10.0) {
            self.minimap_mode = MinimapMode::LockDirection;
            self.map_rotation_deg = 0.0;
            self.view_heading = self.camera_heading.or(self.body_heading);
        } else if ninl >= self.config.follow_view_min_inliers.max(8) {
            self.minimap_mode = MinimapMode::FollowView;
            self.map_rotation_deg = theta_map_deg;
            self.view_heading = Some(wrap_angle_360(-theta_map_deg));
        }
    }

    fn update_zoom_from_span(&mut self, span_w: f64) {
        if !self.span_confirmed {
            self.confirmed_span_world = span_w;
            self.span_confirmed = true;
        } else {
            self.confirmed_span_world = 0.65 * self.confirmed_span_world + 0.35 * span_w;
        }
        let want_regime = if span_w < 230.0 {
            ZoomRegime::City
        } else {
            ZoomRegime::OpenWorld
        };
        if want_regime != self.zoom_regime {
            self.zoom_alt_streak += 1;
            if self.zoom_alt_streak >= self.config.zoom_switch_consecutive_wins {
                self.zoom_regime = want_regime;
                self.zoom_alt_streak = 0;
            }
        } else {
            self.zoom_alt_streak = 0;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_candidate_layers(
        &mut self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        mm_gray: ArrayView2<'_, u8>,
        cone_excl: f64,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        cur_is_ug: bool,
        cur_floor_id: Option<i32>,
        cur_ninl: usize,
        max_dist: f64,
        was_resumed: bool,
        ts: f64,
        p_score: f64,
    ) -> Option<MinimapPose> {
        let (Some(db), Some(_)) = (self.multimap_db.as_ref(), self.ug_provider.as_ref()) else {
            return None;
        };
        let pad = if max_dist > 100.0 { 120.0 } else { 30.0 };
        let overlapping = db.find_overlapping_floors(map_id, anchor_x, anchor_y, pad);
        if overlapping.is_empty() {
            self.pending_layer_key = None;
            self.pending_layer_score = 0;
            return None;
        }

        let sort_key = |rec: &FloorOverlayRecord| -> (i32, f64) {
            let inside = rec.lx <= anchor_x
                && anchor_x <= rec.rx
                && rec.ly <= anchor_y
                && anchor_y <= rec.ry;
            let area = (rec.rx - rec.lx) * (rec.ry - rec.ly);
            (if inside { 0 } else { 1 }, area)
        };

        let mut candidates: Vec<(bool, Option<i32>, String)> = Vec::new();
        if !cur_is_ug {
            let mut sorted = overlapping;
            sorted.sort_by(|a, b| {
                let ka = sort_key(a);
                let kb = sort_key(b);
                ka.0.cmp(&kb.0).then_with(|| ka.1.total_cmp(&kb.1))
            });
            for rec in sorted.into_iter().take(10) {
                let fname = if rec.floor_short.is_empty() {
                    rec.floor_name.clone()
                } else {
                    rec.floor_short.clone()
                };
                candidates.push((true, Some(rec.floor_id), fname));
            }
        } else {
            candidates.push((false, None, "G".to_owned()));
            let cur_gid = overlapping
                .iter()
                .find(|r| Some(r.floor_id) == cur_floor_id)
                .map(|r| r.group_id);
            let mut siblings: Vec<FloorOverlayRecord> = overlapping
                .into_iter()
                .filter(|r| Some(r.floor_id) != cur_floor_id)
                .collect();
            siblings.sort_by(|a, b| {
                let same_a = i32::from(cur_gid.is_some_and(|gid| a.group_id != gid));
                let same_b = i32::from(cur_gid.is_some_and(|gid| b.group_id != gid));
                let ka = sort_key(a);
                let kb = sort_key(b);
                same_a
                    .cmp(&same_b)
                    .then_with(|| ka.0.cmp(&kb.0))
                    .then_with(|| ka.1.total_cmp(&kb.1))
            });
            for rec in siblings.into_iter().take(10) {
                let fname = if rec.floor_short.is_empty() {
                    rec.floor_name.clone()
                } else {
                    rec.floor_short.clone()
                };
                candidates.push((true, Some(rec.floor_id), fname));
            }
        }

        let min_cand_ninl = if cur_ninl == 0 {
            8
        } else {
            10usize.max(cur_ninl + 4)
        };
        let tiers: &[i32] = if self.config.enable_z0_city {
            if self.zoom_regime == ZoomRegime::City
                || (self.span_confirmed && self.confirmed_span_world < 210.0)
            {
                &[0, -1]
            } else {
                &[-1, 0]
            }
        } else {
            &[-1]
        };
        struct LayerCandidate {
            is_ug: bool,
            floor_id: Option<i32>,
            floor_name: String,
            ninl: usize,
            wx: f64,
            wy: f64,
            span_w: f64,
            theta_map: f64,
            zoom_tier: i32,
        }
        let mut best_cand: Option<LayerCandidate> = None;

        for (c_ug, c_fid, c_fname) in candidates {
            for &tier in tiers {
                let Some(cell_c_idx) =
                    self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, c_ug, c_fid, tier)
                else {
                    continue;
                };
                let Some((wx, wy, ninl, span_w, theta_map)) =
                    self.match_sift_feats(kp_m, des_m, mm_sz, cell_c_idx, anchor_x, anchor_y, max_dist)
                else {
                    continue;
                };
                if ninl < min_cand_ninl {
                    continue;
                }
                if best_cand.as_ref().is_none_or(|b| ninl > b.ninl) {
                    best_cand = Some(LayerCandidate {
                        is_ug: c_ug,
                        floor_id: c_fid,
                        floor_name: c_fname.clone(),
                        ninl,
                        wx,
                        wy,
                        span_w,
                        theta_map,
                        zoom_tier: tier,
                    });
                }
                if ninl >= 16 {
                    break;
                }
            }
        }

        let Some(LayerCandidate {
            is_ug: c_ug,
            floor_id: c_fid,
            floor_name: c_fname,
            ninl,
            wx,
            wy,
            span_w,
            theta_map,
            zoom_tier,
        }) = best_cand
        else {
            if cur_ninl >= 10 {
                self.pending_layer_key = None;
                self.pending_layer_score = 0;
            } else {
                self.pending_layer_score = self.pending_layer_score.saturating_sub(1);
                if self.pending_layer_score == 0 {
                    self.pending_layer_key = None;
                }
            }
            return None;
        };

        let lkey = (c_ug, c_fid, c_fname.clone());
        if self.pending_layer_key.as_ref() == Some(&lkey) {
            self.pending_layer_score += 2;
        } else {
            self.pending_layer_key = Some(lkey);
            self.pending_layer_score = 2;
        }

        let immediate_resume_switch = was_resumed && cur_ninl == 0 && ninl >= 13;
        if !(self.pending_layer_score >= 3 || immediate_resume_switch) {
            return None;
        }

        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.ug_wp_scan = None;
        self.motion_fallback_frames = 0;
        self.consecutive_sift_misses = 0;
        self.sift_interframe_budget = 0;
        self.just_resumed_from_pause = false;
        self.resume_frames_left = 0;
        self.long_pause_pending = false;
        self.relocate_tier2_left = 0;
        self.global_vote_bins.clear();
        self.global_query_count = 0;
        self.last_zoom_tier = zoom_tier;
        self.last_sift_inliers = ninl;
        self.stationary_settled = true;
        self.update_zoom_from_span(span_w);
        self.apply_rotation_mode(theta_map, ninl);
        let _ = self
            .fsm
            .set_anchor(map_id, wx, wy, ts, c_ug, c_fid, &c_fname);
        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
        Some(self.build_pose(
            ts,
            false,
            "layer_switch_sift",
            Some(format!("layer_switch_{c_fname}")),
            true,
            p_score,
            ninl,
        ))
    }

    /// (Re)builds the underground teleport-waypoint list for `map_id`.
    fn ensure_ug_waypoint_candidates(&mut self, map_id: i32, near: Option<(f64, f64)>) {
        if self.ug_wp_candidates_map == Some(map_id) {
            return;
        }
        self.ug_wp_candidates_map = Some(map_id);
        self.ug_wp_candidates.clear();
        self.ug_wp_cursor = 0;
        self.ug_wp_scan = None;
        let Some(db) = self.multimap_db.as_ref() else {
            return;
        };
        let mut by_floor: BTreeMap<i32, Vec<UgWaypointCandidate>> = BTreeMap::new();
        for wp in db.waypoints_for_map(map_id) {
            let Some(pg) = wp.point_group.as_ref() else {
                continue;
            };
            let Some(fid) = pg.floor_id.filter(|&f| f != 0) else {
                continue;
            };
            if !wp.x_pos.is_finite() || !wp.y_pos.is_finite() {
                continue;
            }
            let Some(rec) = db.get_floor_overlay(map_id, fid, Some(pg.group_id)) else {
                continue;
            };
            let floor_name = if rec.floor_short.is_empty() {
                rec.floor_name.clone()
            } else {
                rec.floor_short.clone()
            };
            let list = by_floor.entry(fid).or_default();
            if list
                .iter()
                .any(|c| (c.wx - wp.x_pos).hypot(c.wy - wp.y_pos) < 1.0)
            {
                continue;
            }
            list.push(UgWaypointCandidate {
                wx: wp.x_pos,
                wy: wp.y_pos,
                floor_id: fid,
                floor_name,
            });
        }
        let dist = |c: &UgWaypointCandidate| near.map_or(0.0, |(x, y)| (c.wx - x).hypot(c.wy - y));
        let mut floors: Vec<Vec<UgWaypointCandidate>> = by_floor.into_values().collect();
        for f in &mut floors {
            f.sort_by(|a, b| dist(a).total_cmp(&dist(b)));
        }
        floors.sort_by(|a, b| dist(&a[0]).total_cmp(&dist(&b[0])));
        self.ug_wp_candidates = floors.into_iter().flatten().collect();
    }

    /// Raw match of the minimap against one candidate at one reference tier (no threshold).
    fn match_ug_waypoint_tier(
        &mut self,
        idx: usize,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        map_id: i32,
        tier: i32,
    ) -> Option<(f64, f64, usize, f64, f64)> {
        let c = self.ug_wp_candidates.get(idx)?.clone();
        let cell = self.get_or_build_ref_cell(map_id, c.wx, c.wy, true, Some(c.floor_id), tier)?;
        self.match_sift_feats(kp_m, des_m, mm_sz, cell, c.wx, c.wy, UG_WAYPOINT_MAX_DIST)
    }

    fn match_ug_waypoint(
        &mut self,
        idx: usize,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        map_id: i32,
    ) -> Option<TieredSiftHit> {
        let c = self.ug_wp_candidates.get(idx)?.clone();
        // Floors can be open-world or city zoom (city floors show ~120 w across the minimap and
        // need the 1 px/unit reference), so try both reference tiers, current zoom first.
        let tiers = if self.zoom_regime == ZoomRegime::City {
            [0, -1]
        } else {
            [-1, 0]
        };
        for tier in tiers {
            let Some(cell) =
                self.get_or_build_ref_cell(map_id, c.wx, c.wy, true, Some(c.floor_id), tier)
            else {
                continue;
            };
            if let Some(hit) =
                self.match_sift_feats(kp_m, des_m, mm_sz, cell, c.wx, c.wy, UG_WAYPOINT_MAX_DIST)
                && hit.2 >= UG_WAYPOINT_MIN_INLIERS
            {
                return Some(TieredSiftHit { hit, tier });
            }
        }
        None
    }

    /// Teleport relocation onto underground floors: the Teyvat global index only covers the
    /// surface, so after a loading screen the minimap is also matched against the HoYoLAB
    /// overlay around every waypoint that sits on an underground floor (a few per step,
    /// round-robin). A hit is only accepted after the same minimap was scored against every
    /// candidate and clearly beat any other floor/place (similar layouts exist across regions).
    fn probe_underground_waypoints(
        &mut self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        map_id: i32,
        near: Option<(f64, f64)>,
    ) -> Option<UgWaypointFix> {
        if self.ug_provider.is_none()
            || !self.config.enable_auto_layer
            || kp_m.len() < self.config.sift_min_inliers
        {
            return None;
        }
        self.ensure_ug_waypoint_candidates(map_id, near);
        let n = self.ug_wp_candidates.len();
        if n == 0 {
            return None;
        }
        let found = |s: &Self, idx: usize, h: (f64, f64, usize, f64, f64), tier: i32| {
            let c = &s.ug_wp_candidates[idx];
            UgWaypointFix {
                wx: h.0,
                wy: h.1,
                ninl: h.2,
                span_w: h.3,
                theta_map: h.4,
                floor_id: c.floor_id,
                floor_name: c.floor_name.clone(),
                zoom_tier: tier,
            }
        };

        // Phase 2: verify a pending hit against every candidate on the frame that produced it.
        if let Some(mut scan) = self.ug_wp_scan.take() {
            if scan.map_id != map_id {
                return None;
            }
            // Overlay crops are cheap and need `&mut self` (decoded-overlay cache); the reference
            // SIFT + matching per candidate is the expensive part and runs in parallel.
            let (step_w, ppu, half_ext) = if scan.tier == 0 {
                (96.0, 1.0, 176.0)
            } else {
                (128.0, 0.5, 280.0)
            };
            let mut jobs = Vec::new();
            if scan.next < n {
                let end = (scan.next + UG_WAYPOINT_SCAN_PER_STEP).min(n);
                for idx in scan.next..end {
                    if idx == scan.best_idx {
                        continue;
                    }
                    let c = self.ug_wp_candidates[idx].clone();
                    let cx = (c.wx / step_w).round_ties_even() * step_w;
                    let cy = (c.wy / step_w).round_ties_even() * step_w;
                    if let (Some(patch), meta) = self.extract_ug_patch_from_provider(
                        map_id, c.floor_id, cx, cy, half_ext, ppu,
                    ) {
                        jobs.push((idx, c.wx, c.wy, patch, meta));
                    } else {
                        scan.pending_indices.push(idx);
                    }
                }
                scan.next = end;
            } else if !scan.pending_indices.is_empty() {
                // Retry candidates whose overlay PNGs were still downloading asynchronously so
                // uncached lookalike rivals are verified instead of silently skipped.
                let batch_len = scan.pending_indices.len().min(UG_WAYPOINT_SCAN_PER_STEP);
                let batch: Vec<usize> = scan.pending_indices.drain(..batch_len).collect();
                let mut still_pending = Vec::new();
                let mut resolved_any = false;
                for idx in batch {
                    if idx == scan.best_idx || idx >= n {
                        continue;
                    }
                    let c = self.ug_wp_candidates[idx].clone();
                    let cx = (c.wx / step_w).round_ties_even() * step_w;
                    let cy = (c.wy / step_w).round_ties_even() * step_w;
                    if let (Some(patch), meta) = self.extract_ug_patch_from_provider(
                        map_id, c.floor_id, cx, cy, half_ext, ppu,
                    ) {
                        jobs.push((idx, c.wx, c.wy, patch, meta));
                        resolved_any = true;
                    } else {
                        still_pending.push(idx);
                    }
                }
                scan.pending_indices.extend(still_pending);
                if resolved_any {
                    scan.stalled_rounds = 0;
                } else {
                    scan.stalled_rounds += 1;
                }
            }

            let this = &*self;
            let hits: Vec<_> = jobs
                .par_iter()
                .filter_map(|(idx, wx, wy, patch, meta)| {
                    let rec = build_ref_cell_record(&this.sift_ref, patch.view(), meta, 0)?;
                    this.match_sift_feats_rec(
                        &scan.kp,
                        &scan.des,
                        scan.mm_sz,
                        &rec,
                        *wx,
                        *wy,
                        UG_WAYPOINT_MAX_DIST,
                    )
                    .map(|h| (*idx, h))
                })
                .collect();
            for (idx, h) in hits {
                let same_spot = self.ug_wp_candidates[idx].floor_id
                    == self.ug_wp_candidates[scan.best_idx].floor_id
                    && (h.0 - scan.best.0).hypot(h.1 - scan.best.1) <= 40.0;
                if same_spot {
                    if h.2 > scan.best.2 {
                        scan.best = h;
                        scan.best_idx = idx;
                    }
                } else if h.2 > scan.best.2 {
                    // A different floor/place matches better: it becomes the hit, the old one
                    // the rival.
                    scan.rival_inliers = scan.rival_inliers.max(scan.best.2);
                    scan.best = h;
                    scan.best_idx = idx;
                } else {
                    scan.rival_inliers = scan.rival_inliers.max(h.2);
                }
            }
            if scan.next < n
                || (!scan.pending_indices.is_empty()
                    && scan.stalled_rounds < UG_WAYPOINT_PENDING_MAX_STALL)
            {
                self.ug_wp_scan = Some(scan);
                return None;
            }
            let best_inl = scan.best.2;
            let min_req = if scan.pending_indices.is_empty() {
                UG_WAYPOINT_MIN_INLIERS
            } else {
                UG_WAYPOINT_MIN_INLIERS.max(UG_WAYPOINT_UNVERIFIED_MIN_INLIERS)
            };
            let unambiguous = best_inl >= min_req
                && best_inl as f64 >= scan.rival_inliers as f64 * UG_WAYPOINT_MIN_RATIO
                && best_inl >= scan.rival_inliers + UG_WAYPOINT_MIN_MARGIN;
            if !unambiguous {
                return None;
            }
            // The player may have moved during the scan: re-match the winner on this frame.
            let h = self.match_ug_waypoint_tier(
                scan.best_idx,
                kp_m,
                des_m,
                mm_sz,
                map_id,
                scan.tier,
            )?;
            if h.2 >= UG_WAYPOINT_MIN_INLIERS && (h.0 - scan.best.0).hypot(h.1 - scan.best.1) <= 40.0
            {
                return Some(found(self, scan.best_idx, h, scan.tier));
            }
            return None;
        }

        // Phase 1: round-robin search for a first hit.
        let mut best: Option<(usize, TieredSiftHit)> = None;
        let per_step = if near.is_some() {
            UG_WAYPOINT_PROBES_PER_STEP
        } else {
            UG_WAYPOINT_PROBES_PER_STEP_COLD
        };
        for _ in 0..per_step.min(n) {
            let idx = self.ug_wp_cursor % n;
            self.ug_wp_cursor = (idx + 1) % n;
            if let Some(th) = self.match_ug_waypoint(idx, kp_m, des_m, mm_sz, map_id)
                && best.as_ref().is_none_or(|b| th.hit.2 > b.1.hit.2)
            {
                best = Some((idx, th));
            }
        }
        let (best_idx, TieredSiftHit { hit, tier }) = best?;
        self.ug_wp_scan = Some(UgWaypointScan {
            kp: kp_m.to_vec(),
            des: des_m.to_vec(),
            mm_sz,
            map_id,
            tier,
            next: 0,
            best_idx,
            best: hit,
            rival_inliers: 0,
            pending_indices: Vec::new(),
            stalled_rounds: 0,
        });
        None
    }

    /// Commits an underground-waypoint relocation (same bookkeeping as a layer switch).
    fn accept_underground_waypoint_fix(
        &mut self,
        map_id: i32,
        fix: UgWaypointFix,
        mm_gray: ArrayView2<'_, u8>,
        cone_excl: f64,
        ts: f64,
        p_score: f64,
    ) -> MinimapPose {
        let UgWaypointFix {
            wx,
            wy,
            ninl,
            span_w,
            theta_map,
            floor_id,
            floor_name,
            zoom_tier,
        } = fix;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.ug_wp_scan = None;
        self.motion_fallback_frames = 0;
        self.consecutive_sift_misses = 0;
        self.sift_interframe_budget = 0;
        self.just_resumed_from_pause = false;
        self.resume_frames_left = 0;
        self.long_pause_pending = false;
        self.relocate_tier2_left = 0;
        self.global_vote_bins.clear();
        self.global_query_count = 0;
        self.last_zoom_tier = zoom_tier;
        self.last_sift_inliers = ninl;
        self.stationary_settled = true;
        self.update_zoom_from_span(span_w);
        self.apply_rotation_mode(theta_map, ninl);
        let _ = self
            .fsm
            .set_anchor(map_id, wx, wy, ts, true, Some(floor_id), &floor_name);
        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
        self.build_pose(
            ts,
            false,
            "hd_sift_ug_waypoint",
            Some(format!("ug_waypoint_{floor_name}")),
            true,
            p_score,
            ninl,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_tier2_neighbors(
        &mut self,
        kp_m: &[KeyPoint],
        des_m: &[[f32; 128]],
        mm_sz: usize,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
        is_ug: bool,
        floor_id: Option<i32>,
    ) -> Option<TieredSiftHit> {
        let mut best: Option<TieredSiftHit> = None;
        for (dx, dy) in [(380.0, 0.0), (-380.0, 0.0), (0.0, 380.0), (0.0, -380.0)] {
            let nx = anchor_x + dx;
            let ny = anchor_y + dy;
            let Some(cell_n) =
                self.get_or_build_ref_cell(map_id, nx, ny, is_ug, floor_id, -1)
            else {
                continue;
            };
            if let Some(cand) = self.match_sift_feats(kp_m, des_m, mm_sz, cell_n, nx, ny, 300.0)
                && cand.2 >= 12
                && best.is_none_or(|b| cand.2 > b.hit.2)
            {
                best = Some(TieredSiftHit {
                    hit: cand,
                    tier: -1,
                });
            }
        }
        if best.is_none() && is_ug && self.config.enable_z0_city {
            for (dx, dy) in [(200.0, 0.0), (-200.0, 0.0), (0.0, 200.0), (0.0, -200.0)] {
                let nx = anchor_x + dx;
                let ny = anchor_y + dy;
                let Some(cell_n) =
                    self.get_or_build_ref_cell(map_id, nx, ny, is_ug, floor_id, 0)
                else {
                    continue;
                };
                if let Some(cand) =
                    self.match_sift_feats(kp_m, des_m, mm_sz, cell_n, nx, ny, 180.0)
                    && cand.2 >= 12
                    && best.is_none_or(|b| cand.2 > b.hit.2)
                {
                    best = Some(TieredSiftHit { hit: cand, tier: 0 });
                }
            }
        }
        best
    }

    fn legacy_annulus_or_orb_match(
        &mut self,
        minimap_gray: ArrayView2<'_, u8>,
        map_id: i32,
        anchor_x: f64,
        anchor_y: f64,
    ) -> (Option<f64>, Option<f64>, f64, String, bool) {
        let cam_pinned_north = self
            .camera_heading
            .is_some_and(|ch| shortest_angle_delta(0.0, ch).abs() < self.config.follow_view_cam_pin_deg);
        let mut best_wx = None;
        let mut best_wy = None;
        let mut best_corr = -1.0f64;
        let mut match_method = "none".to_owned();
        let curr_regime = self.zoom_regime;
        let alt_regime = match curr_regime {
            ZoomRegime::OpenWorld => ZoomRegime::City,
            ZoomRegime::City => ZoomRegime::OpenWorld,
        };

        if self.minimap_mode == MinimapMode::FollowView {
            if let Some((o_wx, o_wy, theta_map, o_conf, _)) =
                self.estimate_follow_view_orb(minimap_gray, map_id, anchor_x, anchor_y, curr_regime)
            {
                self.map_rotation_deg = theta_map;
                self.view_heading = Some(wrap_angle_360(-self.map_rotation_deg));
                let derot = self.match_annulus_template(
                    minimap_gray,
                    map_id,
                    anchor_x,
                    anchor_y,
                    curr_regime,
                    -theta_map,
                    Some(0.0),
                );
                if let Some((dwx, dwy, dcorr)) = derot
                    && dcorr >= self.config.template_min_corr
                {
                    best_wx = Some(dwx);
                    best_wy = Some(dwy);
                    best_corr = dcorr;
                    match_method = "follow_view_annulus".to_owned();
                } else {
                    best_wx = Some(o_wx);
                    best_wy = Some(o_wy);
                    best_corr = o_conf;
                    match_method = "follow_view_orb".to_owned();
                }
            }
            return (best_wx, best_wy, best_corr, match_method, false);
        }

        let cone = self.cone_mask_heading();
        let curr_res = self.match_annulus_template(
            minimap_gray,
            map_id,
            anchor_x,
            anchor_y,
            curr_regime,
            0.0,
            cone,
        );
        let curr_corr = curr_res.map_or(-1.0, |r| r.2);

        let alt_res = if curr_corr <= (1.0 - self.config.zoom_switch_margin + 1e-6) {
            self.match_annulus_template(
                minimap_gray,
                map_id,
                anchor_x,
                anchor_y,
                alt_regime,
                0.0,
                cone,
            )
        } else {
            None
        };
        let alt_corr = alt_res.map_or(-1.0, |r| r.2);
        let alt_near_anchor =
            alt_res.is_some_and(|r| (r.0 - anchor_x).hypot(r.1 - anchor_y) <= 45.0);
        let alt_clear_win = alt_near_anchor
            && alt_corr >= self.config.zoom_switch_min_corr
            && (alt_corr - curr_corr.max(0.0)) >= self.config.zoom_switch_margin;

        let mut zoom_pending_switch = false;
        if alt_clear_win {
            self.zoom_alt_streak += 1;
            if self.zoom_alt_streak >= self.config.zoom_switch_consecutive_wins {
                self.zoom_regime = alt_regime;
                self.zoom_alt_streak = 0;
                let (awx, awy, acorr) = alt_res.unwrap();
                best_wx = Some(awx);
                best_wy = Some(awy);
                best_corr = acorr;
                match_method = "annulus_template_zoom_switch".to_owned();
            } else {
                zoom_pending_switch = true;
                if let Some((cwx, cwy, ccorr)) = curr_res
                    && ccorr >= self.config.template_min_corr
                {
                    best_wx = Some(cwx);
                    best_wy = Some(cwy);
                    best_corr = ccorr;
                    match_method = "annulus_template".to_owned();
                }
            }
        } else {
            self.zoom_alt_streak = 0;
            if let Some((cwx, cwy, ccorr)) = curr_res {
                best_wx = Some(cwx);
                best_wy = Some(cwy);
                best_corr = ccorr;
                match_method = "annulus_template".to_owned();
            }
        }

        if !zoom_pending_switch
            && (cam_pinned_north || self.camera_heading.is_none())
            && best_corr < 0.65
            && let Some((o_wx, o_wy, theta_map, o_conf, _)) =
                self.estimate_follow_view_orb(minimap_gray, map_id, anchor_x, anchor_y, self.zoom_regime)
        {
            let rot_mag = shortest_angle_delta(0.0, theta_map).abs();
            if rot_mag >= self.config.follow_view_min_map_rot_deg {
                self.minimap_mode = MinimapMode::FollowView;
                self.map_rotation_deg = theta_map;
                self.view_heading = Some(wrap_angle_360(-self.map_rotation_deg));
                let derot = self.match_annulus_template(
                    minimap_gray,
                    map_id,
                    anchor_x,
                    anchor_y,
                    self.zoom_regime,
                    -theta_map,
                    Some(0.0),
                );
                if let Some((dwx, dwy, dcorr)) = derot
                    && dcorr >= self.config.template_min_corr
                {
                    best_wx = Some(dwx);
                    best_wy = Some(dwy);
                    best_corr = dcorr;
                    match_method = "follow_view_annulus".to_owned();
                } else {
                    best_wx = Some(o_wx);
                    best_wy = Some(o_wy);
                    best_corr = o_conf;
                    match_method = "follow_view_orb".to_owned();
                }
            }
        }

        (best_wx, best_wy, best_corr, match_method, zoom_pending_switch)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_global_teyvat_relocate(
        &mut self,
        mm_gray: ArrayView2<'_, u8>,
        mm_bgr: Option<ArrayView3<'_, u8>>,
        kp_m_in: Option<&[KeyPoint]>,
        des_m_in: Option<&[[f32; 128]]>,
        mm_sz_in: usize,
        ts: f64,
        p_score: f64,
        cone_excl: f64,
        t_match_start: Instant,
    ) -> Option<MinimapPose> {
        if !self.config.enable_global_relocate {
            return None;
        }
        let reloc = self.global_relocator.as_ref().map(Arc::clone)?;
        // CRITICAL INVARIANT: check is_ready() BEFORE incrementing global_query_count!
        if !reloc.is_ready() {
            return None;
        }

        let q_idx = self.global_query_count;
        self.global_query_count += 1;
        if !(q_idx < 6 || q_idx.is_multiple_of(4)) {
            return None;
        }

        let cands = if let Some(bgr) = mm_bgr {
            reloc.query_candidates(bgr, Some(&mut self.global_vote_bins), 3, 3.5)
        } else {
            reloc.query_candidates_gray(mm_gray, Some(&mut self.global_vote_bins), 3, 3.5)
        };
        if cands.is_empty() {
            return None;
        }

        let owned_sift;
        let (kp_m, des_m, mm_sz) = match (kp_m_in, des_m_in) {
            (Some(k), Some(d)) => (k, d, mm_sz_in),
            _ => {
                owned_sift = self.extract_mm_sift(mm_gray, mm_bgr, 128);
                (owned_sift.0.as_slice(), owned_sift.1.as_slice(), owned_sift.2)
            }
        };
        if kp_m.is_empty() || des_m.is_empty() {
            return None;
        }

        let mut best_global: Option<(f64, f64, usize, f64, f64)> = None;
        for cand in cands {
            let Some(cell_g) =
                self.get_or_build_ref_cell(2, cand.world_x, cand.world_y, false, None, -1)
            else {
                continue;
            };
            let Some((gwx, gwy, gninl, gspan, g_theta_map)) =
                self.match_sift_feats(kp_m, des_m, mm_sz, cell_g, cand.world_x, cand.world_y, 260.0)
            else {
                continue;
            };
            let mut verified = gninl >= 16;
            if !verified && gninl >= 10 {
                let is_fv = g_theta_map.abs() > 10.0;
                let s_chk = self.match_sobel_fast(
                    mm_gray,
                    cell_g,
                    gwx,
                    gwy,
                    gspan,
                    16.0,
                    if is_fv { -g_theta_map } else { 0.0 },
                    if is_fv {
                        Some(0.0)
                    } else {
                        self.cone_mask_heading()
                    },
                );
                if let Some((sx, sy, sc)) = s_chk
                    && sc >= 0.30
                    && (sx - gwx).hypot(sy - gwy) <= 12.0
                {
                    verified = true;
                }
            }
            if verified && best_global.is_none_or(|b| gninl > b.2) {
                best_global = Some((gwx, gwy, gninl, gspan, g_theta_map));
            }
        }

        let (gwx, gwy, gninl, gspan, g_theta_map) = best_global?;
        self.long_pause_pending = false;
        self.relocate_tier2_left = 0;
        self.just_resumed_from_pause = false;
        self.resume_frames_left = 0;
        self.motion_fallback_frames = 0;
        self.consecutive_sift_misses = 0;
        self.sift_interframe_budget = 0;
        self.pending_layer_key = None;
        self.pending_layer_score = 0;
        self.global_vote_bins.clear();
        self.global_query_count = 0;
        self.last_zoom_tier = -1;
        self.last_sift_inliers = gninl;
        self.stationary_settled = true;
        self.update_zoom_from_span(gspan);
        self.apply_rotation_mode(g_theta_map, gninl);
        let _ = self.fsm.set_anchor(2, gwx, gwy, ts, false, None, "G");
        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((gwx, gwy)));
        self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
        Some(self.build_pose(
            ts,
            false,
            "global_teyvat_relocate",
            Some("global_teyvat_relocate".to_owned()),
            true,
            p_score,
            gninl,
        ))
    }

    pub fn step(
        &mut self,
        minimap: Option<FrameView<'_>>,
        now: Option<f64>,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        self.step_with_paimon(minimap, None, now, 1.0, underground_overlay)
    }

    pub fn step_array3(
        &mut self,
        minimap: Option<ArrayView3<'_, u8>>,
        now: Option<f64>,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.pivot_offset_frac = (0.0, 0.0);
        match minimap {
            Some(arr) => {
                let gray = if arr.dim().2 == 1 {
                    arr.slice(s![.., .., 0]).to_owned()
                } else {
                    bgr_to_gray(arr)?
                };
                self.step_core(Some(gray.view()), Some(arr), 1.0, ts, underground_overlay)
            }
            None => self.step_core(None, None, 1.0, ts, underground_overlay),
        }
    }

    pub fn step_with_paimon(
        &mut self,
        minimap: Option<FrameView<'_>>,
        paimon_maybe: Option<FrameView<'_>>,
        now: Option<f64>,
        ui_scale: f64,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.pivot_offset_frac = (0.0, 0.0);

        let pm_gray_opt = paimon_maybe.and_then(|v| frame_view_to_gray_or_bgr_gray(v).ok());
        let p_score = self.check_paimon(pm_gray_opt.as_ref().map(|a| a.view()), ui_scale);
        if p_score < self.config.paimon_thresh {
            if p_score < 0.25
                && let Some(mm) = minimap
                && is_strided_blank_or_flash_frame(mm)
            {
                self.long_pause_pending = true;
                self.relocate_tier2_left = 2;
            }
            return self.pause(Some(ts), "paimon_hidden", p_score);
        }

        let (mm_gray_opt, mm_bgr_owned) = match minimap {
            Some(view) => frame_view_to_gray_and_bgr_opt(view),
            None => (None, None),
        };
        self.step_core(
            mm_gray_opt.as_ref().map(|g| g.view()),
            mm_bgr_owned.as_ref().map(|b| b.view()),
            p_score,
            ts,
            underground_overlay,
        )
    }

    pub fn step_from_hud(
        &mut self,
        hud_tl: Option<FrameView<'_>>,
        frame_w: u32,
        frame_h: u32,
        now: Option<f64>,
        gamepad_mode: bool,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;

        let Some(hud_view) = hud_tl else {
            return self.pause(Some(ts), "empty_hud", 0.0);
        };
        if hud_view.width == 0 || hud_view.height == 0 || hud_view.data.is_empty() {
            return self.pause(Some(ts), "empty_hud", 0.0);
        }

        // `gamepad_mode` forces the controller layout; otherwise the HUD layout is auto-detected
        // every frame from the minimap border position (template-free) and, as a fallback, from
        // where the Paimon icon was matched.
        let forced = gamepad_mode;
        let mut gp = forced || self.gamepad_layout;
        self.reset_hud_calibration_if_changed((frame_w, frame_h, gp));
        let mut lay = self.get_layout(frame_w, frame_h, gp)?;
        let hud_hw = hud_view.width as usize;
        let hud_hh = hud_view.height as usize;

        // Paimon search window: identical for both layouts, but taller than `paimon_maybe_rect`
        // so the controller-scale template still fits.
        let pmx = lay.paimon_maybe_rect.x.max(0) as usize;
        let pmy = lay.paimon_maybe_rect.y.max(0) as usize;
        let pmw = lay.paimon_maybe_rect.width.max(0) as usize;
        let pmh = (lay.paimon_maybe_rect.height.max(0) as usize)
            .max((PAIMON_SEARCH_H_1080 * lay.scale_ui).round() as usize)
            .min(hud_hh.saturating_sub(pmy));
        let pm_crop = crop_frame_view_gray(hud_view, pmx, pmy, pmw, pmh);
        let (p_score, matched_gp) =
            self.check_paimon_multi(pm_crop.as_ref().map(|a| a.view()), lay.scale_ui, gp);
        let paimon_ok = self.has_paimon_tpl && p_score >= self.config.paimon_thresh;

        let (border_kb, border_gp) = self.hud_layout_border_scores(hud_view, frame_w, frame_h)?;
        let border_vote = self.border_layout_vote(border_kb, border_gp);

        if !forced {
            let paimon_vote = if paimon_ok {
                self.paimon_suggests_gamepad_layout()
            } else {
                None
            };
            if let Some(want_gp) = border_vote.or(paimon_vote) {
                if want_gp == self.gamepad_layout {
                    self.gamepad_layout_votes = 0;
                } else {
                    // Unambiguous case (minimap border only at the other layout's spot): switch on
                    // this frame so the overlay never drops while the game swaps its HUD.
                    let cur_border = if self.gamepad_layout { border_gp } else { border_kb };
                    let needed = if border_vote == Some(want_gp)
                        && cur_border < self.gate.border_coherence
                    {
                        1
                    } else {
                        GAMEPAD_LAYOUT_VOTES_TO_SWITCH
                    };
                    self.gamepad_layout_votes = self.gamepad_layout_votes.saturating_add(1);
                    if self.gamepad_layout_votes >= needed {
                        self.gamepad_layout = want_gp;
                        self.gamepad_layout_votes = 0;
                        gp = want_gp;
                        self.reset_hud_calibration_if_changed((frame_w, frame_h, gp));
                        lay = self.get_layout(frame_w, frame_h, gp)?;
                        // The crop geometry changed: inter-frame references are no longer comparable.
                        self.clear_phase_keyframe();
                        self.gate.reset_keyframe();
                    }
                }
            }
        }
        let gamepad_mode = gp;

        // A template that never matches while the minimap is clearly on screen is stale or was
        // bootstrapped from the wrong HUD layout: discard it (and its cache) and re-bootstrap.
        let border_cur = if gp { border_gp } else { border_kb };
        if self.has_paimon_tpl && !paimon_ok && border_cur >= self.gate.border_coherence {
            let since = *self.paimon_miss_since.get_or_insert(ts);
            if ts - since >= PAIMON_STALE_TEMPLATE_SECS {
                self.discard_paimon_template();
            }
        } else {
            self.paimon_miss_since = None;
        }

        if self.has_paimon_tpl
            && p_score >= 0.72
            && matched_gp == gp
            && !self.cal_locked
            && let Some((lx, ly)) = self.paimon_canvas_xy()
        {
            let px_phys = pmx as i32 + (lx * lay.scale_ui).round_ties_even() as i32;
            let py_phys = pmy as i32 + (ly * lay.scale_ui).round_ties_even() as i32;
            let raw_dx = px_phys - lay.paimon_rect.x;
            let raw_dy = py_phys - lay.paimon_rect.y;
            let lim_x = (45.0 * lay.scale_ui).round_ties_even() as i32;
            let lim_y = (25.0 * lay.scale_ui).round_ties_even() as i32;
            if raw_dx.abs() <= lim_x && raw_dy.abs() <= lim_y {
                self.cal_offset_samples.push((raw_dx, raw_dy));
                let dxs: Vec<i32> = self.cal_offset_samples.iter().map(|s| s.0).collect();
                let dys: Vec<i32> = self.cal_offset_samples.iter().map(|s| s.1).collect();
                self.cal_dx_px = median_i32_rounded(&dxs);
                self.cal_dy_px = median_i32_rounded(&dys);
                if self.cal_offset_samples.len() >= 3 {
                    self.cal_locked = true;
                }
            }
        }

        let mx = lay.minimap_rect.x;
        let my = lay.minimap_rect.y;
        let mw = lay.minimap_rect.width.max(0) as usize;
        let mh = lay.minimap_rect.height.max(0) as usize;
        let cx = (mx + self.cal_dx_px)
            .clamp(0, (hud_hw.saturating_sub(mw)) as i32) as usize;
        let cy = (my + self.cal_dy_px)
            .clamp(0, (hud_hh.saturating_sub(mh)) as i32) as usize;

        let (piv_x_1080, piv_y_1080) = if gamepad_mode {
            MINIMAP_PIVOT_GAMEPAD_1080P
        } else {
            MINIMAP_PIVOT_DESKTOP_1080P
        };
        let piv_x_edge = piv_x_1080 * lay.scale_ui + self.cal_dx_px as f64;
        let piv_y_edge = piv_y_1080 * lay.scale_ui + self.cal_dy_px as f64;
        let crop_cx_edge = cx as f64 + 0.5 * mw as f64;
        let crop_cy_edge = cy as f64 + 0.5 * mh as f64;
        self.pivot_offset_frac = if mw > 0 && mh > 0 {
            (
                ((piv_x_edge - crop_cx_edge) / mw as f64).clamp(-0.08, 0.08),
                ((piv_y_edge - crop_cy_edge) / mh as f64).clamp(-0.08, 0.08),
            )
        } else {
            (0.0, 0.0)
        };

        let (mm_gray_opt, mm_bgr_opt) = crop_frame_view_gray_and_bgr(hud_view, cx, cy, mw, mh);

        if self.has_paimon_tpl && p_score < self.config.paimon_thresh {
            if let Some(mg) = mm_gray_opt.as_ref()
                && is_strided_blank_or_flash_gray(mg.view())
            {
                self.long_pause_pending = true;
                self.relocate_tier2_left = 2;
            }
            return self.pause(Some(ts), "paimon_hidden", p_score);
        }

        let pose = self.step_core(
            mm_gray_opt.as_ref().map(|g| g.view()),
            mm_bgr_opt.as_ref().map(|b| b.view()),
            p_score,
            ts,
            underground_overlay,
        )?;

        // Bootstrap only when the minimap border confirms the layout in use, so the Paimon
        // template is never cut from the wrong HUD layout.
        if !self.has_paimon_tpl && self.paimon_cache_path.is_some() {
            if pose.state == TrackerState::Tracking
                && pose.sift_inliers >= 12
                && border_vote == Some(gamepad_mode)
            {
                self.paimon_bootstrap_streak += 1;
                if self.paimon_bootstrap_streak >= 3
                    && let Some(hud_gray) = crop_frame_view_gray(hud_view, 0, 0, hud_hw, hud_hh)
                {
                    self.try_bootstrap_paimon(hud_gray.view(), &lay);
                }
            } else {
                self.paimon_bootstrap_streak = 0;
            }
        }
        Ok(pose)
    }

    pub fn step_from_hud_array3(
        &mut self,
        hud_tl: Option<ArrayView3<'_, u8>>,
        frame_w: u32,
        frame_h: u32,
        now: Option<f64>,
        gamepad_mode: bool,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        let Some(arr) = hud_tl else {
            return self.step_from_hud(None, frame_w, frame_h, now, gamepad_mode, underground_overlay);
        };
        let (h, w, c) = arr.dim();
        let format = match c {
            1 => PixelFormat::Gray8,
            3 => PixelFormat::Bgr8,
            4 => PixelFormat::Bgra8,
            _ => return self.pause(now, "empty_hud", 0.0),
        };
        let owned;
        let data = if let Some(s) = arr.as_slice() {
            s
        } else {
            owned = arr.as_standard_layout().into_owned();
            owned.as_slice().unwrap()
        };
        let fv = FrameView {
            width: w as u32,
            height: h as u32,
            stride: w * c,
            format,
            data,
        };
        self.step_from_hud(Some(fv), frame_w, frame_h, now, gamepad_mode, underground_overlay)
    }

    pub fn step_headings_only(
        &mut self,
        minimap: Option<FrameView<'_>>,
        now: Option<f64>,
    ) -> Option<MinimapPose> {
        let view = minimap?;
        if view.width == 0 || view.height == 0 || view.format == PixelFormat::Gray8 {
            return None;
        }
        if self.fsm.state != TrackerState::Tracking
            || self.pause_start_ts.is_some()
            || self.long_pause_pending
        {
            return None;
        }
        // Cheap blank/flash gate straight from the source bytes (same samples as the BGR array
        // would give: the first three channels of every 6th pixel of every 6th row) so rejected
        // frames never pay for the full frame copy.
        let (w, h) = (view.width as usize, view.height as usize);
        let ch = view.format.channels();
        if view.stride < w * ch || view.data.len() < (h - 1) * view.stride + w * ch {
            return None;
        }
        let (s, s2, n) = strided_u8_sums(view.data, view.stride, w, h, ch, 3, 6);
        if !headings_gate_passes(s, s2, n) {
            return None;
        }
        let arr = frame_view_to_bgr_preserving_alpha(view)?;
        self.step_headings_only_gated(arr.view(), now)
    }

    pub fn step_headings_only_array3(
        &mut self,
        minimap: Option<ArrayView3<'_, u8>>,
        now: Option<f64>,
    ) -> Option<MinimapPose> {
        let arr = minimap?;
        let (h, w, c) = arr.dim();
        if h == 0 || w == 0 || (c != 3 && c != 4) {
            return None;
        }
        if self.fsm.state != TrackerState::Tracking
            || self.pause_start_ts.is_some()
            || self.long_pause_pending
        {
            return None;
        }
        let (s, s2, n) = if let Some(sl) = arr.as_slice() {
            strided_u8_sums(sl, w * c, w, h, c, 3, 6)
        } else {
            let (mut s, mut s2, mut n) = (0u64, 0u64, 0usize);
            for y in (0..h).step_by(6) {
                for x in (0..w).step_by(6) {
                    for k in 0..3 {
                        let v = arr[[y, x, k]] as u64;
                        s += v;
                        s2 += v * v;
                        n += 1;
                    }
                }
            }
            (s, s2, n)
        };
        if !headings_gate_passes(s, s2, n) {
            return None;
        }
        self.step_headings_only_gated(arr, now)
    }

    /// Post-gate part of the heading-only fast path (`arr` is BGR/BGRA, `h, w > 0`).
    fn step_headings_only_gated(
        &mut self,
        arr: ArrayView3<'_, u8>,
        now: Option<f64>,
    ) -> Option<MinimapPose> {
        let ts = self.resolve_timestamp(now);
        self.last_timestamp = ts;
        self.update_headings_from_color(Some(arr), f64::INFINITY, f64::INFINITY, f64::INFINITY, ts);
        Some(self.build_pose(ts, true, "heading_fast", None, false, 1.0, 0))
    }

    fn step_core(
        &mut self,
        mm_gray_opt: Option<ArrayView2<'_, u8>>,
        mm_bgr_opt: Option<ArrayView3<'_, u8>>,
        p_score: f64,
        ts: f64,
        underground_overlay: Option<UndergroundOverlayInput<'_>>,
    ) -> CvResult<MinimapPose> {
        self.last_match_ms = 0.0;
        if let Some(ps) = self.pause_start_ts {
            if (ts - ps) >= 1.2 {
                self.long_pause_pending = true;
                self.relocate_tier2_left = 2;
                // Re-rank underground teleport candidates around the last known position.
                self.ug_wp_candidates_map = None;
            }
            self.pause_start_ts = None;
        }

        // 1. Fast Gate + Cyan Arrow Rescue
        let mut gate_res = if let Some(bgr) = mm_bgr_opt {
            self.gate.check_array3(Some(bgr), false)
        } else {
            self.gate.check_gray(mm_gray_opt, false)
        };
        self.last_hdr_clipped = gate_res.hdr_clipped;
        if !gate_res.valid
            && gate_res.reason.as_deref() == Some("no_circular_minimap_border")
            && gate_res.inner_std >= self.config.gate_min_std
            && let Some(bgr) = mm_bgr_opt
        {
            let rescue = extract_player_arrow_360(bgr);
            if rescue.heading_deg.is_some() && rescue.confidence >= 0.55 {
                gate_res.valid = true;
                gate_res.reason = None;
            }
        }

        if !gate_res.valid {
            self.clear_phase_keyframe();
            self.cone_sector_ref = None;
            self.cone_sector_prev = None;
            self.cone_static_streak = 0;
            self.pending_body_heading = None;
            self.sift_interframe_budget = 0;
            self.zoom_alt_streak = 0;
            if self.config.hold_on_phase_exhausted
                && self.fsm.state == TrackerState::Tracking
                && self.fsm.x.is_some()
            {
                self.fsm.touch_stationary(ts)?;
                return Ok(self.build_pose(
                    ts,
                    true,
                    "gate_hold",
                    gate_res.reason,
                    false,
                    p_score,
                    0,
                ));
            }
            self.motion_fallback_frames = 0;
            let (_, _, reason) = self.fsm.update(
                &PoseMeasurement {
                    found: false,
                    reason: gate_res.reason,
                    ..PoseMeasurement::default()
                },
                ts,
            )?;
            return Ok(self.build_pose(
                ts,
                false,
                "gate_rejected",
                reason,
                false,
                p_score,
                0,
            ));
        }

        let mm_gray = mm_gray_opt.expect("valid gate implies non-empty minimap");

        // 2. Extract 360 headings
        self.update_headings_from_color(
            mm_bgr_opt,
            gate_res.frame_diff,
            gate_res.alpha_diff,
            gate_res.center_diff,
            ts,
        );

        // 3. Stationary fast-path skip
        let mut terrain_stationary = gate_res.stationary;
        if !terrain_stationary
            && !self.long_pause_pending
            && self.fsm.state == TrackerState::Tracking
            && self.fsm.x.is_some()
            && self.minimap_mode == MinimapMode::LockDirection
            && let Some(cone_h) = self.cone_mask_heading()
        {
            terrain_stationary =
                self.gate
                    .is_terrain_stationary_excluding_cones(Some(cone_h), 56.0, None);
        }

        if terrain_stationary
            && !self.long_pause_pending
            && self.ug_wp_scan.is_none()
            && self.pending_layer_score == 0
            && self.fsm.state == TrackerState::Tracking
            && self.fsm.x.is_some()
        {
            // One-shot settle on moving -> stationary transition: runs a single coarse-to-fine
            // Sobel match on the crisp static frame so residual moving lag is never frozen.
            if self.config.enable_stationary_settle
                && !self.stationary_settled
                && (self.has_paimon_tpl || self.paimon_cache_path.is_none())
                && self.span_confirmed
                && self.minimap_mode == MinimapMode::LockDirection
                && let (Some(map_id), Some(cur_x), Some(cur_y)) =
                    (self.fsm.map_id, self.fsm.x, self.fsm.y)
            {
                self.stationary_settled = true;
                let is_ug = self.fsm.is_underground;
                let floor_id = self.fsm.floor_id;
                let want_z0 =
                    self.config.enable_z0_city && self.confirmed_span_world < 195.0;
                let mut z_tier = if want_z0 { 0 } else { -1 };
                let mut cell_opt =
                    self.get_or_build_ref_cell(map_id, cur_x, cur_y, is_ug, floor_id, z_tier);
                if cell_opt.is_none() && z_tier == 0 {
                    z_tier = -1;
                    cell_opt =
                        self.get_or_build_ref_cell(map_id, cur_x, cur_y, is_ug, floor_id, -1);
                }
                if let Some(c_idx) = cell_opt {
                    let cone_excl = self.cone_mask_heading().unwrap_or(0.0);
                    if let Some((wx, wy, sc)) = self.match_sobel_fast(
                        mm_gray,
                        c_idx,
                        cur_x,
                        cur_y,
                        self.confirmed_span_world,
                        14.0,
                        0.0,
                        Some(cone_excl),
                    ) && sc >= self.config.interframe_sobel_min_corr
                        && (wx - cur_x).hypot(wy - cur_y) <= 12.0
                    {
                        let _ = self.fsm.settle_position(wx, wy, sc.clamp(0.0, 1.0), ts);
                        self.last_zoom_tier = z_tier;
                        self.motion_fallback_frames = 0;
                        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                        let cam_for_kf = self.cone_mask_heading();
                        if let Some(bgr) = mm_bgr_opt {
                            self.gate.commit_keyframe_array3(bgr, cam_for_kf);
                        } else {
                            self.gate.commit_keyframe_gray(mm_gray, cam_for_kf);
                        }
                    }
                }
            }
            if gate_res.center_diff >= self.config.gate_cone_change_diff
                || gate_res.alpha_diff >= self.config.gate_cone_change_diff
            {
                if let Some(bgr) = mm_bgr_opt {
                    self.gate.commit_heading_keyframe_array3(bgr);
                } else {
                    self.gate.commit_heading_keyframe_gray(mm_gray);
                }
            }
            self.stationary_skips += 1;
            self.fsm.touch_stationary(ts)?;
            return Ok(self.build_pose(
                ts,
                true,
                "stationary_skip",
                None,
                false,
                p_score,
                0,
            ));
        }

        let cam_for_kf = self.cone_mask_heading();
        if let Some(bgr) = mm_bgr_opt {
            self.gate.commit_keyframe_array3(bgr, cam_for_kf);
        } else {
            self.gate.commit_keyframe_gray(mm_gray, cam_for_kf);
        }

        let cone_excl = if self.minimap_mode == MinimapMode::LockDirection {
            self.cone_mask_heading().unwrap_or(0.0)
        } else {
            0.0
        };

        // Cold-start anchor search
        if self.fsm.x.is_none() || self.fsm.y.is_none() || self.fsm.map_id.is_none() {
            if let (Some(loc), Some(bgr)) = (self.global_locator.as_ref(), mm_bgr_opt)
                && let Some((g_mid, g_wx, g_wy, g_conf)) = loc(bgr, self.fsm.map_id)
            {
                let meas = PoseMeasurement {
                    found: true,
                    map_id: Some(g_mid),
                    world_x: Some(g_wx),
                    world_y: Some(g_wy),
                    confidence: g_conf,
                    is_underground: self.fsm.is_underground,
                    floor_id: self.fsm.floor_id,
                    floor_name: self.fsm.floor_name.clone(),
                    match_method: "global".to_owned(),
                    reason: None,
                };
                let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                if acc {
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((g_wx, g_wy)));
                } else {
                    self.clear_phase_keyframe();
                }
                return Ok(self.build_pose(ts, false, "global", reason, acc, p_score, 0));
            }
            if matches!(self.fsm.map_id, None | Some(2)) {
                let mm_sz = mm_gray.dim().0.min(mm_gray.dim().1);
                if let Some(cold_pose) = self.try_global_teyvat_relocate(
                    mm_gray,
                    mm_bgr_opt,
                    None,
                    None,
                    mm_sz,
                    ts,
                    p_score,
                    cone_excl,
                    Instant::now(),
                ) {
                    self.matcher_calls += 1;
                    return Ok(cold_pose);
                }
            }
            // Cold start while underground: try the underground teleport waypoints too.
            let cold_map = self.fsm.map_id.unwrap_or(2);
            let (kp_c, des_c, sz_c) = self.extract_mm_sift(mm_gray, mm_bgr_opt, 128);
            if let Some(fix) = self.probe_underground_waypoints(&kp_c, &des_c, sz_c, cold_map, None) {
                self.matcher_calls += 1;
                return Ok(self.accept_underground_waypoint_fix(
                    cold_map, fix, mm_gray, cone_excl, ts, p_score,
                ));
            }
            self.seed_phase_keyframe_lazy(mm_gray, cone_excl, None);
            let (_, _, reason) = self.fsm.update(
                &PoseMeasurement {
                    found: false,
                    reason: Some("no_anchor".to_owned()),
                    ..PoseMeasurement::default()
                },
                ts,
            )?;
            return Ok(self.build_pose(ts, false, "none", reason, false, p_score, 0));
        }

        let t_match_start = Instant::now();
        self.matcher_calls += 1;
        let map_id = self.fsm.map_id.unwrap();
        let anchor_x = self.fsm.x.unwrap();
        let anchor_y = self.fsm.y.unwrap();
        let is_ug = self.fsm.is_underground;
        let floor_id = self.fsm.floor_id;

        // Underground without overlay provider: bounded odometry hold
        if is_ug && self.ug_provider.is_none() && underground_overlay.is_none() {
            self.ensure_phase_keyframe_ready();
            let curr_phase = self.prepare_phase_patch(mm_gray, Some(cone_excl));
            let phase_res = curr_phase
                .as_ref()
                .and_then(|cp| self.run_phase_correlate_fallback(cp.view()));
            if let Some(est) = phase_res {
                let step_d = (est.world_x - anchor_x).hypot(est.world_y - anchor_y);
                if step_d <= 18.0 {
                    let meas = PoseMeasurement {
                        found: true,
                        map_id: Some(map_id),
                        world_x: Some(est.world_x),
                        world_y: Some(est.world_y),
                        confidence: est.confidence,
                        is_underground: true,
                        floor_id,
                        floor_name: self.fsm.floor_name.clone(),
                        match_method: "motion".to_owned(),
                        reason: None,
                    };
                    let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                    if acc
                        && est.should_promote
                        && let Some(cp) = curr_phase
                    {
                        self.promote_phase_keyframe(cp, est.world_x, est.world_y);
                    }
                    self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                    return Ok(self.build_pose(
                        ts,
                        false,
                        "underground_odometry",
                        reason,
                        false,
                        p_score,
                        0,
                    ));
                }
            } else if self.phase_keyframe_gray.is_none()
                && let Some(cp) = curr_phase
            {
                self.promote_phase_keyframe(cp, anchor_x, anchor_y);
            }
            self.fsm.touch_stationary(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                true,
                "underground_hold",
                None,
                false,
                p_score,
                0,
            ));
        }

        self.layer_probe_tick += 1;

        // 4B. Hybrid Inter-Frame Zero-Mean Sobel Fast Path (skipped while Paimon bootstrap is pending!)
        if self.config.enable_interframe_sobel
            && self.sift_interframe_budget > 0
            && (self.has_paimon_tpl || self.paimon_cache_path.is_none())
            && self.span_confirmed
            && self.minimap_mode == MinimapMode::LockDirection
            && !self.just_resumed_from_pause
            && !self.long_pause_pending
            && self.consecutive_sift_misses == 0
            && self.pending_layer_score == 0
        {
            let want_z0_fast =
                self.config.enable_z0_city && self.confirmed_span_world < 195.0;
            let mut z_tier_fast = if want_z0_fast { 0 } else { -1 };
            let mut cell_fast = self.get_or_build_ref_cell(
                map_id,
                anchor_x,
                anchor_y,
                is_ug,
                floor_id,
                z_tier_fast,
            );
            if cell_fast.is_none() && z_tier_fast == 0 {
                z_tier_fast = -1;
                cell_fast =
                    self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, -1);
            }
            self.sift_interframe_budget -= 1;
            if let Some(cf_idx) = cell_fast {
                let fast_res = self.match_sobel_fast(
                    mm_gray,
                    cf_idx,
                    anchor_x,
                    anchor_y,
                    self.confirmed_span_world,
                    18.0,
                    0.0,
                    Some(cone_excl),
                );
                if let Some((wx, wy, sc)) = fast_res
                    && sc >= self.config.interframe_sobel_min_corr
                    && (wx - anchor_x).hypot(wy - anchor_y) <= 24.0
                {
                    self.last_zoom_tier = z_tier_fast;
                    self.motion_fallback_frames = 0;
                    self.view_heading = self.camera_heading;
                    let meas = PoseMeasurement {
                        found: true,
                        map_id: Some(map_id),
                        world_x: Some(wx),
                        world_y: Some(wy),
                        confidence: sc.clamp(0.0, 1.0),
                        is_underground: is_ug,
                        floor_id,
                        floor_name: self.fsm.floor_name.clone(),
                        match_method: "hd_sobel_fast".to_owned(),
                        reason: None,
                    };
                    let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                    if acc {
                        self.stationary_settled = false;
                        self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                    } else {
                        self.clear_phase_keyframe();
                    }
                    self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                    return Ok(self.build_pose(
                        ts,
                        false,
                        "hd_sobel_fast",
                        reason,
                        acc,
                        p_score,
                        0,
                    ));
                }
            }
            self.sift_interframe_budget = 0;
        }

        // 5. Primary: Single-pass Local-Cell SIFT (128x128)
        let (kp_m, des_m, mm_sz) = self.extract_mm_sift(mm_gray, mm_bgr_opt, 128);
        let wide_search = self.just_resumed_from_pause || self.consecutive_sift_misses >= 2;
        let max_dist = if wide_search { 320.0 } else { 85.0 };
        let want_z0 = self.config.enable_z0_city
            && !wide_search
            && !self.long_pause_pending
            && self.span_confirmed
            && self.confirmed_span_world < 195.0;
        let mut z_tier = if want_z0 { 0 } else { -1 };
        let mut cell_opt =
            self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, z_tier);
        if cell_opt.is_none() && z_tier == 0 {
            z_tier = -1;
            cell_opt = self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, -1);
        }

        let mut sift_res = None;
        if let Some(c_idx) = cell_opt
            && let Some(cand) =
                self.match_sift_feats(&kp_m, &des_m, mm_sz, c_idx, anchor_x, anchor_y, max_dist)
        {
            let c_dist = (cand.0 - anchor_x).hypot(cand.1 - anchor_y);
            if c_dist <= 85.0 || (self.just_resumed_from_pause && cand.2 >= 7) || cand.2 >= 9 {
                sift_res = Some(cand);
            }
        }

        if sift_res.is_none() && z_tier == 0 {
            z_tier = -1;
            if let Some(cell_n1) =
                self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, -1)
            {
                cell_opt = Some(cell_n1);
                if let Some(cand) =
                    self.match_sift_feats(&kp_m, &des_m, mm_sz, cell_n1, anchor_x, anchor_y, max_dist)
                {
                    let c_dist = (cand.0 - anchor_x).hypot(cand.1 - anchor_y);
                    if c_dist <= 85.0 || cand.2 >= 9 {
                        sift_res = Some(cand);
                    }
                }
            }
        } else if z_tier == -1
            && self.config.enable_z0_city
            && sift_res.is_none_or(|r| r.3 < 195.0 && r.2 < 14)
            && (is_ug
                || self.zoom_regime == ZoomRegime::City
                || !self.span_confirmed
                || self.confirmed_span_world < 210.0
                || self.just_resumed_from_pause)
            && let Some(cell_z0) =
                self.get_or_build_ref_cell(map_id, anchor_x, anchor_y, is_ug, floor_id, 0)
            && let Some(cand) =
                self.match_sift_feats(&kp_m, &des_m, mm_sz, cell_z0, anchor_x, anchor_y, max_dist)
        {
            let c_dist = (cand.0 - anchor_x).hypot(cand.1 - anchor_y);
            if (c_dist <= 85.0 || (self.just_resumed_from_pause && cand.2 >= 7) || cand.2 >= 9)
                && sift_res.is_none_or(|prev| cand.2 > prev.2)
            {
                sift_res = Some(cand);
                z_tier = 0;
                cell_opt = Some(cell_z0);
            }
        }

        self.last_zoom_tier = z_tier;

        // 5B. Automatic Surface <-> Underground floor switch probe
        let cur_ninl = sift_res.map_or(0, |r| r.2);
        self.last_sift_inliers = cur_ninl;
        if sift_res.is_some() && cur_ninl >= 10 {
            self.pending_layer_key = None;
            self.pending_layer_score = 0;
        } else if self.ug_provider.is_some()
            && self.config.enable_auto_layer
            && ((sift_res.is_none()
                && (self.just_resumed_from_pause
                    || self.consecutive_sift_misses >= 1
                    || self.pending_layer_score > 0))
                || (self.layer_probe_tick.is_multiple_of(12) && cur_ninl < 10))
            && let Some(layer_pose) = self.probe_candidate_layers(
                &kp_m,
                &des_m,
                mm_sz,
                mm_gray,
                cone_excl,
                map_id,
                anchor_x,
                anchor_y,
                is_ug,
                floor_id,
                cur_ninl,
                max_dist,
                self.just_resumed_from_pause,
                ts,
                p_score,
            )
        {
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(layer_pose);
        }

        // 5C. Tier-2 Post-Loading Neighbor Probing (+-380w)
        let mut tier2_reacquire = false;
        if sift_res.is_none() && self.long_pause_pending && self.relocate_tier2_left > 0 {
            self.relocate_tier2_left -= 1;
            if let Some(TieredSiftHit {
                hit: cand_t2,
                tier: t2_tier,
            }) = self.probe_tier2_neighbors(
                &kp_m, &des_m, mm_sz, map_id, anchor_x, anchor_y, is_ug, floor_id,
            ) {
                sift_res = Some(cand_t2);
                self.last_zoom_tier = t2_tier;
                tier2_reacquire = true;
            }
        }

        if let Some((wx, wy, ninl, span_w, theta_map)) = sift_res {
            let dist_from_anchor = (wx - anchor_x).hypot(wy - anchor_y);
            let was_resumed = self.just_resumed_from_pause;
            self.motion_fallback_frames = 0;
            self.consecutive_sift_misses = 0;
            self.just_resumed_from_pause = false;
            self.resume_frames_left = 0;
            self.long_pause_pending = false;
            self.relocate_tier2_left = 0;
            self.global_vote_bins.clear();
            self.global_query_count = 0;

            self.update_zoom_from_span(span_w);
            self.apply_rotation_mode(theta_map, ninl);

            if (was_resumed && dist_from_anchor > 55.0 && ninl >= 7) || tier2_reacquire {
                self.sift_interframe_budget = 0;
                self.stationary_settled = true;
                let fname = self.fsm.floor_name.clone();
                self.fsm
                    .set_anchor(map_id, wx, wy, ts, is_ug, floor_id, &fname)?;
                self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(
                    ts,
                    false,
                    if tier2_reacquire {
                        "hd_sift_tier2"
                    } else {
                        "hd_sift_reacquire"
                    },
                    Some(
                        if tier2_reacquire {
                            "tier2_reacquire"
                        } else {
                            "post_pause_reacquire"
                        }
                        .to_owned(),
                    ),
                    true,
                    p_score,
                    ninl,
                ));
            }

            let conf = (0.45 + 0.04 * ninl as f64).min(0.98);
            let meas = PoseMeasurement {
                found: true,
                map_id: Some(map_id),
                world_x: Some(wx),
                world_y: Some(wy),
                confidence: conf,
                is_underground: is_ug,
                floor_id,
                floor_name: self.fsm.floor_name.clone(),
                match_method: "hd_sift".to_owned(),
                reason: None,
            };
            let (acc, _, reason) = self.fsm.update(&meas, ts)?;
            if acc {
                self.stationary_settled = false;
                self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
            } else {
                self.clear_phase_keyframe();
            }
            let should_bc = acc && ninl >= self.config.broadcast_min_sift_inliers;
            if acc
                && ninl >= 10
                && self.minimap_mode == MinimapMode::LockDirection
                && self.span_confirmed
                && self.config.enable_interframe_sobel
            {
                self.sift_interframe_budget = self.config.interframe_sobel_k;
            } else {
                self.sift_interframe_budget = 0;
            }
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "hd_sift",
                reason,
                should_bc,
                p_score,
                ninl,
            ));
        }

        self.sift_interframe_budget = 0;
        self.consecutive_sift_misses += 1;
        if self.resume_frames_left > 0 {
            self.resume_frames_left -= 1;
            if self.resume_frames_left == 0 {
                self.just_resumed_from_pause = false;
            }
        }

        // 5D. Safe Relocating Guard + Tier-3 Full-Teyvat Global Auto-Relocate
        if self.config.enable_relocating_guard && self.long_pause_pending {
            let strict_sobel = if let Some(c_idx) = cell_opt
                && self.span_confirmed
            {
                let is_fv = self.minimap_mode == MinimapMode::FollowView;
                self.match_sobel_fast(
                    mm_gray,
                    c_idx,
                    anchor_x,
                    anchor_y,
                    self.confirmed_span_world,
                    24.0,
                    if is_fv { -self.map_rotation_deg } else { 0.0 },
                    if is_fv {
                        Some(0.0)
                    } else {
                        self.cone_mask_heading()
                    },
                )
            } else {
                None
            };

            if let Some((wx, wy, sc)) = strict_sobel
                && sc >= 0.58
            {
                self.long_pause_pending = false;
                self.relocate_tier2_left = 0;
                self.just_resumed_from_pause = false;
                self.motion_fallback_frames = 0;
                self.global_vote_bins.clear();
                self.global_query_count = 0;
                let meas = PoseMeasurement {
                    found: true,
                    map_id: Some(map_id),
                    world_x: Some(wx),
                    world_y: Some(wy),
                    confidence: sc.min(1.0),
                    is_underground: is_ug,
                    floor_id,
                    floor_name: self.fsm.floor_name.clone(),
                    match_method: "hd_sobel_resume".to_owned(),
                    reason: None,
                };
                let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                if acc {
                    self.stationary_settled = false;
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                } else {
                    self.clear_phase_keyframe();
                }
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(ts, false, "hd_sobel", reason, acc, p_score, 0));
            }

            // While an underground hit is being verified the minimap shows a floor, so skip the
            // (surface-only, costly) global query; it resumes if the verification rejects it.
            if map_id == 2
                && self.ug_wp_scan.is_none()
                && let Some(glob_pose) = self.try_global_teyvat_relocate(
                    mm_gray,
                    mm_bgr_opt,
                    Some(&kp_m),
                    Some(&des_m),
                    mm_sz,
                    ts,
                    p_score,
                    cone_excl,
                    t_match_start,
                )
            {
                return Ok(glob_pose);
            }

            // Teleport onto an underground floor: the surface-only global index above cannot see
            // it, so also try the waypoints that sit on underground floors.
            if let Some(fix) = self.probe_underground_waypoints(
                &kp_m,
                &des_m,
                mm_sz,
                map_id,
                Some((anchor_x, anchor_y)),
            ) {
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.accept_underground_waypoint_fix(
                    map_id, fix, mm_gray, cone_excl, ts, p_score,
                ));
            }

            self.clear_phase_keyframe();
            self.fsm.touch_stationary(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "relocating_hold",
                Some("teleport_relocating_hold".to_owned()),
                false,
                p_score,
                0,
            ));
        }

        // 6. Secondary Fallback: Fast Zero-Mean Sobel
        let mut sobel_res: Option<(f64, f64, f64)> = None;
        if let Some(c_idx) = cell_opt {
            let probe_spans: &[f64] = if self.span_confirmed {
                &[self.confirmed_span_world]
            } else {
                &[180.0, 360.0]
            };
            let is_fv = self.minimap_mode == MinimapMode::FollowView;
            let pre_rot = if is_fv { -self.map_rotation_deg } else { 0.0 };
            let cone_h = if is_fv {
                Some(0.0)
            } else {
                self.cone_mask_heading()
            };
            for &p_span in probe_spans {
                if let Some(cand_s) = self.match_sobel_fast(
                    mm_gray, c_idx, anchor_x, anchor_y, p_span, 42.0, pre_rot, cone_h,
                ) && sobel_res.is_none_or(|b| cand_s.2 > b.2)
                {
                    sobel_res = Some(cand_s);
                    if !self.span_confirmed && cand_s.2 >= self.config.sobel_min_corr {
                        self.confirmed_span_world = p_span;
                    }
                }
            }
        }
        if let Some((wx, wy, sc)) = sobel_res
            && sc >= self.config.sobel_min_corr
        {
            self.motion_fallback_frames = 0;
            self.view_heading = if self.minimap_mode == MinimapMode::FollowView {
                Some(wrap_angle_360(-self.map_rotation_deg))
            } else {
                self.camera_heading
            };
            let meas = PoseMeasurement {
                found: true,
                map_id: Some(map_id),
                world_x: Some(wx),
                world_y: Some(wy),
                confidence: sc.clamp(0.0, 1.0),
                is_underground: is_ug,
                floor_id,
                floor_name: self.fsm.floor_name.clone(),
                match_method: "hd_sobel".to_owned(),
                reason: None,
            };
            let (acc, _, reason) = self.fsm.update(&meas, ts)?;
            if acc {
                self.stationary_settled = false;
                self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
            } else {
                self.clear_phase_keyframe();
            }
            let should_bc = acc && sc >= self.config.broadcast_min_sobel_corr;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "hd_sobel",
                reason,
                should_bc,
                p_score,
                0,
            ));
        }

        // 6B. Legacy z=-2 Annulus / ORB fallback
        if !is_ug {
            let (l_wx_opt, l_wy_opt, l_corr, l_method, zoom_pending) =
                self.legacy_annulus_or_orb_match(mm_gray, map_id, anchor_x, anchor_y);
            if let (Some(l_wx), Some(l_wy)) = (l_wx_opt, l_wy_opt)
                && l_corr >= self.config.template_min_corr
                && (l_corr >= 0.65 || (l_wx - anchor_x).hypot(l_wy - anchor_y) <= 45.0)
            {
                self.motion_fallback_frames = 0;
                let meas = PoseMeasurement {
                    found: true,
                    map_id: Some(map_id),
                    world_x: Some(l_wx),
                    world_y: Some(l_wy),
                    confidence: l_corr.clamp(0.0, 1.0),
                    is_underground: is_ug,
                    floor_id,
                    floor_name: self.fsm.floor_name.clone(),
                    match_method: l_method.clone(),
                    reason: None,
                };
                let (acc, _, reason) = self.fsm.update(&meas, ts)?;
                if acc {
                    self.stationary_settled = false;
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((l_wx, l_wy)));
                } else {
                    self.clear_phase_keyframe();
                }
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(ts, false, &l_method, reason, acc, p_score, 0));
            }
            if zoom_pending && l_corr < self.config.template_min_corr {
                let (_, _, reason) = self.fsm.update(
                    &PoseMeasurement {
                        found: false,
                        reason: Some("zoom_switch_pending".to_owned()),
                        ..PoseMeasurement::default()
                    },
                    ts,
                )?;
                if self.fsm.state == TrackerState::Lost {
                    self.clear_phase_keyframe();
                } else {
                    self.seed_phase_keyframe_lazy(mm_gray, cone_excl, None);
                }
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(
                    ts,
                    false,
                    "zoom_switch_pending",
                    reason,
                    false,
                    p_score,
                    0,
                ));
            }
        }

        // 6C. Prolonged drift / silent portal recovery without a loading pause:
        // When `hold_on_phase_exhausted` keeps the tracker in `anchor_hold` after an unannounced
        // portal, elevator, or uncached layer transition, run throttled, strictly-verified Tier-2,
        // global Teyvat, and underground-waypoint recovery so the player never has to teleport out.
        if !self.long_pause_pending
            && self.consecutive_sift_misses >= 12
            && (!terrain_stationary || self.ug_wp_scan.is_some())
            && kp_m.len() >= self.config.sift_min_inliers
        {
            if self.consecutive_sift_misses.is_multiple_of(6)
                && let Some(TieredSiftHit {
                    hit: (wx, wy, ninl, span_w, theta_map),
                    tier: t2_tier,
                }) = self.probe_tier2_neighbors(
                    &kp_m, &des_m, mm_sz, map_id, anchor_x, anchor_y, is_ug, floor_id,
                )
            {
                self.motion_fallback_frames = 0;
                self.consecutive_sift_misses = 0;
                self.just_resumed_from_pause = false;
                self.resume_frames_left = 0;
                self.global_vote_bins.clear();
                self.global_query_count = 0;
                self.ug_wp_scan = None;
                self.last_zoom_tier = t2_tier;
                self.last_sift_inliers = ninl;
                self.stationary_settled = true;
                self.update_zoom_from_span(span_w);
                self.apply_rotation_mode(theta_map, ninl);
                let fname = self.fsm.floor_name.clone();
                self.fsm
                    .set_anchor(map_id, wx, wy, ts, is_ug, floor_id, &fname)?;
                self.seed_phase_keyframe_lazy(mm_gray, cone_excl, Some((wx, wy)));
                self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                return Ok(self.build_pose(
                    ts,
                    false,
                    "hd_sift_tier2",
                    Some("anchor_hold_tier2_recovery".to_owned()),
                    true,
                    p_score,
                    ninl,
                ));
            }
            if self.consecutive_sift_misses >= 18 {
                if map_id == 2
                    && self.ug_wp_scan.is_none()
                    && let Some(glob_pose) = self.try_global_teyvat_relocate(
                        mm_gray,
                        mm_bgr_opt,
                        Some(&kp_m),
                        Some(&des_m),
                        mm_sz,
                        ts,
                        p_score,
                        cone_excl,
                        t_match_start,
                    )
                {
                    return Ok(glob_pose);
                }
                if let Some(fix) = self.probe_underground_waypoints(
                    &kp_m,
                    &des_m,
                    mm_sz,
                    map_id,
                    Some((anchor_x, anchor_y)),
                ) {
                    self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
                    return Ok(self.accept_underground_waypoint_fix(
                        map_id, fix, mm_gray, cone_excl, ts, p_score,
                    ));
                }
            }
        }

        // 7. Bounded Dual-Space Keyframe phaseCorrelate fallback + Peak Veto
        if self.pending_layer_score > 0 && cur_ninl == 0 {
            self.clear_phase_keyframe();
            self.fsm.touch_stationary(ts)?;
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            return Ok(self.build_pose(
                ts,
                false,
                "anchor_hold",
                Some("pending_layer_hold".to_owned()),
                false,
                p_score,
                0,
            ));
        }

        self.ensure_phase_keyframe_ready();
        let curr_phase = self.prepare_phase_patch(mm_gray, Some(cone_excl));

        if self.motion_fallback_frames >= self.config.max_phase_fallback_frames {
            self.clear_phase_keyframe();
            self.prev_mm_gray_for_phase = Some(mm_gray.to_owned());
            self.prev_cone_excl_for_phase = Some(cone_excl);
            self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
            if self.config.hold_on_phase_exhausted {
                self.fsm.touch_stationary(ts)?;
                return Ok(self.build_pose(
                    ts,
                    false,
                    "anchor_hold",
                    Some("low_texture_hold".to_owned()),
                    false,
                    p_score,
                    0,
                ));
            }
            self.fsm.force_lost(ts)?;
            return Ok(self.build_pose(
                ts,
                false,
                "phase_budget_exhausted",
                Some("motion_fallback_budget_exceeded".to_owned()),
                false,
                p_score,
                0,
            ));
        }

        let phase_res = curr_phase
            .as_ref()
            .and_then(|cp| self.run_phase_correlate_fallback(cp.view()));

        let match_method: String;
        let reason: Option<String>;
        if let Some(est) = phase_res {
            self.motion_fallback_frames += 1;
            match_method = "motion".to_owned();
            let meas = PoseMeasurement {
                found: true,
                map_id: Some(map_id),
                world_x: Some(est.world_x),
                world_y: Some(est.world_y),
                confidence: est.confidence,
                is_underground: is_ug,
                floor_id,
                floor_name: self.fsm.floor_name.clone(),
                match_method: "motion".to_owned(),
                reason: None,
            };
            let (acc, _, rsn) = self.fsm.update(&meas, ts)?;
            if acc {
                self.stationary_settled = false;
                if est.should_promote
                    && let Some(cp) = curr_phase
                {
                    self.promote_phase_keyframe(cp, est.world_x, est.world_y);
                }
            }
            reason = rsn;
        } else {
            // Seed keyframe only when none exists yet; never overwrite a valid keyframe with a
            // peak-vetoed frame so the anchor remains uncorrupted.
            if self.phase_keyframe_gray.is_none()
                && let Some(cp) = curr_phase
            {
                self.promote_phase_keyframe(cp, anchor_x, anchor_y);
            }
            if self.config.hold_on_phase_exhausted
                && self.fsm.state == TrackerState::Tracking
                && self.fsm.x.is_some()
            {
                self.fsm.touch_stationary(ts)?;
                match_method = "anchor_hold".to_owned();
                reason = Some("low_texture_hold".to_owned());
            } else {
                match_method = "none".to_owned();
                (_, _, reason) = self.fsm.update(
                    &PoseMeasurement {
                        found: false,
                        reason: Some("template_and_phase_failed".to_owned()),
                        ..PoseMeasurement::default()
                    },
                    ts,
                )?;
                if self.fsm.state == TrackerState::Lost {
                    self.clear_phase_keyframe();
                }
            }
        }

        // 8. Optional explicit multi-layer floor comparison
        if let Some(ug_in) = underground_overlay
            && self.fsm.state == TrackerState::Tracking
            && let (Some(fx), Some(fy), Some(fmid)) = (self.fsm.x, self.fsm.y, self.fsm.map_id)
        {
            let span_w = if self.span_confirmed {
                self.confirmed_span_world
            } else {
                self.span_for_regime(self.zoom_regime)
            };
            let half_e = 0.5 * span_w;
            let cmp_ppu = 0.5;
            let (surf_p, _) = self.tile_cache.extract_local_patch(fmid, fx, fy, half_e, cmp_ppu);
            let (ug_p, _) = self.tile_cache.extract_underground_patch(
                Some(ug_in.image),
                &ug_in.bounds,
                fx,
                fy,
                half_e,
                cmp_ppu,
                None,
            );
            if let (Some(sp), Some(up)) = (surf_p, ug_p) {
                self.compare_surface_vs_underground_gray(
                    mm_gray,
                    Some(sp.view()),
                    Some(up.view()),
                    ug_in.floor_id,
                    ug_in.floor_name,
                    Some(cmp_ppu),
                    true,
                );
            }
        }

        self.last_match_ms = t_match_start.elapsed().as_secs_f64() * 1000.0;
        Ok(self.build_pose(ts, false, &match_method, reason, false, p_score, 0))
    }
}

fn frame_view_to_gray_or_bgr_gray(view: FrameView<'_>) -> CvResult<Array2<u8>> {
    crate::ops::color::frame_view_to_gray_array(view)
}

fn frame_view_to_bgr_preserving_alpha(view: FrameView<'_>) -> Option<Array3<u8>> {
    match view.format {
        PixelFormat::Gray8 => None,
        PixelFormat::Bgr8 | PixelFormat::Bgra8 => frame_view_to_array3(view).ok(),
        PixelFormat::Rgba8 => {
            let arr = frame_view_to_array3(view).ok()?;
            crate::ops::color::swap_rb(arr.view()).ok()
        }
    }
}

fn frame_view_to_gray_and_bgr_opt(view: FrameView<'_>) -> (Option<Array2<u8>>, Option<Array3<u8>>) {
    if view.width == 0 || view.height == 0 || view.data.is_empty() {
        return (None, None);
    }
    match view.format {
        PixelFormat::Gray8 => (frame_view_to_gray_or_bgr_gray(view).ok(), None),
        PixelFormat::Bgr8 | PixelFormat::Bgra8 | PixelFormat::Rgba8 => {
            let Some(bgr) = frame_view_to_bgr_preserving_alpha(view) else {
                return (None, None);
            };
            let gray = bgr_to_gray(bgr.view()).ok();
            (gray, Some(bgr))
        }
    }
}

fn crop_frame_view_gray(
    view: FrameView<'_>,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> Option<Array2<u8>> {
    let vw = view.width as usize;
    let vh = view.height as usize;
    let x1 = vw.min(x0 + w);
    let y1 = vh.min(y0 + h);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    let ch = view.format.channels();
    if view.stride < vw * ch || view.data.len() < (vh - 1) * view.stride + vw * ch {
        return None;
    }
    let cw = x1 - x0;
    let ch_h = y1 - y0;
    let mut out = Array2::<u8>::zeros((ch_h, cw));
    let dst = out.as_slice_mut()?;
    let fmt = view.format;
    for (dy, dst_row) in dst.chunks_exact_mut(cw).enumerate() {
        let base = (y0 + dy) * view.stride;
        match fmt {
            PixelFormat::Gray8 => {
                dst_row.copy_from_slice(&view.data[base + x0..base + x1]);
            }
            PixelFormat::Bgr8 | PixelFormat::Bgra8 => {
                let src = &view.data[base + x0 * ch..base + x1 * ch];
                for (d, px) in dst_row.iter_mut().zip(src.chunks_exact(ch)) {
                    *d = bgr_px_to_gray(px[0], px[1], px[2]);
                }
            }
            PixelFormat::Rgba8 => {
                let src = &view.data[base + x0 * 4..base + x1 * 4];
                for (d, px) in dst_row.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
                    *d = bgr_px_to_gray(px[2], px[1], px[0]);
                }
            }
        }
    }
    Some(out)
}

fn crop_frame_view_gray_and_bgr(
    view: FrameView<'_>,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
) -> (Option<Array2<u8>>, Option<Array3<u8>>) {
    let vw = view.width as usize;
    let vh = view.height as usize;
    let x1 = vw.min(x0 + w);
    let y1 = vh.min(y0 + h);
    if x1 <= x0 || y1 <= y0 {
        return (None, None);
    }
    let ch = view.format.channels();
    if view.stride < vw * ch || view.data.len() < (vh - 1) * view.stride + vw * ch {
        return (None, None);
    }
    if view.format == PixelFormat::Gray8 {
        return (crop_frame_view_gray(view, x0, y0, w, h), None);
    }
    let cw = x1 - x0;
    let ch_h = y1 - y0;
    let out_c = if ch == 4 { 4 } else { 3 };
    let mut bgr = Array3::<u8>::zeros((ch_h, cw, out_c));
    let mut gray = Array2::<u8>::zeros((ch_h, cw));
    let (Some(bgr_s), Some(gray_s)) = (bgr.as_slice_mut(), gray.as_slice_mut()) else {
        return (None, None);
    };
    let fmt = view.format;
    for dy in 0..ch_h {
        let base = (y0 + dy) * view.stride + x0 * ch;
        let src = &view.data[base..base + cw * ch];
        let bgr_row = &mut bgr_s[dy * cw * out_c..(dy + 1) * cw * out_c];
        let gray_row = &mut gray_s[dy * cw..(dy + 1) * cw];
        match fmt {
            PixelFormat::Bgr8 => {
                for ((px, d), g) in src
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(bgr_row.as_chunks_mut::<3>().0.iter_mut())
                    .zip(gray_row.iter_mut())
                {
                    *d = *px;
                    *g = bgr_px_to_gray(px[0], px[1], px[2]);
                }
            }
            PixelFormat::Bgra8 => {
                for ((px, d), g) in src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(bgr_row.as_chunks_mut::<4>().0.iter_mut())
                    .zip(gray_row.iter_mut())
                {
                    *d = *px;
                    *g = bgr_px_to_gray(px[0], px[1], px[2]);
                }
            }
            PixelFormat::Rgba8 => {
                for ((px, d), g) in src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(bgr_row.as_chunks_mut::<4>().0.iter_mut())
                    .zip(gray_row.iter_mut())
                {
                    *d = [px[2], px[1], px[0], px[3]];
                    *g = bgr_px_to_gray(px[2], px[1], px[0]);
                }
            }
            PixelFormat::Gray8 => unreachable!(),
        }
    }
    (Some(gray), Some(bgr))
}

fn is_strided_blank_or_flash_gray(gray: ArrayView2<'_, u8>) -> bool {
    let (h, w) = gray.dim();
    let (mut s, mut s2, mut n) = (0u64, 0u64, 0usize);
    for y in (0..h).step_by(4) {
        for x in (0..w).step_by(4) {
            let v = gray[[y, x]] as u64;
            s += v;
            s2 += v * v;
            n += 1;
        }
    }
    let (mean, std) = mean_std_from_sums(s, s2, n);
    std < 12.0 || !(22.0..=238.0).contains(&mean)
}

fn is_strided_blank_or_flash_frame(view: FrameView<'_>) -> bool {
    let w = view.width as usize;
    let h = view.height as usize;
    let ch = view.format.channels();
    if w == 0 || h == 0 || view.stride < w * ch || view.data.len() < (h - 1) * view.stride + w * ch
    {
        return false;
    }
    let (s, s2, n) = strided_u8_sums(view.data, view.stride, w, h, ch, ch, 4);
    let (mean, std) = mean_std_from_sums(s, s2, n);
    std < 12.0 || !(22.0..=238.0).contains(&mean)
}

// ---------------------------------------------------------------------------
// Exponential Backoff Scheduler & Single-Owner Daemon Worker
// ---------------------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct LocalizationScheduler {
    pub tracking_interval: f64,
    pub lost_base_interval: f64,
    pub lost_max_interval: f64,
    pub backoff_factor: f64,
    last_run_at: Option<f64>,
    consecutive_misses: usize,
}

impl Default for LocalizationScheduler {
    fn default() -> Self {
        Self::new(0.10, 0.25, 2.0, 1.45)
    }
}

impl LocalizationScheduler {
    pub fn new(
        tracking_interval: f64,
        lost_base_interval: f64,
        lost_max_interval: f64,
        backoff_factor: f64,
    ) -> Self {
        Self {
            tracking_interval,
            lost_base_interval,
            lost_max_interval,
            backoff_factor,
            last_run_at: None,
            consecutive_misses: 0,
        }
    }

    #[inline]
    pub fn consecutive_misses(&self) -> usize {
        self.consecutive_misses
    }

    pub fn interval_for(&self, state: TrackerState) -> f64 {
        if state == TrackerState::Tracking {
            return self.tracking_interval;
        }
        let exp = self.consecutive_misses.min(8) as i32;
        let backoff = self.lost_base_interval * self.backoff_factor.powi(exp);
        backoff.min(self.lost_max_interval)
    }

    pub fn due(&self, now: f64, state: TrackerState) -> bool {
        self.last_run_at
            .is_none_or(|t| (now - t + 1e-9) >= self.interval_for(state))
    }

    pub fn mark_run(&mut self, now: f64) {
        self.last_run_at = Some(now);
    }

    pub fn observe_result(&mut self, found: bool, state: TrackerState) {
        if found || state == TrackerState::Tracking {
            self.consecutive_misses = 0;
        } else {
            self.consecutive_misses += 1;
        }
    }

    pub fn force_next(&mut self) {
        self.last_run_at = None;
        self.consecutive_misses = 0;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveResult {
    pub pose: MinimapPose,
    pub captured_at: f64,
    pub processing_ms: f64,
    pub generation: u64,
    pub search_mode: String,
}

pub fn visible_snapshot(
    result: Option<&LiveResult>,
    now: Option<f64>,
    max_age: f64,
) -> Option<MinimapPose> {
    let res = result?;
    let ts = now.unwrap_or(res.captured_at);
    if (ts - res.captured_at) > max_age {
        let mut clamped = res.pose.clone();
        clamped.state = TrackerState::Lost;
        clamped.world_x = None;
        clamped.world_y = None;
        clamped.lat = None;
        clamped.lng = None;
        clamped.confidence = 0.0;
        clamped.reason = Some("capture_expired".to_owned());
        Some(clamped)
    } else {
        Some(res.pose.clone())
    }
}

struct WorkerShared {
    generation: u64,
    paused: bool,
    latest: Option<LiveResult>,
    pending_anchor: Option<(i32, f64, f64, bool, Option<i32>, String)>,
    error: Option<String>,
}

pub type CaptureFrameFn = Box<dyn FnMut() -> Option<gh_core::frame::FrameBuf> + Send>;

pub struct LocalizationWorker {
    shared: Arc<Mutex<WorkerShared>>,
    stop_flag: Arc<AtomicBool>,
    cvar: Arc<Condvar>,
    max_age: f64,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    thread: Option<JoinHandle<()>>,
}

impl LocalizationWorker {
    pub fn new(
        mut tracker: HybridMinimapTracker,
        mut capture_fn: CaptureFrameFn,
        mut scheduler: LocalizationScheduler,
        max_age: f64,
        poll_sleep: Duration,
        clock: Option<Arc<dyn Fn() -> f64 + Send + Sync>>,
    ) -> Self {
        let start_inst = Instant::now();
        let clock_fn: Arc<dyn Fn() -> f64 + Send + Sync> =
            clock.unwrap_or_else(|| Arc::new(move || start_inst.elapsed().as_secs_f64()));
        let shared = Arc::new(Mutex::new(WorkerShared {
            generation: 0,
            paused: false,
            latest: None,
            pending_anchor: None,
            error: None,
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let cvar = Arc::new(Condvar::new());
        let poll_dur = poll_sleep.max(Duration::from_millis(1));

        let shared_w = Arc::clone(&shared);
        let stop_w = Arc::clone(&stop_flag);
        let cvar_w = Arc::clone(&cvar);
        let clock_w = Arc::clone(&clock_fn);

        let handle = std::thread::Builder::new()
            .name("genshin-helper-minimap-worker".to_owned())
            .spawn(move || {
                let mut seen_generation: u64 = u64::MAX;
                let mut was_paused = false;
                while !stop_w.load(Ordering::Acquire) {
                    let (current, paused, pending_anchor) = {
                        let mut g = shared_w.lock().expect("worker shared lock");
                        (g.generation, g.paused, g.pending_anchor.take())
                    };

                    if let Some((mid, wx, wy, is_ug, fid, fname)) = pending_anchor {
                        let now_ts = clock_w();
                        match tracker.set_map_m_anchor(
                            mid,
                            wx,
                            wy,
                            is_ug,
                            fid,
                            &fname,
                            Some(now_ts),
                        ) {
                            Ok(pose) => {
                                scheduler.force_next();
                                seen_generation = current;
                                let mut g = shared_w.lock().expect("worker shared lock");
                                if !stop_w.load(Ordering::Acquire)
                                    && current == g.generation
                                    && !g.paused
                                {
                                    g.latest = Some(LiveResult {
                                        pose,
                                        captured_at: now_ts,
                                        processing_ms: 0.0,
                                        generation: current,
                                        search_mode: "anchor".to_owned(),
                                    });
                                }
                            }
                            Err(e) => {
                                shared_w.lock().expect("worker shared lock").error =
                                    Some(e.to_string());
                                break;
                            }
                        }
                    }

                    if paused {
                        if !was_paused {
                            let _ = tracker.pause(Some(clock_w()), "worker_paused", 0.0);
                            was_paused = true;
                        }
                        let g = shared_w.lock().expect("worker shared lock");
                        if !stop_w.load(Ordering::Acquire) && g.paused && g.pending_anchor.is_none()
                        {
                            let _ = cvar_w.wait_timeout(g, Duration::from_millis(20));
                        }
                        continue;
                    }

                    if was_paused {
                        let _ = tracker.pause(Some(clock_w()), "worker_resumed", 0.0);
                        scheduler.force_next();
                        was_paused = false;
                    }

                    if current != seen_generation {
                        scheduler.force_next();
                        seen_generation = current;
                    }

                    let now_due = clock_w();
                    if !scheduler.due(now_due, tracker.state()) {
                        let g = shared_w.lock().expect("worker shared lock");
                        if !stop_w.load(Ordering::Acquire) && g.pending_anchor.is_none() {
                            let _ = cvar_w.wait_timeout(g, poll_dur);
                        }
                        continue;
                    }

                    let started = Instant::now();
                    let frame = capture_fn();
                    let captured_at = clock_w();
                    scheduler.mark_run(captured_at);

                    let (pose_res, search_mode, found) = match frame {
                        None => (
                            tracker.pause(Some(captured_at), "no_capture_frame", 0.0),
                            "paused".to_owned(),
                            false,
                        ),
                        Some(fb) => {
                            let fv = fb.as_view();
                            let gate_peek = tracker.gate.check(Some(fv), false);
                            if !gate_peek.valid {
                                let rsn = gate_peek
                                    .reason
                                    .unwrap_or_else(|| "minimap_not_visible".to_owned());
                                (
                                    tracker.pause(Some(captured_at), &rsn, 0.0),
                                    "gate_pause".to_owned(),
                                    false,
                                )
                            } else {
                                match tracker.step(Some(fv), Some(captured_at), None) {
                                    Ok(p) => {
                                        let sm = p.match_method.clone();
                                        let ok = p.state == TrackerState::Tracking
                                            && p.world_x.is_some();
                                        (Ok(p), sm, ok)
                                    }
                                    Err(e) => (Err(e), "error".to_owned(), false),
                                }
                            }
                        }
                    };

                    let pose = match pose_res {
                        Ok(p) => p,
                        Err(e) => {
                            shared_w.lock().expect("worker shared lock").error =
                                Some(e.to_string());
                            break;
                        }
                    };

                    scheduler.observe_result(found, pose.state);
                    let proc_ms = started.elapsed().as_secs_f64() * 1000.0;

                    let mut g = shared_w.lock().expect("worker shared lock");
                    if stop_w.load(Ordering::Acquire) || current != g.generation || g.paused {
                        continue;
                    }
                    g.latest = Some(LiveResult {
                        pose,
                        captured_at,
                        processing_ms: (proc_ms * 1000.0).round() / 1000.0,
                        generation: current,
                        search_mode,
                    });
                }
            })
            .ok();

        Self {
            shared,
            stop_flag,
            cvar,
            max_age,
            clock: clock_fn,
            thread: handle,
        }
    }

    pub fn generation(&self) -> u64 {
        self.shared.lock().expect("worker lock").generation
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn set_paused(&self, paused: bool) {
        let mut g = self.shared.lock().expect("worker lock");
        if paused != g.paused {
            g.paused = paused;
            g.generation += 1;
            g.latest = None;
            self.cvar.notify_all();
        }
    }

    pub fn anchor(
        &self,
        map_id: i32,
        world_x: f64,
        world_y: f64,
        is_underground: bool,
        floor_id: Option<i32>,
        floor_name: &str,
    ) {
        let mut g = self.shared.lock().expect("worker lock");
        g.pending_anchor = Some((
            map_id,
            world_x,
            world_y,
            is_underground,
            floor_id,
            floor_name.to_owned(),
        ));
        g.generation += 1;
        self.cvar.notify_all();
    }

    pub fn latest(&self) -> CvResult<Option<LiveResult>> {
        let g = self.shared.lock().expect("worker lock");
        if let Some(err) = &g.error {
            return Err(CvError::InvalidArgument(format!(
                "Localization worker failed: {err}"
            )));
        }
        Ok(g.latest.clone())
    }

    pub fn visible_snapshot(&self, now: Option<f64>, max_age: Option<f64>) -> CvResult<Option<MinimapPose>> {
        let res = self.latest()?;
        let ts = now.unwrap_or_else(|| (self.clock)());
        let age = max_age.unwrap_or(self.max_age);
        Ok(visible_snapshot(res.as_ref(), Some(ts), age))
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        {
            let mut g = self.shared.lock().expect("worker lock");
            g.generation += 1;
            g.latest = None;
        }
        self.cvar.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LocalizationWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locator::TerrainRaster;
    use crate::ops::morph::draw_filled_circle_u8;
    use crate::tile_cache::TileCacheConfig;
    use gh_core::frame::FrameBuf;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn lcg_bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (s >> 56) as u8
            })
            .collect()
    }

    #[test]
    fn crop_and_blank_gate_helpers_match_per_pixel_reference() {
        for fmt in [
            PixelFormat::Gray8,
            PixelFormat::Bgr8,
            PixelFormat::Bgra8,
            PixelFormat::Rgba8,
        ] {
            let ch = fmt.channels();
            let (w, h) = (37usize, 29usize);
            let stride = w * ch + 5;
            let data = lcg_bytes(h * stride, 17 + ch as u64);
            let view = FrameView {
                width: w as u32,
                height: h as u32,
                stride,
                format: fmt,
                data: &data,
            };
            let px = |x: usize, y: usize| -> (u8, u8, u8, u8) {
                let o = y * stride + x * ch;
                match fmt {
                    PixelFormat::Gray8 => (data[o], data[o], data[o], 255),
                    PixelFormat::Bgr8 => (data[o], data[o + 1], data[o + 2], 255),
                    PixelFormat::Bgra8 => (data[o], data[o + 1], data[o + 2], data[o + 3]),
                    PixelFormat::Rgba8 => (data[o + 2], data[o + 1], data[o], data[o + 3]),
                }
            };
            // Second rect is clamped by the frame edge.
            for &(x0, y0, cw, chh) in &[(3usize, 2usize, 20usize, 15usize), (30, 20, 20, 15)] {
                let gray = crop_frame_view_gray(view, x0, y0, cw, chh).unwrap();
                let (g2, b2) = crop_frame_view_gray_and_bgr(view, x0, y0, cw, chh);
                let g2 = g2.unwrap();
                assert_eq!(gray.dim(), (h.min(y0 + chh) - y0, w.min(x0 + cw) - x0));
                assert_eq!(gray, g2);
                for ((dy, dx), &g) in gray.indexed_iter() {
                    let (b, gg, r, a) = px(x0 + dx, y0 + dy);
                    let exp = if fmt == PixelFormat::Gray8 { b } else { bgr_px_to_gray(b, gg, r) };
                    assert_eq!(g, exp, "{fmt:?} gray ({dy},{dx})");
                    if let Some(bgr) = b2.as_ref() {
                        assert_eq!(bgr[[dy, dx, 0]], b);
                        assert_eq!(bgr[[dy, dx, 1]], gg);
                        assert_eq!(bgr[[dy, dx, 2]], r);
                        if ch == 4 {
                            assert_eq!(bgr[[dy, dx, 3]], a);
                        }
                    }
                }
                assert_eq!(b2.is_some(), fmt != PixelFormat::Gray8);
                if let Some(bgr) = b2.as_ref() {
                    assert_eq!(bgr.dim().2, if ch == 4 { 4 } else { 3 });
                }
            }

            // Blank/flash gate vs the former Vec + mean_f64_u8/std_f64_u8 implementation.
            let mut vals = Vec::new();
            for y in (0..h).step_by(4) {
                for x in (0..w).step_by(4) {
                    for c in 0..ch {
                        vals.push(data[y * stride + x * ch + c]);
                    }
                }
            }
            let (s, s2, n) = strided_u8_sums(&data, stride, w, h, ch, ch, 4);
            let (mean, std) = mean_std_from_sums(s, s2, n);
            assert_eq!(mean.to_bits(), mean_f64_u8(&vals).to_bits());
            assert_eq!(std.to_bits(), std_f64_u8(&vals).to_bits());
            let expect = std_f64_u8(&vals) < 12.0
                || !(22.0..=238.0).contains(&mean_f64_u8(&vals));
            assert_eq!(is_strided_blank_or_flash_frame(view), expect);

            // Headings gate: samples must equal those of the converted BGR(A) array.
            if fmt != PixelFormat::Gray8 {
                let arr = frame_view_to_bgr_preserving_alpha(view).unwrap();
                let mut samples = Vec::new();
                for y in (0..h).step_by(6) {
                    for x in (0..w).step_by(6) {
                        for k in 0..3 {
                            samples.push(arr[[y, x, k]]);
                        }
                    }
                }
                let (s, s2, n) = strided_u8_sums(&data, stride, w, h, ch, 3, 6);
                let (mean, std) = mean_std_from_sums(s, s2, n);
                assert_eq!(mean.to_bits(), mean_f64_u8(&samples).to_bits());
                assert_eq!(std.to_bits(), std_f64_u8(&samples).to_bits());
                let (s_a, s2_a, n_a) =
                    strided_u8_sums(arr.as_slice().unwrap(), w * ch, w, h, ch, 3, 6);
                assert_eq!((s, s2, n), (s_a, s2_a, n_a));
            }
        }

        // Gray gate vs reference.
        let g = Array2::from_shape_vec((31, 45), lcg_bytes(31 * 45, 5)).unwrap();
        let vals: Vec<u8> = (0..31)
            .step_by(4)
            .flat_map(|y| (0..45).step_by(4).map(move |x| (y, x)))
            .map(|(y, x)| g[[y, x]])
            .collect();
        let expect = std_f64_u8(&vals) < 12.0 || !(22.0..=238.0).contains(&mean_f64_u8(&vals));
        assert_eq!(is_strided_blank_or_flash_gray(g.view()), expect);
        let flat = Array2::<u8>::from_elem((31, 45), 128);
        assert!(is_strided_blank_or_flash_gray(flat.view()));
    }

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "{prefix}_{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_empty_cache(tmp: &Path) -> LruTerrainTileCache {
        LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.join("tiles")),
            terrain_data: BTreeMap::new(),
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap()
    }

    fn make_circular_minimap_from_gray(base: ArrayView2<'_, u8>) -> Array3<u8> {
        let (h, w) = base.dim();
        let mut bgr = Array3::<u8>::zeros((h, w, 3));
        let cx = w as f64 * 0.5;
        let cy = h as f64 * 0.5;
        let outer_r = (0.46 * h.min(w) as f64).round_ties_even();
        for y in 0..h {
            for x in 0..w {
                let rr = (x as f64 - cx).hypot(y as f64 - cy);
                if rr <= outer_r - 1.0 {
                    let v = base[[y, x]];
                    bgr[[y, x, 0]] = v;
                    bgr[[y, x, 1]] = v;
                    bgr[[y, x, 2]] = v;
                } else if (rr - outer_r).abs() <= 1.5 {
                    bgr[[y, x, 0]] = 215;
                    bgr[[y, x, 1]] = 224;
                    bgr[[y, x, 2]] = 232;
                } else {
                    bgr[[y, x, 0]] = 18;
                    bgr[[y, x, 1]] = 20;
                    bgr[[y, x, 2]] = 24;
                }
            }
        }
        bgr
    }

    fn make_synthetic_badge_bgr_and_mask() -> (Array3<u8>, Array2<u8>) {
        let (w, h) = (68usize, 77usize);
        let mut bgr = Array3::<u8>::zeros((h, w, 3));
        let mut mask = Array2::<u8>::zeros((h, w));
        for y in 0..h {
            let dy = (y as f64 - 38.0) / 35.0;
            for x in 0..w {
                let dx = (x as f64 - 33.5) / 30.0;
                if dx * dx + dy * dy <= 1.0 {
                    mask[[y, x]] = 255;
                }
                let rr = (x as f64 - 34.0).hypot(y as f64 - 38.0);
                if (rr - 26.0).abs() <= 2.0 {
                    bgr[[y, x, 0]] = 215;
                    bgr[[y, x, 1]] = 225;
                    bgr[[y, x, 2]] = 240;
                } else if rr <= 22.0 {
                    let stripe = if (x as isize - y as isize).abs() < 4 {
                        230
                    } else {
                        75
                    };
                    bgr[[y, x, 0]] = stripe;
                    bgr[[y, x, 1]] = (stripe as u16 / 2 + 40) as u8;
                    bgr[[y, x, 2]] = 165;
                } else {
                    bgr[[y, x, 0]] = 24;
                    bgr[[y, x, 1]] = 24;
                    bgr[[y, x, 2]] = 24;
                }
            }
        }
        (bgr, mask)
    }

    #[test]
    fn config_validation_rejects_invalid_bounds() {
        let c1 = MinimapTrackerConfig {
            smoothing_alpha: 0.0,
            ..Default::default()
        };
        assert!(c1.validate().is_err());

        let c2 = MinimapTrackerConfig {
            smoothing_alpha: 1.1,
            ..Default::default()
        };
        assert!(c2.validate().is_err());

        let c3 = MinimapTrackerConfig {
            acquire_hits: 0,
            ..Default::default()
        };
        assert!(c3.validate().is_err());

        let c4 = MinimapTrackerConfig {
            lost_timeout_seconds: 0.0,
            ..Default::default()
        };
        assert!(c4.validate().is_err());

        let c5 = MinimapTrackerConfig {
            max_phase_fallback_frames: 0,
            ..Default::default()
        };
        assert!(c5.validate().is_err());

        assert!(MinimapTrackerConfig::production_defaults().validate().is_ok());
    }

    #[test]
    fn minimap_gate_rejects_black_white_flat_and_unbordered() {
        let mut gate = MinimapGate::default();
        assert_eq!(gate.check(None, false).reason.as_deref(), Some("empty_frame"));

        let tiny = Array3::<u8>::zeros((20, 20, 3));
        assert_eq!(
            gate.check_array3(Some(tiny.view()), false).reason.as_deref(),
            Some("invalid_dimensions")
        );

        for fill in [0u8, 255, 120] {
            let flat = Array3::<u8>::from_elem((218, 218, 3), fill);
            let res = gate.check_array3(Some(flat.view()), false);
            assert!(!res.valid);
            assert_eq!(res.reason.as_deref(), Some("blank_or_flash_frame"));
        }

        // Unbordered square texture -> fails circular border check
        let mut tex = Array3::<u8>::zeros((218, 218, 3));
        for y in 0..218 {
            for x in 0..218 {
                let v = (((x * 13 + y * 7) % 180) + 30) as u8;
                tex[[y, x, 0]] = v;
                tex[[y, x, 1]] = v;
                tex[[y, x, 2]] = v;
            }
        }
        let unb = gate.check_array3(Some(tex.view()), false);
        assert!(!unb.valid);
        assert_eq!(unb.reason.as_deref(), Some("no_circular_minimap_border"));

        // Circular bordered HDR-washed frame
        let mut gray = Array2::<u8>::from_elem((218, 218), 252);
        for y in 40..170 {
            for x in 40..170 {
                if (x + y) % 14 < 5 {
                    gray[[y, x]] = 180;
                }
            }
        }
        let mm_hdr = make_circular_minimap_from_gray(gray.view());
        let r_hdr = gate.check_array3(Some(mm_hdr.view()), true);
        assert!(r_hdr.valid);
        assert!(r_hdr.hdr_clipped);

        // Identical second frame -> stationary == true
        let r_stat = gate.check_array3(Some(mm_hdr.view()), true);
        assert!(r_stat.valid);
        assert!(r_stat.stationary);
    }

    #[test]
    fn fsm_transitions_pause_and_velocity_gate() {
        let cfg = MinimapTrackerConfig {
            acquire_hits: 2,
            relocate_hits: 3,
            smoothing_alpha: 0.4,
            lost_timeout_seconds: 1.5,
            max_phase_fallback_frames: 5,
            ..MinimapTrackerConfig::default()
        };
        let mut fsm = TrackerFSM::new(cfg).unwrap();
        assert_eq!(fsm.state, TrackerState::Lost);

        let m1 = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(100.0),
            world_y: Some(200.0),
            confidence: 0.85,
            match_method: "global".into(),
            ..PoseMeasurement::default()
        };
        let (acc1, _, _) = fsm.update(&m1, 10.0).unwrap();
        assert!(!acc1);
        assert_eq!(fsm.state, TrackerState::Acquiring);
        assert!(fsm.x.is_none());

        let m2 = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(104.0),
            world_y: Some(204.0),
            confidence: 0.88,
            match_method: "global".into(),
            ..PoseMeasurement::default()
        };
        let (acc2, _, _) = fsm.update(&m2, 10.1).unwrap();
        assert!(acc2);
        assert_eq!(fsm.state, TrackerState::Tracking);
        assert!((fsm.x.unwrap() - 102.0).abs() < 1e-6);

        let m3 = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(112.0),
            world_y: Some(202.0),
            confidence: 0.90,
            match_method: "annulus_template".into(),
            ..PoseMeasurement::default()
        };
        fsm.update(&m3, 10.2).unwrap();
        assert!((fsm.x.unwrap() - 106.0).abs() < 1e-6);

        // Pause freezes across 12s (> 1.5s timeout)
        fsm.pause(10.5).unwrap();
        fsm.pause(22.5).unwrap();
        let m_res = PoseMeasurement {
            found: true,
            map_id: Some(2),
            world_x: Some(106.0),
            world_y: Some(202.0),
            confidence: 0.85,
            match_method: "annulus_template".into(),
            ..PoseMeasurement::default()
        };
        fsm.update(&m_res, 22.6).unwrap();
        assert_eq!(fsm.state, TrackerState::Tracking);

        // Teleport outside velocity gate -> Relocating (3 hits)
        for (i, dt) in [(900.0, 22.7), (902.0, 22.8), (901.0, 22.9)] {
            let mt = PoseMeasurement {
                found: true,
                map_id: Some(2),
                world_x: Some(i),
                world_y: Some(900.0),
                confidence: 0.90,
                match_method: "global".into(),
                ..PoseMeasurement::default()
            };
            fsm.update(&mt, dt).unwrap();
        }
        assert_eq!(fsm.state, TrackerState::Tracking);
        assert!((fsm.x.unwrap() - 901.0).abs() < 2.0);

        // Timeout > 1.5s -> Lost
        let miss = PoseMeasurement::default();
        fsm.update(&miss, 23.5).unwrap();
        assert_eq!(fsm.state, TrackerState::Tracking);
        fsm.update(&miss, 24.6).unwrap();
        assert_eq!(fsm.state, TrackerState::Lost);
        assert!(fsm.x.is_none());
    }

    #[test]
    fn phase_correlate_budget_exhaustion_fails_safe_to_lost() {
        let tmp = TempDirGuard::new("gh_mt_phase");
        let cache = make_empty_cache(&tmp.0);
        let cfg = MinimapTrackerConfig {
            max_phase_fallback_frames: 5,
            hold_on_phase_exhausted: false,
            ..MinimapTrackerConfig::default()
        };
        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        let mut t = 100.0;
        tracker
            .set_map_m_anchor(2, 0.0, 0.0, false, None, "G", Some(t))
            .unwrap();

        let mut big_wave = Array2::<u8>::zeros((420, 420));
        for y in 0..420 {
            for x in 0..420 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 120.0
                    + 32.0 * (xf * 0.17 + yf * 0.09).sin()
                    + 26.0 * (xf * 0.11 - yf * 0.21).cos()
                    + 18.0 * ((xf - 210.0).hypot(yf - 210.0) * 0.23).sin();
                big_wave[[y, x]] = v.clamp(20.0, 220.0) as u8;
            }
        }

        let mm0 = make_circular_minimap_from_gray(big_wave.slice(s![100..318, 100..318]));
        let g0 = bgr_to_gray(mm0.view()).unwrap();
        tracker.prev_phase_gray = tracker.prepare_phase_patch(g0.view(), None);

        let mut prev_x = tracker.fsm.x.unwrap();
        for k in 1..=5 {
            t += 0.1;
            let ox = 100 + k * 4;
            let mm_k = make_circular_minimap_from_gray(big_wave.slice(s![100..318, ox..ox + 218]));
            let pk = tracker.step_array3(Some(mm_k.view()), Some(t), None).unwrap();
            assert_eq!(pk.state, TrackerState::Tracking);
            assert_eq!(pk.match_method, "motion");
            assert!(pk.world_x.unwrap() > prev_x);
            prev_x = pk.world_x.unwrap();
        }

        t += 0.1;
        let ox = 100 + 6 * 4;
        let mm_6 = make_circular_minimap_from_gray(big_wave.slice(s![100..318, ox..ox + 218]));
        let p6 = tracker.step_array3(Some(mm_6.view()), Some(t), None).unwrap();
        assert_eq!(p6.state, TrackerState::Lost);
        assert!(p6.world_x.is_none());
        assert_eq!(p6.reason.as_deref(), Some("motion_fallback_budget_exceeded"));
    }

    #[test]
    fn paimon_matcher_auto_bootstrap_and_sobel_guard() {
        let tmp = TempDirGuard::new("gh_mt_paimon");
        let paimon_path = tmp.0.join("paimon_tpl.npz");

        // Build textured 1024x1024 synthetic raster so SIFT achieves >= 12 inliers cleanly
        let mut canvas = Array2::<u8>::zeros((1024, 1024));
        let mut st = 0x5555_1234_9999_0001u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for y in 0..1024 {
            for x in 0..1024 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 115.0
                    + 35.0 * (xf * 0.17).sin() * (yf * 0.13).cos()
                    + 30.0 * (xf * 0.31 - yf * 0.27).cos()
                    + 25.0 * ((xf * 0.07).sin() + (yf * 0.09).cos());
                canvas[[y, x]] = v.clamp(20.0, 230.0) as u8;
            }
        }
        for _ in 0..1800 {
            let cx = (next() % 980 + 22) as i32;
            let cy = (next() % 980 + 22) as i32;
            let r = (next() % 4 + 1) as i32;
            let col = if (next() & 1) == 0 {
                (next() % 40 + 200) as u8
            } else {
                (next() % 40 + 15) as u8
            };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }

        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: canvas,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.0.join("tiles")),
            terrain_data: terrain,
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap();

        let mut tracker = HybridMinimapTracker::new(
            Arc::new(cache),
            MinimapTrackerConfig::production_defaults(),
        )
        .unwrap()
        .with_paimon_cache_path(paimon_path.clone());

        let (badge, _) = make_synthetic_badge_bgr_and_mask();
        let lay = compute_ui_layout(1920, 1080, false).unwrap();
        let mut t = 10.0;
        let wx0 = 1024.0;
        let wy0 = 1024.0;
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let hud_w = (lay.minimap_rect.x + lay.minimap_rect.width + 48) as usize;
        let hud_h = (lay.minimap_rect.y + lay.minimap_rect.height + 28) as usize;

        for i in 1..=5 {
            t += 0.2;
            let (patch_opt, _) = tracker.tile_cache.extract_local_patch(
                2,
                wx0 + i as f64 * 12.0,
                wy0 + i as f64 * 8.0,
                180.0,
                218.0 / 360.0,
            );
            let patch = patch_opt.unwrap();
            let mm_sq = resize_u8(patch.view(), 218, 218, Interpolation::Linear).unwrap();
            let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
            let mut hud = Array3::<u8>::from_elem((hud_h, hud_w, 3), 24);
            let mx = lay.minimap_rect.x as usize;
            let my = lay.minimap_rect.y as usize;
            hud.slice_mut(s![my..my + 218, mx..mx + 218, ..])
                .assign(&mm_bgr);
            let px = lay.paimon_rect.x as usize;
            let py = lay.paimon_rect.y as usize;
            hud.slice_mut(s![py..py + 77, px..px + 68, ..])
                .assign(&badge);

            let pose = tracker
                .step_from_hud_array3(Some(hud.view()), 1920, 1080, Some(t), false, None)
                .unwrap();
            assert_eq!(pose.state, TrackerState::Tracking);
            if !tracker.has_paimon_tpl() {
                assert_ne!(
                    pose.match_method, "hd_sobel_fast",
                    "hd_sobel_fast must be skipped until Paimon bootstrap completes"
                );
            }
        }
        assert!(tracker.has_paimon_tpl(), "Paimon auto-bootstrap did not trigger");
        assert!(paimon_path.is_file());
        let npz = NpzArchive::read_file(&paimon_path).unwrap();
        assert!(npz.get("tpl_gray").is_some() && npz.get("mask").is_some());

        // Remove Paimon badge -> paimon_pause
        t += 0.2;
        let (patch_opt, _) =
            tracker
                .tile_cache
                .extract_local_patch(2, wx0 + 60.0, wy0 + 40.0, 180.0, 218.0 / 360.0);
        let mm_sq = resize_u8(patch_opt.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
        let mut hud_no_pm = Array3::<u8>::from_elem((hud_h, hud_w, 3), 24);
        let mx = lay.minimap_rect.x as usize;
        let my = lay.minimap_rect.y as usize;
        hud_no_pm
            .slice_mut(s![my..my + 218, mx..mx + 218, ..])
            .assign(&mm_bgr);
        let pause_pose = tracker
            .step_from_hud_array3(Some(hud_no_pm.view()), 1920, 1080, Some(t), false, None)
            .unwrap();
        assert_eq!(pause_pose.match_method, "paimon_pause");
        assert!(!pause_pose.should_broadcast_web);
    }

    #[test]
    fn is_ready_guard_does_not_increment_global_query_count() {
        let tmp = TempDirGuard::new("gh_mt_isready");
        let cache = make_empty_cache(&tmp.0);
        let reloc = Arc::new(TeyvatGlobalRelocator::new(
            None,
            Some(tmp.0.join("missing_v3.npz")),
            true,
        ));
        assert!(!reloc.is_ready());
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default())
            .unwrap()
            .with_global_relocator(reloc);

        let mm = Array2::<u8>::from_elem((128, 128), 100);
        for k in 0..10 {
            let res = tracker.try_global_teyvat_relocate(
                mm.view(),
                None,
                None,
                None,
                128,
                1.0 + k as f64 * 0.1,
                1.0,
                0.0,
                Instant::now(),
            );
            assert!(res.is_none());
            assert_eq!(
                tracker.global_query_count, 0,
                "global_query_count must remain 0 while relocator is not ready"
            );
        }
    }

    #[test]
    fn localization_scheduler_and_visible_snapshot_staleness() {
        let mut sched = LocalizationScheduler::default();
        assert!((sched.interval_for(TrackerState::Tracking) - 0.10).abs() < 1e-9);
        assert!((sched.interval_for(TrackerState::Lost) - 0.25).abs() < 1e-9);
        let mut prev = 0.25;
        for _ in 0..5 {
            sched.observe_result(false, TrackerState::Lost);
            let nxt = sched.interval_for(TrackerState::Lost);
            assert!(nxt > prev || (nxt - 2.0).abs() < 1e-6);
            prev = nxt;
        }
        assert!(prev <= 2.0 + 1e-6);
        sched.observe_result(true, TrackerState::Tracking);
        assert_eq!(sched.consecutive_misses(), 0);
        assert!((sched.interval_for(TrackerState::Lost) - 0.25).abs() < 1e-9);

        let tmp = TempDirGuard::new("gh_mt_snap");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        let pose = tracker
            .set_map_m_anchor(2, 10.0, 20.0, false, None, "G", Some(1.0))
            .unwrap();
        let lr = LiveResult {
            pose,
            captured_at: 5.0,
            processing_ms: 1.2,
            generation: 1,
            search_mode: "anchor".into(),
        };
        let fresh = visible_snapshot(Some(&lr), Some(5.5), 1.5).unwrap();
        assert_eq!(fresh.state, TrackerState::Tracking);
        assert_eq!(fresh.world_x, Some(10.0));

        let stale = visible_snapshot(Some(&lr), Some(7.0), 1.5).unwrap();
        assert_eq!(stale.state, TrackerState::Lost);
        assert!(stale.world_x.is_none());
        assert_eq!(stale.reason.as_deref(), Some("capture_expired"));
    }

    #[test]
    fn paimon_position_selects_desktop_or_controller_hud_layout() {
        let tmp = TempDirGuard::new("gh_mt_gp_layout");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        assert!(!tracker.gamepad_layout());
        assert_eq!(tracker.paimon_suggests_gamepad_layout(), None);

        tracker.paimon_last_xy_1080 = Some((26, 13));
        assert_eq!(tracker.paimon_suggests_gamepad_layout(), Some(false));
        tracker.paimon_last_xy_1080 = Some((88, 43));
        assert_eq!(tracker.paimon_suggests_gamepad_layout(), Some(true));
    }

    /// Synthetic "cave map" texture: dark background with many random filled blocks.
    fn make_cave_texture(size: usize, mut seed: u32) -> Array2<u8> {
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut img = Array2::<u8>::from_elem((size, size), 28);
        // Same block density per area whatever the size (900 blocks per 1024^2 px).
        for _ in 0..(900 * size * size / (1024 * 1024)) {
            let w = 6 + (next() % 50) as usize;
            let h = 6 + (next() % 50) as usize;
            let x0 = (next() as usize) % (size - w);
            let y0 = (next() as usize) % (size - h);
            let v = 60 + (next() % 170) as u8;
            img.slice_mut(s![y0..y0 + h, x0..x0 + w]).fill(v);
        }
        // Fine detail (props, stairs, small buildings) so city-zoomed views stay textured.
        for _ in 0..(16000 * size * size / (1024 * 1024)) {
            let w = 2 + (next() % 4) as usize;
            let h = 2 + (next() % 4) as usize;
            let x0 = (next() as usize) % (size - w);
            let y0 = (next() as usize) % (size - h);
            let v = 40 + (next() % 200) as u8;
            img.slice_mut(s![y0..y0 + h, x0..x0 + w]).fill(v);
        }
        img
    }

    struct MockUgOverlays(HashMap<i32, Vec<u8>>);
    impl UndergroundOverlaySource for MockUgOverlays {
        fn get_overlay_bytes(&self, _map_id: i32, floor_id: &str, _async_fetch: bool) -> Option<Vec<u8>> {
            let fid: i32 = floor_id.rsplit(':').next()?.parse().ok()?;
            self.0.get(&fid).cloned()
        }
    }

    fn png_bytes(gray: &Array2<u8>) -> Vec<u8> {
        let (h, w) = gray.dim();
        let img = image::GrayImage::from_raw(w as u32, h as u32, gray.iter().copied().collect()).unwrap();
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn teleport_onto_underground_floor_relocates_via_underground_waypoints() {
        // One cave group with two floors covering the same area (1000..3048 world, 1 px/unit like
        // real HoYoLAB floor overlays):
        // floor 901 is where the player is, floor 902 is a decoy with a different overlay.
        let db_json = r#"{
            "version": "test",
            "maps": {"2": {
                "id": 2, "name": "Teyvat",
                "waypoints": [
                    {"id": 1, "label_id": 2, "is_primary": true, "x_pos": 2000.0, "y_pos": 2100.0, "area_id": 1, "map_id": 2, "point_group": {"group_id": 900, "floor_id": 902}},
                    {"id": 2, "label_id": 2, "is_primary": true, "x_pos": 1500.0, "y_pos": 1400.0, "area_id": 1, "map_id": 2, "point_group": {"group_id": 900, "floor_id": 901}},
                    {"id": 3, "label_id": 2, "is_primary": true, "x_pos": 2000.0, "y_pos": 2100.0, "area_id": 1, "map_id": 2, "point_group": {"group_id": 900, "floor_id": 901}},
                    {"id": 4, "label_id": 2, "is_primary": true, "x_pos": 500.0, "y_pos": 500.0, "area_id": 1, "map_id": 2, "point_group": null}
                ],
                "point_groups": [{"id": 900, "map_id": 2, "name": "Cave", "floors": [
                    {"id": 901, "floor_name": "Lower", "floor_short": "b1", "index": 1,
                     "overlay": {"url": "u901", "l_x": 1000.0, "l_y": 1000.0, "r_x": 3048.0, "r_y": 3048.0}},
                    {"id": 902, "floor_name": "Deep", "floor_short": "b2", "index": 2,
                     "overlay": {"url": "u902", "l_x": 1000.0, "l_y": 1000.0, "r_x": 3048.0, "r_y": 3048.0}}
                ]}]
            }}
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(db_json).unwrap());
        let ov901 = make_cave_texture(2048, 0x1234_5678);
        let ov902 = make_cave_texture(2048, 0x0bad_f00d);
        let ug: Arc<dyn UndergroundOverlaySource> = Arc::new(MockUgOverlays(HashMap::from([
            (901, png_bytes(&ov901)),
            (902, png_bytes(&ov902)),
        ])));

        // Minimap as the game would draw it: floor 901 around a spot next to the waypoint.
        let (px, py) = (2025.0, 2085.0);
        let rec = db.get_floor_overlay(2, 901, None).unwrap();
        let bounds = crate::tile_cache::OverlayBounds::from_floor_overlay_meta(&rec.overlay);
        let make_minimap = |span: f64| {
            let (patch, _) =
                extract_underground_patch_gray(ov901.view(), &bounds, px, py, 0.5 * span, 1.0, None);
            let patch = patch.unwrap();
            let sq = resize_u8(patch.view(), 218, 218, Interpolation::Area).unwrap();
            make_circular_minimap_from_gray(sq.view())
        };

        let new_tracker = |tmp: &TempDirGuard| {
            HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
                .unwrap()
                .with_multimap_db(Arc::clone(&db))
                .with_ug_provider(Arc::clone(&ug))
        };
        let check = |pose: &MinimapPose, what: &str| {
            assert_eq!(pose.match_method, "hd_sift_ug_waypoint", "{what}: {pose:?}");
            assert!(pose.is_underground, "{what}");
            assert_eq!(pose.floor_id, Some(901), "{what}: picked the decoy floor");
            let (wx, wy) = (pose.world_x.unwrap(), pose.world_y.unwrap());
            assert!((wx - px).hypot(wy - py) <= 20.0, "{what}: ({wx:.1},{wy:.1}) vs ({px},{py})");
        };

        // 1. App started while underground (no position yet).
        let tmp = TempDirGuard::new("gh_mt_ug_cold");
        let mut tr = new_tracker(&tmp);
        let span = tr.config.open_world_span_world;
        let mm = make_minimap(span);
        let mut ts = 1.0;
        let mut fixed = None;
        for _ in 0..12 {
            ts += 0.1;
            let pose = tr.step_array3(Some(mm.view()), Some(ts), None).unwrap();
            if pose.match_method == "hd_sift_ug_waypoint" {
                fixed = Some(pose);
                break;
            }
        }
        check(&fixed.expect("cold start underground never relocated"), "cold start");

        // 2. Tracking on the surface far away, loading screen (teleport), then the cave minimap.
        let tmp2 = TempDirGuard::new("gh_mt_ug_teleport");
        let mut tr2 = new_tracker(&tmp2);
        let mut ts = 1.0;
        tr2.set_map_m_anchor(2, 500.0, 500.0, false, None, "G", Some(ts)).unwrap();
        ts += 0.1;
        tr2.pause(Some(ts), "loading", 0.0).unwrap();
        ts += 3.0;
        let mut fixed = None;
        for _ in 0..12 {
            ts += 0.1;
            let pose = tr2.step_array3(Some(mm.view()), Some(ts), None).unwrap();
            if pose.match_method == "hd_sift_ug_waypoint" {
                fixed = Some(pose);
                break;
            }
            assert!(!pose.is_underground || pose.floor_id == Some(901), "wrong floor: {pose:?}");
        }
        check(&fixed.expect("teleport underground never relocated"), "teleport");

        // 3. City-zoomed floor (e.g. Novokitezhgrad: ~120 w across the minimap). The coarse
        //    0.5 px/unit reference leaves too little detail; the 1 px/unit tier must find it.
        let tmp3 = TempDirGuard::new("gh_mt_ug_city");
        let mut tr3 = new_tracker(&tmp3);
        let mm_city = make_minimap(120.0);
        let mut ts = 1.0;
        tr3.set_map_m_anchor(2, 500.0, 500.0, false, None, "G", Some(ts)).unwrap();
        ts += 0.1;
        tr3.pause(Some(ts), "loading", 0.0).unwrap();
        ts += 3.0;
        let mut fixed = None;
        for _ in 0..12 {
            ts += 0.1;
            let pose = tr3.step_array3(Some(mm_city.view()), Some(ts), None).unwrap();
            if pose.match_method == "hd_sift_ug_waypoint" {
                fixed = Some(pose);
                break;
            }
        }
        check(&fixed.expect("city-zoomed underground floor never relocated"), "city floor");
    }

    #[test]
    fn underground_waypoint_relocation_refuses_ambiguous_lookalike_floors() {
        // Two floors in different regions drawn with the same layout (like two "L5" mansion
        // floors): the minimap matches both equally, so neither may be accepted.
        let db_json = r#"{
            "version": "test",
            "maps": {"2": {
                "id": 2, "name": "Teyvat",
                "waypoints": [
                    {"id": 1, "label_id": 2, "is_primary": true, "x_pos": 2000.0, "y_pos": 2100.0, "area_id": 1, "map_id": 2, "point_group": {"group_id": 900, "floor_id": 901}},
                    {"id": 2, "label_id": 2, "is_primary": true, "x_pos": 7000.0, "y_pos": 7100.0, "area_id": 2, "map_id": 2, "point_group": {"group_id": 950, "floor_id": 951}}
                ],
                "point_groups": [
                    {"id": 900, "map_id": 2, "name": "A", "floors": [
                        {"id": 901, "floor_name": "Hall", "floor_short": "L5", "index": 5,
                         "overlay": {"url": "a", "l_x": 1000.0, "l_y": 1000.0, "r_x": 3048.0, "r_y": 3048.0}}]},
                    {"id": 950, "map_id": 2, "name": "B", "floors": [
                        {"id": 951, "floor_name": "Hall", "floor_short": "L5", "index": 5,
                         "overlay": {"url": "b", "l_x": 6000.0, "l_y": 6000.0, "r_x": 8048.0, "r_y": 8048.0}}]}
                ]
            }}
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(db_json).unwrap());
        let ov = make_cave_texture(2048, 0x1234_5678);
        let bytes = png_bytes(&ov);
        let ug: Arc<dyn UndergroundOverlaySource> =
            Arc::new(MockUgOverlays(HashMap::from([(901, bytes.clone()), (951, bytes)])));
        let rec = db.get_floor_overlay(2, 901, None).unwrap();
        let bounds = crate::tile_cache::OverlayBounds::from_floor_overlay_meta(&rec.overlay);
        let tmp = TempDirGuard::new("gh_mt_ug_ambiguous");
        let mut tr =
            HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
                .unwrap()
                .with_multimap_db(Arc::clone(&db))
                .with_ug_provider(Arc::clone(&ug));
        let span = tr.config.open_world_span_world;
        let (patch, _) =
            extract_underground_patch_gray(ov.view(), &bounds, 2025.0, 2085.0, 0.5 * span, 1.0, None);
        let sq = resize_u8(patch.unwrap().view(), 218, 218, Interpolation::Area).unwrap();
        let mm = make_circular_minimap_from_gray(sq.view());
        let mut ts = 1.0;
        for step in 0..20 {
            ts += 0.1;
            let pose = tr.step_array3(Some(mm.view()), Some(ts), None).unwrap();
            assert_ne!(
                pose.match_method, "hd_sift_ug_waypoint",
                "step {step}: accepted an ambiguous floor {:?} at ({:?},{:?})",
                pose.floor_id, pose.world_x, pose.world_y
            );
        }
    }

    #[test]
    fn border_probe_tells_keyboard_and_controller_hud_layouts_apart() {
        let (fw, fh) = (1920u32, 1080u32);
        let (hud_w, hud_h) = (330usize, 270usize);
        let tmp = TempDirGuard::new("gh_mt_border_probe");
        let mut tr =
            HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
                .unwrap();
        let make_hud = |want_gp: bool| {
            let r = compute_ui_layout(fw, fh, want_gp).unwrap().minimap_rect;
            // Dark, slightly textured HUD background with a textured circular minimap on it.
            let mut hud = Array3::<u8>::from_elem((hud_h, hud_w, 3), 22);
            for ((y, x, _), v) in hud.indexed_iter_mut() {
                *v = v.wrapping_add(((x * 7 + y * 13) % 9) as u8);
            }
            let mut base = Array2::<u8>::zeros((r.height as usize, r.width as usize));
            for ((y, x), v) in base.indexed_iter_mut() {
                *v = (90 + ((x / 9 + y / 7) % 2) * 70 + (x * y) % 23) as u8;
            }
            let mm = make_circular_minimap_from_gray(base.view());
            hud.slice_mut(s![
                r.y as usize..(r.y + r.height) as usize,
                r.x as usize..(r.x + r.width) as usize,
                ..
            ])
            .assign(&mm);
            (hud, r)
        };
        fn fv(a: &Array3<u8>) -> FrameView<'_> {
            FrameView {
                width: a.dim().1 as u32,
                height: a.dim().0 as u32,
                stride: a.dim().1 * 3,
                format: PixelFormat::Bgr8,
                data: a.as_slice().unwrap(),
            }
        }
        let huds = [make_hud(false), make_hud(true)];
        let blank = Array3::<u8>::from_elem((hud_h, hud_w, 3), 12);
        for (want_gp, (hud, _)) in [(false, &huds[0]), (true, &huds[1])] {
            let (kb, gp) = tr.hud_layout_border_scores(fv(hud), fw, fh).unwrap();
            assert_eq!(
                tr.border_layout_vote(kb, gp),
                Some(want_gp),
                "want_gp={want_gp}: kb={kb:.3} gp={gp:.3}"
            );
        }
        // Repeated keyboard <-> controller swaps (with HUD-hidden frames in between): without a
        // Paimon template the layout follows the minimap border on the first frame of each swap.
        let mut ts = 1.0;
        for swap in 0..20 {
            let want_gp = swap % 2 == 1;
            if swap % 3 == 0 {
                ts += 0.05;
                let before = tr.gamepad_layout();
                tr.step_from_hud(Some(fv(&blank)), fw, fh, Some(ts), false, None).unwrap();
                assert_eq!(tr.gamepad_layout(), before, "blank frame must not flip the layout");
            }
            let (hud, r) = &huds[want_gp as usize];
            ts += 0.05;
            tr.step_from_hud(Some(fv(hud)), fw, fh, Some(ts), false, None).unwrap();
            assert_eq!(tr.gamepad_layout(), want_gp, "swap {swap}");
            let cap = tr.minimap_capture_rect(fw, fh, false).unwrap();
            assert_eq!((cap.x, cap.y, cap.width), (r.x, r.y, r.width), "swap {swap}");
        }
    }

    /// Real-screenshot check of keyboard/mouse vs controller HUD handling. Needs two full client
    /// screenshots of the same spot (`kb.png`, `gp.png`) in `GH_HUD_LAYOUT_FIXTURES`; skipped
    /// otherwise (the screenshots contain a UID and are never committed).
    #[test]
    #[ignore = "needs local GH_HUD_LAYOUT_FIXTURES screenshots"]
    fn hud_layout_detection_on_real_keyboard_and_controller_screenshots() {
        let Ok(dir) = std::env::var("GH_HUD_LAYOUT_FIXTURES") else {
            eprintln!("GH_HUD_LAYOUT_FIXTURES not set; skipping");
            return;
        };
        let dir = PathBuf::from(dir);
        let kb = crate::image_io::read_image_bgr(&dir.join("kb.png")).expect("kb.png");
        let gp = crate::image_io::read_image_bgr(&dir.join("gp.png")).expect("gp.png");
        let (fh, fw, _) = kb.dim();
        let (fw, fh) = (fw as u32, fh as u32);

        // Same HUD capture region as the tracking loop (keyboard layout + calibration padding).
        let lay_kb = compute_ui_layout(fw, fh, false).unwrap();
        let lay_gp = compute_ui_layout(fw, fh, true).unwrap();
        let mm = lay_kb.minimap_rect;
        let pm = lay_kb.paimon_maybe_rect;
        let hud_w = (fw as i32)
            .min((mm.x + mm.width + (48.0 * lay_kb.scale_ui).round() as i32).max(pm.x + pm.width))
            as usize;
        let hud_h = (fh as i32)
            .min((mm.y + mm.height + (28.0 * lay_kb.scale_ui).round() as i32).max(pm.y + pm.height))
            as usize;
        let hud = |a: &Array3<u8>| a.slice(s![0..hud_h, 0..hud_w, ..]).to_owned();
        let (hud_kb, hud_gp) = (hud(&kb), hud(&gp));
        fn view(a: &Array3<u8>) -> FrameView<'_> {
            FrameView {
                width: a.dim().1 as u32,
                height: a.dim().0 as u32,
                stride: a.dim().1 * 3,
                format: PixelFormat::Bgr8,
                data: a.as_slice().unwrap(),
            }
        }

        let tmp = TempDirGuard::new("gh_mt_hud_fixture");
        let mut tr = HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
            .unwrap()
            .with_paimon_cache_path(tmp.0.join("paimon_tpl.npz"));

        let (kb_kb, kb_gp) = tr.hud_layout_border_scores(view(&hud_kb), fw, fh).unwrap();
        let (gp_kb, gp_gp) = tr.hud_layout_border_scores(view(&hud_gp), fw, fh).unwrap();
        eprintln!("border scores kb-frame: kb={kb_kb:.3} gp={kb_gp:.3}; gp-frame: kb={gp_kb:.3} gp={gp_gp:.3}");
        assert_eq!(tr.border_layout_vote(kb_kb, kb_gp), Some(false));
        assert_eq!(tr.border_layout_vote(gp_kb, gp_gp), Some(true));

        let pm_h = ((PAIMON_SEARCH_H_1080 * lay_kb.scale_ui).round() as usize).min(hud_h);
        let pm_crop = |a: &Array3<u8>| crop_frame_view_gray(view(a), 0, 0, pm.width as usize, pm_h).unwrap();

        // Template cut from the keyboard HUD must find Paimon on both HUDs.
        let g_kb = crop_frame_view_gray(view(&hud_kb), 0, 0, hud_w, hud_h).unwrap();
        tr.try_bootstrap_paimon(g_kb.view(), &lay_kb);
        assert!(tr.has_paimon_tpl());
        for (name, a, want_gp) in [("kb", &hud_kb, false), ("gp", &hud_gp, true)] {
            for prefer in [false, true] {
                tr.paimon_last_xy_1080 = None;
                tr.paimon_last_xy_gp = None;
                let (s, matched_gp) = tr.check_paimon_multi(Some(pm_crop(a).view()), lay_kb.scale_ui, prefer);
                eprintln!("kb-template {name} prefer_gp={prefer}: score={s:.3} matched_gp={matched_gp} xy={:?}", tr.paimon_canvas_xy());
                assert!(s >= tr.config.paimon_thresh, "{name}: Paimon not found ({s:.3})");
                assert_eq!(tr.paimon_suggests_gamepad_layout(), Some(want_gp), "{name}");
            }
        }

        // Template cut from the controller HUD must work the same way.
        let mut tr2 = HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
            .unwrap()
            .with_paimon_cache_path(tmp.0.join("paimon_tpl2.npz"));
        let g_gp = crop_frame_view_gray(view(&hud_gp), 0, 0, hud_w, hud_h).unwrap();
        tr2.try_bootstrap_paimon(g_gp.view(), &lay_gp);
        assert!(tr2.has_paimon_tpl());
        for (name, a, want_gp) in [("kb", &hud_kb, false), ("gp", &hud_gp, true)] {
            tr2.paimon_last_xy_1080 = None;
            tr2.paimon_last_xy_gp = None;
            let (s, _) = tr2.check_paimon_multi(Some(pm_crop(a).view()), lay_kb.scale_ui, false);
            eprintln!("gp-template {name}: score={s:.3} xy={:?}", tr2.paimon_canvas_xy());
            assert!(s >= tr2.config.paimon_thresh, "{name}: Paimon not found ({s:.3})");
            assert_eq!(tr2.paimon_suggests_gamepad_layout(), Some(want_gp), "{name}");
        }

        // The M-map probe must not mistake either in-world HUD (controller button prompts
        // included) for an open map, which would hide every overlay.
        for (name, frame) in [("kb", &kb), ("gp", &gp)] {
            let pr = crate::map_state::MapScreenStateMachine::get_slider_probe_rect(0, 0, fw as i32, fh as i32);
            let roi = frame
                .slice(s![
                    pr.y as usize..(pr.y + pr.height) as usize,
                    pr.x as usize..(pr.x + pr.width) as usize,
                    ..
                ])
                .to_owned();
            let (hit, score) = crate::map_state::MapScreenStateMachine::is_slider_probe_frame(
                Some(view(&roi)),
                fw as usize,
                fh as usize,
            );
            eprintln!("M-map slider probe {name}: hit={hit} score={score:.3}");
            assert!(!hit, "{name}: in-world HUD misdetected as open M-map");
        }

        // Full step: switching HUDs flips the detected layout and never pauses on Paimon.
        let mut ts = 1.0;
        for (name, a, want_gp) in [("gp", &hud_gp, true), ("kb", &hud_kb, false), ("gp", &hud_gp, true)] {
            for i in 0..(GAMEPAD_LAYOUT_VOTES_TO_SWITCH as usize + 1) {
                ts += 0.05;
                let pose = tr
                    .step_from_hud(Some(view(a)), fw, fh, Some(ts), false, None)
                    .unwrap();
                assert_ne!(pose.match_method, "paimon_pause", "{name}");
                assert_eq!(tr.gamepad_layout(), want_gp, "{name}: layout must flip on frame 0 (got frame {i})");
            }
            assert_eq!(tr.gamepad_layout(), want_gp, "{name}");
            let r = tr.minimap_capture_rect(fw, fh, false).unwrap();
            let want = if want_gp { lay_gp.minimap_rect } else { lay_kb.minimap_rect };
            assert!((r.x - want.x).abs() <= 12 && (r.y - want.y).abs() <= 12, "{name}: {r:?} vs {want:?}");
        }

        // Stress: many rapid keyboard <-> controller swaps (1-4 frames each), with cross-fade frames
        // (the game blends the two HUDs while swapping) and blank frames (HUD hidden) in between.
        // Pure frames must never pause on Paimon and must crop the right minimap on the first frame;
        // ambiguous frames must not flip the layout.
        let blend = |a: &Array3<u8>, b: &Array3<u8>| {
            let mut o = a.clone();
            o.zip_mut_with(b, |x, &y| *x = ((*x as u16 + y as u16) / 2) as u8);
            o
        };
        let fade = blend(&hud_kb, &hud_gp);
        let blank = Array3::<u8>::from_elem(hud_kb.dim(), 12);
        let mut rng = 0x2545_f491u32;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        let mut want_gp = tr.gamepad_layout();
        for swap in 0..60 {
            want_gp = !want_gp;
            let before = tr.gamepad_layout();
            for _ in 0..(next() % 3) {
                ts += 0.05;
                let filler = if next() % 2 == 0 { &fade } else { &blank };
                tr.step_from_hud(Some(view(filler)), fw, fh, Some(ts), false, None).unwrap();
                assert_eq!(tr.gamepad_layout(), before, "swap {swap}: ambiguous frame flipped the layout");
            }
            let a = if want_gp { &hud_gp } else { &hud_kb };
            for f in 0..(1 + next() % 4) {
                ts += 0.05;
                let pose = tr.step_from_hud(Some(view(a)), fw, fh, Some(ts), false, None).unwrap();
                assert_ne!(pose.match_method, "paimon_pause", "swap {swap} frame {f}");
                assert_eq!(tr.gamepad_layout(), want_gp, "swap {swap} frame {f}");
                let r = tr.minimap_capture_rect(fw, fh, false).unwrap();
                let want = if want_gp { lay_gp.minimap_rect } else { lay_kb.minimap_rect };
                assert!((r.x - want.x).abs() <= 12 && (r.y - want.y).abs() <= 12, "swap {swap}: {r:?}");
            }
        }
        assert!(tr.has_paimon_tpl(), "the good template must survive repeated swaps");

        // A corrupt cached template (never matches anything) must be discarded after
        // PAIMON_STALE_TEMPLATE_SECS instead of pausing tracking forever.
        let bad_path = tmp.0.join("paimon_bad.npz");
        std::fs::write(&bad_path, b"corrupt").unwrap();
        let mut noise = Array2::<u8>::zeros((77, 68));
        let mut seed = 0x9e37_79b9u32;
        for v in noise.iter_mut() {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            *v = (seed & 0xff) as u8;
        }
        let mask = Array2::<u8>::from_elem((77, 68), 255);
        let mut tr3 = HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
            .unwrap()
            .with_paimon_template_gray(noise.view(), mask.view());
        tr3.paimon_cache_path = Some(bad_path.clone());
        assert!(tr3.has_paimon_tpl());
        let mut ts = 1.0;
        let mut hidden = 0;
        while ts < 1.0 + PAIMON_STALE_TEMPLATE_SECS + 1.0 {
            ts += 0.25;
            let pose = tr3.step_from_hud(Some(view(&hud_kb)), fw, fh, Some(ts), false, None).unwrap();
            if pose.match_method == "paimon_pause" {
                hidden += 1;
            }
        }
        eprintln!("bad template: {hidden} paimon_pause frames before discard");
        assert!(!tr3.has_paimon_tpl(), "stale template must be discarded");
        assert!(!bad_path.exists(), "stale template cache must be deleted");
        let pose = tr3.step_from_hud(Some(view(&hud_kb)), fw, fh, Some(ts + 0.25), false, None).unwrap();
        assert_ne!(pose.match_method, "paimon_pause");
    }

    #[test]
    fn localization_worker_mailbox_anchor_pause_and_shutdown() {
        let tmp = TempDirGuard::new("gh_mt_worker");
        let cache = make_empty_cache(&tmp.0);
        let tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        let cap: CaptureFrameFn = Box::new(|| {
            Some(FrameBuf::new_zeroed(218, 218, PixelFormat::Bgra8))
        });
        let mut worker = LocalizationWorker::new(
            tracker,
            cap,
            LocalizationScheduler::new(0.02, 0.05, 0.5, 1.45),
            1.5,
            Duration::from_millis(5),
            None,
        );
        assert!(worker.is_running());
        worker.anchor(2, -500.0, -1266.0, false, None, "G");

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut got = None;
        while Instant::now() < deadline {
            if let Ok(Some(res)) = worker.latest() {
                got = Some(res);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let res = got.expect("worker failed to publish anchor");
        assert_eq!(res.pose.state, TrackerState::Tracking);

        let g0 = worker.generation();
        worker.set_paused(true);
        assert_eq!(worker.generation(), g0 + 1);
        assert!(worker.latest().unwrap().is_none());

        worker.set_paused(false);
        assert_eq!(worker.generation(), g0 + 2);
        worker.stop();
        assert!(!worker.is_running());
    }

    #[test]
    fn kalman_2d_eliminates_constant_velocity_lag_and_resets_on_stop() {
        let mut cfg_ema = MinimapTrackerConfig::production_defaults();
        cfg_ema.enable_kalman_filter = false;
        let mut fsm_ema = TrackerFSM::new(cfg_ema).unwrap();

        let mut cfg_kf = MinimapTrackerConfig::production_defaults();
        cfg_kf.enable_kalman_filter = true;
        assert!(cfg_kf.enable_kalman_filter);
        let mut fsm_kf = TrackerFSM::new(cfg_kf).unwrap();

        let mut t = 10.0;
        fsm_ema.set_anchor(2, 0.0, 0.0, t, false, None, "G").unwrap();
        fsm_kf.set_anchor(2, 0.0, 0.0, t, false, None, "G").unwrap();

        // Sprint at 20 w/s East + 10 w/s South at 12.5 Hz (dt = 0.08 s)
        let dt = 0.08;
        let (vx_true, vy_true) = (20.0, 10.0);
        for step in 1..=20 {
            t += dt;
            let tx = vx_true * (step as f64 * dt);
            let ty = vy_true * (step as f64 * dt);
            let m = PoseMeasurement {
                found: true,
                map_id: Some(2),
                world_x: Some(tx),
                world_y: Some(ty),
                confidence: 0.85,
                match_method: "hd_sobel_fast".into(),
                ..PoseMeasurement::default()
            };
            fsm_ema.update(&m, t).unwrap();
            fsm_kf.update(&m, t).unwrap();
        }
        let true_x = vx_true * (20.0 * dt);
        let true_y = vy_true * (20.0 * dt);
        let err_ema = (fsm_ema.x.unwrap() - true_x).hypot(fsm_ema.y.unwrap() - true_y);
        let err_kf = (fsm_kf.x.unwrap() - true_x).hypot(fsm_kf.y.unwrap() - true_y);
        assert!(
            err_kf < 0.35 && err_kf < err_ema * 0.3,
            "Kalman must cut steady-state velocity lag: err_kf={err_kf:.3} vs err_ema={err_ema:.3}"
        );
        let (est_vx, est_vy) = fsm_kf.velocity();
        assert!((est_vx - vx_true).abs() < 3.0 && (est_vy - vy_true).abs() < 2.0);

        // Settle-on-stop snaps position and zeroes velocity cleanly.
        t += dt;
        fsm_kf.settle_position(true_x + 0.5, true_y - 0.5, 0.9, t).unwrap();
        assert_eq!(fsm_kf.velocity(), (0.0, 0.0));
        assert!((fsm_kf.x.unwrap() - (true_x + 0.5)).abs() < 1e-9);
        assert!((fsm_kf.y.unwrap() - (true_y - 0.5)).abs() < 1e-9);
    }

    #[test]
    fn subpixel_pivot_offset_compensates_1440p_crop_rounding_and_follow_view() {
        let tmp = TempDirGuard::new("gh_mt_pivot");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker =
            HybridMinimapTracker::new(cache, MinimapTrackerConfig::production_defaults()).unwrap();

        // Simulate 1440p desktop HUD: lay.minimap_rect = (79, 20, 291, 291), scale_ui = 4/3.
        let lay = compute_ui_layout(2560, 1440, false).unwrap();
        let piv_x = MINIMAP_PIVOT_DESKTOP_1080P.0 * lay.scale_ui;
        let piv_y = MINIMAP_PIVOT_DESKTOP_1080P.1 * lay.scale_ui;
        let crop_cx = lay.minimap_rect.x as f64 + 0.5 * lay.minimap_rect.width as f64;
        let crop_cy = lay.minimap_rect.y as f64 + 0.5 * lay.minimap_rect.height as f64;
        tracker.pivot_offset_frac = (
            (piv_x - crop_cx) / lay.minimap_rect.width as f64,
            (piv_y - crop_cy) / lay.minimap_rect.height as f64,
        );

        let (wx, wy) = tracker.apply_pivot_offset(100.0, 200.0, 363.6, 0.0);
        // Expected shift: dx ≈ -0.50 px * (363.6/291) ≈ -0.625w, dy ≈ +0.767 px * 1.249 ≈ +0.958w
        assert!((wx - 99.375).abs() < 0.05, "wx={wx}");
        assert!((wy - 200.958).abs() < 0.05, "wy={wy}");

        // 90 deg CW map rotation rotates screen offset by -90 deg (CCW): (dx, dy) -> (dy, -dx)
        let (rx, ry) = tracker.apply_pivot_offset(100.0, 200.0, 363.6, 90.0);
        assert!((rx - (100.0 + (wy - 200.0))).abs() < 1e-6);
        assert!((ry - (200.0 - (wx - 100.0))).abs() < 1e-6);
    }

    #[test]
    fn stationary_settle_runs_once_and_snaps_lagged_pose() {
        let tmp = TempDirGuard::new("gh_mt_settle");
        // Build textured 1024x1024 synthetic raster at z=-1 (0.5 ppu)
        let mut canvas = Array2::<u8>::zeros((1024, 1024));
        let mut st = 0x1357_2468_ABCD_EF01u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for y in 0..1024 {
            for x in 0..1024 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 120.0
                    + 35.0 * (xf * 0.15).sin() * (yf * 0.11).cos()
                    + 28.0 * (xf * 0.27 - yf * 0.23).cos();
                canvas[[y, x]] = v.clamp(20.0, 230.0) as u8;
            }
        }
        for _ in 0..1400 {
            let cx = (next() % 980 + 22) as i32;
            let cy = (next() % 980 + 22) as i32;
            let r = (next() % 4 + 1) as i32;
            let col = if (next() & 1) == 0 { 215 } else { 30 };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }

        let mut terrain = BTreeMap::new();
        terrain.insert(
            2,
            Arc::new(TerrainRaster {
                gray: canvas,
                meta: [0.0, 0.0, -1.0, 0.0, 0.0],
            }),
        );
        let cache = LruTerrainTileCache::from_config(TileCacheConfig {
            max_tiles: 16,
            tile_size: 256,
            npz_path: None,
            use_default_npz: false,
            disk_cache_dir: Some(tmp.0.join("tiles")),
            terrain_data: terrain,
            tile_provider: None,
            async_fetch: false,
        })
        .unwrap();

        let mut cfg = MinimapTrackerConfig::production_defaults();
        cfg.enable_stationary_settle = true;
        cfg.open_world_span_world = 360.0;
        let mut tracker = HybridMinimapTracker::new(Arc::new(cache), cfg).unwrap();

        let (wx_true, wy_true) = (1024.0, 1024.0);
        let mut t = 10.0;
        tracker
            .set_map_m_anchor(2, wx_true, wy_true, false, None, "G", Some(t))
            .unwrap();
        tracker.span_confirmed = true;
        tracker.confirmed_span_world = 360.0;

        // Render static minimap at true position, prime gate keyframe, then inject a 4.5w moving lag!
        let (patch_opt, _) =
            tracker
                .tile_cache
                .extract_local_patch(2, wx_true, wy_true, 180.0, 218.0 / 360.0);
        let mm_sq = resize_u8(patch_opt.unwrap().view(), 218, 218, Interpolation::Linear).unwrap();
        let mm_bgr = make_circular_minimap_from_gray(mm_sq.view());
        tracker.gate.commit_keyframe_array3(mm_bgr.view(), None);

        // Simulate residual lag after moving just before stopping:
        tracker.fsm.x = Some(wx_true - 4.5);
        tracker.fsm.y = Some(wy_true + 3.0);
        tracker.stationary_settled = false;

        // Frame 1 (stationary): settles cleanly onto (wx_true, wy_true) and returns stationary_skip!
        t += 0.1;
        let p1 = tracker
            .step_array3(Some(mm_bgr.view()), Some(t), None)
            .unwrap();
        assert_eq!(p1.match_method, "stationary_skip");
        assert!(!p1.should_broadcast_web);
        let err1 = (p1.world_x.unwrap() - wx_true).hypot(p1.world_y.unwrap() - wy_true);
        assert!(err1 < 1.0, "stationary settle should snap lagged pose: err1={err1:.3}w");
        assert!(tracker.stationary_settled);

        // Frame 2 (stationary): pure 0-ms skip (matcher_calls unchanged).
        let calls_before = tracker.matcher_calls();
        t += 0.1;
        let p2 = tracker
            .step_array3(Some(mm_bgr.view()), Some(t), None)
            .unwrap();
        assert_eq!(p2.match_method, "stationary_skip");
        assert_eq!(tracker.matcher_calls(), calls_before);
    }

    fn make_textured_phase_terrain_grid() -> Array2<f64> {
        let mut canvas = Array2::<u8>::zeros((360, 360));
        for y in 0..360 {
            for x in 0..360 {
                let xf = x as f64;
                let yf = y as f64;
                let v = 122.0
                    + 28.0 * (xf * 0.13 + yf * 0.07).sin()
                    + 22.0 * (xf * 0.09 - yf * 0.19).cos()
                    + 18.0 * ((xf - 180.0).hypot(yf - 180.0) * 0.17).sin();
                canvas[[y, x]] = v.clamp(25.0, 225.0) as u8;
            }
        }
        let mut st = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            st >> 32
        };
        for _ in 0..650 {
            let cx = (next() % 336 + 12) as i32;
            let cy = (next() % 336 + 12) as i32;
            let r = (next() % 6 + 2) as i32;
            let col = if (next() & 1) == 0 {
                (next() % 45 + 195) as u8
            } else {
                (next() % 45 + 20) as u8
            };
            draw_filled_circle_u8(&mut canvas, cx, cy, r, col);
        }
        canvas.mapv(|v| v as f64)
    }

    fn sample_bilinear_u8(grid: &Array2<f64>, sx: f64, sy: f64, size: usize) -> Array2<u8> {
        let (gh, gw) = grid.dim();
        let mut out = Array2::<u8>::zeros((size, size));
        for y in 0..size {
            let fy = (sy + y as f64).clamp(0.0, (gh - 2) as f64);
            let y0 = fy.floor() as usize;
            let wy = fy - y0 as f64;
            for x in 0..size {
                let fx = (sx + x as f64).clamp(0.0, (gw - 2) as f64);
                let x0 = fx.floor() as usize;
                let wx = fx - x0 as f64;
                let v00 = grid[[y0, x0]];
                let v10 = grid[[y0, x0 + 1]];
                let v01 = grid[[y0 + 1, x0]];
                let v11 = grid[[y0 + 1, x0 + 1]];
                let top = v00 + wx * (v10 - v00);
                let bot = v01 + wx * (v11 - v01);
                let val = top + wy * (bot - top);
                out[[y, x]] = val.clamp(0.0, 255.0).round_ties_even() as u8;
            }
        }
        out
    }

    #[test]
    fn phase_correlate_dual_space_keyframe_accumulates_subpixel_motion() {
        let tmp = TempDirGuard::new("gh_mt_phase_kf");
        let cache = make_empty_cache(&tmp.0);
        let cfg = MinimapTrackerConfig {
            max_phase_fallback_frames: 20,
            hold_on_phase_exhausted: false,
            smoothing_alpha: 1.0,
            enable_kalman_filter: false,
            gate_stationary_diff: 0.01,
            ..MinimapTrackerConfig::default()
        };
        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        let mut t = 50.0;
        let (wx0, wy0) = (100.0, 200.0);
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let grid = make_textured_phase_terrain_grid();
        let mm0 = make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 40.0, 40.0, 218).view());
        let g0 = bgr_to_gray(mm0.view()).unwrap();
        tracker.seed_phase_keyframe_lazy(g0.view(), 0.0, Some((wx0, wy0)));

        // Sub-pixel motion per frame: (0.50, 0.25) mm_px -> ~0.413 phase_px/frame (< 1 px).
        // Across 14 frames, total motion is (7.0, 3.5) mm_px (~5.78 phase_px), crossing the
        // PHASE_KEYFRAME_STEP_PX (2.5 px) promotion threshold cleanly without rounding drift.
        let (step_mm_x, step_mm_y) = (0.50f64, 0.25f64);
        let n_frames = 14usize;
        let mut promoted_after_step_7 = false;
        let mut prev_x = wx0;

        for k in 1..=n_frames {
            t += 0.1;
            let patch_k = sample_bilinear_u8(
                &grid,
                40.0 + k as f64 * step_mm_x,
                40.0 + k as f64 * step_mm_y,
                218,
            );
            let mm_k = make_circular_minimap_from_gray(patch_k.view());
            let pk = tracker
                .step_array3(Some(mm_k.view()), Some(t), None)
                .unwrap();
            assert_eq!(pk.state, TrackerState::Tracking);
            assert_eq!(pk.match_method, "motion", "frame {k} must use motion fallback");
            assert!(
                pk.world_x.unwrap() > prev_x,
                "frame {k} must accumulate monotonically: prev={prev_x:.3} curr={:.3}",
                pk.world_x.unwrap()
            );
            prev_x = pk.world_x.unwrap();

            if k <= 5 {
                assert_eq!(
                    tracker.phase_keyframe_anchor,
                    Some((wx0, wy0)),
                    "frame {k} (< PHASE_KEYFRAME_STEP_PX) must keep initial keyframe anchor"
                );
            }
            if k == 7
                && let Some((ax, _)) = tracker.phase_keyframe_anchor
                && ax > wx0 + 4.0
            {
                promoted_after_step_7 = true;
            }
        }

        assert!(
            promoted_after_step_7,
            "keyframe must promote once cumulative phase shift crosses {PHASE_KEYFRAME_STEP_PX} px"
        );

        let crop_w_px = (round_usize_even(0.80 * 218.0) - round_usize_even(0.20 * 218.0)) as f64;
        let world_per_mm_px = (0.60 * tracker.config.open_world_span_world) / crop_w_px;
        let expected_x = wx0 + (n_frames as f64 * step_mm_x) * world_per_mm_px;
        let expected_y = wy0 + (n_frames as f64 * step_mm_y) * world_per_mm_px;
        let final_x = tracker.fsm.x.unwrap();
        let final_y = tracker.fsm.y.unwrap();
        let err = (final_x - expected_x).hypot(final_y - expected_y);
        assert!(
            err < 1.5,
            "14-frame sub-pixel accumulation drifted: got=({final_x:.3}, {final_y:.3}) \
             expected=({expected_x:.3}, {expected_y:.3}) err={err:.3}w"
        );
    }

    #[test]
    fn phase_correlate_peak_veto_rejects_flat_ambiguous_and_excessive_shift() {
        let tmp = TempDirGuard::new("gh_mt_phase_veto");
        let cache = make_empty_cache(&tmp.0);
        let cfg = MinimapTrackerConfig {
            max_phase_fallback_frames: 10,
            hold_on_phase_exhausted: true,
            smoothing_alpha: 1.0,
            enable_kalman_filter: false,
            gate_stationary_diff: 0.01,
            ..MinimapTrackerConfig::default()
        };
        let mut tracker = HybridMinimapTracker::new(cache, cfg).unwrap();
        let mut t = 20.0;
        let (wx0, wy0) = (100.0, 200.0);
        tracker
            .set_map_m_anchor(2, wx0, wy0, false, None, "G", Some(t))
            .unwrap();

        let grid = make_textured_phase_terrain_grid();
        let mm0 = make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 40.0, 40.0, 218).view());
        let g0 = bgr_to_gray(mm0.view()).unwrap();
        tracker.seed_phase_keyframe_lazy(g0.view(), 0.0, Some((wx0, wy0)));
        tracker.ensure_phase_keyframe_ready();

        // 1. Flat uniform patch -> vetoed.
        let flat = Array2::<f32>::from_elem((tracker.phase_size, tracker.phase_size), 128.0);
        assert!(
            tracker.run_phase_correlate_fallback(flat.view()).is_none(),
            "flat patch must trigger peak veto"
        );

        // 2. NaN-poisoned patch -> vetoed.
        let kf = tracker.phase_keyframe_gray.clone().unwrap();
        let mut nan_patch = kf.clone();
        nan_patch[[12, 12]] = f32::NAN;
        assert!(
            tracker.run_phase_correlate_fallback(nan_patch.view()).is_none(),
            "NaN patch must trigger peak veto"
        );

        // 3. Symmetric bimodal double-shift (+/-8 px) -> equal competing peaks -> vetoed.
        let sz = tracker.phase_size;
        let mut bimodal = Array2::<f32>::zeros((sz, sz));
        for y in 0..sz {
            for x in 0..sz {
                let left = kf[[y, (x + 8) % sz]];
                let right = kf[[y, (x + sz - 8) % sz]];
                bimodal[[y, x]] = 0.5 * (left + right);
            }
        }
        assert!(
            tracker.run_phase_correlate_fallback(bimodal.view()).is_none(),
            "bimodal ambiguous peak must trigger peak veto"
        );

        // 4. Periodic checkerboard pattern (period 12 px) -> multi-peak ambiguity -> vetoed.
        let mut cb0 = Array2::<f32>::zeros((sz, sz));
        let mut cb1 = Array2::<f32>::zeros((sz, sz));
        for y in 0..sz {
            for x in 0..sz {
                cb0[[y, x]] = if ((x / 6) + (y / 6)).is_multiple_of(2) {
                    215.0
                } else {
                    35.0
                };
                let xs = (x + 2) % sz;
                cb1[[y, x]] = if ((xs / 6) + (y / 6)).is_multiple_of(2) {
                    215.0
                } else {
                    35.0
                };
            }
        }
        let cb_peak = phase_correlate_with_peak_quality(
            cb0.view(),
            cb1.view(),
            Some(tracker.hann_window.view()),
        );
        if let Some(p) = cb_peak {
            assert!(
                p.peak_to_second_ratio < PHASE_PEAK_MIN_RATIO
                    || p.psr < PHASE_PEAK_MIN_PSR
                    || p.response < tracker.config.phase_min_response,
                "periodic checkerboard must fail peak sharpness veto: {p:?}"
            );
        }

        // 5. Excessive shift (> phase_max_shift_frac * phase_size = 24 px) via step_array3:
        //    must be vetoed without corrupting fsm anchor or phase_keyframe_anchor!
        t += 0.1;
        let mm_jump =
            make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 82.0, 40.0, 218).view());
        let p_jump = tracker
            .step_array3(Some(mm_jump.view()), Some(t), None)
            .unwrap();
        assert_eq!(p_jump.state, TrackerState::Tracking);
        assert_eq!(p_jump.match_method, "anchor_hold");
        assert_eq!(tracker.fsm.x, Some(wx0));
        assert_eq!(tracker.fsm.y, Some(wy0));
        assert_eq!(tracker.phase_keyframe_anchor, Some((wx0, wy0)));

        // 6. Subsequent valid small shift still tracks accurately off the uncorrupted keyframe.
        t += 0.1;
        let mm_ok =
            make_circular_minimap_from_gray(sample_bilinear_u8(&grid, 43.0, 40.0, 218).view());
        let p_ok = tracker
            .step_array3(Some(mm_ok.view()), Some(t), None)
            .unwrap();
        assert_eq!(p_ok.match_method, "motion");
        assert!(
            (p_ok.world_x.unwrap() - (wx0 + 4.98)).abs() < 1.2,
            "valid frame after veto must recover cleanly from untouched keyframe: wx={:?}",
            p_ok.world_x
        );
    }

    #[test]
    fn fast_60hz_inner_cone_sector_gate_holds_stationary_snow_and_unlocks_on_turn() {
        let tmp = TempDirGuard::new("gh_mt_snow_cone");
        let cache = make_empty_cache(&tmp.0);
        let mut tracker = HybridMinimapTracker::new(cache, MinimapTrackerConfig::default()).unwrap();
        tracker
            .set_map_m_anchor(2, 100.0, 200.0, false, None, "G", Some(10.0))
            .unwrap();
        assert_eq!(tracker.fsm.state, TrackerState::Tracking);

        let make_frame = |cone_deg: f64, snow_seed: usize| -> Array3<u8> {
            let sz = 212usize;
            let c = sz as f64 * 0.5;
            let mut img = Array3::<u8>::zeros((sz, sz, 3));
            for y in 0..sz {
                for x in 0..sz {
                    let b = (55.0 + 18.0 * (x as f64 / 17.0).sin() + 14.0 * (y as f64 / 23.0).cos())
                        .clamp(15.0, 170.0);
                    let g = (82.0 + 20.0 * (x as f64 / 13.0).cos() + 12.0 * (y as f64 / 19.0).sin())
                        .clamp(20.0, 175.0);
                    let r = (62.0 + 15.0 * ((x + y) as f64 / 21.0).sin()).clamp(15.0, 170.0);
                    let dx = x as f64 - c;
                    let dy = y as f64 - c;
                    let rad = dx.hypot(dy);
                    let ang = wrap_angle_360(dx.atan2(-dy).to_degrees());
                    let in_cone = rad >= 18.0
                        && rad <= c * 0.65
                        && shortest_angle_delta(cone_deg, ang).abs() <= 45.0;
                    let a = if in_cone { 0.25 } else { 0.0 };
                    img[[y, x, 0]] = ((1.0 - a) * b + 255.0 * a).round() as u8;
                    img[[y, x, 1]] = ((1.0 - a) * g + 255.0 * a).round() as u8;
                    img[[y, x, 2]] = ((1.0 - a) * r + 255.0 * a).round() as u8;
                }
            }
            if snow_seed > 0 {
                // Falling snowflakes + pulsing outer rim diamond while camera stays fixed.
                for k in 0..14usize {
                    let sx = 35 + ((k * 29 + snow_seed * 17) % 140);
                    let sy = 35 + ((k * 41 + snow_seed * 23) % 140);
                    for dy in 0..2 {
                        for dx in 0..2 {
                            img[[sy + dy, sx + dx, 0]] = 250;
                            img[[sy + dy, sx + dx, 1]] = 250;
                            img[[sy + dy, sx + dx, 2]] = 250;
                        }
                    }
                }
                let rim_v = if snow_seed.is_multiple_of(2) { 250u8 } else { 140u8 };
                for y in 92..120 {
                    for x in 6..28 {
                        img[[y, x, 0]] = rim_v;
                        img[[y, x, 1]] = rim_v;
                        img[[y, x, 2]] = rim_v;
                    }
                }
            }
            img
        };

        // Initial lock at 120 deg.
        let f0 = make_frame(120.0, 0);
        let p0 = tracker
            .step_headings_only_array3(Some(f0.view()), Some(10.05))
            .expect("initial 60Hz pose");
        let locked = p0.camera_heading.expect("initial cone heading");
        assert!(
            shortest_angle_delta(120.0, locked).abs() < 3.0,
            "initial lock expected ~120 deg, got {locked:.2}"
        );

        // 2 seconds of stationary snow ticks at 60 Hz must hold exact heading (zero jitter, zero Body snap).
        for step in 1..=60 {
            let fs = make_frame(120.0, step);
            let ps = tracker
                .step_headings_only_array3(Some(fs.view()), Some(10.05 + step as f64 * 0.033))
                .expect("stationary snow pose");
            assert_eq!(
                ps.camera_heading,
                Some(locked),
                "stationary snow frame {step} jittered cone: {:?} vs {locked:.2}",
                ps.camera_heading
            );
        }

        // Genuine camera turn to 155 deg unlocks immediately.
        let ft = make_frame(155.0, 61);
        let pt = tracker
            .step_headings_only_array3(Some(ft.view()), Some(12.2))
            .expect("turned pose");
        let after = pt.camera_heading.expect("turned cone heading");
        assert!(
            shortest_angle_delta(155.0, after).abs() < 8.0,
            "real camera turn must unlock immediately: got {after:.2}"
        );
    }

    #[test]
    fn probe_candidate_layers_reaches_deep_multi_floor_and_city_z0_underground() {
        // 5 overlapping floors; floor 805 has the largest area so ascending-area sort places it
        // at index 4 (past the old `.take(3)` truncation), and the minimap is at city zoom (120w)
        // which requires reference tier `z0` (1 px/unit).
        let db_json = r#"{
            "version": "test",
            "maps": {"2": {
                "id": 2, "name": "Teyvat",
                "waypoints": [],
                "point_groups": [{
                    "id": 800, "map_id": 2, "name": "Five-Floor Mansion",
                    "floors": [
                        {"id": 801, "floor_name": "L1", "floor_short": "L1", "index": 0,
                         "overlay": {"url": "a", "l_x": 1000.0, "l_y": 1000.0, "r_x": 3048.0, "r_y": 3048.0}},
                        {"id": 802, "floor_name": "L2", "floor_short": "L2", "index": 1,
                         "overlay": {"url": "b", "l_x": 990.0, "l_y": 990.0, "r_x": 3058.0, "r_y": 3058.0}},
                        {"id": 803, "floor_name": "L3", "floor_short": "L3", "index": 2,
                         "overlay": {"url": "c", "l_x": 980.0, "l_y": 980.0, "r_x": 3068.0, "r_y": 3068.0}},
                        {"id": 804, "floor_name": "L4", "floor_short": "L4", "index": 3,
                         "overlay": {"url": "d", "l_x": 970.0, "l_y": 970.0, "r_x": 3078.0, "r_y": 3078.0}},
                        {"id": 805, "floor_name": "L5", "floor_short": "L5", "index": 4,
                         "overlay": {"url": "e", "l_x": 960.0, "l_y": 960.0, "r_x": 3088.0, "r_y": 3088.0}}
                    ]
                }]
            }}
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(db_json).unwrap());
        let ovs: HashMap<i32, Array2<u8>> = [
            (801, 0x1111_2222u32),
            (802, 0x2222_3333u32),
            (803, 0x3333_4444u32),
            (804, 0x4444_5555u32),
            (805, 0x5555_6666u32),
        ]
        .into_iter()
        .map(|(fid, seed)| (fid, make_cave_texture(2048, seed)))
        .collect();
        let ug: Arc<dyn UndergroundOverlaySource> = Arc::new(MockUgOverlays(
            ovs.iter().map(|(&fid, img)| (fid, png_bytes(img))).collect(),
        ));

        let rec5 = db.get_floor_overlay(2, 805, None).unwrap();
        let bounds5 = crate::tile_cache::OverlayBounds::from_floor_overlay_meta(&rec5.overlay);
        let make_city_mm = |px: f64, py: f64| {
            let (patch, _) = extract_underground_patch_gray(
                ovs[&805].view(),
                &bounds5,
                px,
                py,
                60.0,
                1.0,
                None,
            );
            let sq = resize_u8(patch.unwrap().view(), 218, 218, Interpolation::Area).unwrap();
            make_circular_minimap_from_gray(sq.view())
        };

        // 1. Walking from surface into the 5th floor at city zoom must switch via `layer_switch_sift` at z0.
        let tmp = TempDirGuard::new("gh_mt_deep_layer_z0");
        let mut tr =
            HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
                .unwrap()
                .with_multimap_db(Arc::clone(&db))
                .with_ug_provider(Arc::clone(&ug));
        let mut ts = 1.0;
        tr.set_map_m_anchor(2, 2020.0, 2080.0, false, None, "G", Some(ts))
            .unwrap();
        let mut switched = None;
        for step in 0..8 {
            ts += 0.1;
            let mm = make_city_mm(2020.0 + step as f64 * 3.0, 2080.0);
            let pose = tr.step_array3(Some(mm.view()), Some(ts), None).unwrap();
            if pose.match_method == "layer_switch_sift" {
                switched = Some(pose);
                break;
            }
        }
        let pose = switched.expect("5th-floor city-zoomed layer switch never fired");
        assert!(pose.is_underground);
        assert_eq!(pose.floor_id, Some(805));
        assert_eq!(pose.zoom_tier, 0, "expected city z0 reference tier: {pose:?}");

        // 2. Post-M-Map anchor & post-pause on city-zoomed underground floor must recover via -1 -> 0 fallback.
        let tmp2 = TempDirGuard::new("gh_mt_post_pause_z0");
        let mut tr2 =
            HybridMinimapTracker::new(make_empty_cache(&tmp2.0), MinimapTrackerConfig::default())
                .unwrap()
                .with_multimap_db(Arc::clone(&db))
                .with_ug_provider(Arc::clone(&ug));
        let mut ts2 = 1.0;
        tr2.set_map_m_anchor(2, 2025.0, 2085.0, true, Some(805), "L5", Some(ts2))
            .unwrap();
        ts2 += 0.1;
        let p_after_anchor = tr2
            .step_array3(Some(make_city_mm(2031.0, 2085.0).view()), Some(ts2), None)
            .unwrap();
        assert_eq!(p_after_anchor.match_method, "hd_sift", "{p_after_anchor:?}");
        assert_eq!(p_after_anchor.zoom_tier, 0, "{p_after_anchor:?}");

        ts2 += 0.1;
        tr2.pause(Some(ts2), "menu", 0.0).unwrap();
        ts2 += 0.5;
        let p_after_pause = tr2
            .step_array3(Some(make_city_mm(2037.0, 2085.0).view()), Some(ts2), None)
            .unwrap();
        assert!(
            matches!(p_after_pause.match_method.as_str(), "hd_sift" | "hd_sift_reacquire"),
            "post-pause city underground failed to lock via z0 fallback: {p_after_pause:?}"
        );
        assert_eq!(p_after_pause.zoom_tier, 0, "{p_after_pause:?}");
    }

    #[test]
    fn underground_waypoint_scan_waits_for_async_rival_overlay_and_anchor_hold_recovers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DelayedRivalUgOverlays {
            ready: HashMap<i32, Vec<u8>>,
            delayed_fid: i32,
            delayed_bytes: Vec<u8>,
            calls: AtomicUsize,
            release_after: usize,
        }
        impl UndergroundOverlaySource for DelayedRivalUgOverlays {
            fn get_overlay_bytes(
                &self,
                _map_id: i32,
                floor_id: &str,
                _async_fetch: bool,
            ) -> Option<Vec<u8>> {
                let fid: i32 = floor_id.rsplit(':').next()?.parse().ok()?;
                if fid == self.delayed_fid {
                    let prev = self.calls.fetch_add(1, Ordering::Relaxed);
                    if prev < self.release_after {
                        return None;
                    }
                    return Some(self.delayed_bytes.clone());
                }
                self.ready.get(&fid).cloned()
            }
        }

        // Part A: Lookalike rival overlay 951 is still downloading for the first 3 queries.
        // UgWaypointScan must retry `pending_indices` and reject the ambiguous match instead of
        // silently skipping 951 and false-locking onto 901.
        let db_json = r#"{
            "version": "test",
            "maps": {"2": {
                "id": 2, "name": "Teyvat",
                "waypoints": [
                    {"id": 1, "label_id": 2, "is_primary": true, "x_pos": 2000.0, "y_pos": 2100.0, "area_id": 1, "map_id": 2, "point_group": {"group_id": 900, "floor_id": 901}},
                    {"id": 2, "label_id": 2, "is_primary": true, "x_pos": 7000.0, "y_pos": 7100.0, "area_id": 2, "map_id": 2, "point_group": {"group_id": 950, "floor_id": 951}}
                ],
                "point_groups": [
                    {"id": 900, "map_id": 2, "name": "A", "floors": [
                        {"id": 901, "floor_name": "Hall", "floor_short": "L5", "index": 0,
                         "overlay": {"url": "a", "l_x": 1000.0, "l_y": 1000.0, "r_x": 3048.0, "r_y": 3048.0}}]},
                    {"id": 950, "map_id": 2, "name": "B", "floors": [
                        {"id": 951, "floor_name": "Hall", "floor_short": "L5", "index": 0,
                         "overlay": {"url": "b", "l_x": 6000.0, "l_y": 6000.0, "r_x": 8048.0, "r_y": 8048.0}}]}
                ]
            }}
        }"#;
        let db = Arc::new(MultimapDb::from_json_str(db_json).unwrap());
        let ov = make_cave_texture(2048, 0x1234_5678);
        let bytes = png_bytes(&ov);
        let delayed_ug: Arc<dyn UndergroundOverlaySource> = Arc::new(DelayedRivalUgOverlays {
            ready: HashMap::from([(901, bytes.clone())]),
            delayed_fid: 951,
            delayed_bytes: bytes,
            calls: AtomicUsize::new(0),
            release_after: 3,
        });
        let rec901 = db.get_floor_overlay(2, 901, None).unwrap();
        let bounds901 = crate::tile_cache::OverlayBounds::from_floor_overlay_meta(&rec901.overlay);

        let tmp = TempDirGuard::new("gh_mt_ug_async_rival");
        let mut tr =
            HybridMinimapTracker::new(make_empty_cache(&tmp.0), MinimapTrackerConfig::default())
                .unwrap()
                .with_multimap_db(Arc::clone(&db))
                .with_ug_provider(delayed_ug);
        let span = tr.config.open_world_span_world;
        let (patch, _) =
            extract_underground_patch_gray(ov.view(), &bounds901, 2025.0, 2085.0, 0.5 * span, 1.0, None);
        let sq = resize_u8(patch.unwrap().view(), 218, 218, Interpolation::Area).unwrap();
        let mm = make_circular_minimap_from_gray(sq.view());
        let mut ts = 1.0;
        for step in 0..20 {
            ts += 0.1;
            let pose = tr.step_array3(Some(mm.view()), Some(ts), None).unwrap();
            assert_ne!(
                pose.match_method, "hd_sift_ug_waypoint",
                "step {step}: accepted ambiguous floor while rival was still downloading: {pose:?}"
            );
        }

        // Part B: Prolonged `anchor_hold` without any loading pause (e.g. silent portal into an
        // underground area) must recover automatically via Section 6C without requiring a teleport.
        let ov_decoy = make_cave_texture(2048, 0x0bad_f00d);
        let distinct_ug: Arc<dyn UndergroundOverlaySource> = Arc::new(MockUgOverlays(HashMap::from([
            (901, png_bytes(&ov)),
            (951, png_bytes(&ov_decoy)),
        ])));
        let tmp2 = TempDirGuard::new("gh_mt_ug_anchor_escape");
        let mut tr2 =
            HybridMinimapTracker::new(make_empty_cache(&tmp2.0), MinimapTrackerConfig::default())
                .unwrap()
                .with_multimap_db(Arc::clone(&db))
                .with_ug_provider(distinct_ug);
        let mut ts2 = 1.0;
        tr2.set_map_m_anchor(2, 500.0, 500.0, false, None, "G", Some(ts2))
            .unwrap();
        let mut recovered = None;
        for step in 0..32 {
            ts2 += 0.1;
            let dx = (step % 4) as f64 * 4.0;
            let (p_i, _) = extract_underground_patch_gray(
                ov.view(),
                &bounds901,
                2025.0 + dx,
                2085.0,
                0.5 * span,
                1.0,
                None,
            );
            let sq_i = resize_u8(p_i.unwrap().view(), 218, 218, Interpolation::Area).unwrap();
            let mm_i = make_circular_minimap_from_gray(sq_i.view());
            let pose = tr2.step_array3(Some(mm_i.view()), Some(ts2), None).unwrap();
            if pose.match_method == "hd_sift_ug_waypoint" {
                recovered = Some(pose);
                break;
            }
        }
        let pose = recovered.expect("prolonged anchor_hold failed to escape to underground waypoint");
        assert!(pose.is_underground);
        assert_eq!(pose.floor_id, Some(901));
    }
}
