//! Save data: the system's save/load dialog (SceSaveDataDialog) and SceAppUtil's save-data
//! calls, with the slot and file storage on the platform (`kernel::Platform::savedata`).
//!
//! The game leads the dialog step by step: it opens a dialog, waits until the person has
//! answered (the *sub status* becomes finished), saves or loads, continues with the next
//! message, and finishes. Behaviour follows Vita3K's `modules/SceCommonDialog` and
//! `modules/SceAppUtil`.
//!
//! A front end that can show the dialog ([`attend`]) asks for what is open ([`prompt`]) and
//! answers it ([`answer`]). Without one, questions are answered yes, a save goes to the slot the
//! game points at or else the first empty one, and a load takes the newest.
//!
//! The engine's links to both libraries are bound here ([`ENGINE`]); the boot layer's import
//! table points at the same functions.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

use crate::guest::{r32, stack_arg, w32};
use crate::kernel::platform;

/// The common dialog open: none (0), or an id per dialog kind ([`DIALOG_SAVE`] and the boot
/// layer's others). One dialog at a time, across kinds.
pub static DIALOG: AtomicU32 = AtomicU32::new(0);
pub const DIALOG_SAVE: u32 = 2;

/// Host storage for save data, paths relative to `savedata0:`.
pub struct Storage {
    /// A slot's 844-byte `SceAppUtilSaveDataSlotParam`, if the slot is in use.
    pub read_slot: fn(id: u32) -> Option<Vec<u8>>,
    pub write_slot: fn(id: u32, param: &[u8]) -> bool,
    pub remove_slot: fn(id: u32),
    /// Write `data` at `offset`; `truncate` cuts the file after it.
    pub write_file: fn(path: &str, offset: u64, data: &[u8], truncate: bool) -> bool,
    pub make_dir: fn(path: &str) -> bool,
    /// A file or a directory with all it holds.
    pub remove: fn(path: &str),
}

fn storage() -> &'static Storage {
    platform().savedata
}

fn cstr(mem: &GuestMemory, ptr: u32, max: u32) -> Vec<u8> {
    (0..max)
        .map_while(|i| mem.read_u8(ptr.wrapping_add(i)).filter(|&b| b != 0))
        .collect()
}

fn string(mem: &GuestMemory, ptr: u32, max: u32) -> String {
    String::from_utf8_lossy(&cstr(mem, ptr, max)).into_owned()
}

const ERROR_NULL: u32 = 0x8002_0402;
const ERROR_NOT_RUNNING: u32 = 0x8002_0404;
const ERROR_NOT_SUPPORTED: u32 = 0x8002_0405;
const ERROR_NOT_FINISHED: u32 = 0x8002_0410;
const ERROR_NOT_IN_USE: u32 = 0x8002_0411;
const ERROR_BUSY: u32 = 0x8002_0401;

const MODE_FIXED: u32 = 1;
const MODE_LIST: u32 = 2;
const MODE_USER_MSG: u32 = 3;
const MODE_SYSTEM_MSG: u32 = 4;
const MODE_ERROR_CODE: u32 = 5;
const MODE_PROGRESS_BAR: u32 = 6;

const TYPE_SAVE: u32 = 1;
const TYPE_LOAD: u32 = 2;

const BUTTON_INVALID: u32 = 0;
/// OK, and YES.
const BUTTON_YES: u32 = 1;
const BUTTON_NO: u32 = 2;

const RESULT_CANCELED: u32 = 1;
const SLOTS_MAX: u32 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Status {
    #[default]
    None,
    Running,
    Finished,
}

impl Status {
    fn code(self) -> u32 {
        match self {
            Status::None => 0,
            Status::Running => 1,
            Status::Finished => 2,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Dialog {
    status: Status,
    sub: Status,
    mode: u32,
    kind: u32,
    userdata: u32,
    result: u32,
    button: u32,
    /// Slots shown, which of them the dialog is about, and which the game's list focuses.
    slots: Vec<u32>,
    selected: usize,
    message: String,
    /// Button ids of the question, yes first; none while only a message is shown.
    buttons: Vec<u32>,
    percent: u32,
    /// Counts the questions asked, so an answer cannot land on the next one.
    asked: u64,
}

static STATE: Mutex<Option<Dialog>> = Mutex::new(None);
static ATTENDED: AtomicBool = AtomicBool::new(false);

fn state() -> MutexGuard<'static, Option<Dialog>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A front end shows the dialogs and answers them.
pub fn attend() {
    ATTENDED.store(true, Ordering::Release);
}

/// What an open dialog shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// Pass to [`answer`].
    pub id: u64,
    pub message: String,
    /// The choices; for a list, its slots. Empty while the game is working.
    pub choices: Vec<String>,
    /// The choice to start on.
    pub focus: usize,
    /// A list, which can be left without choosing.
    pub list: bool,
}

/// The dialog on screen, if any.
pub fn prompt() -> Option<Prompt> {
    let state = state();
    let d = state.as_ref()?;
    if d.status != Status::Running || d.mode == MODE_FIXED && d.sub == Status::Finished {
        return None;
    }
    let waiting = d.sub == Status::Running;
    let list = d.mode == MODE_LIST;
    let choices = if !waiting {
        Vec::new()
    } else if list {
        d.slots.iter().map(|id| slot_title(*id)).collect()
    } else {
        d.buttons
            .iter()
            .map(|b| {
                match (*b, d.buttons.len()) {
                    (BUTTON_NO, _) => "No",
                    (_, 1) => "OK",
                    _ => "Yes",
                }
                .to_string()
            })
            .collect()
    };
    (!d.message.is_empty() || !choices.is_empty()).then(|| Prompt {
        id: d.asked,
        message: d.message.clone(),
        choices,
        focus: if list { d.selected } else { 0 },
        list,
    })
}

/// Answer prompt `id` with a choice, or leave a list without one.
pub fn answer(id: u64, choice: Option<usize>) {
    if let Some(d) = state().as_mut()
        && d.asked == id
        && d.sub == Status::Running
    {
        d.answer(choice);
    }
}

impl Dialog {
    fn answer(&mut self, choice: Option<usize>) {
        if self.mode == MODE_LIST {
            match choice {
                Some(i) if i < self.slots.len() => {
                    self.selected = i;
                    self.result = 0;
                }
                _ => self.result = RESULT_CANCELED,
            }
        } else {
            let Some(button) = choice.and_then(|i| self.buttons.get(i)) else {
                return;
            };
            self.button = *button;
            self.result = 0;
        }
        self.sub = Status::Finished;
    }

    /// Answer without anyone to ask.
    fn settle(&mut self) {
        if self.sub != Status::Running || ATTENDED.load(Ordering::Acquire) {
            return;
        }
        if self.mode == MODE_LIST {
            let newest = || {
                (0..self.slots.len())
                    .filter(|i| slot_exists(self.slots[*i]))
                    .max_by_key(|i| slot_time(self.slots[*i]))
            };
            let empty = || (0..self.slots.len()).find(|i| !slot_exists(self.slots[*i]));
            let choice = match self.kind {
                TYPE_SAVE => empty().or(Some(self.selected)),
                _ => newest(),
            };
            self.answer(choice);
        } else if !self.buttons.is_empty() {
            self.answer(Some(0));
        }
    }

    /// Show what the parameters `p` describe.
    fn show(&mut self, mem: &GuestMemory, p: u32, opening: bool) {
        self.mode = r32(mem, p + 80);
        let kind = r32(mem, p + 84);
        if kind != 0 || opening {
            self.kind = kind;
        }
        self.userdata = r32(mem, p + 120);
        self.button = BUTTON_INVALID;
        self.buttons.clear();
        self.message.clear();
        self.percent = 0;
        self.asked += 1;
        self.sub = Status::Running;
        self.status = Status::Running;
        let param = |offset: u32| r32(mem, p + offset);
        let target = match self.mode {
            MODE_FIXED => {
                let fixed = param(88);
                self.sub = Status::Finished;
                (fixed != 0).then_some(fixed)
            }
            MODE_LIST => {
                self.list(mem, p);
                None
            }
            MODE_USER_MSG => {
                let user = param(96);
                let text = r32(mem, user + 4);
                self.message = string(mem, text, 512);
                self.buttons = match r32(mem, user) {
                    0 => vec![BUTTON_YES],
                    1 => vec![BUTTON_YES, BUTTON_NO],
                    _ => Vec::new(),
                };
                Some(user + 8)
            }
            MODE_SYSTEM_MSG => {
                let system = param(100);
                let kind = r32(mem, system);
                self.system_message(kind);
                Some(system + 8)
            }
            MODE_ERROR_CODE => {
                let error = param(104);
                let code = r32(mem, error);
                self.message = match self.kind {
                    TYPE_SAVE => format!("Could not save the file.\n(0x{code:08X})"),
                    TYPE_LOAD => format!("Could not load the file.\n(0x{code:08X})"),
                    _ => format!("An error has occurred.\n(0x{code:08X})"),
                };
                self.buttons = vec![BUTTON_YES];
                Some(error + 4)
            }
            MODE_PROGRESS_BAR => {
                // barType, sysMsgParam (type, value, slot, reserved: 56 bytes), msg, slot.
                let bar = param(108);
                let text = r32(mem, bar + 60);
                if text != 0 {
                    self.message = string(mem, text, 512);
                } else {
                    let kind = r32(mem, bar + 4);
                    self.system_message(kind);
                    self.buttons.clear();
                }
                Some(bar + 64)
            }
            _ => None,
        };
        if let Some(slot) = target {
            let id = r32(mem, slot);
            if self.slots.is_empty() || opening {
                self.slots = vec![id];
                self.selected = 0;
            } else if let Some(s) = self.slots.get_mut(self.selected) {
                *s = id;
            }
        }
        self.settle();
    }

    fn list(&mut self, mem: &GuestMemory, p: u32) {
        let list = r32(mem, p + 92);
        let slots = r32(mem, list);
        let count = r32(mem, list + 4).min(SLOTS_MAX);
        let focus = r32(mem, list + 8);
        let focus_id = r32(mem, list + 12);
        let title = r32(mem, list + 16);
        self.slots = (0..count)
            .map(|i| r32(mem, slots + i * 16))
            .filter(|id| *id < SLOTS_MAX)
            .collect();
        self.message = match (title, self.kind) {
            (0, TYPE_SAVE) => "Save".into(),
            (0, TYPE_LOAD) => "Load".into(),
            (0, _) => "Delete".into(),
            _ => string(mem, title, 256),
        };
        let exists = |i: &usize| slot_exists(self.slots[*i]);
        let time = |i: &usize| slot_time(self.slots[*i]);
        let last = self.slots.len().saturating_sub(1);
        let mut all = 0..self.slots.len();
        self.selected = match focus {
            1 => Some(last),
            2 => all.find(|i| !exists(i)),
            3 => all.rfind(|i| !exists(i)),
            4 => all.find(exists),
            5 => all.rfind(exists),
            6 => all.filter(exists).max_by_key(time),
            7 => all.filter(exists).min_by_key(time),
            8 => self.slots.iter().position(|id| *id == focus_id),
            _ => None,
        }
        .unwrap_or(0);
    }

    fn system_message(&mut self, message: u32) {
        let by_kind = |save: &str, load: &str, delete: &str| match self.kind {
            TYPE_SAVE => save.to_string(),
            TYPE_LOAD => load.to_string(),
            _ => delete.to_string(),
        };
        let (text, buttons) = match message {
            1 => ("There is no saved data.".into(), 1),
            2 => (
                by_kind(
                    "Do you want to save the data?",
                    "Do you want to load this saved data?",
                    "Do you want to delete this saved data?",
                ),
                2,
            ),
            3 => ("Do you want to overwrite this saved data?".into(), 2),
            4 => ("There is not enough free space.".into(), 0),
            5 => (
                by_kind(
                    "Saving...\nDo not power off the system or close the application.",
                    "Loading...",
                    "Please wait...",
                ),
                0,
            ),
            6 => (
                by_kind(
                    "Saving complete.",
                    "Loading complete.",
                    "Deletion complete.",
                ),
                1,
            ),
            7 => (
                by_kind(
                    "Do you want to cancel saving?",
                    "Do you want to cancel loading?",
                    "Do you want to cancel deleting?",
                ),
                2,
            ),
            8 => ("The file is corrupt.".into(), 1),
            9 => ("Could not save. There is not enough free space.".into(), 1),
            12 => ("There is no saved data to import.".into(), 1),
            _ => (String::new(), 1),
        };
        self.message = text;
        self.buttons = [BUTTON_YES, BUTTON_NO][..buttons].to_vec();
    }
}

/// Run `f` on the open dialog; what it returns is the call's result.
fn with(cpu: &mut Cpu, missing: u32, f: impl FnOnce(&mut Dialog) -> u32) {
    let mut state = state();
    cpu.r[0] = match state.as_mut() {
        Some(d) => f(d),
        None => missing,
    };
}

pub fn init(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    if p == 0 {
        cpu.r[0] = ERROR_NULL;
        return;
    }
    if DIALOG
        .compare_exchange(0, DIALOG_SAVE, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        cpu.r[0] = ERROR_BUSY;
        return;
    }
    let mut d = Dialog::default();
    d.show(mem, p, true);
    *state() = Some(d);
    cpu.r[0] = 0;
}

pub fn continue_(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    if p == 0 {
        cpu.r[0] = ERROR_NULL;
        return;
    }
    with(cpu, ERROR_NOT_RUNNING, |d| {
        if d.status != Status::Running {
            ERROR_NOT_RUNNING
        } else if d.sub != Status::Finished {
            ERROR_NOT_FINISHED
        } else {
            d.show(mem, p, false);
            0
        }
    });
}

pub fn finish(cpu: &mut Cpu, _: &mut GuestMemory) {
    if cpu.r[0] == 0 {
        cpu.r[0] = ERROR_NULL;
        return;
    }
    with(cpu, ERROR_NOT_RUNNING, |d| {
        if d.status != Status::Running {
            ERROR_NOT_RUNNING
        } else if d.sub != Status::Finished {
            ERROR_NOT_FINISHED
        } else {
            d.sub = Status::Running;
            d.status = Status::Finished;
            0
        }
    });
}

pub fn status(cpu: &mut Cpu, _: &mut GuestMemory) {
    with(cpu, 0, |d| d.status.code());
}

pub fn sub_status(cpu: &mut Cpu, _: &mut GuestMemory) {
    with(cpu, 0, |d| match d.status {
        Status::Running => d.sub.code(),
        _ => 0,
    });
}

/// `int sceSaveDataDialogGetResult(SceSaveDataDialogResult *result)`: mode, result, buttonId,
/// slotId, slotInfo (isExist, slotParam), userdata.
pub fn result(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    if out == 0 {
        cpu.r[0] = ERROR_NULL;
        return;
    }
    with(cpu, ERROR_NOT_FINISHED, |d| {
        if d.status != Status::Finished && d.sub != Status::Finished {
            return ERROR_NOT_FINISHED;
        }
        w32(mem, out, d.mode);
        w32(mem, out + 4, d.result);
        w32(mem, out + 8, d.button);
        if let Some(&slot) = d.slots.get(d.selected) {
            w32(mem, out + 12, slot);
            let info = r32(mem, out + 16);
            if info != 0 {
                let param = slot_param(slot);
                w32(mem, info, u32::from(param.is_some()));
                let into = r32(mem, info + 4);
                if let (Some(param), true) = (param, into != 0) {
                    let _ = mem.write_bytes(into, &param);
                }
            }
        }
        w32(mem, out + 20, d.userdata);
        0
    });
}

/// `sceSaveDataDialogSubClose()`: the game closes the message it shows.
pub fn sub_close(cpu: &mut Cpu, _: &mut GuestMemory) {
    with(cpu, ERROR_NOT_RUNNING, |d| {
        if d.sub != Status::Running {
            return ERROR_NOT_RUNNING;
        }
        d.sub = Status::Finished;
        d.result = 0;
        d.button = BUTTON_INVALID;
        0
    });
}

pub fn progress_inc(cpu: &mut Cpu, _: &mut GuestMemory) {
    let delta = cpu.r[1];
    progress(cpu, |now| now.saturating_add(delta));
}

pub fn progress_set(cpu: &mut Cpu, _: &mut GuestMemory) {
    let value = cpu.r[1];
    progress(cpu, |_| value);
}

fn progress(cpu: &mut Cpu, f: impl FnOnce(u32) -> u32) {
    with(cpu, ERROR_NOT_RUNNING, |d| {
        if d.mode != MODE_PROGRESS_BAR {
            return ERROR_NOT_SUPPORTED;
        }
        d.percent = f(d.percent).min(100);
        0
    });
}

pub fn term(cpu: &mut Cpu, _: &mut GuestMemory) {
    let mut state = state();
    cpu.r[0] = match state.as_ref() {
        None => ERROR_NOT_IN_USE,
        Some(d) if d.status != Status::Finished => ERROR_NOT_FINISHED,
        Some(_) => {
            *state = None;
            DIALOG.store(0, Ordering::Release);
            0
        }
    };
}

// ---- SceAppUtil ------------------------------------------------------------------------------

const APPUTIL_ERROR_PARAMETER: u32 = 0x8010_0600;
const APPUTIL_ERROR_NOT_MOUNTED: u32 = 0x8010_0604;
const APPUTIL_ERROR_SAVEDATA_SLOT_NOT_FOUND: u32 = 0x8010_0641;
const APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS: u32 = 0x8010_0648;
const ERRNO_ENOENT: u32 = 0x8001_0002;
const SLOT_MAX: u32 = 0x100;
/// `sizeof(SceAppUtilSaveDataSlotParam)`; `modifiedTime` is at 780.
const SLOT_PARAM_SIZE: u32 = 844;
const SLOT_MODIFIED_TIME: usize = 780;

/// A slot's parameters, if it is in use.
pub fn slot_param(id: u32) -> Option<Vec<u8>> {
    (storage().read_slot)(id).filter(|p| p.len() == SLOT_PARAM_SIZE as usize)
}

pub fn slot_exists(id: u32) -> bool {
    slot_param(id).is_some()
}

/// When a slot was last saved, in an order that compares: year, month, day, hour, minute,
/// second, microsecond.
pub fn slot_time(id: u32) -> [u32; 7] {
    let Some(param) = slot_param(id) else {
        return [0; 7];
    };
    let half = |i: usize| {
        let at = SLOT_MODIFIED_TIME + i * 2;
        u32::from(u16::from_le_bytes([param[at], param[at + 1]]))
    };
    let micros = half(6) | (half(7) << 16);
    [half(0), half(1), half(2), half(3), half(4), half(5), micros]
}

/// How a slot is called in a list: its title and when it was saved.
pub fn slot_title(id: u32) -> String {
    let Some(param) = slot_param(id) else {
        return format!("{id}: New saved data");
    };
    let field = |from: usize, len: usize| {
        let bytes: Vec<u8> = param[from..from + len]
            .iter()
            .copied()
            .take_while(|b| *b != 0)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let [year, month, day, hour, minute, ..] = slot_time(id);
    format!(
        "{id}: {} {}  {year:04}-{month:02}-{day:02} {hour:02}:{minute:02}",
        field(4, 64),
        field(68, 128)
    )
}

/// Calls with nothing to do: shutdown, mounting `savedata0:` (mounted at boot), music and photo
/// libraries (none).
pub fn accept(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = 0;
}

/// `sceAppUtilInit(SceAppUtilInitParam *init, SceAppUtilBootParam *boot)`: the boot parameters
/// (attribute, app version, reserved) say a normal launch: all zero.
pub fn app_init(c: &mut Cpu, m: &mut GuestMemory) {
    if c.r[1] != 0 {
        let _ = m.write_bytes(c.r[1], &[0u8; 40]);
    }
    c.r[0] = 0;
}

/// `int sceAppUtilSaveDataSlotGetParam(unsigned slotId, SceAppUtilSaveDataSlotParam *param,
/// SceAppUtilMountPoint *mountPoint)`.
pub fn slot_get_param(c: &mut Cpu, m: &mut GuestMemory) {
    let (id, out) = (c.r[0], c.r[1]);
    c.r[0] = match slot_param(id) {
        Some(mut param) if out != 0 => {
            param[..4].copy_from_slice(&0u32.to_le_bytes());
            let _ = m.write_bytes(out, &param);
            0
        }
        Some(_) => APPUTIL_ERROR_PARAMETER,
        None => APPUTIL_ERROR_SAVEDATA_SLOT_NOT_FOUND,
    };
}

/// `int sceAppUtilSaveDataSlotSetParam(unsigned slotId, SceAppUtilSaveDataSlotParam *param, ...)`:
/// only for a slot that exists.
pub fn slot_set_param(c: &mut Cpu, m: &mut GuestMemory) {
    let (id, param) = (c.r[0], c.r[1]);
    c.r[0] = if !slot_exists(id) {
        APPUTIL_ERROR_SAVEDATA_SLOT_NOT_FOUND
    } else {
        let bytes = m.read_bytes(param, SLOT_PARAM_SIZE).unwrap_or_default();
        if bytes.len() == SLOT_PARAM_SIZE as usize && (storage().write_slot)(id, &bytes) {
            0
        } else {
            APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS
        }
    };
}

/// `int sceAppUtilSaveDataDataSave(SceAppUtilSaveDataFileSlot *slot,
/// SceAppUtilSaveDataDataSaveItem *files, unsigned count, SceAppUtilMountPoint *mountPoint,
/// SceSize *requiredSizeKiB)`. An item (64 bytes) is dataPath, buf, bufSize, pad, offset:i64,
/// mode (0 file, 1 file then truncate after it, 2 directory). The slot's parameters get the
/// modification time.
pub fn data_save(c: &mut Cpu, m: &mut GuestMemory) {
    let (slot, files, count) = (c.r[0], c.r[1], c.r[2]);
    let required = stack_arg(c, m, 0);
    c.r[0] = save(m, slot, files, count, required);
}

pub fn save(m: &mut GuestMemory, slot: u32, files: u32, count: u32, required: u32) -> u32 {
    let slot_id = (slot != 0).then(|| r32(m, slot));
    if slot_id.is_some_and(|id| id >= SLOT_MAX) {
        return APPUTIL_ERROR_PARAMETER;
    }
    if required != 0 {
        w32(m, required, 0);
    }
    let st = storage();
    for i in 0..count {
        let item = files + i * 64;
        let path = string(m, r32(m, item), 1024);
        let (buf, size) = (r32(m, item + 4), r32(m, item + 8));
        let offset = u64::from(r32(m, item + 16)) | (u64::from(r32(m, item + 20)) << 32);
        let mode = r32(m, item + 24);
        if mode == 2 {
            if !(st.make_dir)(&path) {
                return APPUTIL_ERROR_PARAMETER;
            }
            continue;
        }
        let data = if buf != 0 {
            m.read_bytes(buf, size).unwrap_or_default()
        } else {
            Vec::new()
        };
        if !(st.write_file)(&path, offset, &data, mode == 1) {
            return APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS;
        }
    }
    if let Some(id) = slot_id {
        let param_ptr = r32(m, slot + 4);
        let mut param = if param_ptr != 0 {
            match m.read_bytes(param_ptr, SLOT_PARAM_SIZE) {
                Some(p) => p,
                None => return APPUTIL_ERROR_PARAMETER,
            }
        } else {
            match slot_param(id) {
                Some(p) => p,
                None => return 0,
            }
        };
        param[SLOT_MODIFIED_TIME..SLOT_MODIFIED_TIME + 16]
            .copy_from_slice(&crate::rtc::date_time(crate::rtc::current_tick()));
        if param_ptr != 0 {
            let _ = m.write_bytes(param_ptr, &param);
        }
        if !(st.write_slot)(id, &param) {
            return APPUTIL_ERROR_SAVEDATA_NO_SPACE_FS;
        }
    }
    0
}

/// `int sceAppUtilSaveDataDataRemove(SceAppUtilSaveDataFileSlot *slot,
/// SceAppUtilSaveDataRemoveItem *files, unsigned count, SceAppUtilMountPoint *mountPoint)`:
/// items (44 bytes) are dataPath, mode; mode 0 also deletes the slot.
pub fn data_remove(c: &mut Cpu, m: &mut GuestMemory) {
    let (slot, files, count) = (c.r[0], c.r[1], c.r[2]);
    let slot_id = (slot != 0).then(|| r32(m, slot));
    if slot_id.is_some_and(|id| id >= SLOT_MAX) {
        c.r[0] = APPUTIL_ERROR_PARAMETER;
        return;
    }
    let st = storage();
    let mut first_mode = 1;
    for i in 0..count {
        let item = files + i * 44;
        if i == 0 {
            first_mode = r32(m, item + 4);
        }
        (st.remove)(&string(m, r32(m, item), 1024));
    }
    if let (Some(id), 0) = (slot_id, first_mode) {
        (st.remove_slot)(id);
    }
    c.r[0] = 0;
}

/// `int sceAppUtilDrmOpen(const SceAppUtilDrmAddcontId *dirName, mountPoint)`: no additional
/// content is installed.
pub fn drm_open(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        APPUTIL_ERROR_PARAMETER
    } else {
        ERRNO_ENOENT
    };
}

pub fn drm_close(c: &mut Cpu, _: &mut GuestMemory) {
    c.r[0] = if c.r[0] == 0 {
        APPUTIL_ERROR_PARAMETER
    } else {
        APPUTIL_ERROR_NOT_MOUNTED
    };
}

/// The engine's links to SceSaveDataDialog and SceAppUtil.
pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8144_79f0, init),
    (0x8144_78f0, status),
    (0x8144_79d0, sub_status),
    (0x8144_79c0, result),
    (0x8144_7870, continue_),
    (0x8144_78c0, sub_close),
    (0x8144_78e0, finish),
    (0x8144_7890, term),
    (0x8144_7ae0, app_init),
    (0x8144_7ab0, accept),
    (0x8144_7af0, accept),
    (0x8144_7b00, accept),
    (0x8144_7ac0, accept),
    (0x8144_7aa0, accept),
    (0x8144_7b10, accept),
    (0x8144_7a80, accept),
    (0x8144_7a70, slot_get_param),
    (0x8144_7a90, slot_set_param),
    (0x8144_7a50, data_save),
    (0x8144_7ad0, data_remove),
    (0x8144_7a40, drm_open),
    (0x8144_7a60, drm_close),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// A question with yes and no, as the game's "save?" step asks it.
    fn question() -> Dialog {
        let mut d = Dialog {
            kind: TYPE_SAVE,
            mode: MODE_SYSTEM_MSG,
            status: Status::Running,
            sub: Status::Running,
            slots: vec![10],
            ..Dialog::default()
        };
        d.system_message(2);
        d
    }

    #[test]
    fn a_question_waits_and_is_answered_by_its_buttons() {
        let mut d = question();
        assert_eq!(d.buttons, [BUTTON_YES, BUTTON_NO]);
        d.answer(Some(5));
        assert_eq!(d.sub, Status::Running, "no such button");
        d.answer(Some(1));
        assert_eq!((d.sub, d.button), (Status::Finished, BUTTON_NO));
    }

    #[test]
    fn a_message_without_buttons_waits_for_the_game() {
        let mut d = question();
        d.system_message(5);
        d.settle();
        assert_eq!(d.sub, Status::Running);
    }

    #[test]
    fn leaving_a_list_cancels_and_choosing_selects() {
        let mut d = Dialog {
            mode: MODE_LIST,
            sub: Status::Running,
            slots: vec![10, 11, 12],
            ..Dialog::default()
        };
        d.answer(None);
        assert_eq!((d.result, d.sub), (RESULT_CANCELED, Status::Finished));
        d.sub = Status::Running;
        d.answer(Some(2));
        assert_eq!((d.result, d.selected), (0, 2));
    }
}
