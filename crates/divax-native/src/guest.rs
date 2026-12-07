//! What native engine code needs to reach the game's own: its memory, its stack arguments, and
//! calls into its recompiled functions.

use divax_rt::{Cpu, GuestMemory, exec};

pub fn r32(m: &GuestMemory, a: u32) -> u32 {
    m.read_u32(a).unwrap_or(0)
}

pub fn w32(m: &mut GuestMemory, a: u32, v: u32) {
    let _ = m.write_u32(a, v);
}

/// The `i`-th stack argument of the function being replaced.
pub fn stack_arg(c: &Cpu, m: &GuestMemory, i: u32) -> u32 {
    r32(m, c.r[13] + 4 * i)
}

/// Call a guest function with its arguments (past the fourth on the stack); its r0. The caller's
/// LR and SP are kept.
pub fn call(c: &mut Cpu, m: &mut GuestMemory, function: u32, args: &[u32]) -> u32 {
    let (lr, sp) = (c.r[14], c.r[13]);
    for (i, a) in args.iter().take(4).enumerate() {
        c.r[i] = *a;
    }
    if args.len() > 4 {
        let at = (sp - 4 * (args.len() as u32 - 4)) & !7;
        for (i, a) in args[4..].iter().enumerate() {
            w32(m, at + 4 * i as u32, *a);
        }
        c.r[13] = at;
    }
    c.r[14] = exec::RETURN_SENTINEL | 1;
    exec::call(c, m, function);
    if c.r[15] != exec::RETURN_SENTINEL {
        exec::stop(exec::Stop::UnexpectedReturn {
            expected: exec::RETURN_SENTINEL,
            got: c.r[15],
        });
    }
    c.r[14] = lr;
    c.r[13] = sp;
    c.r[0]
}

/// Run `f` with `size` bytes of the guest stack below the caller's (8-aligned, returned as its
/// address) for out-parameters of guest calls.
pub fn with_frame<T>(c: &mut Cpu, size: u32, f: impl FnOnce(&mut Cpu, u32) -> T) -> T {
    let sp = c.r[13];
    let frame = (sp - size) & !7;
    c.r[13] = frame;
    let out = f(c, frame);
    c.r[13] = sp;
    out
}

/// The system-call ABI as the console's libraries see it: arguments in r0–r3 then on the stack,
/// and guest memory that must be mapped (an access outside it is the guest's fault, and stops
/// the guest thread as the console would).
pub mod abi {
    use divax_rt::exec::{self, Stop};
    use divax_rt::{Cpu, GuestMemory};

    /// Stop the guest thread with a fault at `addr`, blamed on the caller.
    pub fn fault(cpu: &mut Cpu, addr: u32) -> ! {
        exec::stop(Stop::Fault {
            at: cpu.r[14] & !1,
            addr,
        })
    }

    /// Argument `i` (0-based): r0–r3, then the stack.
    pub fn arg(cpu: &mut Cpu, mem: &GuestMemory, i: usize) -> u32 {
        if i < 4 {
            cpu.r[i]
        } else {
            let at = cpu.r[13].wrapping_add(4 * (i as u32 - 4));
            mem.read_u32(at).unwrap_or_else(|| fault(cpu, at))
        }
    }

    pub fn read_u32(cpu: &mut Cpu, mem: &GuestMemory, addr: u32) -> u32 {
        mem.read_u32(addr).unwrap_or_else(|| fault(cpu, addr))
    }

    pub fn write_u32(cpu: &mut Cpu, mem: &mut GuestMemory, addr: u32, value: u32) {
        if mem.write_u32(addr, value).is_none() {
            fault(cpu, addr)
        }
    }

    pub fn read(cpu: &mut Cpu, mem: &GuestMemory, addr: u32, len: u32) -> Vec<u8> {
        if len == 0 {
            return Vec::new();
        }
        mem.read_bytes(addr, len)
            .unwrap_or_else(|| fault(cpu, addr))
    }

    pub fn write(cpu: &mut Cpu, mem: &mut GuestMemory, addr: u32, bytes: &[u8]) {
        if !bytes.is_empty() && mem.write_bytes(addr, bytes).is_none() {
            fault(cpu, addr)
        }
    }

    /// A NUL-terminated guest string (without the NUL), at most `limit` bytes.
    pub fn cstr(cpu: &mut Cpu, mem: &GuestMemory, addr: u32, limit: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = addr;
        while (out.len() as u32) < limit {
            let byte = mem.read_u8(at).unwrap_or_else(|| fault(cpu, at));
            if byte == 0 {
                break;
            }
            out.push(byte);
            at = at.wrapping_add(1);
        }
        out
    }

    /// The same string, lossily as text.
    pub fn text(cpu: &mut Cpu, mem: &GuestMemory, addr: u32, limit: u32) -> String {
        String::from_utf8_lossy(&cstr(cpu, mem, addr, limit)).into_owned()
    }
}
