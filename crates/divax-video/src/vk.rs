//! Vulkan H.264 decoding (`VK_KHR_video_decode_h264`) on the renderer's own `VkDevice`: one
//! access unit in, one NV12 picture out, in decode order. The pictures are copied back to the
//! CPU: the decoder goes on reading its own images as references. Used on Windows; Linux
//! decodes through libavcodec, macOS and Android through their system decoders.

use crate::DecodedFrame;
use ash::khr::{video_decode_queue, video_queue};
use ash::vk;
use ash::vk::native as h264;
use divax_vulkan::VulkanContext;

const FORMAT: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;

/// The bits of one NAL unit after its header byte, emulation prevention removed.
struct Bits {
    data: Vec<u8>,
    pos: usize,
}

impl Bits {
    fn new(nal: &[u8]) -> Self {
        let mut data = Vec::with_capacity(nal.len());
        let mut zeros = 0;
        for &b in nal {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            data.push(b);
        }
        Self { data, pos: 8 }
    }
    fn bit(&mut self) -> u32 {
        let byte = self.data.get(self.pos / 8).copied().unwrap_or(0);
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        u32::from(v)
    }
    fn bits(&mut self, n: u32) -> u32 {
        (0..n).fold(0, |v, _| (v << 1) | self.bit())
    }
    fn ue(&mut self) -> u32 {
        let mut zeros = 0;
        while zeros < 31 && self.bit() == 0 {
            zeros += 1;
        }
        (1 << zeros) - 1 + self.bits(zeros)
    }
    fn se(&mut self) -> i32 {
        let v = self.ue() as i32;
        if v % 2 == 0 { -(v / 2) } else { (v + 1) / 2 }
    }
    /// Whether anything is left before the stop bit that ends the unit.
    fn more(&self) -> bool {
        self.data
            .iter()
            .rposition(|&b| b != 0)
            .is_some_and(|last| self.pos < last * 8 + 7 - self.data[last].trailing_zeros() as usize)
    }
    /// `count` scaling lists: 4x4 ones, then 8x8 ones from the seventh on.
    fn scaling_lists(&mut self, count: usize) -> Box<h264::StdVideoH264ScalingLists> {
        let mut lists: Box<h264::StdVideoH264ScalingLists> = Box::new(zeroed());
        for i in 0..count {
            if self.bit() == 0 {
                continue;
            }
            lists.scaling_list_present_mask |= 1 << i;
            let list: &mut [u8] = if i < 6 {
                &mut lists.ScalingList4x4[i]
            } else {
                &mut lists.ScalingList8x8[i - 6]
            };
            let (mut last, mut next) = (8i32, 8i32);
            for (j, value) in list.iter_mut().enumerate() {
                if next != 0 {
                    next = (last + self.se()).rem_euclid(256);
                    if j == 0 && next == 0 {
                        lists.use_default_scaling_matrix_mask |= 1 << i;
                    }
                }
                last = if next == 0 { last } else { next };
                *value = last as u8;
            }
        }
        lists
    }
}

fn zeroed<T>() -> T {
    // SAFETY: only used for the std-video structs: plain numbers, and pointers that may be null.
    unsafe { std::mem::zeroed() }
}

/// A sequence parameter set, and the size of the picture inside the coded one.
struct Sps {
    std: h264::StdVideoH264SequenceParameterSet,
    /// What `std.pScalingLists` points at.
    _lists: Option<Box<h264::StdVideoH264ScalingLists>>,
    coded: vk::Extent2D,
    shown: vk::Rect2D,
}

fn parse_sps(nal: &[u8]) -> Result<Sps, String> {
    let mut b = Bits::new(nal);
    let mut s: h264::StdVideoH264SequenceParameterSet = zeroed();
    s.profile_idc = b.bits(8);
    let _constraints = b.bits(8);
    let level = b.bits(8);
    // The std header counts the levels instead of spelling them.
    s.level_idc = [10, 11, 12, 13, 20, 21, 22, 30, 31, 32, 40, 41, 42, 50, 51, 52, 60, 61, 62]
        .iter()
        .position(|&l| l == level)
        .ok_or_else(|| format!("level {level}"))? as u32;
    s.seq_parameter_set_id = b.ue() as u8;
    s.chroma_format_idc = 1;
    let mut lists = None;
    if s.profile_idc >= 100 {
        let (chroma, luma_bits, chroma_bits) = (b.ue(), b.ue(), b.ue());
        if (chroma, luma_bits, chroma_bits) != (1, 0, 0) {
            return Err("not 8-bit 4:2:0".into());
        }
        s.flags.set_qpprime_y_zero_transform_bypass_flag(b.bit());
        if b.bit() != 0 {
            s.flags.set_seq_scaling_matrix_present_flag(1);
            lists = Some(b.scaling_lists(8));
        }
    }
    s.log2_max_frame_num_minus4 = b.ue() as u8;
    s.pic_order_cnt_type = b.ue();
    match s.pic_order_cnt_type {
        0 => s.log2_max_pic_order_cnt_lsb_minus4 = b.ue() as u8,
        2 => {}
        other => return Err(format!("picture order count type {other}")),
    }
    if s.log2_max_frame_num_minus4 > 12 || s.log2_max_pic_order_cnt_lsb_minus4 > 12 {
        return Err("a broken sequence parameter set".into());
    }
    s.max_num_ref_frames = b.ue() as u8;
    s.flags.set_gaps_in_frame_num_value_allowed_flag(b.bit());
    s.pic_width_in_mbs_minus1 = b.ue();
    s.pic_height_in_map_units_minus1 = b.ue();
    if b.bit() == 0 {
        return Err("interlaced".into());
    }
    s.flags.set_frame_mbs_only_flag(1);
    s.flags.set_direct_8x8_inference_flag(b.bit());
    if b.bit() != 0 {
        s.flags.set_frame_cropping_flag(1);
        s.frame_crop_left_offset = b.ue();
        s.frame_crop_right_offset = b.ue();
        s.frame_crop_top_offset = b.ue();
        s.frame_crop_bottom_offset = b.ue();
    }
    if s.pic_width_in_mbs_minus1 >= 256 || s.pic_height_in_map_units_minus1 >= 256 {
        return Err("larger than 4096 pixels".into());
    }
    let coded = vk::Extent2D {
        width: (s.pic_width_in_mbs_minus1 + 1) * 16,
        height: (s.pic_height_in_map_units_minus1 + 1) * 16,
    };
    // Cropping counts chroma samples: pairs of pixels.
    let inside = |size: u32, before: u32, after: u32| {
        size.checked_sub(before.saturating_add(after).saturating_mul(2)).filter(|&n| n > 0)
    };
    let shown = inside(coded.width, s.frame_crop_left_offset, s.frame_crop_right_offset)
        .zip(inside(coded.height, s.frame_crop_top_offset, s.frame_crop_bottom_offset))
        .map(|(width, height)| vk::Rect2D {
            offset: vk::Offset2D {
                x: s.frame_crop_left_offset as i32 * 2,
                y: s.frame_crop_top_offset as i32 * 2,
            },
            extent: vk::Extent2D { width, height },
        })
        .ok_or("cropped to nothing")?;
    s.pScalingLists = lists.as_deref().map_or(std::ptr::null(), |l| l);
    Ok(Sps { std: s, _lists: lists, coded, shown })
}

struct Pps {
    std: h264::StdVideoH264PictureParameterSet,
    /// What `std.pScalingLists` points at.
    _lists: Option<Box<h264::StdVideoH264ScalingLists>>,
}

fn parse_pps(nal: &[u8]) -> Result<Pps, String> {
    let mut b = Bits::new(nal);
    let mut p: h264::StdVideoH264PictureParameterSet = zeroed();
    let mut lists = None;
    p.pic_parameter_set_id = b.ue() as u8;
    p.seq_parameter_set_id = b.ue() as u8;
    p.flags.set_entropy_coding_mode_flag(b.bit());
    p.flags.set_bottom_field_pic_order_in_frame_present_flag(b.bit());
    if b.ue() != 0 {
        return Err("slice groups".into());
    }
    p.num_ref_idx_l0_default_active_minus1 = b.ue() as u8;
    p.num_ref_idx_l1_default_active_minus1 = b.ue() as u8;
    p.flags.set_weighted_pred_flag(b.bit());
    p.weighted_bipred_idc = b.bits(2);
    p.pic_init_qp_minus26 = b.se() as i8;
    p.pic_init_qs_minus26 = b.se() as i8;
    p.chroma_qp_index_offset = b.se() as i8;
    p.second_chroma_qp_index_offset = p.chroma_qp_index_offset;
    p.flags.set_deblocking_filter_control_present_flag(b.bit());
    p.flags.set_constrained_intra_pred_flag(b.bit());
    p.flags.set_redundant_pic_cnt_present_flag(b.bit());
    if b.more() {
        let transform_8x8 = b.bit();
        p.flags.set_transform_8x8_mode_flag(transform_8x8);
        if b.bit() != 0 {
            p.flags.set_pic_scaling_matrix_present_flag(1);
            lists = Some(b.scaling_lists(6 + 2 * transform_8x8 as usize));
        }
        p.second_chroma_qp_index_offset = b.se() as i8;
    }
    p.pScalingLists = lists.as_deref().map_or(std::ptr::null(), |l| l);
    Ok(Pps { std: p, _lists: lists })
}

/// What the decoder needs of a picture's first slice header.
#[derive(Debug, PartialEq)]
struct Slice {
    idr: bool,
    reference: bool,
    intra: bool,
    frame_num: u32,
    idr_pic_id: u32,
    poc_lsb: u32,
    delta_poc_bottom: i32,
}

fn parse_slice(nal: &[u8], sps: &Sps, pps: &Pps) -> Slice {
    // The fields wanted here all sit in the first few bytes.
    let mut b = Bits::new(&nal[..nal.len().min(64)]);
    let idr = nal[0] & 0x1f == 5;
    let _first_mb = b.ue();
    let intra = matches!(b.ue() % 5, 2 | 4);
    let _pps_id = b.ue();
    let frame_num = b.bits(u32::from(sps.std.log2_max_frame_num_minus4) + 4);
    let idr_pic_id = if idr { b.ue() } else { 0 };
    let (mut poc_lsb, mut delta_poc_bottom) = (0, 0);
    if sps.std.pic_order_cnt_type == 0 {
        poc_lsb = b.bits(u32::from(sps.std.log2_max_pic_order_cnt_lsb_minus4) + 4);
        if pps.std.flags.bottom_field_pic_order_in_frame_present_flag() != 0 {
            delta_poc_bottom = b.se();
        }
    }
    Slice { idr, reference: nal[0] & 0x60 != 0, intra, frame_num, idr_pic_id, poc_lsb, delta_poc_bottom }
}

/// A decoded picture later ones are predicted from.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Reference {
    slot: u32,
    frame_num: u32,
    poc: [i32; 2],
}

/// The reference pictures and the counters picture order is derived from.
#[derive(Default)]
struct References {
    held: Vec<Reference>,
    /// Of the last reference picture (type 0).
    poc_msb: i32,
    poc_lsb: i32,
    /// Of the last picture (type 2).
    frame_num: u32,
    frame_num_offset: u32,
}

impl References {
    /// The picture order count of `s` (H.264 8.2.1). An IDR picture drops every reference.
    fn order(&mut self, s: &Slice, sps: &h264::StdVideoH264SequenceParameterSet) -> [i32; 2] {
        if s.idr {
            *self = Self::default();
        }
        if sps.pic_order_cnt_type == 2 {
            if s.frame_num < self.frame_num {
                self.frame_num_offset += 1 << (sps.log2_max_frame_num_minus4 + 4);
            }
            self.frame_num = s.frame_num;
            let poc = 2 * (self.frame_num_offset + s.frame_num) as i32 - i32::from(!s.reference);
            return [poc; 2];
        }
        let max = 1i32 << (sps.log2_max_pic_order_cnt_lsb_minus4 + 4);
        let lsb = s.poc_lsb as i32;
        let msb = if lsb < self.poc_lsb && self.poc_lsb - lsb >= max / 2 {
            self.poc_msb + max
        } else if lsb > self.poc_lsb && lsb - self.poc_lsb > max / 2 {
            self.poc_msb - max
        } else {
            self.poc_msb
        };
        if s.reference {
            (self.poc_msb, self.poc_lsb) = (msb, lsb);
        }
        [msb + lsb, msb + lsb + s.delta_poc_bottom]
    }

    /// A slot no reference is in.
    fn free_slot(&self) -> u32 {
        (0..).find(|slot| self.held.iter().all(|r| r.slot != *slot)).unwrap_or(0)
    }

    /// Keep `new` in the sliding window (H.264 8.2.5.3): the oldest makes room.
    // shortcut: explicit reference marking (MMCO) is ignored; none of the three games' movies
    // uses it. Parse `dec_ref_pic_marking` if a stream that does turns up.
    fn keep(&mut self, new: Reference, max: usize) {
        while self.held.len() >= max.max(1) {
            self.held.remove(0);
        }
        self.held.push(new);
    }
}

/// An image or buffer with its memory; freed by [`Session`].
struct Image {
    image: vk::Image,
    view: vk::ImageView,
}

struct Buffer {
    buffer: vk::Buffer,
    size: u64,
    ptr: *mut u8,
}

/// Everything made for one stream's parameter sets.
struct Session {
    cx: &'static VulkanContext,
    video: video_queue::Device,
    decode: video_decode_queue::Device,
    session: vk::VideoSessionKHR,
    params: vk::VideoSessionParametersKHR,
    memory: Vec<vk::DeviceMemory>,
    images: Vec<Image>,
    buffers: Vec<vk::Buffer>,
    video_pool: vk::CommandPool,
    copy_pool: vk::CommandPool,
    decoded: vk::Semaphore,
    fence: vk::Fence,
    size_alignment: u64,
    /// The access units go in here, the finished pictures come out there.
    input: Option<Buffer>,
    output: Option<Buffer>,
    /// Nothing decoded yet: the session needs its reset, the images their first layout.
    fresh: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        let device = &self.cx.device;
        // SAFETY: every submission was waited for; all of it was made on this device, and
        // null handles are ignored.
        unsafe {
            for i in &self.images {
                device.destroy_image_view(i.view, None);
                device.destroy_image(i.image, None);
            }
            for &b in &self.buffers {
                device.destroy_buffer(b, None);
            }
            (self.video.fp().destroy_video_session_parameters_khr)(
                device.handle(),
                self.params,
                std::ptr::null(),
            );
            (self.video.fp().destroy_video_session_khr)(device.handle(), self.session, std::ptr::null());
            for &m in &self.memory {
                device.free_memory(m, None);
            }
            device.destroy_command_pool(self.video_pool, None);
            device.destroy_command_pool(self.copy_pool, None);
            device.destroy_semaphore(self.decoded, None);
            device.destroy_fence(self.fence, None);
        }
    }
}

fn why(what: &'static str) -> impl Fn(vk::Result) -> String {
    move |e| format!("{what}: {e}")
}

/// Call `f` with the decode profile of `sps`, which sessions, images and buffers all name.
fn with_profile<T>(profile_idc: u32, f: impl FnOnce(&vk::VideoProfileInfoKHR) -> T) -> T {
    let mut h264 = vk::VideoDecodeH264ProfileInfoKHR::default()
        .std_profile_idc(profile_idc)
        .picture_layout(vk::VideoDecodeH264PictureLayoutFlagsKHR::PROGRESSIVE);
    f(&vk::VideoProfileInfoKHR::default()
        .video_codec_operation(vk::VideoCodecOperationFlagsKHR::DECODE_H264)
        .chroma_subsampling(vk::VideoChromaSubsamplingFlagsKHR::TYPE_420)
        .luma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .chroma_bit_depth(vk::VideoComponentBitDepthFlagsKHR::TYPE_8)
        .push_next(&mut h264))
}

impl Session {
    fn new(cx: &'static VulkanContext, sps: &Sps, pps: &Pps) -> Result<Self, String> {
        let device = &cx.device;
        let mut s = Self {
            cx,
            video: video_queue::Device::new(&cx.instance, device),
            decode: video_decode_queue::Device::new(&cx.instance, device),
            session: vk::VideoSessionKHR::null(),
            params: vk::VideoSessionParametersKHR::null(),
            memory: Vec::new(),
            images: Vec::new(),
            buffers: Vec::new(),
            video_pool: vk::CommandPool::null(),
            copy_pool: vk::CommandPool::null(),
            decoded: vk::Semaphore::null(),
            fence: vk::Fence::null(),
            size_alignment: 1,
            input: None,
            output: None,
            fresh: true,
        };
        with_profile(sps.std.profile_idc, |profile| s.create(sps, pps, profile))?;
        Ok(s)
    }

    fn create(&mut self, sps: &Sps, pps: &Pps, profile: &vk::VideoProfileInfoKHR) -> Result<(), String> {
        let cx = self.cx;
        let device = &cx.device;
        let query = video_queue::Instance::new(&cx.entry, &cx.instance);
        let mut h264_caps = vk::VideoDecodeH264CapabilitiesKHR::default();
        let mut decode_caps = vk::VideoDecodeCapabilitiesKHR::default();
        let mut caps = vk::VideoCapabilitiesKHR::default()
            .push_next(&mut decode_caps)
            .push_next(&mut h264_caps);
        // SAFETY: the profile and the capability chain are complete and outlive the call.
        unsafe {
            (query.fp().get_physical_device_video_capabilities_khr)(cx.physical, profile, &mut caps)
        }
        .result()
        .map_err(why("this profile"))?;
        let (low, high) = (caps.min_coded_extent, caps.max_coded_extent);
        let grain = caps.picture_access_granularity;
        let max_slots = caps.max_dpb_slots;
        let max_active = caps.max_active_reference_pictures;
        let header = caps.std_header_version;
        self.size_alignment = caps.min_bitstream_buffer_size_alignment.max(1);
        let slots = u32::from(sps.std.max_num_ref_frames) + 1;
        let coded = sps.coded;
        if coded.width < low.width
            || coded.height < low.height
            || coded.width > high.width
            || coded.height > high.height
            || slots > max_slots
            || slots - 1 > max_active
            || sps.std.level_idc > h264_caps.max_level_idc
        {
            return Err(format!("{}x{} with {slots} pictures is beyond this GPU", coded.width, coded.height));
        }

        let info = vk::VideoSessionCreateInfoKHR::default()
            .queue_family_index(cx.video_family())
            .video_profile(profile)
            .picture_format(FORMAT)
            .max_coded_extent(coded)
            .reference_picture_format(FORMAT)
            .max_dpb_slots(slots)
            .max_active_reference_pictures(slots - 1)
            .std_header_version(&header);
        // SAFETY: as above; the handle is written on success.
        unsafe {
            (self.video.fp().create_video_session_khr)(
                device.handle(),
                &info,
                std::ptr::null(),
                &mut self.session,
            )
        }
        .result()
        .map_err(why("no session"))?;
        self.bind_session_memory()?;

        let (all_sps, all_pps) = ([sps.std], [pps.std]);
        let add = vk::VideoDecodeH264SessionParametersAddInfoKHR::default()
            .std_sp_ss(&all_sps)
            .std_pp_ss(&all_pps);
        let mut sets = vk::VideoDecodeH264SessionParametersCreateInfoKHR::default()
            .max_std_sps_count(1)
            .max_std_pps_count(1)
            .parameters_add_info(&add);
        let info = vk::VideoSessionParametersCreateInfoKHR::default()
            .video_session(self.session)
            .push_next(&mut sets);
        // SAFETY: the sets and their scaling lists are copied during the call.
        unsafe {
            (self.video.fp().create_video_session_parameters_khr)(
                device.handle(),
                &info,
                std::ptr::null(),
                &mut self.params,
            )
        }
        .result()
        .map_err(why("no session parameters"))?;

        // One image holds every reference, a layer each. Where the decoder cannot write its
        // output there, a second image takes the output.
        let size = vk::Extent2D {
            width: coded.width.next_multiple_of(grain.width.max(1)),
            height: coded.height.next_multiple_of(grain.height.max(1)),
        };
        let shown = vk::ImageUsageFlags::VIDEO_DECODE_DST_KHR | vk::ImageUsageFlags::TRANSFER_SRC;
        let kept = vk::ImageUsageFlags::VIDEO_DECODE_DPB_KHR;
        if decode_caps.flags.contains(vk::VideoDecodeCapabilityFlagsKHR::DPB_AND_OUTPUT_COINCIDE) {
            self.add_image(&query, profile, size, slots, kept | shown)?;
        } else {
            self.add_image(&query, profile, size, slots, kept)?;
            self.add_image(&query, profile, size, 1, shown)?;
        }

        let pool = |family| {
            let info = vk::CommandPoolCreateInfo::default().queue_family_index(family);
            // SAFETY: a plain object on a live device, as are the next three.
            unsafe { device.create_command_pool(&info, None) }.map_err(why("no command pool"))
        };
        self.video_pool = pool(cx.video_family())?;
        self.copy_pool = pool(cx.queue_family)?;
        // SAFETY: as above.
        self.decoded = unsafe { device.create_semaphore(&Default::default(), None) }
            .map_err(why("no semaphore"))?;
        // SAFETY: as above.
        self.fence =
            unsafe { device.create_fence(&Default::default(), None) }.map_err(why("no fence"))?;
        let bytes = u64::from(sps.shown.extent.width.next_multiple_of(2))
            * u64::from(sps.shown.extent.height.next_multiple_of(2))
            * 3
            / 2;
        self.output = Some(self.buffer(bytes, vk::BufferUsageFlags::TRANSFER_DST, None)?);
        Ok(())
    }

    fn allocate(&mut self, needs: vk::MemoryRequirements, ty: Option<u32>) -> Result<vk::DeviceMemory, String> {
        let ty = ty.ok_or("no memory type fits")?;
        let info = vk::MemoryAllocateInfo::default()
            .allocation_size(needs.size)
            .memory_type_index(ty);
        // SAFETY: a plain allocation on a live device, freed with the session.
        let memory = unsafe { self.cx.device.allocate_memory(&info, None) }.map_err(why("no memory"))?;
        self.memory.push(memory);
        Ok(memory)
    }

    /// Local memory when `bits` allows it, else any.
    fn local(&self, bits: u32) -> Option<u32> {
        self.cx
            .memory_type(bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| self.cx.memory_type(bits, vk::MemoryPropertyFlags::empty()))
    }

    fn bind_session_memory(&mut self) -> Result<(), String> {
        let handle = self.cx.device.handle();
        let get = self.video.fp().get_video_session_memory_requirements_khr;
        let mut count = 0;
        // SAFETY: the usual count-then-fill pair on our own session.
        unsafe { get(handle, self.session, &mut count, std::ptr::null_mut()) }
            .result()
            .map_err(why("session memory"))?;
        let mut needs = vec![vk::VideoSessionMemoryRequirementsKHR::default(); count as usize];
        // SAFETY: as above.
        unsafe { get(handle, self.session, &mut count, needs.as_mut_ptr()) }
            .result()
            .map_err(why("session memory"))?;
        let mut binds = Vec::new();
        for n in &needs {
            let r = n.memory_requirements;
            let memory = self.allocate(r, self.local(r.memory_type_bits))?;
            binds.push(
                vk::BindVideoSessionMemoryInfoKHR::default()
                    .memory_bind_index(n.memory_bind_index)
                    .memory(memory)
                    .memory_size(r.size),
            );
        }
        // SAFETY: each binding got memory of the size and type it asked for.
        unsafe {
            (self.video.fp().bind_video_session_memory_khr)(
                handle,
                self.session,
                binds.len() as u32,
                binds.as_ptr(),
            )
        }
        .result()
        .map_err(why("session memory"))
    }

    fn add_image(
        &mut self,
        query: &video_queue::Instance,
        profile: &vk::VideoProfileInfoKHR,
        size: vk::Extent2D,
        layers: u32,
        usage: vk::ImageUsageFlags,
    ) -> Result<(), String> {
        let cx = self.cx;
        let device = &cx.device;
        let mut profiles =
            vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(profile));
        let info = vk::PhysicalDeviceVideoFormatInfoKHR::default()
            .image_usage(usage)
            .push_next(&mut profiles);
        let get = query.fp().get_physical_device_video_format_properties_khr;
        let mut count = 0;
        // SAFETY: the usual count-then-fill pair, with a complete chain.
        unsafe { get(cx.physical, &info, &mut count, std::ptr::null_mut()) }
            .result()
            .map_err(why("no picture format"))?;
        let mut formats = vec![vk::VideoFormatPropertiesKHR::default(); count as usize];
        // SAFETY: as above.
        unsafe { get(cx.physical, &info, &mut count, formats.as_mut_ptr()) }
            .result()
            .map_err(why("no picture format"))?;
        let tiling = formats
            .iter()
            .find(|f| f.format == FORMAT)
            .ok_or("no NV12 pictures")?
            .image_tiling;

        let mut profiles =
            vk::VideoProfileListInfoKHR::default().profiles(std::slice::from_ref(profile));
        let families = [cx.video_family(), cx.queue_family];
        let mut info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D { width: size.width, height: size.height, depth: 1 })
            .mip_levels(1)
            .array_layers(layers)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(tiling)
            .usage(usage)
            .push_next(&mut profiles);
        // Written by the video queue, copied by the graphics queue.
        if families[0] != families[1] {
            info = info.sharing_mode(vk::SharingMode::CONCURRENT).queue_family_indices(&families);
        }
        // SAFETY: the format, tiling and usage were just reported as supported together.
        let image = unsafe { device.create_image(&info, None) }.map_err(why("no picture"))?;
        self.images.push(Image { image, view: vk::ImageView::null() });
        // SAFETY: our image; its memory is bound before the view is made.
        let needs = unsafe { device.get_image_memory_requirements(image) };
        let memory = self.allocate(needs, self.local(needs.memory_type_bits))?;
        let view = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
            .format(FORMAT)
            .subresource_range(layer_range(0, layers));
        // SAFETY: as above.
        let view = unsafe {
            device
                .bind_image_memory(image, memory, 0)
                .and_then(|()| device.create_image_view(&view, None))
        }
        .map_err(why("no picture"))?;
        self.images.last_mut().expect("pushed above").view = view;
        Ok(())
    }

    /// A buffer the CPU sees all of, always mapped.
    fn buffer(
        &mut self,
        size: u64,
        usage: vk::BufferUsageFlags,
        profile: Option<&vk::VideoProfileInfoKHR>,
    ) -> Result<Buffer, String> {
        let device = &self.cx.device;
        let mut profiles = vk::VideoProfileListInfoKHR::default();
        let mut info = vk::BufferCreateInfo::default().size(size).usage(usage);
        if let Some(p) = profile {
            profiles = profiles.profiles(std::slice::from_ref(p));
            info = info.push_next(&mut profiles);
        }
        // SAFETY: a plain buffer on a live device, freed with the session.
        let buffer = unsafe { device.create_buffer(&info, None) }.map_err(why("no buffer"))?;
        self.buffers.push(buffer);
        // SAFETY: our buffer.
        let needs = unsafe { device.get_buffer_memory_requirements(buffer) };
        let mapped = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        // Reading back from uncached memory is slow.
        let ty = self
            .cx
            .memory_type(needs.memory_type_bits, mapped | vk::MemoryPropertyFlags::HOST_CACHED)
            .or_else(|| self.cx.memory_type(needs.memory_type_bits, mapped));
        let memory = self.allocate(needs, ty)?;
        // SAFETY: fresh host-visible memory of the size the buffer needs, mapped until freed.
        let ptr = unsafe {
            device
                .bind_buffer_memory(buffer, memory, 0)
                .and_then(|()| device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()))
        }
        .map_err(why("no buffer"))?
        .cast::<u8>();
        Ok(Buffer { buffer, size, ptr })
    }

    /// Put `slices` in the input buffer, each behind a start code. Their offsets, and the size.
    fn load(&mut self, slices: &[&[u8]], profile_idc: u32) -> Result<(Vec<u32>, u64), String> {
        let used: usize = slices.iter().map(|s| s.len() + 3).sum();
        let size = (used as u64).next_multiple_of(self.size_alignment);
        if self.input.as_ref().is_none_or(|b| b.size < size) {
            // The old one goes with the session: a stream outgrows it a few times at most.
            let roomy = size.next_power_of_two().max(1 << 18).next_multiple_of(self.size_alignment);
            self.input = Some(with_profile(profile_idc, |p| {
                self.buffer(roomy, vk::BufferUsageFlags::VIDEO_DECODE_SRC_KHR, Some(p))
            })?);
        }
        let input = self.input.as_ref().expect("made above");
        // SAFETY: mapped, `size` bytes at least, and no submission is using it.
        let out = unsafe { std::slice::from_raw_parts_mut(input.ptr, size as usize) };
        let mut offsets = Vec::with_capacity(slices.len());
        let mut at = 0;
        for s in slices {
            offsets.push(at as u32);
            out[at..at + 3].copy_from_slice(&[0, 0, 1]);
            out[at + 3..at + 3 + s.len()].copy_from_slice(s);
            at += 3 + s.len();
        }
        out[at..].fill(0);
        Ok((offsets, size))
    }

    /// Decode the loaded picture into `new.slot` and copy it out.
    fn run(
        &mut self,
        sps: &Sps,
        picture: &h264::StdVideoDecodeH264PictureInfo,
        new: Reference,
        held: &[Reference],
        (offsets, size): (Vec<u32>, u64),
    ) -> Result<(Vec<u8>, Vec<u8>), String> {
        let cx = self.cx;
        let device = &cx.device;
        let (Some(input), Some(output)) = (&self.input, &self.output) else {
            return Err("nothing loaded".into());
        };
        let resource = |image: &Image, layer| {
            vk::VideoPictureResourceInfoKHR::default()
                .coded_extent(sps.coded)
                .base_array_layer(layer)
                .image_view_binding(image.view)
        };
        // The new picture last; it has no slot until this decode gives it one.
        let all: Vec<Reference> = held.iter().copied().chain([new]).collect();
        let infos: Vec<h264::StdVideoDecodeH264ReferenceInfo> = all
            .iter()
            .map(|r| h264::StdVideoDecodeH264ReferenceInfo {
                flags: zeroed(),
                FrameNum: r.frame_num as u16,
                reserved: 0,
                PicOrderCnt: r.poc,
            })
            .collect();
        let mut dpb: Vec<_> = infos
            .iter()
            .map(|i| vk::VideoDecodeH264DpbSlotInfoKHR::default().std_reference_info(i))
            .collect();
        let resources: Vec<_> = all.iter().map(|r| resource(&self.images[0], r.slot)).collect();
        let slots: Vec<_> = all
            .iter()
            .zip(&resources)
            .zip(&mut dpb)
            .map(|((r, res), info)| {
                vk::VideoReferenceSlotInfoKHR::default()
                    .slot_index(r.slot as i32)
                    .picture_resource(res)
                    .push_next(info)
            })
            .collect();
        let mut begin_slots = slots.clone();
        begin_slots[held.len()].slot_index = -1;
        let begin = vk::VideoBeginCodingInfoKHR::default()
            .video_session(self.session)
            .video_session_parameters(self.params)
            .reference_slots(&begin_slots);

        // Where the finished picture is, and the layout the decoder leaves it in.
        let (target, layer, layout) = match self.images.get(1) {
            Some(separate) => (separate, 0, vk::ImageLayout::VIDEO_DECODE_DST_KHR),
            None => (&self.images[0], new.slot, vk::ImageLayout::VIDEO_DECODE_DPB_KHR),
        };
        let mut h264_picture = vk::VideoDecodeH264PictureInfoKHR::default()
            .std_picture_info(picture)
            .slice_offsets(&offsets);
        let decode = vk::VideoDecodeInfoKHR::default()
            .src_buffer(input.buffer)
            .src_buffer_range(size)
            .dst_picture_resource(resource(target, layer))
            .setup_reference_slot(&slots[held.len()])
            .reference_slots(&slots[..held.len()])
            .push_next(&mut h264_picture);

        let any = vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE;
        let change = |image, range, from, to| {
            vk::ImageMemoryBarrier::default()
                .image(image)
                .subresource_range(range)
                .old_layout(from)
                .new_layout(to)
                .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                .dst_access_mask(any)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        };
        let every = vk::PipelineStageFlags::ALL_COMMANDS;
        let record = |pool| -> Result<vk::CommandBuffer, vk::Result> {
            // SAFETY: the pool's last submission was waited for.
            unsafe {
                device.reset_command_pool(pool, vk::CommandPoolResetFlags::RELEASE_RESOURCES)?;
                let info = vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1);
                let cmd = device.allocate_command_buffers(&info)?[0];
                let once = vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT;
                device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(once))?;
                Ok(cmd)
            }
        };

        let mut layouts = Vec::new();
        if self.fresh {
            let layers = u32::from(sps.std.max_num_ref_frames) + 1;
            layouts.push(change(
                self.images[0].image,
                layer_range(0, layers),
                vk::ImageLayout::UNDEFINED,
                vk::ImageLayout::VIDEO_DECODE_DPB_KHR,
            ));
        }
        if let Some(separate) = self.images.get(1) {
            layouts.push(change(separate.image, layer_range(0, 1), vk::ImageLayout::UNDEFINED, layout));
        }
        let earlier = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(any);
        let video_cmd = record(self.video_pool).map_err(why("cannot record"))?;
        // SAFETY: a recording command buffer of the video family; every struct outlives it.
        unsafe {
            device.cmd_pipeline_barrier(
                video_cmd,
                every,
                every,
                vk::DependencyFlags::empty(),
                &[earlier],
                &[],
                &layouts,
            );
            (self.video.fp().cmd_begin_video_coding_khr)(video_cmd, &begin);
            if self.fresh {
                let reset = vk::VideoCodingControlInfoKHR::default()
                    .flags(vk::VideoCodingControlFlagsKHR::RESET);
                (self.video.fp().cmd_control_video_coding_khr)(video_cmd, &reset);
            }
            (self.decode.fp().cmd_decode_video_khr)(video_cmd, &decode);
            (self.video.fp().cmd_end_video_coding_khr)(video_cmd, &Default::default());
            device.end_command_buffer(video_cmd)
        }
        .map_err(why("cannot record"))?;

        // The luma plane, then the chroma plane at half its size, tightly packed.
        let vk::Rect2D { offset, extent } = sps.shown;
        let (w, h) = (extent.width, extent.height);
        let plane = |aspect, at: u64, part: u32| {
            vk::BufferImageCopy::default()
                .buffer_offset(at)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: aspect,
                    mip_level: 0,
                    base_array_layer: layer,
                    layer_count: 1,
                })
                .image_offset(vk::Offset3D { x: offset.x / part as i32, y: offset.y / part as i32, z: 0 })
                .image_extent(vk::Extent3D { width: w / part, height: h / part, depth: 1 })
        };
        let luma = (w * h) as usize;
        let planes = [
            plane(vk::ImageAspectFlags::PLANE_0, 0, 1),
            plane(vk::ImageAspectFlags::PLANE_1, luma as u64, 2),
        ];
        let source = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        let range = layer_range(layer, 1);
        let copy_cmd = record(self.copy_pool).map_err(why("cannot record"))?;
        // SAFETY: as above, for the graphics family; the buffer holds both planes.
        unsafe {
            let turn = |from, to| {
                let barrier = [change(target.image, range, from, to)];
                let none = vk::DependencyFlags::empty();
                device.cmd_pipeline_barrier(copy_cmd, every, every, none, &[], &[], &barrier);
            };
            turn(layout, source);
            device.cmd_copy_image_to_buffer(copy_cmd, target.image, source, output.buffer, &planes);
            turn(source, layout);
            let read = vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            device.cmd_pipeline_barrier(
                copy_cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[read],
                &[],
                &[],
            );
            device.end_command_buffer(copy_cmd)
        }
        .map_err(why("cannot record"))?;

        let (video_cmds, copy_cmds, semaphores) = ([video_cmd], [copy_cmd], [self.decoded]);
        let first = vk::SubmitInfo::default().command_buffers(&video_cmds).signal_semaphores(&semaphores);
        let then = vk::SubmitInfo::default()
            .command_buffers(&copy_cmds)
            .wait_semaphores(&semaphores)
            .wait_dst_stage_mask(&[vk::PipelineStageFlags::ALL_COMMANDS]);
        {
            let queue = cx.video_queue_lock().lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: a complete command buffer for this queue's family, submitted under its lock.
            unsafe { device.queue_submit(*queue, &[first], vk::Fence::null()) }
                .map_err(why("cannot decode"))?;
        }
        cx.submit(&[then], self.fence)?;
        // SAFETY: our fence, just submitted; nothing else uses it.
        unsafe {
            device
                .wait_for_fences(&[self.fence], true, u64::MAX)
                .and_then(|()| device.reset_fences(&[self.fence]))
        }
        .map_err(why("cannot decode"))?;
        self.fresh = false;
        // SAFETY: mapped and coherent, and the copy into it is done.
        let pixels = unsafe { std::slice::from_raw_parts(output.ptr, luma + luma / 2) };
        Ok((pixels[..luma].to_vec(), pixels[luma..].to_vec()))
    }
}

fn layer_range(first: u32, count: u32) -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: first,
        layer_count: count,
    }
}

/// A Vulkan H.264 decoder. One access unit in, at most one picture out per
/// [`VkDecoder::decode`], in decode order.
pub struct VkDecoder {
    cx: &'static VulkanContext,
    /// The parameter sets in use, as they came: a stream repeats them at every IDR picture.
    sps_nal: Vec<u8>,
    pps_nal: Vec<u8>,
    stream: Option<(Session, Sps, Pps)>,
    refs: References,
    failed: bool,
}

// SAFETY: used by one thread at a time; the raw pointers are the session's own mappings.
unsafe impl Send for VkDecoder {}

impl VkDecoder {
    /// A decoder on the renderer's device, when that decodes H.264.
    pub fn new_if_supported() -> Option<Self> {
        let cx = divax_vulkan::vulkan_context().ok()?;
        cx.video_decode.then(|| Self {
            cx,
            sps_nal: Vec::new(),
            pps_nal: Vec::new(),
            stream: None,
            refs: References::default(),
            failed: false,
        })
    }

    /// Decode one access unit (Annex B). After an error every later picture is missing.
    pub fn decode(&mut self, es: &[u8], pts: (u32, u32)) -> Option<DecodedFrame> {
        if self.failed {
            return None;
        }
        self.try_decode(es, pts).unwrap_or_else(|e| {
            eprintln!("[video] Vulkan cannot decode this movie ({e}): it stays black");
            self.failed = true;
            None
        })
    }

    fn try_decode(&mut self, es: &[u8], pts: (u32, u32)) -> Result<Option<DecodedFrame>, String> {
        let nals = crate::parse_annex_b(es);
        let of = |ty: u8| nals.iter().copied().filter(move |n| n[0] & 0x1f == ty);
        let sps = of(7).next_back().unwrap_or(&self.sps_nal).to_vec();
        let pps = of(8).next_back().unwrap_or(&self.pps_nal).to_vec();
        if sps != self.sps_nal || pps != self.pps_nal {
            self.stream = None;
            (self.sps_nal, self.pps_nal) = (sps, pps);
        }
        let slices: Vec<&[u8]> =
            nals.iter().copied().filter(|n| matches!(n[0] & 0x1f, 1 | 5)).collect();
        if slices.is_empty() || self.sps_nal.is_empty() || self.pps_nal.is_empty() {
            return Ok(None);
        }
        if self.stream.is_none() {
            // Decoding starts at an IDR picture: the others need pictures from before.
            if slices[0][0] & 0x1f != 5 {
                return Ok(None);
            }
            let (sps, pps) = (parse_sps(&self.sps_nal)?, parse_pps(&self.pps_nal)?);
            let session = Session::new(self.cx, &sps, &pps)?;
            let size = sps.shown.extent;
            eprintln!("[video] H.264 decoder: Vulkan ({}x{})", size.width, size.height);
            self.stream = Some((session, sps, pps));
        }
        let Some((session, sps, pps)) = &mut self.stream else {
            return Ok(None);
        };

        let head = parse_slice(slices[0], sps, pps);
        let poc = self.refs.order(&head, &sps.std);
        let new = Reference { slot: self.refs.free_slot(), frame_num: head.frame_num, poc };
        let mut flags: h264::StdVideoDecodeH264PictureInfoFlags = zeroed();
        flags.set_IdrPicFlag(head.idr.into());
        flags.set_is_reference(head.reference.into());
        flags.set_is_intra(slices.iter().all(|s| parse_slice(s, sps, pps).intra).into());
        let picture = h264::StdVideoDecodeH264PictureInfo {
            flags,
            seq_parameter_set_id: sps.std.seq_parameter_set_id,
            pic_parameter_set_id: pps.std.pic_parameter_set_id,
            reserved1: 0,
            reserved2: 0,
            frame_num: head.frame_num as u16,
            idr_pic_id: head.idr_pic_id as u16,
            PicOrderCnt: poc,
        };
        let loaded = session.load(&slices, sps.std.profile_idc)?;
        let (y_plane, uv_plane) = session.run(sps, &picture, new, &self.refs.held, loaded)?;
        if head.reference {
            self.refs.keep(new, sps.std.max_num_ref_frames.into());
        }
        Ok(Some(DecodedFrame {
            width: sps.shown.extent.width,
            height: sps.shown.extent.height,
            y_plane,
            uv_plane,
            pts,
            gpu: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The start of an x264 stream: 720x408, two references, a B picture between the others.
    const SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1f, 0xac, 0xec, 0x0b, 0x43, 0x5f, 0x97, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00,
        0x10, 0x00, 0x00, 0x07, 0x80, 0xf1, 0x83, 0x13, 0x80,
    ];
    const PPS: &[u8] = &[0x68, 0xea, 0xa3, 0xcb, 0x30, 0x02, 0xc0];
    const SLICES: [&[u8]; 6] = [
        &[0x65, 0x88, 0x84, 0x00, 0x9f, 0xfe],
        &[0x41, 0x9a, 0x29, 0x90, 0x9f, 0xfd],
        &[0x01, 0x9e, 0x45, 0xe4, 0x7f, 0x06],
        &[0x41, 0x9a, 0x50, 0x21, 0x1f, 0xfd],
        &[0x01, 0x9e, 0x6d, 0xe4, 0x7f, 0x05],
        &[0x41, 0x9a, 0x74, 0x23, 0xff, 0xfc],
    ];

    #[test]
    fn reads_the_headers_and_orders_the_pictures() {
        let (sps, pps) = (parse_sps(SPS).unwrap(), parse_pps(PPS).unwrap());
        assert_eq!((sps.coded.width, sps.coded.height), (720, 416));
        assert_eq!((sps.shown.extent.width, sps.shown.extent.height), (720, 408));
        assert_eq!((sps.std.level_idc, sps.std.max_num_ref_frames), (8, 2));
        assert_eq!(pps.std.flags.transform_8x8_mode_flag(), 1);
        assert_eq!(pps.std.flags.pic_scaling_matrix_present_flag(), 1);
        assert_eq!(pps.std.second_chroma_qp_index_offset, -2);

        let mut refs = References::default();
        let mut seen = Vec::new();
        for nal in SLICES {
            let s = parse_slice(nal, &sps, &pps);
            let poc = refs.order(&s, &sps.std);
            let slot = refs.free_slot();
            assert!(slot <= 2, "two references and the new picture fit three slots");
            seen.push((s.frame_num, poc[0]));
            if s.reference {
                refs.keep(Reference { slot, frame_num: s.frame_num, poc }, 2);
            }
        }
        assert_eq!(seen, [(0, 0), (1, 4), (2, 2), (2, 8), (3, 6), (3, 10)]);
        assert_eq!(refs.held.iter().map(|r| r.frame_num).collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn picture_order_wraps_and_an_idr_starts_over() {
        let sps = parse_sps(SPS).unwrap().std;
        let mut refs = References::default();
        let picture = |idr, poc_lsb| Slice {
            idr,
            reference: true,
            intra: idr,
            frame_num: 0,
            idr_pic_id: 0,
            poc_lsb,
            delta_poc_bottom: 0,
        };
        let mut order = |idr, lsb| refs.order(&picture(idr, lsb), &sps)[0];
        assert_eq!([order(true, 0), order(false, 6), order(false, 12), order(false, 2)], [0, 6, 12, 18]);
        assert_eq!(order(false, 14), 14, "back below the wrap");
        assert_eq!(order(true, 0), 0);
    }

    #[test]
    fn refuses_what_it_cannot_decode() {
        assert!(parse_sps(&[0x67]).is_err());
        // High 4:4:4 (profile 244), chroma format 3.
        assert!(parse_sps(&[0x67, 244, 0, 0x1f, 0b1001_0011, 0xff]).is_err());
    }
}
