//! Encoder settings `examples/quality.rs` varies to measure picture quality. Not part of the
//! crate's interface: the pipeline always runs with [`Overrides::default`], which changes nothing.

use ws_nvenc_sys as nv;
use ws_proto::VideoCodec;

#[cfg(windows)]
pub use crate::win::experiment::{Caps, Converter, Harness, Packet, Session};

/// Spatial adaptive quantization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpatialAq {
    Off,
    /// The driver picks the strength.
    Auto,
    /// 1..=15.
    Strength(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultiPass {
    Off,
    QuarterResolution,
    FullResolution,
}

/// Departures from the production encoder settings; `None` and `false` leave a setting as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Overrides {
    /// 1..=7.
    pub preset: Option<u8>,
    /// The low-latency tuning instead of ultra-low-latency.
    pub low_latency_tuning: bool,
    pub spatial_aq: Option<SpatialAq>,
    pub temporal_aq: Option<bool>,
    pub multi_pass: Option<MultiPass>,
    pub vbv_frames: Option<f64>,
    /// A keyframe's VBV in frames at the target bitrate, whatever `vbv_frames` is; 1 turns the
    /// boost off, leaving `vbv_frames`. Production gives it `vbv_frames` times the keyframe scale.
    pub keyframe_frames: Option<u8>,
    /// Size of the decoded picture buffer.
    pub dpb_frames: Option<u32>,
    /// Reference frames a P frame may use, 1..=7.
    pub ref_l0: Option<u32>,
}

/// The settings of an encoder config that the experiments are about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Settings {
    pub spatial_aq: bool,
    /// 0 is the driver's choice.
    pub aq_strength: u32,
    pub temporal_aq: bool,
    pub lookahead: bool,
    /// The `NV_ENC_MULTI_PASS` value: 0 one pass, 1 quarter resolution, 2 full resolution.
    pub multi_pass: i64,
    pub vbv_bits: u32,
    /// 0 is the driver's choice.
    pub dpb_frames: u32,
    /// 0 is the driver's choice.
    pub ref_l0: i64,
}

impl Settings {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn read(codec: VideoCodec, config: &nv::NV_ENC_CONFIG) -> Self {
        let rc = &config.rcParams;
        // SAFETY: the union member matches the codec the config is for.
        let (dpb_frames, ref_l0) = unsafe {
            let c = &config.encodeCodecConfig;
            match codec {
                VideoCodec::H264 => (c.h264Config.maxNumRefFrames, c.h264Config.numRefL0.0),
                VideoCodec::H265 => (c.hevcConfig.maxNumRefFramesInDPB, c.hevcConfig.numRefL0.0),
                VideoCodec::Av1 => (c.av1Config.maxNumRefFramesInDPB, c.av1Config.numFwdRefs.0),
            }
        };
        Self {
            spatial_aq: rc.enableAQ() != 0,
            aq_strength: rc.aqStrength(),
            temporal_aq: rc.enableTemporalAQ() != 0,
            lookahead: rc.enableLookahead() != 0,
            multi_pass: i64::from(rc.multiPass.0),
            vbv_bits: rc.vbvBufferSize,
            dpb_frames,
            ref_l0: i64::from(ref_l0),
        }
    }
}

impl Overrides {
    pub(crate) fn preset(&self, production: u8) -> u8 {
        self.preset.unwrap_or(production)
    }

    pub(crate) fn tuning(&self) -> nv::NV_ENC_TUNING_INFO {
        if self.low_latency_tuning {
            nv::NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_LOW_LATENCY
        } else {
            nv::NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY
        }
    }

    pub(crate) fn vbv_frames(&self, production: f64) -> f64 {
        self.vbv_frames.unwrap_or(production)
    }

    pub(crate) fn keyframe_scale(&self, production: u8) -> u8 {
        self.keyframe_frames.unwrap_or(production)
    }

    /// The VBV a keyframe gets, in frames, at the scale [`Self::keyframe_scale`] returned.
    pub(crate) fn keyframe_vbv(&self, vbv_frames: f64, scale: u8) -> f64 {
        match self.keyframe_frames {
            Some(frames) => f64::from(frames),
            None => vbv_frames * f64::from(scale),
        }
    }

    /// Applies what is set on top of the production `config` for `codec`. The VBV, preset and
    /// tuning go in earlier, through the methods above.
    pub(crate) fn apply(&self, codec: VideoCodec, config: &mut nv::NV_ENC_CONFIG) {
        let rc = &mut config.rcParams;
        if let Some(aq) = self.spatial_aq {
            rc.set_enableAQ(u32::from(aq != SpatialAq::Off));
            rc.set_aqStrength(match aq {
                SpatialAq::Strength(s) => u32::from(s),
                SpatialAq::Off | SpatialAq::Auto => 0,
            });
        }
        if let Some(on) = self.temporal_aq {
            rc.set_enableTemporalAQ(u32::from(on));
        }
        if let Some(pass) = self.multi_pass {
            rc.multiPass = match pass {
                MultiPass::Off => nv::NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED,
                MultiPass::QuarterResolution => {
                    nv::NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION
                }
                MultiPass::FullResolution => nv::NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_FULL_RESOLUTION,
            };
        }
        // Only the union member matching `codec`, which the config is for, is written.
        let c = &mut config.encodeCodecConfig;
        match codec {
            VideoCodec::H264 => {
                if let Some(n) = self.dpb_frames {
                    c.h264Config.maxNumRefFrames = n;
                }
                if let Some(n) = self.ref_l0 {
                    c.h264Config.numRefL0 = ref_count(n);
                }
            }
            VideoCodec::H265 => {
                if let Some(n) = self.dpb_frames {
                    c.hevcConfig.maxNumRefFramesInDPB = n;
                }
                if let Some(n) = self.ref_l0 {
                    c.hevcConfig.numRefL0 = ref_count(n);
                }
            }
            VideoCodec::Av1 => {}
        }
    }
}

fn ref_count(n: u32) -> nv::NV_ENC_NUM_REF_FRAMES {
    use nv::NV_ENC_NUM_REF_FRAMES as N;
    match n {
        0 => N::NV_ENC_NUM_REF_FRAMES_AUTOSELECT,
        1 => N::NV_ENC_NUM_REF_FRAMES_1,
        2 => N::NV_ENC_NUM_REF_FRAMES_2,
        3 => N::NV_ENC_NUM_REF_FRAMES_3,
        4 => N::NV_ENC_NUM_REF_FRAMES_4,
        5 => N::NV_ENC_NUM_REF_FRAMES_5,
        6 => N::NV_ENC_NUM_REF_FRAMES_6,
        _ => N::NV_ENC_NUM_REF_FRAMES_7,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(config: &nv::NV_ENC_CONFIG) -> &[u8] {
        // SAFETY: `preset_like` allocated it zeroed and wrote fields in place only, so the
        // padding is initialized.
        unsafe {
            std::slice::from_raw_parts(
                std::ptr::from_ref(config).cast::<u8>(),
                std::mem::size_of_val(config),
            )
        }
    }

    fn preset_like() -> Box<nv::NV_ENC_CONFIG> {
        let layout = std::alloc::Layout::new::<nv::NV_ENC_CONFIG>();
        // SAFETY: the layout is not zero-sized.
        let raw = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<nv::NV_ENC_CONFIG>();
        assert!(!raw.is_null());
        // SAFETY: from the global allocator with this type's layout, and all zeros is a valid
        // config, as its `Default` is.
        let mut c = unsafe { Box::from_raw(raw) };
        c.rcParams.set_enableAQ(1);
        c.rcParams.set_aqStrength(5);
        c.rcParams.set_enableTemporalAQ(1);
        c.rcParams.multiPass = nv::NV_ENC_MULTI_PASS::NV_ENC_TWO_PASS_QUARTER_RESOLUTION;
        c
    }

    #[test]
    fn default_overrides_leave_the_production_config_alone() {
        let none = Overrides::default();
        for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
            let mut config = preset_like();
            none.apply(codec, &mut config);
            assert_eq!(bytes(&config), bytes(&preset_like()), "{codec:?}");
        }
        assert_eq!(none.preset(4), 4);
        assert_eq!(none.vbv_frames(1.2), 1.2);
        assert_eq!(none.keyframe_scale(3), 3);
        assert_eq!(none.keyframe_vbv(1.2, 3), 1.2 * 3.0);
        assert_eq!(
            none.tuning(),
            nv::NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY
        );
    }

    #[test]
    fn a_keyframe_budget_does_not_follow_the_vbv() {
        let o = Overrides {
            vbv_frames: Some(1.5),
            keyframe_frames: Some(2),
            ..Default::default()
        };
        assert_eq!(o.keyframe_vbv(o.vbv_frames(1.0), o.keyframe_scale(4)), 2.0);
    }

    #[test]
    fn set_overrides_reach_the_config() {
        let o = Overrides {
            spatial_aq: Some(SpatialAq::Strength(8)),
            temporal_aq: Some(false),
            multi_pass: Some(MultiPass::FullResolution),
            dpb_frames: Some(2),
            ref_l0: Some(2),
            ..Default::default()
        };
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let mut config = preset_like();
            o.apply(codec, &mut config);
            let s = Settings::read(codec, &config);
            assert_eq!(
                (s.spatial_aq, s.aq_strength, s.temporal_aq, s.multi_pass),
                (true, 8, false, 2)
            );
            assert_eq!((s.dpb_frames, s.ref_l0), (2, 2));
        }
    }
}
