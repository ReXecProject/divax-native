//! The real-time clock: ticks (microseconds since 0001-01-01) and `SceDateTime`s from the host's
//! clock, in UTC (the console's time zone is UTC here).
//!
//! The engine's and libfios2's links to the RTC functions are bound here (see [`ENGINE`]), and the
//! boot layer's import table points at the same functions.

use divax_rt::{Cpu, GuestMemory, exec::GuestFn};

/// Ticks from 0001-01-01 to 1970-01-01.
pub const UNIX_EPOCH_TICKS: u64 = 62_135_596_800_000_000;

/// Microseconds since 1970-01-01 now.
pub fn unix_micros() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// Days since 1970-01-01 → (year, month, day) (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// (year, month, day) → days since 1970-01-01.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A tick as a `SceDateTime`: year, month, day, hour, minute, second (u16), microsecond (u32).
pub fn date_time(tick: u64) -> [u8; 16] {
    let micros = tick as i128 - UNIX_EPOCH_TICKS as i128;
    let secs = micros.div_euclid(1_000_000) as i64;
    let sub = micros.rem_euclid(1_000_000) as u32;
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let rem = secs.rem_euclid(86_400);
    let mut out = [0u8; 16];
    for (i, v) in [year, month, day, rem / 3600, rem / 60 % 60, rem % 60]
        .into_iter()
        .enumerate()
    {
        out[2 * i..2 * i + 2].copy_from_slice(&(v as u16).to_le_bytes());
    }
    out[12..16].copy_from_slice(&sub.to_le_bytes());
    out
}

/// A `SceDateTime` as a tick.
pub fn tick(date: &[u8]) -> u64 {
    let h = |i: usize| i64::from(u16::from_le_bytes([date[i], date[i + 1]]));
    let micro = u32::from_le_bytes([date[12], date[13], date[14], date[15]]);
    let days = days_from_civil(h(0), h(2), h(4));
    let secs = days * 86_400 + h(6) * 3600 + h(8) * 60 + h(10);
    (i128::from(secs) * 1_000_000 + i128::from(micro) + UNIX_EPOCH_TICKS as i128) as u64
}

pub fn current_tick() -> u64 {
    UNIX_EPOCH_TICKS + unix_micros()
}

fn put_u64(_: &mut Cpu, mem: &mut GuestMemory, addr: u32, value: u64) {
    let _ = mem.write_bytes(addr, &value.to_le_bytes());
}

fn get_u64(_: &mut Cpu, mem: &GuestMemory, addr: u32) -> u64 {
    let b = read(mem, addr, 8);
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

fn read(mem: &GuestMemory, addr: u32, len: u32) -> Vec<u8> {
    mem.read_bytes(addr, len)
        .unwrap_or_else(|| vec![0; len as usize])
}

fn write(_: &mut Cpu, mem: &mut GuestMemory, addr: u32, bytes: &[u8]) {
    let _ = mem.write_bytes(addr, bytes);
}

const SCE_RTC_ERROR_INVALID_POINTER: u32 = 0x8025_1010;

/// `int sceRtcGetCurrentTick(SceRtcTick *tick)` (and the network tick).
pub fn get_current_tick(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let out = cpu.r[0];
    if out == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    put_u64(cpu, mem, out, current_tick());
    cpu.r[0] = 0;
}

/// `int sceRtcGetCurrentClock(SceDateTime *time, int timeZoneMinutes)`.
pub fn get_current_clock(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (out, zone) = (cpu.r[0], cpu.r[1] as i32);
    if out == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let t = current_tick().wrapping_add_signed(i64::from(zone) * 60_000_000);
    write(cpu, mem, out, &date_time(t));
    cpu.r[0] = 0;
}

/// `unsigned sceRtcGetTickResolution(void)`: ticks per second.
pub fn get_tick_resolution(cpu: &mut Cpu, _: &mut GuestMemory) {
    cpu.r[0] = 1_000_000;
}

/// `int sceRtcGetTick(const SceDateTime *time, SceRtcTick *tick)`.
pub fn get_tick(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (date, out) = (cpu.r[0], cpu.r[1]);
    if date == 0 || out == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let bytes = read(mem, date, 16);
    put_u64(cpu, mem, out, tick(&bytes));
    cpu.r[0] = 0;
}

/// `int sceRtcSetTick(SceDateTime *time, const SceRtcTick *tick)`.
pub fn set_tick(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (date, input) = (cpu.r[0], cpu.r[1]);
    if date == 0 || input == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let t = get_u64(cpu, mem, input);
    write(cpu, mem, date, &date_time(t));
    cpu.r[0] = 0;
}

/// `int sceRtcSetTime64_t(SceDateTime *time, SceUInt64 seconds)`: seconds since 1970 in r2:r3.
pub fn set_time64(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let date = cpu.r[0];
    let secs = u64::from(cpu.r[2]) | (u64::from(cpu.r[3]) << 32);
    if date == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    write(
        cpu,
        mem,
        date,
        &date_time(UNIX_EPOCH_TICKS.wrapping_add(secs.wrapping_mul(1_000_000))),
    );
    cpu.r[0] = 0;
}

/// `int sceRtcGetTime64_t(const SceDateTime *time, SceUInt64 *seconds)`.
pub fn get_time64(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (date, out) = (cpu.r[0], cpu.r[1]);
    if date == 0 || out == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let bytes = read(mem, date, 16);
    let secs = tick(&bytes).wrapping_sub(UNIX_EPOCH_TICKS) / 1_000_000;
    put_u64(cpu, mem, out, secs);
    cpu.r[0] = 0;
}

/// `int sceRtcConvert{Utc,Local}To{Local,Utc}Time(const SceRtcTick *in, SceRtcTick *out)`: the
/// time zone is UTC, so a copy.
pub fn convert_zone(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (input, out) = (cpu.r[0], cpu.r[1]);
    if input == 0 || out == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let t = get_u64(cpu, mem, input);
    put_u64(cpu, mem, out, t);
    cpu.r[0] = 0;
}

const SCE_RTC_ERROR_INVALID_VALUE: u32 = 0x8025_1001;

fn tick_add_scaled(cpu: &mut Cpu, mem: &mut GuestMemory, amount: i128, unit_us: i128) {
    let (dst, src) = (cpu.r[0], cpu.r[1]);
    if dst == 0 || src == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let base = i128::from(get_u64(cpu, mem, src));
    let Some(next) = amount.checked_mul(unit_us).and_then(|d| base.checked_add(d)) else {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_VALUE;
        return;
    };
    if next < 0 || next > i128::from(u64::MAX) {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_VALUE;
        return;
    }
    put_u64(cpu, mem, dst, next as u64);
    cpu.r[0] = 0;
}

/// `int sceRtcTickAddMinutes(SceRtcTick *dst, const SceRtcTick *src, SceLong64 num)` (r2:r3).
pub fn tick_add_minutes(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let num = (u64::from(cpu.r[2]) | (u64::from(cpu.r[3]) << 32)) as i64;
    tick_add_scaled(cpu, mem, i128::from(num), 60_000_000);
}

/// `int sceRtcTickAddHours(SceRtcTick *dst, const SceRtcTick *src, int num)`.
pub fn tick_add_hours(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let num = cpu.r[2] as i32;
    tick_add_scaled(cpu, mem, i128::from(num), 3_600_000_000);
}

/// `int sceRtcTickAddDays(SceRtcTick *dst, const SceRtcTick *src, int num)`.
pub fn tick_add_days(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let num = cpu.r[2] as i32;
    tick_add_scaled(cpu, mem, i128::from(num), 86_400_000_000);
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 30,
    }
}

/// `int sceRtcTickAddYears(SceRtcTick *dst, const SceRtcTick *src, int num)`.
pub fn tick_add_years(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (dst, src, num) = (cpu.r[0], cpu.r[1], cpu.r[2] as i32);
    if dst == 0 || src == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let mut dt = date_time(get_u64(cpu, mem, src));
    let year = i64::from(u16::from_le_bytes([dt[0], dt[1]])) + i64::from(num);
    if !(1..=9999).contains(&year) {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_VALUE;
        return;
    }
    let month = i64::from(u16::from_le_bytes([dt[2], dt[3]]));
    let day = i64::from(u16::from_le_bytes([dt[4], dt[5]])).min(days_in_month(year, month));
    dt[0..2].copy_from_slice(&(year as u16).to_le_bytes());
    dt[4..6].copy_from_slice(&(day as u16).to_le_bytes());
    put_u64(cpu, mem, dst, tick(&dt));
    cpu.r[0] = 0;
}

/// `int sceRtcFormatRFC3339LocalTime(char *pszDateTime, const SceRtcTick *pUtc)`.
pub fn format_rfc3339_local(cpu: &mut Cpu, mem: &mut GuestMemory) {
    let (out, input) = (cpu.r[0], cpu.r[1]);
    if out == 0 || input == 0 {
        cpu.r[0] = SCE_RTC_ERROR_INVALID_POINTER;
        return;
    }
    let dt = date_time(get_u64(cpu, mem, input));
    let h = |i: usize| u16::from_le_bytes([dt[i], dt[i + 1]]);
    let micro = u32::from_le_bytes([dt[12], dt[13], dt[14], dt[15]]);
    let text = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:02}Z\0",
        h(0),
        h(2),
        h(4),
        h(6),
        h(8),
        h(10),
        micro / 10_000
    );
    write(cpu, mem, out, text.as_bytes());
    cpu.r[0] = 0;
}

/// The engine's links (`0x814475b0…`, `0x814487c0`) and libfios2's (`0xb2223ba8`, `GetTime64_t`).
pub static ENGINE: &[(u32, GuestFn)] = &[
    (0x8144_75b0, convert_zone),
    (0x8144_75c0, convert_zone),
    (0x8144_75d0, get_current_tick),
    (0x8144_87c0, set_time64),
    (0x8144_75e0, get_time64),
    (0x8144_75f0, set_tick),
    (0x8144_7600, get_current_tick),
    (0x8144_7610, get_tick),
    (0xb222_3ba8, get_time64),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_and_dates_round_trip() {
        // 2026-12-02 01:02:03.000004 UTC
        let t = UNIX_EPOCH_TICKS + 1_796_173_323_000_004;
        let d = date_time(t);
        let h = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]);
        assert_eq!(
            (h(0), h(2), h(4), h(6), h(8), h(10)),
            (2026, 12, 2, 1, 2, 3)
        );
        assert_eq!(tick(&d), t);
        // 0001-01-01 is tick 0; a leap day survives the trip.
        assert_eq!(tick(&date_time(0)), 0);
        let leap = date_time(UNIX_EPOCH_TICKS + 951_782_400_000_000); // 2000-02-29
        assert_eq!(
            (
                u16::from_le_bytes([leap[2], leap[3]]),
                u16::from_le_bytes([leap[4], leap[5]])
            ),
            (2, 29)
        );
    }

    #[test]
    fn tick_add_and_rfc3339_work() {
        let mut mem = GuestMemory::new(0x1000).unwrap();
        let mut c = Cpu::new();
        // 2024-02-29 12:30:45.123456 UTC (leap day)
        let mut dt = [0u8; 16];
        for (i, v) in [2024u16, 2, 29, 12, 30, 45].into_iter().enumerate() {
            dt[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
        }
        dt[12..16].copy_from_slice(&123_456u32.to_le_bytes());
        let src = tick(&dt);
        mem.write_bytes(0x100, &src.to_le_bytes()).unwrap();

        // +1 year clamps Feb 29 -> Feb 28 2025
        c.r[0] = 0x200;
        c.r[1] = 0x100;
        c.r[2] = 1;
        tick_add_years(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        let next = get_u64(&mut c, &mem, 0x200);
        let nd = date_time(next);
        let h = |i: usize| u16::from_le_bytes([nd[i], nd[i + 1]]);
        assert_eq!((h(0), h(2), h(4)), (2025, 2, 28));

        // +2 days, +3 hours, +15 minutes
        c.r[0] = 0x200;
        c.r[1] = 0x100;
        c.r[2] = 2;
        tick_add_days(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        assert_eq!(get_u64(&mut c, &mem, 0x200), src + 2 * 86_400_000_000);
        c.r[0] = 0x200;
        c.r[1] = 0x100;
        c.r[2] = 3;
        tick_add_hours(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        assert_eq!(get_u64(&mut c, &mem, 0x200), src + 3 * 3_600_000_000);
        c.r[0] = 0x200;
        c.r[1] = 0x100;
        c.r[2] = 15;
        c.r[3] = 0;
        tick_add_minutes(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        assert_eq!(get_u64(&mut c, &mem, 0x200), src + 15 * 60_000_000);

        // RFC3339 format
        c.r[0] = 0x300;
        c.r[1] = 0x100;
        format_rfc3339_local(&mut c, &mut mem);
        assert_eq!(c.r[0], 0);
        let out = mem.read_bytes(0x300, 24).unwrap();
        assert_eq!(&out, b"2024-02-29T12:30:45.12Z\0");
    }
}
