//! SceSaveDataDialog: the system's save/load dialog, which the game leads step by step — it opens
//! a dialog, waits until the person has answered (the *sub status* becomes finished), saves or
//! loads, continues with the next message, and finishes. Behaviour follows Vita3K's
//! `modules/SceCommonDialog`.
//!
//! A front end that can show the dialog ([`attend`]) asks for what is open ([`prompt`]) and
//! answers it ([`answer`]). Without one, questions are answered yes, a save goes to the slot the
//! game points at or else the first empty one, and a load takes the newest.

use crate::apputil;
use crate::devices::{DIALOG, SAVE};
use crate::hle::{cstr, read_u32, write, write_u32};
use divax_rt::{Cpu, GuestMemory};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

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
        d.slots.iter().map(|id| apputil::slot_title(*id)).collect()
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
                    .filter(|i| apputil::slot_exists(self.slots[*i]))
                    .max_by_key(|i| apputil::slot_time(self.slots[*i]))
            };
            let empty = || (0..self.slots.len()).find(|i| !apputil::slot_exists(self.slots[*i]));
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
    fn show(&mut self, cpu: &mut Cpu, mem: &GuestMemory, p: u32, opening: bool) {
        self.mode = read_u32(cpu, mem, p + 80);
        let kind = read_u32(cpu, mem, p + 84);
        if kind != 0 || opening {
            self.kind = kind;
        }
        self.userdata = read_u32(cpu, mem, p + 120);
        self.button = BUTTON_INVALID;
        self.buttons.clear();
        self.message.clear();
        self.percent = 0;
        self.asked += 1;
        self.sub = Status::Running;
        self.status = Status::Running;
        let param = |cpu: &mut Cpu, offset: u32| read_u32(cpu, mem, p + offset);
        let target = match self.mode {
            MODE_FIXED => {
                let fixed = param(cpu, 88);
                self.sub = Status::Finished;
                (fixed != 0).then_some(fixed)
            }
            MODE_LIST => {
                self.list(cpu, mem, p);
                None
            }
            MODE_USER_MSG => {
                let user = param(cpu, 96);
                let text = read_u32(cpu, mem, user + 4);
                self.message = String::from_utf8_lossy(&cstr(cpu, mem, text, 512)).into_owned();
                self.buttons = match read_u32(cpu, mem, user) {
                    0 => vec![BUTTON_YES],
                    1 => vec![BUTTON_YES, BUTTON_NO],
                    _ => Vec::new(),
                };
                Some(user + 8)
            }
            MODE_SYSTEM_MSG => {
                let system = param(cpu, 100);
                let kind = read_u32(cpu, mem, system);
                self.system_message(kind);
                Some(system + 8)
            }
            MODE_ERROR_CODE => {
                let error = param(cpu, 104);
                let code = read_u32(cpu, mem, error);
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
                let bar = param(cpu, 108);
                let text = read_u32(cpu, mem, bar + 60);
                if text != 0 {
                    self.message = String::from_utf8_lossy(&cstr(cpu, mem, text, 512)).into_owned();
                } else {
                    let kind = read_u32(cpu, mem, bar + 4);
                    self.system_message(kind);
                    self.buttons.clear();
                }
                Some(bar + 64)
            }
            _ => None,
        };
        if let Some(slot) = target {
            let id = read_u32(cpu, mem, slot);
            if self.slots.is_empty() || opening {
                self.slots = vec![id];
                self.selected = 0;
            } else if let Some(s) = self.slots.get_mut(self.selected) {
                *s = id;
            }
        }
        self.settle();
    }

    fn list(&mut self, cpu: &mut Cpu, mem: &GuestMemory, p: u32) {
        let list = read_u32(cpu, mem, p + 92);
        let slots = read_u32(cpu, mem, list);
        let count = read_u32(cpu, mem, list + 4).min(SLOTS_MAX);
        let focus = read_u32(cpu, mem, list + 8);
        let focus_id = read_u32(cpu, mem, list + 12);
        let title = read_u32(cpu, mem, list + 16);
        self.slots = (0..count)
            .map(|i| read_u32(cpu, mem, slots + i * 16))
            .filter(|id| *id < SLOTS_MAX)
            .collect();
        self.message = match (title, self.kind) {
            (0, TYPE_SAVE) => "Save".into(),
            (0, TYPE_LOAD) => "Load".into(),
            (0, _) => "Delete".into(),
            _ => String::from_utf8_lossy(&cstr(cpu, mem, title, 256)).into_owned(),
        };
        let exists = |i: &usize| apputil::slot_exists(self.slots[*i]);
        let time = |i: &usize| apputil::slot_time(self.slots[*i]);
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
fn with(cpu: &mut Cpu, missing: u32, f: impl FnOnce(&mut Cpu, &mut Dialog) -> u32) {
    let mut state = state();
    cpu.r[0] = match state.as_mut() {
        Some(d) => f(cpu, d),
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
        .compare_exchange(0, SAVE, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        cpu.r[0] = ERROR_BUSY;
        return;
    }
    let mut d = Dialog::default();
    d.show(cpu, mem, p, true);
    *state() = Some(d);
    cpu.r[0] = 0;
}

pub fn continue_(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let p = cpu.r[0];
    if p == 0 {
        cpu.r[0] = ERROR_NULL;
        return;
    }
    with(cpu, ERROR_NOT_RUNNING, |cpu, d| {
        if d.status != Status::Running {
            ERROR_NOT_RUNNING
        } else if d.sub != Status::Finished {
            ERROR_NOT_FINISHED
        } else {
            d.show(cpu, mem, p, false);
            0
        }
    });
}

pub fn finish(cpu: &mut Cpu, _: &mut GuestMemory) {
    if cpu.r[0] == 0 {
        cpu.r[0] = ERROR_NULL;
        return;
    }
    with(cpu, ERROR_NOT_RUNNING, |_, d| {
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
    with(cpu, 0, |_, d| d.status.code());
}

pub fn sub_status(cpu: &mut Cpu, _: &mut GuestMemory) {
    with(cpu, 0, |_, d| match d.status {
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
    with(cpu, ERROR_NOT_FINISHED, |cpu, d| {
        if d.status != Status::Finished && d.sub != Status::Finished {
            return ERROR_NOT_FINISHED;
        }
        write_u32(cpu, mem, out, d.mode);
        write_u32(cpu, mem, out + 4, d.result);
        write_u32(cpu, mem, out + 8, d.button);
        if let Some(&slot) = d.slots.get(d.selected) {
            write_u32(cpu, mem, out + 12, slot);
            let info = read_u32(cpu, mem, out + 16);
            if info != 0 {
                let param = apputil::slot_param(slot);
                write_u32(cpu, mem, info, u32::from(param.is_some()));
                let into = read_u32(cpu, mem, info + 4);
                if let (Some(param), true) = (param, into != 0) {
                    write(cpu, mem, into, &param);
                }
            }
        }
        write_u32(cpu, mem, out + 20, d.userdata);
        0
    });
}

/// `sceSaveDataDialogSubClose()`: the game closes the message it shows.
pub fn sub_close(cpu: &mut Cpu, _: &mut GuestMemory) {
    with(cpu, ERROR_NOT_RUNNING, |_, d| {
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
    with(cpu, ERROR_NOT_RUNNING, |_, d| {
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
