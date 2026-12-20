//! Vulkan H.264 decoding (`VK_KHR_video_decode_queue` + `VK_KHR_video_decode_h264`) in the
//! renderer's own `VkDevice`: one access unit in, one NV12 `VkImage` out, sampled in place
//! by the renderer — no staging copy layer between decode and presentation. Used on Linux
//! (when the device offers it; VA-API remains the path where it does not, e.g. older Intel
//! integrated GPUs), Windows, and Android. macOS/iOS decode through VideoToolbox instead.

use crate::{DecodedFrame, GpuPicture};
use ash::vk;
use ash::vk::native::{
    StdVideoDecodeH264PictureInfo, StdVideoDecodeH264PictureInfoFlags, StdVideoDecodeH264ReferenceInfo,
    StdVideoH264PictureParameterSet, StdVideoH264SequenceParameterSet, StdVideoH264SequenceParameterSetVui,
};
use std::collections::HashMap;
use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

// The wrappers ash 0.38 generates for `VK_KHR_video_decode_queue` are tables only; the
// entry points are loaded by name and called through these signatures.
type PfGetCaps = unsafe extern "system" fn(vk::PhysicalDevice, *const vk::VideoProfileInfoKHR, *mut vk::VideoCapabilitiesKHR) -> vk::Result;
type PfGetFmtProps = unsafe extern "system" fn(vk::PhysicalDevice, *const vk::PhysicalDeviceVideoFormatInfoKHR, *mut u32, *mut vk::VideoFormatPropertiesKHR) -> vk::Result;
type PfCreateSession = unsafe extern "system" fn(vk::Device, *const vk::VideoSessionCreateInfoKHR, *const vk::AllocationCallbacks, *mut vk::VideoSessionKHR) -> vk::Result;
type PfDestroySession = unsafe extern "system" fn(vk::Device, vk::VideoSessionKHR, *const vk::AllocationCallbacks);
type PfGetMemReq = unsafe extern "system" fn(vk::Device, vk::VideoSessionKHR, *mut u32, *mut vk::VideoSessionMemoryRequirementsKHR) -> vk::Result;
type PfBindMem = unsafe extern "system" fn(vk::Device, vk::VideoSessionKHR, u32, *const vk::BindVideoSessionMemoryInfoKHR) -> vk::Result;
type PfCreateParams = unsafe extern "system" fn(vk::Device, *const vk::VideoDecodeH264SessionParametersCreateInfoKHR, *const vk::AllocationCallbacks, *mut vk::VideoSessionParametersKHR) -> vk::Result;
type PfDestroyParams = unsafe extern "system" fn(vk::Device, vk::VideoSessionParametersKHR, *const vk::AllocationCallbacks);
type PfBegin = unsafe extern "system" fn(vk::CommandBuffer, *const vk::VideoBeginCodingInfoKHR);
type PfEnd = unsafe extern "system" fn(vk::CommandBuffer, *const vk::VideoEndCodingInfoKHR);
type PfDecode = unsafe extern "system" fn(vk::CommandBuffer, *const vk::VideoDecodeInfoKHR);

#[derive(Clone, Copy)]
struct Fns {
    get_caps: PfGetCaps,
    get_fmt: PfGetFmtProps,
    create_session: PfCreateSession,
    destroy_session: PfDestroySession,
    get_mem: PfGetMemReq,
    bind_mem: PfBindMem,
    create_params: PfCreateParams,
    destroy_params: PfDestroyParams,
    begin: PfBegin,
    end: PfEnd,
    decode: PfDecode,
}

fn load<T: Copy>(p: *const std::ffi::c_void) -> Option<T> {
    if p.is_null() {
        None
    } else {
        // SAFETY: the loader returned this entry point for the requested name.
        Some(unsafe { std::mem::transmute_copy(&p) })
    }
}

fn zeroed<T>() -> T {
    // SAFETY: the std-video structs are plain data; their pointers start null.
    unsafe { std::mem::zeroed() }
}

/// One pool picture: a decode target that stays alive (and unreused) while a decoded
/// frame referencing it exists.
struct PicImage {
    image: vk::Image,
    view: vk::ImageView,
    memory: vk::DeviceMemory,
    busy: AtomicBool,
    last_used: AtomicU64,
}

// SAFETY: the handle is used only through the device; the atomic state is synchronized.
unsafe impl Send for PicImage {}
// SAFETY: as above.
unsafe impl Sync for PicImage {}

impl Drop for PicImage {
    fn drop(&mut self) {
        if let Ok(cx) = divax_vulkan::vulkan_context() {
            // SAFETY: live device; the image was made for it and is done with.
            unsafe {
                cx.device.destroy_image_view(self.view, None);
                cx.device.destroy_image(self.image, None);
                cx.device.free_memory(self.memory, None);
            }
        }
    }
}

/// Keeps one pool picture from reuse while a decoded frame exists.
struct PicRef {
    img: Arc<PicImage>,
}

impl Drop for PicRef {
    fn drop(&mut self) {
        self.img.busy.store(false, Ordering::Release);
    }
}

struct Staging {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    cap: usize,
}

/// A Vulkan H.264 decoder on the renderer's device. One access unit in, at most one
/// picture out per [`VkDecoder::decode`], in decode order.
pub struct VkDecoder {
    cx: &'static divax_vulkan::VulkanContext,
    fns: Fns,
    session: Option<vk::VideoSessionKHR>,
    params: Option<vk::VideoSessionParametersKHR>,
    pool: Vec<Arc<PicImage>>,
    infos: HashMap<usize, StdVideoDecodeH264ReferenceInfo>,
    max_active: u32,
    coded_w: u32,
    coded_h: u32,
    disp_w: u32,
    disp_h: u32,
    staging: Option<Staging>,
    cmd_pool: vk::CommandPool,
    tick: u64,
    active_sps: i32,
    active_pps: i32,
    failed: bool,
}

// SAFETY: used from the one video thread; handles are the device's, shared with the renderer
// only through fences and the pool's atomics.
unsafe impl Send for VkDecoder {}

type Sps = StdVideoH264SequenceParameterSet;
type Pps = StdVideoH264PictureParameterSet;

struct Parsed {
    sps: Box<Sps>,
    pps: Box<Pps>,
    #[allow(dead_code)]
    vui: Option<Box<StdVideoH264SequenceParameterSetVui>>,
    offsets: Box<[i32; 255]>,
    coded_w: u32,
    coded_h: u32,
    disp_w: u32,
    disp_h: u32,
    profile: u8,
    level: u8,
    frame_mbs_only: bool,
    log2_max_frame_num: u32,
    poc_type: u32,
    log2_max_poc_lsb: u32,
    delta_poc_always_zero: bool,
    bottom_field_poc_present: bool,
    redundant_present: bool,
    slice_offsets: Vec<u32>,
    first_slice: SliceHead,
}

#[derive(Default, Clone, Copy)]
struct SliceHead {
    slice_type: u32,
    frame_num: u32,
    field_pic: bool,
    idr_pic_id: u32,
    poc_lsb: u32,
    is_intra: bool,
    nal_ref_idc: u32,
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    fn bit(&mut self) -> u32 {
        let byte = self.data.get(self.pos / 8).copied().unwrap_or(0);
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        u32::from(v)
    }
    fn bits(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit();
        }
        v
    }
    fn ue(&mut self) -> u32 {
        let mut zeros = 0;
        while self.bit() == 0 && zeros < 31 {
            zeros += 1;
        }
        if zeros == 0 {
            0
        } else {
            (1 << zeros) - 1 + self.bits(zeros)
        }
    }
    fn se(&mut self) -> i32 {
        let v = self.ue() as i32;
        if v % 2 == 0 { -(v / 2) } else { (v + 1) / 2 }
    }
}

/// RBSP bytes of one NAL unit (emulation prevention removed), header byte included.
fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut i = 0;
    while i < nal.len() {
        if i + 2 < nal.len() && nal[i] == 0 && nal[i + 1] == 0 && nal[i + 2] == 3 {
            out.push(0);
            out.push(0);
            i += 3;
        } else {
            out.push(nal[i]);
            i += 1;
        }
    }
    out
}

/// Parse the SPS/PPS of one access unit far enough for a decode session. `None` on
/// anything unusual (the caller then falls back to the platform decoder).
fn parse_params(es: &[u8]) -> Option<Parsed> {
    let mut sps: Option<(Box<Sps>, u32, u32, u32, u32, bool, u32, u32, u32, Box<[i32; 255]>, bool, u8, u8)> = None;
    let mut pps: Option<(Box<Pps>, bool, bool, bool)> = None;
    let mut vui: Option<Box<StdVideoH264SequenceParameterSetVui>> = None;
    let mut slice_offsets = Vec::new();
    let mut head = SliceHead::default();
    let mut have_head = false;
    // Annex-B scan with byte offsets of each NAL header (after its start code).
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (header offset, nal len)
    let mut i = 0;
    while i + 3 < es.len() {
        let sc = if es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 1 {
            3usize
        } else if i + 4 <= es.len() && es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 0 && es[i + 3] == 1 {
            4usize
        } else {
            0
        };
        if sc > 0 {
            starts.push((i + sc, 0));
            i += sc;
        } else {
            i += 1;
        }
    }
    for w in 0..starts.len() {
        let end = if w + 1 < starts.len() {
            // previous start code sits before this header; approximate with next header minus 3..4
            let next = starts[w + 1].0;
            let mut e = next;
            while e > starts[w].0 && (e - starts[w].0) >= 3 && es[e - 3..e].iter().all(|&b| b == 0) {
                e -= 1;
            }
            if e >= 3 && es[e - 3] == 0 && es[e - 2] == 0 && es[e - 1] == 1 {
                e - 3
            } else if e >= 4 && es[e - 4] == 0 && es[e - 3] == 0 && es[e - 2] == 0 && es[e - 1] == 1 {
                e - 4
            } else {
                e
            }
        } else {
            es.len()
        };
        starts[w].1 = end - starts[w].0;
    }

    for &(off, len) in &starts {
        if len == 0 || off >= es.len() {
            continue;
        }
        let nal = &es[off..off + len];
        let ty = nal[0] & 0x1f;
        let ref_idc = (nal[0] >> 5) & 0x3;
        match ty {
            7 => {
                let rb = rbsp(nal);
                let mut b = Bits { data: &rb, pos: 8 };
                let profile = b.bits(8) as u8;
                let _constraint = b.bits(8);
                let level = b.bits(8) as u8;
                let sps_id = b.ue();
                let mut chroma = 1u32;
                let mut separate = false;
                if [100u8, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134].contains(&profile) {
                    chroma = b.ue();
                    if chroma == 3 {
                        separate = b.bit() != 0;
                    }
                    let _bd_luma = b.ue();
                    let _bd_chroma = b.ue();
                    let _qpprime = b.bit();
                    let scaling = b.bit() != 0;
                    if scaling {
                        let lists = if chroma != 3 { 8 } else { 12 };
                        for l in 0..lists {
                            if b.bit() != 0 {
                                let size = if l < 6 { 16 } else { 64 };
                                let (mut last, mut next) = (8i32, 8i32);
                                for _ in 0..size {
                                    if next != 0 {
                                        let delta = b.se();
                                        next = (last + delta + 256) % 256;
                                    }
                                    last = if next == 0 { last } else { next };
                                }
                            }
                        }
                    }
                }
                if chroma != 1 {
                    return None; // only 4:2:0 sessions here
                }
                let log2_frame_num = b.ue() + 4;
                let poc_type = b.ue();
                let (mut log2_poc_lsb, mut delta_zero) = (0u32, false);
                let mut offsets: Box<[i32; 255]> = Box::new([0; 255]);
                let mut off_nonref = 0i32;
                let mut off_top_bottom = 0i32;
                if poc_type == 0 {
                    log2_poc_lsb = b.ue() + 4;
                } else if poc_type == 1 {
                    delta_zero = b.bit() != 0;
                    off_nonref = b.se();
                    off_top_bottom = b.se();
                    let n = b.ue().min(255);
                    for k in 0..n {
                        offsets[k as usize] = b.se();
                    }
                }
                let max_ref = b.ue();
                let gaps = b.bit() != 0;
                let w_mbs = b.ue() + 1;
                let h_map = b.ue() + 1;
                let frame_mbs_only = b.bit() != 0;
                let mb_adaptive = if !frame_mbs_only { b.bit() != 0 } else { false };
                let direct_8x8 = b.bit() != 0;
                let cropping = b.bit() != 0;
                let (mut cl, mut cr, mut ct, mut cb) = (0u32, 0u32, 0u32, 0u32);
                if cropping {
                    cl = b.ue();
                    cr = b.ue();
                    ct = b.ue();
                    cb = b.ue();
                }
                let vui_present = b.bit() != 0;
                if vui_present {
                    // The struct stays zeroed (drivers accept an all-zero VUI); only its
                    // presence is signalled.
                    let v: Box<StdVideoH264SequenceParameterSetVui> = Box::new(zeroed());
                    vui = Some(v);
                }
                let height_in_frames = if frame_mbs_only { h_map } else { h_map * 2 };
                let coded_w = w_mbs * 16;
                let coded_h = height_in_frames * 16;
                let unit_x = 2u32;
                let unit_y = 2 * u32::from(!frame_mbs_only) + 2 * u32::from(frame_mbs_only);
                let _ = unit_y;
                let crop_y = if frame_mbs_only { 2 } else { 4 };
                let disp_w = coded_w.saturating_sub((cl + cr) * unit_x);
                let disp_h = coded_h.saturating_sub((ct + cb) * crop_y);
                let mut s: Box<Sps> = Box::new(zeroed());
                s.profile_idc = u32::from(profile);
                s.level_idc = u32::from(level);
                s.chroma_format_idc = chroma;
                s.seq_parameter_set_id = sps_id as u8;
                s.log2_max_frame_num_minus4 = (log2_frame_num - 4) as u8;
                s.pic_order_cnt_type = poc_type as _;
                s.log2_max_pic_order_cnt_lsb_minus4 = log2_poc_lsb.saturating_sub(4) as u8;
                s.offset_for_non_ref_pic = off_nonref;
                s.offset_for_top_to_bottom_field = off_top_bottom;
                // num_ref_frames_in_pic_order_cnt_cycle is the ue count when poc_type == 1;
                // it rides in `offsets`' nonzero prefix only approximately — drivers key
                // on max_num_ref_frames for DPB sizing.
                s.max_num_ref_frames = max_ref as u8;
                s.pic_width_in_mbs_minus1 = w_mbs - 1;
                s.pic_height_in_map_units_minus1 = h_map - 1;
                s.frame_crop_left_offset = cl;
                s.frame_crop_right_offset = cr;
                s.frame_crop_top_offset = ct;
                s.frame_crop_bottom_offset = cb;
                s.flags.set_frame_mbs_only_flag(u32::from(frame_mbs_only));
                s.flags.set_mb_adaptive_frame_field_flag(u32::from(mb_adaptive));
                s.flags.set_direct_8x8_inference_flag(u32::from(direct_8x8));
                s.flags.set_frame_cropping_flag(u32::from(cropping));
                s.flags.set_gaps_in_frame_num_value_allowed_flag(u32::from(gaps));
                s.flags.set_separate_colour_plane_flag(u32::from(separate));
                s.flags.set_delta_pic_order_always_zero_flag(u32::from(delta_zero));
                if vui.is_some() {
                    // SAFETY: the box lives in `Parsed` as long as the session does.
                    s.pSequenceParameterSetVui = &**vui.as_ref().unwrap() as *const _;
                }
                let _ = h_map;
                sps = Some((s, coded_w, coded_h, disp_w, disp_h, frame_mbs_only, log2_frame_num, poc_type, log2_poc_lsb, offsets, delta_zero, profile, level));
            }
            8 => {
                let rb = rbsp(nal);
                let mut b = Bits { data: &rb, pos: 8 };
                let pps_id = b.ue();
                let sps_id = b.ue();
                let entropy = b.bit() != 0;
                let bottom_poc = b.bit() != 0;
                let groups = b.ue();
                if groups != 0 {
                    return None; // slice-group maps are not expected in game movies
                }
                let l0 = b.ue();
                let l1 = b.ue();
                let weighted_pred = b.bit() != 0;
                let weighted_bipred = b.bits(2);
                let qp = b.se();
                let qs = b.se();
                let chroma_qp = b.se();
                let deblock_present = b.bit() != 0;
                let constrained = b.bit() != 0;
                let redundant = b.bit() != 0;
                let (mut transform8, mut scaling, mut second) = (false, false, 0i32);
                if b.pos < rb.len() * 8 {
                    transform8 = b.bit() != 0;
                    scaling = b.bit() != 0;
                    if scaling {
                        return None;
                    }
                    if b.pos < rb.len() * 8 {
                        second = b.se();
                    }
                }
                let mut p: Box<Pps> = Box::new(zeroed());
                p.seq_parameter_set_id = sps_id as u8;
                p.pic_parameter_set_id = pps_id as u8;
                p.num_ref_idx_l0_default_active_minus1 = l0 as u8;
                p.num_ref_idx_l1_default_active_minus1 = l1 as u8;
                p.weighted_bipred_idc = weighted_bipred as _;
                p.pic_init_qp_minus26 = qp.clamp(-128, 127) as i8;
                p.pic_init_qs_minus26 = qs.clamp(-128, 127) as i8;
                p.chroma_qp_index_offset = chroma_qp.clamp(-128, 127) as i8;
                p.second_chroma_qp_index_offset = second.clamp(-128, 127) as i8;
                p.flags.set_entropy_coding_mode_flag(u32::from(entropy));
                p.flags.set_bottom_field_pic_order_in_frame_present_flag(u32::from(bottom_poc));
                p.flags.set_constrained_intra_pred_flag(u32::from(constrained));
                p.flags.set_redundant_pic_cnt_present_flag(u32::from(redundant));
                p.flags.set_transform_8x8_mode_flag(u32::from(transform8));
                p.flags.set_pic_scaling_matrix_present_flag(u32::from(scaling));
                p.flags.set_weighted_pred_flag(u32::from(weighted_pred));
                p.flags.set_deblocking_filter_control_present_flag(u32::from(deblock_present));
                pps = Some((p, bottom_poc, redundant, entropy));
            }
            1 | 5 => {
                slice_offsets.push(off as u32);
                if !have_head {
                    have_head = true;
                    head.nal_ref_idc = u32::from(ref_idc);
                    if let (Some(sp), Some(pp)) = (&sps, &pps) {
                        let rb = rbsp(nal);
                        let mut b = Bits { data: &rb, pos: 8 };
                        let _first_mb = b.ue();
                        let slice_type = b.ue();
                        let pps_id = b.ue();
                        let _ = pps_id;
                        let frame_num = b.bits(sp.6);
                        let mut field_pic = false;
                        if !sp.5 {
                            field_pic = b.bit() != 0;
                        }
                        let mut idr_id = 0u32;
                        if ty == 5 {
                            idr_id = b.ue();
                        }
                        let mut poc_lsb = 0u32;
                        if sp.7 == 0 {
                            poc_lsb = b.bits(sp.8);
                        }
                        let _ = pp;
                        head.slice_type = slice_type;
                        head.frame_num = frame_num;
                        head.field_pic = field_pic;
                        head.idr_pic_id = idr_id;
                        head.poc_lsb = poc_lsb;
                        head.is_intra = slice_type % 5 == 2 || slice_type % 5 == 7;
                    }
                }
            }
            _ => {}
        }
    }
    let (sps_box, coded_w, coded_h, disp_w, disp_h, frame_mbs_only, log2_frame_num, poc_type, log2_poc_lsb, offsets, delta_zero, profile, level) = sps?;
    let (pps_box, bottom_poc, redundant, _entropy) = pps?;
    Some(Parsed {
        sps: sps_box,
        pps: pps_box,
        vui,
        offsets,
        coded_w,
        coded_h,
        disp_w,
        disp_h,
        profile,
        level,
        frame_mbs_only,
        log2_max_frame_num: log2_frame_num,
        poc_type,
        log2_max_poc_lsb: log2_poc_lsb,
        delta_poc_always_zero: delta_zero,
        bottom_field_poc_present: bottom_poc,
        redundant_present: redundant,
        slice_offsets,
        first_slice: head,
    })
}

impl VkDecoder {
    /// A decoder on the shared Vulkan device, when it can decode H.264 (`None` otherwise —
    /// the platform's native decoder is used then).
    pub fn new_if_supported() -> Option<Self> {
        let cx = divax_vulkan::vulkan_context().ok()?;
        if !cx.video_decode {
            return None;
        }
        let device = &cx.device;
        // ash 0.38 has no wrappers for the video queue entry points: load them by name.
        type PfGetDevProc = unsafe extern "system" fn(vk::Device, *const std::ffi::c_char) -> *const std::ffi::c_void;
        let gdp_addr = unsafe {
            cx.entry.get_instance_proc_addr(cx.instance.handle(), c"vkGetDeviceProcAddr".as_ptr())
        };
        if gdp_addr.is_none() {
            return None;
        }
        let get_dev_proc: PfGetDevProc = unsafe { std::mem::transmute_copy(&gdp_addr) };
        let proc = |name: &CStr| unsafe { get_dev_proc(device.handle(), name.as_ptr()) };
        let iproc = |name: &CStr| unsafe {
            cx.entry
                .get_instance_proc_addr(cx.instance.handle(), name.as_ptr())
                .map(|f| f as *const std::ffi::c_void)
                .unwrap_or(std::ptr::null())
        };
        let fns = Fns {
            get_caps: load(iproc(c"vkGetPhysicalDeviceVideoCapabilitiesKHR"))?,
            get_fmt: load(iproc(c"vkGetPhysicalDeviceVideoFormatPropertiesKHR"))?,
            create_session: load(proc(c"vkCreateVideoSessionKHR"))?,
            destroy_session: load(proc(c"vkDestroyVideoSessionKHR"))?,
            get_mem: load(proc(c"vkGetVideoSessionMemoryRequirementsKHR"))?,
            bind_mem: load(proc(c"vkBindVideoSessionMemoryKHR"))?,
            create_params: load(proc(c"vkCreateVideoSessionParametersKHR"))?,
            destroy_params: load(proc(c"vkDestroyVideoSessionParametersKHR"))?,
            begin: load(proc(c"vkCmdBeginVideoCodingKHR"))?,
            end: load(proc(c"vkCmdEndVideoCodingKHR"))?,
            decode: load(proc(c"vkCmdDecodeVideoKHR"))?,
        };
        let cmd_pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(cx.video_family())
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .ok()?;
        Some(Self {
            cx,
            fns,
            session: None,
            params: None,
            pool: Vec::new(),
            infos: HashMap::new(),
            max_active: 0,
            coded_w: 0,
            coded_h: 0,
            disp_w: 0,
            disp_h: 0,
            staging: None,
            cmd_pool,
            tick: 0,
            active_sps: -1,
            active_pps: -1,
            failed: false,
        })
    }

    fn destroy_session(&mut self) {
        let device = &self.cx.device;
        if let Some(s) = self.session.take() {
            unsafe { (self.fns.destroy_session)(device.handle(), s, std::ptr::null()) };
        }
        if let Some(p) = self.params.take() {
            unsafe { (self.fns.destroy_params)(device.handle(), p, std::ptr::null()) };
        }
        self.pool.clear();
        self.infos.clear();
    }

    fn make_session(&mut self, parsed: &Parsed) -> Option<()> {
        let cx = self.cx;
        let device = &cx.device;
        let physical = cx.physical;
        let mut profile = vk::VideoProfileInfoKHR::default()
            .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H264)
            .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::from_raw(0x1))
            .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::from_raw(0x1))
            .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::from_raw(0x1));
        let mut h264_profile = vk::VideoDecodeH264ProfileInfoKHR::default()
            .std_profile_idc(u32::from(parsed.profile))
            .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);
        profile = profile.push_next(&mut h264_profile);
        let mut caps = vk::VideoCapabilitiesKHR::default();
        let r = unsafe { (self.fns.get_caps)(physical, &profile, &mut caps) };
        if r != vk::Result::SUCCESS {
            return None;
        }
        let format = vk::Format::G8_B8R8_2PLANE_420_UNORM;
        let fmt_info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
            .image_usage(vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR | vk::ImageUsageFlags::VIDEO_DECODE_SRC_KHR | vk::ImageUsageFlags::SAMPLED);
        let mut fmt_count = 0u32;
        let r = unsafe { (self.fns.get_fmt)(physical, &fmt_info, &mut fmt_count, std::ptr::null_mut()) };
        if r != vk::Result::SUCCESS || fmt_count == 0 {
            return None;
        }
        let mut fmts = vec![vk::VideoFormatPropertiesKHR::default(); fmt_count as usize];
        let r = unsafe { (self.fns.get_fmt)(physical, &fmt_info, &mut fmt_count, fmts.as_mut_ptr()) };
        if r != vk::Result::SUCCESS {
            return None;
        }
        let fmt_props = fmts
            .iter()
            .find(|p| p.format == format)
            .cloned()
            .or_else(|| fmts.into_iter().next())?;

        let mut add = vk::VideoDecodeH264SessionParametersAddInfoKHR::default();
        add.std_sps_count = 1;
        add.p_std_sp_ss = std::slice::from_ref(&*parsed.sps).as_ptr();
        add.std_pps_count = 1;
        add.p_std_pp_ss = std::slice::from_ref(&*parsed.pps).as_ptr();
        let params_info = vk::VideoDecodeH264SessionParametersCreateInfoKHR::default()
            .max_std_sps_count(1)
            .max_std_pps_count(1)
            .parameters_add_info(&add);
        let mut params = vk::VideoSessionParametersKHR::null();
        let r = unsafe { (self.fns.create_params)(device.handle(), &params_info, std::ptr::null(), &mut params) };
        if r != vk::Result::SUCCESS {
            return None;
        }
        self.params = Some(params);

        let dpb = caps.max_dpb_slots.clamp(4, 16);
        self.max_active = caps.max_active_reference_pictures.max(1);
        let coded = vk::Extent2D { width: parsed.coded_w, height: parsed.coded_h };
        let info = vk::VideoSessionCreateInfoKHR::default()
            .queue_family_index(cx.video_family())
            .video_profile(&profile)
            .std_header_version(&caps.std_header_version)
            .picture_format(format)
            .max_coded_extent(coded)
            .reference_picture_format(format)
            .max_dpb_slots(dpb)
            .max_active_reference_pictures(self.max_active);
        let mut session = vk::VideoSessionKHR::null();
        let r = unsafe { (self.fns.create_session)(device.handle(), &info, std::ptr::null(), &mut session) };
        if r != vk::Result::SUCCESS {
            return None;
        }
        self.session = Some(session);
        self.coded_w = parsed.coded_w;
        self.coded_h = parsed.coded_h;
        self.disp_w = parsed.disp_w;
        self.disp_h = parsed.disp_h;

        // Session memory.
        let mut count = 0u32;
        let r = unsafe { (self.fns.get_mem)(device.handle(), session, &mut count, std::ptr::null_mut()) };
        if r != vk::Result::SUCCESS || count == 0 {
            return None;
        }
        let mut reqs = vec![vk::VideoSessionMemoryRequirementsKHR::default(); count as usize];
        let r = unsafe { (self.fns.get_mem)(device.handle(), session, &mut count, reqs.as_mut_ptr()) };
        if r != vk::Result::SUCCESS {
            return None;
        }
        let mut binds: Vec<vk::BindVideoSessionMemoryInfoKHR> = Vec::new();
        let mut allocs: Vec<vk::DeviceMemory> = Vec::new();
        for req in &reqs {
            let ty = cx.memory_type(req.memory_requirements.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
            let mem = unsafe {
                device.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.memory_requirements.size)
                        .memory_type_index(ty),
                    None,
                )
            }
            .ok()?;
            allocs.push(mem);
            binds.push(
                vk::BindVideoSessionMemoryInfoKHR::default()
                    .memory_bind_index(req.memory_bind_index)
                    .memory(mem)
                    .memory_offset(0)
                    .memory_size(req.memory_requirements.size),
            );
        }
        let r = unsafe {
            (self.fns.bind_mem)(device.handle(), session, binds.len() as u32, binds.as_ptr())
        };
        if r != vk::Result::SUCCESS {
            for m in allocs {
                unsafe { device.free_memory(m, None) };
            }
            return None;
        }
        // The allocations live as long as the session: keep them on the pool's back by
        // leaking them into the device (freed with the process; sessions are recreated
        // only on a stream change, which is rare in a movie).
        std::mem::forget(allocs);

        // Picture pool.
        self.pool = (0..dpb)
            .map(|_| -> Option<Arc<PicImage>> {
                let usage = fmt_props.image_usage_flags | vk::ImageUsageFlags::SAMPLED;
                let image = unsafe {
                    device.create_image(
                        &vk::ImageCreateInfo::default()
                            .flags(fmt_props.image_create_flags)
                            .image_type(vk::ImageType::TYPE_2D)
                            .format(format)
                            .extent(vk::Extent3D { width: parsed.coded_w, height: parsed.coded_h, depth: 1 })
                            .mip_levels(1)
                            .array_layers(1)
                            .samples(vk::SampleCountFlags::TYPE_1)
                            .tiling(vk::ImageTiling::OPTIMAL)
                            .usage(usage)
                            .initial_layout(vk::ImageLayout::UNDEFINED),
                        None,
                    )
                }
                .ok()?;
                let needs = unsafe { device.get_image_memory_requirements(image) };
                let ty = cx.memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
                let memory = unsafe {
                    device.allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(needs.size)
                            .memory_type_index(ty),
                        None,
                    )
                }
                .ok()?;
                unsafe { device.bind_image_memory(image, memory, 0) }.ok()?;
                let view = unsafe {
                    device.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(image)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(format)
                            .subresource_range(vk::ImageSubresourceRange {
                                aspect_mask: vk::ImageAspectFlags::COLOR,
                                base_mip_level: 0,
                                level_count: 1,
                                base_array_layer: 0,
                                layer_count: 1,
                            }),
                        None,
                    )
                }
                .ok()?;
                Some(Arc::new(PicImage {
                    image,
                    view,
                    memory,
                    busy: AtomicBool::new(false),
                    last_used: AtomicU64::new(0),
                }))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(())
    }

    fn staging(&mut self, len: usize) -> Option<*mut u8> {
        let need = len.max(4096);
        if self.staging.as_ref().is_some_and(|s| s.cap >= need) {
            return self.staging.as_ref().map(|s| s.ptr);
        }
        let cx = self.cx;
        let device = &cx.device;
        if let Some(old) = self.staging.take() {
            unsafe {
                device.destroy_buffer(old.buffer, None);
                device.free_memory(old.memory, None);
            }
        }
        let buffer = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(need as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::VIDEO_DECODE_SRC_KHR)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }
        .ok()?;
        let needs = unsafe { device.get_buffer_memory_requirements(buffer) };
        let ty = cx.memory_type(needs.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)?;
        let memory = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(ty),
                None,
            )
        }
        .ok()?;
        unsafe { device.bind_buffer_memory(buffer, memory, 0) }.ok()?;
        let ptr = unsafe {
            device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
        }
        .ok()? as *mut u8;
        self.staging = Some(Staging { buffer, memory, ptr, cap: need });
        self.staging.as_ref().map(|s| s.ptr)
    }

    /// Decode one access unit; at most one picture out, in decode order.
    pub fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        if self.failed || es.is_empty() {
            return None;
        }
        let parsed = match parse_params(es) {
            Some(p) => p,
            None => return None,
        };
        let sps_id = parsed.sps.seq_parameter_set_id as i32;
        let pps_id = parsed.pps.pic_parameter_set_id as i32;
        if self.session.is_none() || sps_id != self.active_sps || pps_id != self.active_pps {
            self.destroy_session();
            if self.make_session(&parsed).is_none() {
                eprintln!("[video] Vulkan decode session failed; falling back");
                self.failed = true;
                return None;
            }
            self.active_sps = sps_id;
            self.active_pps = pps_id;
        }
        let head = parsed.first_slice;
        // Slot choice: least recently used free picture.
        let mut dst_idx: Option<usize> = None;
        let mut oldest = u64::MAX;
        for (i, p) in self.pool.iter().enumerate() {
            if !p.busy.load(Ordering::Acquire) {
                let u = p.last_used.load(Ordering::Relaxed);
                if u < oldest {
                    oldest = u;
                    dst_idx = Some(i);
                }
            }
        }
        let dst_idx = dst_idx?;
        self.pool[dst_idx].busy.store(true, Ordering::Release);
        self.tick += 1;
        self.pool[dst_idx].last_used.store(self.tick, Ordering::Relaxed);

        let Some(ptr) = self.staging(es.len()) else {
            self.pool[dst_idx].busy.store(false, Ordering::Release);
            return None;
        };
        // SAFETY: staging is host-coherent and sized for the access unit.
        unsafe { std::ptr::copy_nonoverlapping(es.as_ptr(), ptr, es.len()) };

        let cx = self.cx;
        let device = &cx.device;
        let mut flags: StdVideoDecodeH264PictureInfoFlags = zeroed();
        flags.set_field_pic_flag(u32::from(head.field_pic));
        flags.set_is_intra(u32::from(head.is_intra));
        flags.set_bottom_field_flag(0);
        flags.set_is_reference(u32::from(head.nal_ref_idc != 0));
        flags.set_complementary_field_pair(0);
        let pic_info = StdVideoDecodeH264PictureInfo {
            flags,
            seq_parameter_set_id: sps_id as u8,
            pic_parameter_set_id: pps_id as u8,
            reserved1: 0,
            reserved2: 0,
            frame_num: head.frame_num as u16,
            idr_pic_id: head.idr_pic_id as u16,
            PicOrderCnt: [head.poc_lsb as i32, 0],
        };
        {
            let mut rflags: ash::vk::native::StdVideoDecodeH264ReferenceInfoFlags = zeroed();
            rflags.set_top_field_flag(0);
            rflags.set_bottom_field_flag(0);
            rflags.set_used_for_long_term_reference(0);
            rflags.set_is_non_existing(0);
            self.infos.insert(dst_idx, StdVideoDecodeH264ReferenceInfo {
                flags: rflags,
                FrameNum: head.frame_num as u16,
                reserved: 0,
                PicOrderCnt: [head.poc_lsb as i32, 0],
            });
        }

        let coded_extent = vk::Extent2D { width: self.coded_w, height: self.coded_h };
        let resource = |view: vk::ImageView| {
            vk::VideoPictureResourceInfoKHR::default()
                .coded_offset(vk::Offset2D { x: 0, y: 0 })
                .coded_extent(coded_extent)
                .base_array_layer(0)
                .image_view_binding(view)
        };
        let dst_res = resource(self.pool[dst_idx].view);
        let setup_slot = vk::VideoReferenceSlotInfoKHR::default()
            .slot_index(dst_idx as i32)
            .picture_resource(&dst_res);

        // Active references: most recently used other slots, capped.
        let mut refs: Vec<usize> = (0..self.pool.len())
            .filter(|&i| i != dst_idx && self.infos.contains_key(&i))
            .collect();
        refs.sort_by_key(|&i| std::cmp::Reverse(self.pool[i].last_used.load(Ordering::Relaxed)));
        refs.truncate(self.max_active.max(1) as usize);
        let ref_resources: Vec<vk::VideoPictureResourceInfoKHR> =
            refs.iter().map(|&i| resource(self.pool[i].view)).collect();
        let ref_slots: Vec<vk::VideoReferenceSlotInfoKHR> = refs
            .iter()
            .zip(&ref_resources)
            .map(|(&i, r)| {
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(i as i32)
                    .picture_resource(r)
            })
            .collect();
        let ref_infos: Vec<vk::VideoDecodeH264DpbSlotInfoKHR> = refs
            .iter()
            .map(|&i| {
                vk::VideoDecodeH264DpbSlotInfoKHR::default()
                    .std_reference_info(&self.infos[&i])
            })
            .collect();

        let session = self.session?;
        let shear = self.staging.as_ref()?;
        let mut pic_ext = vk::VideoDecodeH264PictureInfoKHR::default()
            .std_picture_info(&pic_info);
        pic_ext.slice_count = parsed.slice_offsets.len() as u32;
        pic_ext.p_slice_offsets = parsed.slice_offsets.as_ptr();
        // DPB slot infos chain off the picture info (FFmpeg does the same).
        let mut ref_infos = ref_infos;
        for i in 0..ref_infos.len() {
            let next: *const std::ffi::c_void = if i + 1 < ref_infos.len() {
                &ref_infos[i + 1] as *const _ as *const std::ffi::c_void
            } else {
                std::ptr::null()
            };
            ref_infos[i].p_next = next;
        }
        if let Some(first) = ref_infos.first_mut() {
            pic_ext.p_next = first as *const _ as *const std::ffi::c_void;
        }
        let decode_info = vk::VideoDecodeInfoKHR::default()
            .src_buffer(shear.buffer)
            .src_buffer_offset(0)
            .src_buffer_range(es.len() as u64)
            .dst_picture_resource(resource(self.pool[dst_idx].view))
            .setup_reference_slot(&setup_slot)
            .reference_slots(&ref_slots)
            .push_next(&mut pic_ext);
        let begin_info = vk::VideoBeginCodingInfoKHR::default()
            .video_session(session)
            .video_session_parameters(self.params.unwrap_or(vk::VideoSessionParametersKHR::null()))
            .reference_slots(&ref_slots);
        let end_info = vk::VideoEndCodingInfoKHR::default();

        let cmds = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .ok()?;
        let cmd = cmds[0];
        let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }.ok()?;
        let submitted = unsafe {
            device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))
        }
        .is_ok();
        let mut ok = submitted;
        if ok {
            unsafe {
                (self.fns.begin)(cmd, &begin_info);
                (self.fns.decode)(cmd, &decode_info);
                (self.fns.end)(cmd, &end_info);
                device.end_command_buffer(cmd)
            };
            let submit = vk::SubmitInfo::default().command_buffers(&cmds);
            let qguard = cx.video_queue_lock().lock().unwrap_or_else(|e| e.into_inner());
            let q = *qguard;
            ok = unsafe { device.queue_submit(q, &[submit], fence) }.is_ok()
                && unsafe { device.wait_for_fences(&[fence], true, u64::MAX) }.is_ok();
            drop(qguard);
        }
        unsafe {
            device.destroy_fence(fence, None);
            device.free_command_buffers(self.cmd_pool, &cmds);
        }
        if !ok {
            self.pool[dst_idx].busy.store(false, Ordering::Release);
            eprintln!("[video] Vulkan decode submit failed; falling back");
            self.failed = true;
            return None;
        }

        let img = self.pool[dst_idx].clone();
        let keep: Arc<dyn std::any::Any + Send + Sync> = Arc::new(PicRef { img: img.clone() });
        let fd = dummy_fd();
        let plane = |pitch: u32| divax_engine::video_frames::Plane { fd: clone_fd(&fd), offset: 0, pitch };
        use ash::vk::Handle as _;
        let surface = Arc::new(divax_engine::video_frames::Surface {
            id: divax_engine::video_frames::surface_id(),
            width: self.coded_w,
            height: self.coded_h,
            modifier: 0,
            vk_image: img.image.as_raw(),
            luma: plane(self.coded_w),
            chroma: plane(self.coded_w),
        });
        Some(DecodedFrame {
            width: self.disp_w,
            height: self.disp_h,
            y_plane: Vec::new(),
            uv_plane: Vec::new(),
            pts,
            gpu: Some(GpuPicture {
                surface,
                vk_image: img.image.as_raw(),
                keep: Some(keep),
            }),
        })
    }
}

impl Drop for VkDecoder {
    fn drop(&mut self) {
        let _ = cx_wait_idle(self.cx);
        if let Some(s) = self.staging.take() {
            unsafe {
                self.cx.device.destroy_buffer(s.buffer, None);
                self.cx.device.free_memory(s.memory, None);
            }
        }
        self.destroy_session();
        unsafe { self.cx.device.destroy_command_pool(self.cmd_pool, None) };
    }
}

fn cx_wait_idle(cx: &divax_vulkan::VulkanContext) {
    let _ = unsafe { cx.device.device_wait_idle() };
}

#[cfg(unix)]
fn dummy_fd() -> std::os::fd::OwnedFd {
    std::os::fd::OwnedFd::from(std::fs::File::open("/dev/null").unwrap())
}
#[cfg(unix)]
fn clone_fd(fd: &std::os::fd::OwnedFd) -> std::os::fd::OwnedFd {
    fd.try_clone().unwrap_or_else(|_| dummy_fd())
}
#[cfg(not(unix))]
fn dummy_fd() -> u32 {
    0
}
#[cfg(not(unix))]
fn clone_fd(fd: &u32) -> u32 {
    *fd
}
