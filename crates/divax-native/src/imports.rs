//! Name-based PS Vita import resolver for games that do not have per-address overrides.
//!
//! Project DIVA X (`game-divax`) links its engine and import stubs directly by guest address.
//! Other Vita games sharing the DivaX core runtime (such as Project DIVA F 2nd) resolve their
//! standard PS Vita imports through [`resolve`] at boot time without hardcoding any addresses.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::w32;
use crate::kernel::platform;

/// `sceDisplayGetRefreshRate(float *out)` -> 0.
unsafe fn display_get_refresh_rate(c: &mut Cpu, m: &mut GuestMemory) {
    trace_refresh(c.r[14]);
    let hz = (platform().refresh_rate)();
    if c.r[0] != 0 {
        w32(m, c.r[0], hz.to_bits());
    }
    c.r[0] = 0;
}

/// `DIVAX_TRACE_REFRESH=1`: count `sceDisplayGetRefreshRate` calls by return
/// address and report the busiest callers every 3000 calls, to learn which
/// engine clocks query the refresh rate (and how often) per game.
fn trace_refresh(lr: u32) {
    use std::sync::{Mutex, OnceLock};
    use std::sync::atomic::{AtomicU64, Ordering};
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("DIVAX_TRACE_REFRESH").is_some()) {
        return;
    }
    static COUNTS: OnceLock<Mutex<std::collections::HashMap<u32, u64>>> = OnceLock::new();
    static TOTAL: AtomicU64 = AtomicU64::new(0);
    let n = TOTAL.fetch_add(1, Ordering::Relaxed) + 1;
    let counts = COUNTS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    *counts.lock().unwrap_or_else(|e| e.into_inner()).entry(lr & !1).or_insert(0) += 1;
    if n % 200 == 0 {
        let mut v: Vec<(u32, u64)> = counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(k, c)| (*k, *c))
            .collect();
        v.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        let top: Vec<String> = v
            .iter()
            .take(8)
            .map(|(a, c)| format!("{a:#010x}:{c}"))
            .collect();
        eprintln!("[refresh-trace] total={n} top {}", top.join(" "));
    }
}

/// `sceDisplaySetFrameBuf(const SceDisplayFrameBuf *pParam, int sync)` -> 0.
unsafe fn display_set_frame_buf(c: &mut Cpu, m: &mut GuestMemory) {
    c.r[0] = (platform().set_frame_buffer)(m, c.r[0]);
}

fn av_players() -> std::sync::MutexGuard<'static, std::collections::HashMap<u32, (u32, u32)>> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<u32, (u32, u32)>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// `sceAvPlayerInit(const SceAvPlayerInitData *initData)`: store the event callback at
/// `+0x28` (`objectPointer`) / `+0x2c` (`eventCallback`) and return a player handle.
unsafe fn av_player_init(c: &mut Cpu, m: &mut GuestMemory) {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let init = c.r[0];
    let (user, cb) = if init != 0 {
        (
            m.read_u32(init.wrapping_add(0x28)).unwrap_or(0),
            m.read_u32(init.wrapping_add(0x2c)).unwrap_or(0),
        )
    } else {
        (0, 0)
    };
    let handle = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    av_players().insert(handle, (user, cb));
    c.r[0] = handle;
}

/// `sceAvPlayerAddSource(player, path)`: immediately signal `SCE_AVPLAYER_STATE_STOP` (1) so
/// games waiting on the event callback do not stall on an unimplemented MP4 stream.
unsafe fn av_player_add_source(c: &mut Cpu, m: &mut GuestMemory) {
    let handle = c.r[0];
    let cb_info = av_players().get(&handle).copied();
    if let Some((user, cb)) = cb_info
        && cb != 0
    {
        crate::guest::call(c, m, cb, &[user, 1, 0, 0]);
    }
    c.r[0] = 0;
}

/// `sceAvPlayerClose(player)`: release the player handle.
unsafe fn av_player_close(c: &mut Cpu, _: &mut GuestMemory) {
    av_players().remove(&c.r[0]);
    c.r[0] = 0;
}

/// `_sceAppMgrGetAppState(SceAppMgrAppState *appState, SceSize len, SceUInt32 version)`:
/// zero the output struct so `systemEventNum` / `appEventNum` are 0 (no pending events).
unsafe fn app_mgr_get_app_state(c: &mut Cpu, m: &mut GuestMemory) {
    let dst = c.r[0];
    let len = c.r[1].min(0x200);
    if dst != 0 && len != 0 {
        let zeros = vec![0u8; len as usize];
        let _ = m.write_bytes(dst, &zeros);
    }
    c.r[0] = 0;
}

/// Resolve a standard PS Vita import name to its native HLE implementation.
pub fn resolve(name: &str) -> Option<GuestFn> {
    Some(match name {
        // ── Kernel: process, threads, TLS, clocks ────────────────────────────────────────────────
        "sceKernelGetProcessParam" => crate::system::process_param,
        "sceKernelGetProcessId" => crate::system::process_id,
        "sceKernelGetModuleInfoByAddr" => crate::system::module_info,
        "sceKernelRegisterThreadEventHandler" => crate::system::register_thread_event_handler,
        "sceKernelUnregisterThreadEventHandler" => crate::system::zero,
        "sceKernelGetStdin" => crate::system::stdin,
        "sceKernelGetStdout" => crate::system::stdout,
        "sceKernelGetStderr" => crate::system::stderr,
        "sceKernelGetThreadId" => crate::kernel::g_81449320,
        "sceKernelGetTLSAddr" => crate::kernel::g_b213c20c,
        "sceKernelGetProcessTime" => crate::kernel::g_814493c0,
        "sceKernelGetProcessTimeWide" => crate::kernel::g_81449470,
        "sceKernelGetSystemTimeWide" => crate::syslib::system_time_wide,
        "sceKernelCreateThread" => crate::syslib::create_thread,
        "sceKernelStartThread" => crate::syslib::start_thread,
        "sceKernelWaitThreadEnd" => crate::syslib::wait_thread_end,
        "sceKernelDeleteThread" => crate::syslib::delete_thread,
        "sceKernelExitThread" | "sceKernelExitDeleteThread" => crate::syslib::exit_thread,
        "sceKernelDelayThread" => crate::kernel::g_814495b0,
        "sceKernelGetThreadInfo" => crate::syslib::thread_info,
        "sceKernelGetThreadCurrentPriority" => crate::syslib::thread_priority,
        "sceKernelChangeThreadPriority"
        | "sceKernelChangeThreadPriority2"
        | "sceKernelChangeThreadCpuAffinityMask"
        | "sceKernelGetThreadCpuAffinityMask2"
        | "sceKernelChangeThreadVfpException"
        | "sceKernelCallModuleExit"
        | "sceKernelPowerTick"
        | "sceKernelGetOpenPsId" => crate::system::zero,
        "sceKernelExitProcess" => crate::syslib::exit_process,
        "sceKernelCallAbortHandler" => crate::syslib::abort,
        "sceKernelLoadStartModule" => crate::syslib::load_start_module,
        "sceKernelLibcTime" => crate::syslib::libc_time,
        "sceKernelLibcGettimeofday" => crate::syslib::libc_gettimeofday,
        "sceKernelLibcMktime" => crate::syslib::libc_mktime,
        "sceKernelLibcGmtime_r" | "sceKernelLibcLocaltime_r" => crate::syslib::libc_gmtime_r,
        "sceKernelLibcClock" => crate::syslib::libc_clock,

        // ── Kernel: sync ─────────────────────────────────────────────────────────────────────────
        "sceKernelCreateLwMutex" => crate::sync::create_lw_mutex,
        "sceKernelDeleteLwMutex" => crate::sync::delete_lw_mutex,
        "sceKernelLockLwMutex" => crate::sync::lock_lw_mutex,
        "sceKernelTryLockLwMutex" => crate::sync::try_lock_lw_mutex,
        "sceKernelUnlockLwMutex" | "sceKernelUnlockLwMutex2" => crate::sync::unlock_lw_mutex,
        "sceKernelCreateLwCond" => crate::sync::create_lw_cond,
        "sceKernelDeleteLwCond" => crate::sync::delete_lw_cond,
        "sceKernelWaitLwCond" => crate::sync::wait_lw_cond,
        "sceKernelSignalLwCond" => crate::sync::signal_lw_cond,
        "sceKernelSignalLwCondAll" => crate::sync::signal_lw_cond_all,
        "sceKernelCreateSema" => crate::sync::create_sema,
        "sceKernelDeleteSema" => crate::sync::delete_sema,
        "sceKernelWaitSema" => crate::sync::wait_sema,
        "sceKernelSignalSema" => crate::sync::signal_sema,

        // ── Kernel: memory blocks ────────────────────────────────────────────────────────────────
        "sceKernelAllocMemBlock" => crate::memory::alloc_link,
        "sceKernelFreeMemBlock" => crate::memory::free_link,
        "sceKernelGetMemBlockBase" => crate::memory::base_link,
        "sceKernelFindMemBlockByAddr" => crate::memory::find_link,

        // ── Clib & runtime helpers ───────────────────────────────────────────────────────────────
        "sceClibMemset" => crate::system::memset,
        "sceClibMemmove" | "sceClibMemcpy" => crate::system::memmove,
        "sceClibPrintf" => crate::syslib::printf,
        "sceClibSnprintf" => crate::syslib::snprintf,
        "__stack_chk_fail" => crate::syslib::stack_chk_fail,
        "sceDbgAssertionHandler" => crate::syslib::assertion,
        "__sce_aeabi_idiv0" | "__sce_aeabi_ldiv0" => crate::system::zero,

        // ── Files & FIOS2 ────────────────────────────────────────────────────────────────────────
        "sceIoOpen" => crate::system::open,
        "sceIoClose" => crate::system::close,
        "sceIoRead" => crate::system::read,
        "sceIoWrite" => crate::system::write,
        "sceIoPread" => crate::system::pread,
        "sceIoPwrite" => crate::syslib::pwrite,
        "sceIoLseek" => crate::system::lseek,
        "sceIoGetstat" => crate::system::getstat,
        "sceIoGetstatByFd" => crate::files::g_b2223c58,
        "sceIoDopen" => crate::system::dopen,
        "sceIoDread" => crate::system::dread,
        "sceIoDclose" => crate::system::dclose,
        "sceIoMkdir" => crate::syslib::mkdir,
        "sceIoRmdir" => crate::syslib::rmdir,
        "sceIoRemove" => crate::syslib::remove,
        "sceIoRename" => crate::syslib::rename,
        "sceIoDevctl" => crate::syslib::devctl,
        "sceIoChstat" | "sceIoIoctl" | "sceIoSync" | "sceIoSyncByFd" => crate::system::zero,
        "sceFiosOverlayResolveWithRangeSync02" => crate::syslib::overlay_resolve,
        "sceFiosOverlayGetList02" => crate::system::overlay_list,
        s if s.starts_with("sceFiosOverlay") => crate::system::zero,

        // ── RTC ──────────────────────────────────────────────────────────────────────────────────
        "sceRtcGetCurrentTick" | "sceRtcGetCurrentNetworkTick" => crate::rtc::get_current_tick,
        "sceRtcGetCurrentClock" => crate::rtc::get_current_clock,
        "sceRtcGetTickResolution" => crate::rtc::get_tick_resolution,
        "sceRtcGetTick" => crate::rtc::get_tick,
        "sceRtcSetTick" => crate::rtc::set_tick,
        "sceRtcGetTime64_t" => crate::rtc::get_time64,
        "sceRtcSetTime64_t" => crate::rtc::set_time64,
        "sceRtcConvertUtcToLocalTime" | "sceRtcConvertLocalTimeToUtc" => crate::rtc::convert_zone,
        "sceRtcTickAddMinutes" => crate::rtc::tick_add_minutes,
        "sceRtcTickAddHours" => crate::rtc::tick_add_hours,
        "sceRtcTickAddDays" => crate::rtc::tick_add_days,
        "sceRtcTickAddYears" => crate::rtc::tick_add_years,
        "sceRtcFormatRFC3339LocalTime" => crate::rtc::format_rfc3339_local,
        s if s.starts_with("sceRtc") => crate::system::zero,

        // ── Input & Display ──────────────────────────────────────────────────────────────────────
        "sceCtrlPeekBufferPositive" => crate::device::g_81447540,
        "sceCtrlSetSamplingMode" => crate::system::ctrl_set_sampling_mode,
        "sceTouchRead" => crate::device::g_81447570,
        "sceTouchPeek" => crate::device::g_814475a0,
        "sceTouchGetPanelInfo" => crate::system::touch_get_panel_info,
        "sceTouchSetSamplingState" | "sceTouchEnableTouchForce" => crate::system::zero,
        "sceDisplayGetRefreshRate" => display_get_refresh_rate,
        "sceDisplaySetFrameBuf" => display_set_frame_buf,
        "sceDisplayWaitVblankStart" => crate::device::wait_vblank_start,
        "sceDisplayWaitVblankStartMulti" => crate::device::g_81367230,

        // ── Video & Audio decoders ───────────────────────────────────────────────────────────────
        "sceVideodecInitLibrary" | "sceVideodecTermLibrary" => crate::device::g_814474e0,
        "sceAvcdecQueryDecoderMemSize" => crate::device::g_814474b0,
        "sceAvcdecCreateDecoder" => crate::device::g_814474d0,
        "sceAvcdecDecode" => crate::device::g_814474c0,
        "sceAvcdecDecodeStop" => crate::device::g_814474a0,
        "sceAvcdecDecodeAvailableSize" => crate::device::g_81447480,
        "sceAvcdecDeleteDecoder" => crate::device::g_81447490,
        "sceAudiodecInitLibrary" | "sceAudiodecTermLibrary" => crate::system::zero,
        "sceAudiodecCreateDecoder" => crate::audiodec::create_decoder,
        "sceAudiodecDecode" => crate::audiodec::decode,
        "sceAudiodecDeleteDecoder" => crate::audiodec::delete_decoder,
        "sceAvPlayerInit" => av_player_init,
        "sceAvPlayerAddSource" => av_player_add_source,
        "sceAvPlayerClose" => av_player_close,
        s if s.starts_with("sceAvPlayer") => crate::system::zero,

        // ── SaveData & AppUtil ───────────────────────────────────────────────────────────────────
        "sceSaveDataDialogInit" => crate::savedata::init,
        "sceSaveDataDialogGetStatus" => crate::savedata::status,
        "sceSaveDataDialogGetSubStatus" => crate::savedata::sub_status,
        "sceSaveDataDialogGetResult" => crate::savedata::result,
        "sceSaveDataDialogContinue" => crate::savedata::continue_,
        "sceSaveDataDialogSubClose" => crate::savedata::sub_close,
        "sceSaveDataDialogFinish" => crate::savedata::finish,
        "sceSaveDataDialogTerm" => crate::savedata::term,
        "sceAppUtilInit" => crate::savedata::app_init,
        "sceAppUtilSaveDataSlotGetParam" => crate::savedata::slot_get_param,
        "sceAppUtilSaveDataSlotSetParam" => crate::savedata::slot_set_param,
        "sceAppUtilSaveDataDataSave" => crate::savedata::data_save,
        "sceAppUtilSaveDataDataRemove" => crate::savedata::data_remove,
        "sceAppUtilDrmOpen" => crate::savedata::drm_open,
        "sceAppUtilDrmClose" => crate::savedata::drm_close,
        "sceAppUtilSystemParamGetString" => crate::system::app_util_system_param_get_string,
        s if s.starts_with("sceAppUtil") => crate::savedata::accept,

        // ── JPEG & Photo export ──────────────────────────────────────────────────────────────────
        "sceJpegDecodeMJpegYCbCr" => crate::jpeg::decode_ycbcr,
        "sceJpegGetOutputInfo" => crate::jpeg::get_output_info,
        "sceJpegCsc" => crate::jpeg::csc_basic,
        "sceJpegMJpegCsc" => crate::jpeg::csc_mjpeg,
        "sceJpegEncoderGetContextSize" => crate::jpeg::enc_context_size,
        "sceJpegEncoderInitWithParam" => crate::jpeg::enc_init_with_param,
        "sceJpegEncoderSetCompressionRatio" => crate::jpeg::enc_set_compression_ratio,
        "sceJpegEncoderSetHeaderMode" => crate::jpeg::enc_set_header_mode,
        "sceJpegEncoderCsc" => crate::jpeg::enc_csc,
        "sceJpegEncoderEncode" => crate::jpeg::enc_encode,
        "sceJpegInitMJpegWithParam" | "sceJpegFinishMJpeg" | "sceJpegEncoderEnd" => {
            crate::jpeg::accept
        }
        "scePhotoExportFromData" => crate::jpeg::photo_export_from_data,

        // ── Dialogs ──────────────────────────────────────────────────────────────────────────────
        "sceCommonDialogUpdate" => crate::system::zero,
        "sceMsgDialogInit" => crate::syslib::msg_init,
        "sceMsgDialogGetStatus" => crate::syslib::msg_status,
        "sceMsgDialogGetResult" => crate::syslib::msg_result,
        "sceMsgDialogTerm" => crate::syslib::msg_term,
        "sceImeDialogInit" => crate::syslib::ime_init,
        "sceImeDialogGetStatus" => crate::syslib::ime_status,
        "sceImeDialogGetResult" => crate::syslib::ime_result,
        "sceImeDialogTerm" => crate::syslib::ime_term,
        "sceImeDialogAbort" => crate::system::zero,
        "scePhotoImportDialogInit" => crate::syslib::photo_init,
        "scePhotoImportDialogGetStatus" => crate::syslib::photo_status,
        "scePhotoImportDialogGetResult" => crate::syslib::photo_result,
        "scePhotoImportDialogTerm" => crate::syslib::photo_term,

        // ── ULT (user-level threads) ─────────────────────────────────────────────────────────────
        "sceUltUlthreadRuntimeGetWorkAreaSize" | "sceUltWaitingQueueResourcePoolGetWorkAreaSize" => {
            crate::ult::work_area_size
        }
        "sceUltQueueDataResourcePoolGetWorkAreaSize" => crate::ult::queue_data_pool_work_area_size,
        "sceUltQueueDataResourcePoolCreate" | "_sceUltQueueDataResourcePoolCreate" => {
            crate::ult::queue_data_pool_create
        }
        "sceUltQueueDataResourcePoolDestroy" => crate::ult::queue_data_pool_destroy,
        "sceUltUlthreadCreate" | "_sceUltUlthreadCreate" => crate::ult::ulthread_create,
        "sceUltUlthreadJoin" => crate::ult::ulthread_join,
        "sceUltUlthreadExit" => crate::ult::ulthread_exit,
        "sceUltUlthreadYield" => crate::ult::ulthread_yield,
        "sceUltMutexCreate" | "_sceUltMutexCreate" => crate::ult::mutex_create,
        "sceUltMutexDestroy" => crate::ult::mutex_destroy,
        "sceUltMutexLock" => crate::ult::mutex_lock,
        "sceUltMutexTryLock" => crate::ult::mutex_try_lock,
        "sceUltMutexUnlock" => crate::ult::mutex_unlock,
        "sceUltConditionVariableCreate" | "_sceUltConditionVariableCreate" => {
            crate::ult::cond_create
        }
        "sceUltConditionVariableDestroy" => crate::ult::cond_destroy,
        "sceUltConditionVariableWait" => crate::ult::cond_wait,
        "sceUltConditionVariableSignal" => crate::ult::cond_signal,
        "sceUltConditionVariableSignalAll" => crate::ult::cond_signal_all,
        "sceUltQueueCreate" | "_sceUltQueueCreate" => crate::ult::queue_create,
        "sceUltQueueDestroy" => crate::ult::queue_destroy,
        "sceUltQueuePush" => crate::ult::queue_push,
        "sceUltQueueTryPush" => crate::ult::queue_try_push,
        "sceUltQueuePop" => crate::ult::queue_pop,
        "sceUltQueueTryPop" => crate::ult::queue_try_pop,
        s if s.starts_with("sceUlt") || s.starts_with("_sceUlt") => crate::ult::accept,

        // ── GXM setup, draw, shaders, textures & transfer ────────────────────────────────────────
        "sceGxmInitialize" => crate::setup::initialize,
        "sceGxmTerminate" => crate::setup::terminate,
        "sceGxmCreateContext" => crate::setup::create_context,
        "sceGxmDestroyContext" => crate::setup::destroy_context,
        "sceGxmMapMemory" => crate::setup::map_memory,
        "sceGxmUnmapMemory" => crate::setup::unmap_memory,
        "sceGxmMapVertexUsseMemory" => crate::setup::map_vertex_usse,
        "sceGxmUnmapVertexUsseMemory" => crate::setup::unmap_vertex_usse,
        "sceGxmMapFragmentUsseMemory" => crate::setup::map_fragment_usse,
        "sceGxmUnmapFragmentUsseMemory" => crate::setup::unmap_fragment_usse,
        "sceGxmGetRenderTargetMemSize" => crate::setup::render_target_mem_size,
        "sceGxmCreateRenderTarget" => crate::setup::create_render_target,
        "sceGxmDestroyRenderTarget" => crate::setup::destroy_render_target,
        "sceGxmRenderTargetGetDriverMemBlock" => crate::setup::render_target_driver_block,
        "sceGxmColorSurfaceInit" => crate::setup::color_surface_init,
        "sceGxmDepthStencilSurfaceInit" => crate::setup::depth_stencil_surface_init,
        "sceGxmDepthStencilSurfaceSetForceStoreMode" => crate::setup::accepted,
        "sceGxmSyncObjectCreate" => crate::setup::sync_object_create,
        "sceGxmSyncObjectDestroy" => crate::setup::sync_object_destroy,
        "sceGxmShaderPatcherCreate" => crate::setup::shader_patcher_create,
        "sceGxmShaderPatcherDestroy" => crate::setup::shader_patcher_destroy,
        "sceGxmShaderPatcherRegisterProgram" => crate::gxm_hle::patcher_register,
        "sceGxmShaderPatcherUnregisterProgram" => crate::gxm_hle::patcher_unregister,
        "sceGxmShaderPatcherGetProgramFromId" => crate::gxm_hle::patcher_get_program_from_id,
        "sceGxmShaderPatcherCreateVertexProgram" => crate::gxm_hle::patcher_create_vp,
        "sceGxmShaderPatcherCreateFragmentProgram" => crate::gxm_hle::patcher_create_fp,
        "sceGxmShaderPatcherAddRefFragmentProgram" => crate::gxm_hle::patcher_add_ref_fp,
        "sceGxmShaderPatcherReleaseVertexProgram"
        | "sceGxmShaderPatcherReleaseFragmentProgram" => crate::gxm_hle::patcher_release_program,
        "sceGxmProgramGetParameterCount" => crate::gxm_hle::program_get_parameter_count,
        "sceGxmProgramGetParameter" => crate::gxm_hle::program_get_parameter,
        "sceGxmProgramFindParameterByName" => crate::gxm_hle::program_find_parameter_by_name,
        "sceGxmProgramParameterGetCategory" => crate::gxm_hle::program_parameter_get_category,
        "sceGxmProgramParameterGetType" => crate::gxm_hle::program_parameter_get_type,
        "sceGxmProgramParameterGetComponentCount" => {
            crate::gxm_hle::program_parameter_get_component_count
        }
        "sceGxmProgramParameterGetArraySize" => crate::gxm_hle::program_parameter_get_array_size,
        "sceGxmProgramParameterGetResourceIndex" => {
            crate::gxm_hle::program_parameter_get_resource_index
        }
        "sceGxmBeginScene" => crate::gxm_hle::begin_scene,
        "sceGxmEndScene" => crate::gxm_hle::end_scene,
        "sceGxmDraw" => crate::gxm_hle::draw,
        "sceGxmSetVertexProgram" => crate::gxm_hle::set_vertex_program,
        "sceGxmSetFragmentProgram" => crate::gxm_hle::set_fragment_program,
        "sceGxmSetVertexStream" => crate::gxm_hle::set_vertex_stream,
        "sceGxmSetFragmentTexture" => crate::gxm_hle::set_fragment_texture,
        "sceGxmReserveVertexDefaultUniformBuffer" => crate::gxm_hle::reserve_vertex_uniforms,
        "sceGxmReserveFragmentDefaultUniformBuffer" => crate::gxm_hle::reserve_fragment_uniforms,
        "sceGxmSetUniformDataF" => crate::gxm_hle::set_uniform_data_f,
        "sceGxmSetViewport" => crate::gxm_hle::set_viewport,
        "sceGxmSetRegionClip" => crate::gxm_hle::set_region_clip,
        "sceGxmSetCullMode" => crate::gxm_hle::set_cull_mode,
        "sceGxmSetFrontDepthFunc" => crate::gxm_hle::set_front_depth_func,
        "sceGxmSetFrontDepthWriteEnable" => crate::gxm_hle::set_front_depth_write_enable,
        "sceGxmSetFrontPolygonMode" => crate::gxm_hle::set_front_polygon_mode,
        "sceGxmSetTwoSidedEnable" => crate::setup::set_two_sided_enable,
        "sceGxmSetBackDepthWriteEnable"
        | "sceGxmSetFrontVisibilityTestEnable"
        | "sceGxmSetFrontVisibilityTestIndex"
        | "sceGxmSetFrontVisibilityTestOp"
        | "sceGxmSetVisibilityBuffer" => crate::setup::accepted,
        "sceGxmTextureInitLinear" => crate::gxm_hle::texture_init_linear,
        "sceGxmTextureInitLinearStrided" => crate::gxm_hle::texture_init_linear_strided,
        "sceGxmTextureInitSwizzled" => crate::gxm_hle::texture_init_swizzled,
        "sceGxmTextureInitTiled" => crate::gxm_hle::texture_init_tiled,
        "sceGxmTextureInitCube" => crate::gxm_hle::texture_init_cube,
        "sceGxmTextureSetMinFilter" => crate::gxm_hle::texture_set_min_filter,
        "sceGxmTextureSetMagFilter" => crate::gxm_hle::texture_set_mag_filter,
        "sceGxmTextureSetMipFilter" => crate::gxm_hle::texture_set_mip_filter,
        "sceGxmTextureSetUAddrMode" => crate::gxm_hle::texture_set_u_addr,
        "sceGxmTextureSetVAddrMode" => crate::gxm_hle::texture_set_v_addr,
        "sceGxmTextureSetLodBias" => crate::gxm_hle::texture_set_lod_bias,
        "sceGxmDisplayQueueAddEntry" => crate::gxm_hle::display_queue_add_entry,
        "sceGxmDisplayQueueFinish" => crate::setup::display_finish,
        "sceGxmFinish" | "sceGxmPadHeartbeat" => crate::setup::accepted,
        "sceGxmTransferCopy" => crate::transfer::copy,
        "sceGxmTransferFinish" => crate::transfer::finish,

        // ── AudioOut & NGS ───────────────────────────────────────────────────────────────────────
        "sceAudioOutOpenPort" => divax_sound::ngs::audio_out_open_port,
        "sceAudioOutReleasePort" => divax_sound::ngs::audio_out_release_port,
        "sceAudioOutSetVolume" => divax_sound::ngs::audio_out_set_volume,
        "sceAudioOutOutput" => divax_sound::ngs::audio_out_output,
        "sceNgsSystemGetRequiredMemorySize" => divax_sound::ngs::system_get_required_mem,
        "sceNgsRackGetRequiredMemorySize" => divax_sound::ngs::rack_get_required_mem,
        "sceNgsSystemInit" => divax_sound::ngs::system_init,
        "sceNgsSystemRelease" => divax_sound::ngs::system_release,
        "sceNgsSystemUpdate" => divax_sound::ngs::system_update,
        "sceNgsRackInit" => divax_sound::ngs::rack_init,
        "sceNgsRackRelease" => divax_sound::ngs::rack_release,
        "sceNgsRackGetVoiceHandle" => divax_sound::ngs::rack_get_voice_handle,
        "sceNgsVoiceDefGetTemplate1" => divax_sound::ngs::voice_def_template1,
        "sceNgsVoiceDefGetMasterBuss" => divax_sound::ngs::voice_def_master_buss,
        "sceNgsVoiceInit" => divax_sound::ngs::voice_init,
        "sceNgsVoicePlay" => divax_sound::ngs::voice_play,
        "sceNgsVoiceKill" => divax_sound::ngs::voice_kill,
        "sceNgsVoicePause" => divax_sound::ngs::voice_pause,
        "sceNgsVoiceResume" => divax_sound::ngs::voice_resume,
        "sceNgsVoiceSetModuleCallback" => divax_sound::ngs::voice_set_module_callback,
        "sceNgsVoiceSetFinishedCallback" => divax_sound::ngs::voice_set_finished_callback,
        "sceNgsVoiceLockParams" => divax_sound::ngs::voice_lock_params,
        "sceNgsVoiceUnlockParams" => divax_sound::ngs::voice_unlock_params,
        "sceNgsVoiceGetStateData" => divax_sound::ngs::voice_get_state_data,
        "sceNgsVoiceGetInfo" => divax_sound::ngs::voice_get_info,
        "sceNgsPatchCreateRouting" => divax_sound::ngs::patch_create_routing,
        "sceNgsPatchRemoveRouting" => divax_sound::ngs::patch_remove_routing,
        "sceNgsPatchGetInfo" => divax_sound::ngs::patch_get_info,
        "sceNgsVoicePatchSetVolumesMatrix" | "sceNgsPatchSetVolumeMatrix" => {
            divax_sound::ngs::patch_set_volume_matrix
        }
        s if s.starts_with("sceNgs") => crate::system::zero,

        // ── Sysmodule, AppMgr, Trophies, NP, Net, HTTP, SSL, Camera, Motion, Smart ───────────────
        "sceSysmoduleLoadModule" | "sceSysmoduleUnloadModule" | "sceSysmoduleIsLoaded" => {
            crate::kernel::sysmodule
        }
        "sceNpTrophyCreateContext" | "sceNpTrophyCreateHandle" => crate::system::trophy_create,
        "sceNpTrophyUnlockTrophy" => crate::system::trophy_unlock,
        "sceNpTrophyGetTrophyUnlockState" => crate::system::trophy_unlock_state,
        "sceNpTrophyGetGameInfo" => crate::system::trophy_get_game_info,
        "sceNpTrophySetupDialogInit" => crate::system::trophy_dialog_init,
        "sceNpTrophySetupDialogGetStatus" => crate::system::trophy_dialog_status,
        "sceNpTrophySetupDialogGetResult" => crate::system::trophy_dialog_result,
        "sceNpTrophySetupDialogTerm" => crate::system::trophy_dialog_term,
        "sceNpManagerGetAccountRegion" | "sceNpGetNpId" | "sceNpManagerGetNpId" => {
            crate::system::np_id
        }
        "sceNpManagerGetChatRestrictionFlag" | "sceNpManagerGetContentRatingFlag" => {
            crate::system::np_no_restriction
        }
        "sceNpGetServiceState" => crate::system::np_service_state,
        "sceNetCtlInetGetState" => crate::syslib::net_ctl_inet_state,
        "sceNetCheckDialogInit" => crate::syslib::net_check_init,
        "sceNetCheckDialogGetStatus" => crate::syslib::net_check_status,
        "sceNetCheckDialogGetResult" => crate::syslib::net_check_result,
        "sceNetCheckDialogTerm" => crate::syslib::net_check_term,
        "sceNpTusInit"
        | "sceNpTusTerm"
        | "sceNpTusCreateTitleCtx"
        | "sceNpTusDestroyTitleCtx"
        | "sceNpTusCreateTransactionCtx"
        | "sceNpTusDestroyTransactionCtx"
        | "sceNpTusAbortTransaction"
        | "sceNpTusGetData"
        | "sceNpTusGetDataAsync"
        | "sceNpTusSetData"
        | "sceNpTusSetDataAsync"
        | "sceNpTusGetMultiSlotDataStatus"
        | "sceNpTusGetMultiSlotDataStatusAsync"
        | "sceNpTusDeleteMultiSlotData"
        | "sceNpTusPollAsync"
        | "sceNpTusWaitAsync"
        | "sceNpTusGetMultiSlotVariable"
        | "sceNpTusSetMultiSlotVariable"
        | "sceNpTusTryAndSetVariable"
        | "sceNpTusAddAndGetVariable" => crate::syslib::tus_cross_save,
        "_sceAppMgrGetAppState" => app_mgr_get_app_state,
        s if s.starts_with("sceAppMgr")
            || s.starts_with("_sceAppMgr")
            || s.starts_with("sceNp")
            || s.starts_with("sceNet")
            || s.starts_with("sceHttp")
            || s.starts_with("sceSsl")
            || s.starts_with("sceCamera")
            || s.starts_with("sceMotion")
            || s.starts_with("sceSmart")
            || s.starts_with("sceShutter")
            || s.starts_with("scePower")
            || s.starts_with("sceScreenShot") =>
        {
            crate::system::zero
        }

        _ => return None,
    })
}
