//! The GXP shader program format, as Vita3K's `gxm/include/gxm/types.h` (`SceGxmProgram`) lays
//! it out. Offsets marked "relative" count from the field that holds them.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Fewer bytes than the header or a table needs.
    Truncated(&'static str),
    /// No "GXP\0" magic.
    NotGxp,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Truncated(what) => write!(f, "GXP truncated: {what}"),
            Error::NotGxp => write!(f, "no GXP signature"),
        }
    }
}

pub const MAGIC: u32 = u32::from_le_bytes(*b"GXP\0");
/// Header fields.
pub const SIZE: usize = 0x08;
pub const PROGRAM_FLAGS: usize = 0x14;
pub const PARAMETER_COUNT: usize = 0x24;
pub const PARAMETERS_OFFSET: usize = 0x28;
pub const VARYINGS_OFFSET: usize = 0x2C;
pub const PRIMARY_REG_COUNT: usize = 0x30;
pub const SECONDARY_REG_COUNT: usize = 0x32;
pub const TEMP_REG_COUNT: usize = 0x34;
pub const PRIMARY_INSTR_COUNT: usize = 0x3C;
pub const PRIMARY_OFFSET: usize = 0x40;
pub const SECONDARY_INSTR_COUNT: usize = 0x44;
pub const SECONDARY_OFFSET: usize = 0x48;
pub const SECONDARY_OFFSET_END: usize = 0x4C;
pub const DEFAULT_UNIFORM_BUFFER_COUNT: usize = 0x64;
pub const LITERALS_COUNT: usize = 0x70;
pub const LITERALS_OFFSET: usize = 0x74;
pub const UNIFORM_BUFFER_COUNT: usize = 0x78;
pub const UNIFORM_BUFFER_OFFSET: usize = 0x7C;
pub const DEPENDENT_SAMPLER_COUNT: usize = 0x80;
pub const DEPENDENT_SAMPLER_OFFSET: usize = 0x84;
pub const CONTAINER_COUNT: usize = 0x90;
pub const CONTAINER_OFFSET: usize = 0x94;
/// The header up to `sampler_query_info_offset`.
pub const HEADER_SIZE: usize = 0x9C;

/// Program flags.
pub const FLAG_FRAGMENT: u32 = 1 << 0;
pub const FLAG_DISCARD_USED: u32 = 1 << 3;
pub const FLAG_DEPTH_USED: u32 = 1 << 4;
pub const FLAG_NATIVECOLOR_USED: u32 = 1 << 6;
pub const FLAG_FRAGCOLOR_USED: u32 = 1 << 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Kind {
    Vertex,
    Fragment,
}

/// `SceGxmParameterCategory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Category {
    Attribute,
    Uniform,
    Sampler,
    AuxiliarySurface,
    UniformBuffer,
    Other(u8),
}

/// `SceGxmParameterType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ParamType {
    F32,
    F16,
    C10,
    U32,
    S32,
    U16,
    S16,
    U8,
    S8,
    Aggregate,
    Other(u8),
}

impl ParamType {
    pub fn from_bits(b: u8) -> Self {
        match b {
            0 => ParamType::F32,
            1 => ParamType::F16,
            2 => ParamType::C10,
            3 => ParamType::U32,
            4 => ParamType::S32,
            5 => ParamType::U16,
            6 => ParamType::S16,
            7 => ParamType::U8,
            8 => ParamType::S8,
            9 => ParamType::Aggregate,
            other => ParamType::Other(other),
        }
    }
}

/// One `SceGxmProgramParameter` (16 bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Parameter {
    pub name: String,
    pub category: Category,
    pub kind: ParamType,
    pub component_count: u8,
    pub container_index: u8,
    pub semantic: u8,
    pub semantic_index: u8,
    pub array_size: u32,
    pub resource_index: u32,
}

/// A register container: where a uniform buffer's first words (or the program's data) live in SA.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Container {
    pub index: u16,
    pub base_sa: u16,
    pub size: u16,
}

/// A buffer the program reads from memory: the SA register (within the data container) that holds
/// its address, and a byte offset already added to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BufferInfo {
    pub buffer: u16,
    pub sa_offset: u16,
    pub base: i32,
}

/// One fragment input (`SceGxmProgramAttributeDescriptor`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FragmentInput {
    pub info: u32,
    pub resource_index: u32,
    pub size: u32,
    pub component_info: u32,
}

/// A sampler whose texture words sit in SA: (resource index × 4 + word, SA offset).
pub type DependentSampler = (u16, u16);

/// The data container's index, and the one literals prefer.
pub const CONTAINER_DATA: u16 = 19;
pub const CONTAINER_LITERAL: u16 = 16;
/// The default uniform buffer.
pub const DEFAULT_BUFFER: u16 = 14;

/// A parsed program. `primary` and `secondary` are the USSE instruction words (64-bit each).
#[derive(Debug, Clone, Serialize)]
pub struct Program {
    pub kind: Kind,
    pub size: u32,
    pub flags: u32,
    pub hash: u64,
    pub primary_regs: u16,
    pub secondary_regs: u16,
    pub temp_regs: u32,
    pub default_uniform_buffer_count: u32,
    pub parameters: Vec<Parameter>,
    #[serde(skip)]
    pub primary: Vec<u64>,
    #[serde(skip)]
    pub secondary: Vec<u64>,
    pub primary_instructions: usize,
    pub secondary_instructions: usize,
    /// Literal table: (index, value) pairs written to secondary attributes before the program.
    pub literals: Vec<(u32, u32)>,
    pub containers: Vec<Container>,
    pub buffers: Vec<BufferInfo>,
    pub dependent_samplers: Vec<DependentSampler>,
    pub fragment_inputs: Vec<FragmentInput>,
    /// Fragment programs: output register type and component count.
    pub fragment_output: Option<(ParamType, u8)>,
    /// Fragment programs: the PA register the output starts at.
    pub fragment_output_start: u8,
    /// Vertex programs: output bit masks (`vertex_outputs1`, `vertex_outputs2`) and the texcoord
    /// pack formats.
    pub vertex_outputs: Option<(u32, u32, u32)>,
}

fn u16_at(b: &[u8], at: usize) -> Result<u16, Error> {
    b.get(at..at + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or(Error::Truncated("u16"))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, Error> {
    b.get(at..at + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or(Error::Truncated("u32"))
}

/// The address a relative offset field points at.
fn relative(b: &[u8], field: usize) -> Result<usize, Error> {
    Ok(field.wrapping_add(u32_at(b, field)? as usize))
}

fn cstr(b: &[u8], at: usize) -> String {
    let tail = b.get(at..).unwrap_or(&[]);
    let end = tail
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(tail.len())
        .min(256);
    String::from_utf8_lossy(&tail[..end]).into_owned()
}

fn words(b: &[u8], at: usize, count: usize) -> Result<Vec<u64>, Error> {
    (0..count)
        .map(|i| {
            b.get(at + 8 * i..at + 8 * i + 8)
                .map(|s| u64::from_le_bytes(s.try_into().unwrap_or([0; 8])))
                .ok_or(Error::Truncated("USSE code"))
        })
        .collect()
}

/// The program's size from its header: how many bytes to read from guest memory.
pub fn declared_size(header: &[u8]) -> Result<u32, Error> {
    if u32_at(header, 0)? != MAGIC {
        return Err(Error::NotGxp);
    }
    u32_at(header, SIZE)
}

impl Program {
    pub fn container(&self, index: u16) -> Option<&Container> {
        self.containers.iter().find(|c| c.index == index)
    }

    /// A bit for each texture unit a sampler parameter declares as a cube.
    pub fn cubes(&self) -> u32 {
        self.parameters
            .iter()
            .filter(|p| p.category == Category::Sampler && p.semantic_index >> 4 & 1 != 0)
            .fold(0, |mask, p| {
                mask | 1u32.checked_shl(p.resource_index).unwrap_or(0)
            })
    }

    pub fn parse(b: &[u8]) -> Result<Self, Error> {
        if b.len() < HEADER_SIZE {
            return Err(Error::Truncated("header"));
        }
        if u32_at(b, 0)? != MAGIC {
            return Err(Error::NotGxp);
        }
        let size = u32_at(b, SIZE)?;
        let flags = u32_at(b, PROGRAM_FLAGS)?;
        let kind = if flags & FLAG_FRAGMENT != 0 {
            Kind::Fragment
        } else {
            Kind::Vertex
        };
        let mut parameters = Vec::new();
        let first = relative(b, PARAMETERS_OFFSET)?;
        for i in 0..u32_at(b, PARAMETER_COUNT)? as usize {
            let p = first + 16 * i;
            let name_at = p.wrapping_add_signed(u32_at(b, p)? as i32 as isize);
            let bits = u16_at(b, p + 4)?;
            let category = match bits & 0xF {
                0 => Category::Attribute,
                1 => Category::Uniform,
                2 => Category::Sampler,
                3 => Category::AuxiliarySurface,
                4 => Category::UniformBuffer,
                other => Category::Other(other as u8),
            };
            parameters.push(Parameter {
                name: cstr(b, name_at),
                category,
                kind: ParamType::from_bits(((bits >> 4) & 0xF) as u8),
                component_count: ((bits >> 8) & 0xF) as u8,
                container_index: ((bits >> 12) & 0xF) as u8,
                semantic: *b.get(p + 6).ok_or(Error::Truncated("parameter"))?,
                semantic_index: *b.get(p + 7).ok_or(Error::Truncated("parameter"))?,
                array_size: u32_at(b, p + 8)?,
                resource_index: u32_at(b, p + 12)?,
            });
        }
        let primary_count = u32_at(b, PRIMARY_INSTR_COUNT)? as usize;
        let primary = words(b, relative(b, PRIMARY_OFFSET)?, primary_count)?;
        let secondary_start = relative(b, SECONDARY_OFFSET)?;
        let secondary_end = relative(b, SECONDARY_OFFSET_END)?;
        // `is_secondary_program_available`: offset < offset_end + 4 (in field-relative terms).
        let secondary = if u32_at(b, SECONDARY_OFFSET)? < u32_at(b, SECONDARY_OFFSET_END)? + 4 {
            let count = u32_at(b, SECONDARY_INSTR_COUNT)? as usize;
            let by_range = secondary_end.saturating_sub(secondary_start).div_ceil(8) + 1;
            words(b, secondary_start, count.min(by_range))?
        } else {
            Vec::new()
        };
        let literals_at = relative(b, LITERALS_OFFSET)?;
        let literals = (0..u32_at(b, LITERALS_COUNT)? as usize)
            .map(|i| {
                Ok((
                    u32_at(b, literals_at + 8 * i)?,
                    u32_at(b, literals_at + 8 * i + 4)?,
                ))
            })
            .collect::<Result<Vec<_>, Error>>()
            .unwrap_or_default();
        let varyings = relative(b, VARYINGS_OFFSET)?;
        let (fragment_output, vertex_outputs) = match kind {
            Kind::Fragment => (
                Some((
                    ParamType::from_bits(
                        *b.get(varyings + 10).ok_or(Error::Truncated("varyings"))?,
                    ),
                    *b.get(varyings + 11).ok_or(Error::Truncated("varyings"))?,
                )),
                None,
            ),
            Kind::Vertex => (
                None,
                Some((
                    u32_at(b, varyings + 16)?,
                    u32_at(b, varyings + 20)?,
                    u32_at(b, varyings + 24)?,
                )),
            ),
        };
        // Tables of small records: (count field, offset field, record size).
        let table = |count: usize, offset: usize, size: usize| -> Result<Vec<usize>, Error> {
            let base = relative(b, offset)?;
            Ok((0..u32_at(b, count)? as usize)
                .map(|i| base + size * i)
                .collect())
        };
        let containers = table(CONTAINER_COUNT, CONTAINER_OFFSET, 8)?
            .into_iter()
            .map(|at| {
                Ok(Container {
                    index: u16_at(b, at)?,
                    base_sa: u16_at(b, at + 4)?,
                    size: u16_at(b, at + 6)?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let buffers = table(UNIFORM_BUFFER_COUNT, UNIFORM_BUFFER_OFFSET, 8)?
            .into_iter()
            .map(|at| {
                Ok(BufferInfo {
                    buffer: u16_at(b, at)?,
                    sa_offset: u16_at(b, at + 2)?,
                    base: u32_at(b, at + 4)? as i32,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let dependent_samplers = table(DEPENDENT_SAMPLER_COUNT, DEPENDENT_SAMPLER_OFFSET, 4)?
            .into_iter()
            .map(|at| Ok((u16_at(b, at)?, u16_at(b, at + 2)?)))
            .collect::<Result<Vec<_>, Error>>()?;
        let mut fragment_inputs = Vec::new();
        let mut fragment_output_start = 0;
        if kind == Kind::Fragment {
            fragment_output_start = *b.get(varyings + 8).ok_or(Error::Truncated("varyings"))?;
            if u32_at(b, varyings + 16)? != 0 {
                let first = relative(b, varyings + 16)?;
                for i in 0..usize::from(u16_at(b, varyings + 12)?) {
                    let at = first + 16 * i;
                    fragment_inputs.push(FragmentInput {
                        info: u32_at(b, at)?,
                        resource_index: u32_at(b, at + 4)?,
                        size: u32_at(b, at + 8)?,
                        component_info: u32_at(b, at + 12)?,
                    });
                }
            }
        }
        let end = (size as usize).min(b.len());
        Ok(Program {
            kind,
            size,
            flags,
            hash: crate::hash64(&b[..end]),
            primary_regs: u16_at(b, PRIMARY_REG_COUNT)?,
            secondary_regs: u16_at(b, SECONDARY_REG_COUNT)?,
            temp_regs: u32_at(b, TEMP_REG_COUNT)?,
            default_uniform_buffer_count: u32_at(b, DEFAULT_UNIFORM_BUFFER_COUNT)?,
            parameters,
            primary_instructions: primary.len(),
            secondary_instructions: secondary.len(),
            primary,
            secondary,
            literals,
            containers,
            buffers,
            dependent_samplers,
            fragment_inputs,
            fragment_output,
            fragment_output_start,
            vertex_outputs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic program: header, one uniform parameter with its name, two USSE words.
    fn sample(fragment: bool) -> Vec<u8> {
        let mut b = vec![0u8; 0x100];
        let put =
            |b: &mut Vec<u8>, at: usize, v: u32| b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(&mut b, 0, MAGIC);
        put(&mut b, SIZE, 0x100);
        put(&mut b, PROGRAM_FLAGS, u32::from(fragment));
        put(&mut b, PARAMETER_COUNT, 1);
        put(&mut b, PARAMETERS_OFFSET, (0xA0 - PARAMETERS_OFFSET) as u32);
        put(&mut b, VARYINGS_OFFSET, (0xC0 - VARYINGS_OFFSET) as u32);
        put(&mut b, PRIMARY_INSTR_COUNT, 2);
        put(&mut b, PRIMARY_OFFSET, (0xE0 - PRIMARY_OFFSET) as u32);
        put(&mut b, SECONDARY_OFFSET, 8);
        put(&mut b, SECONDARY_OFFSET_END, 0);
        put(&mut b, DEFAULT_UNIFORM_BUFFER_COUNT, 4);
        put(&mut b, LITERALS_OFFSET, 0);
        // Parameter: name at +0x10 from it, uniform, F32, 4 components, container 14.
        put(&mut b, 0xA0, 0x10);
        b[0xA4..0xA6].copy_from_slice(&(1u16 | (4 << 8) | (14 << 12)).to_le_bytes());
        put(&mut b, 0xA8, 1);
        put(&mut b, 0xAC, 8);
        b[0xB0..0xB6].copy_from_slice(b"wvp\0\0\0");
        b[0xC0 + 10] = 1;
        b[0xC0 + 11] = 4;
        put(&mut b, 0xC0 + 16, 0x15);
        b[0xE0..0xE8].copy_from_slice(&0x1122_3344_5566_7788u64.to_le_bytes());
        b
    }

    #[test]
    fn parses_header_parameters_and_code() {
        let p = Program::parse(&sample(false)).unwrap();
        assert_eq!(p.kind, Kind::Vertex);
        assert_eq!(p.default_uniform_buffer_count, 4);
        assert_eq!(p.parameters.len(), 1);
        let q = &p.parameters[0];
        assert_eq!(q.name, "wvp");
        assert_eq!(
            (q.category, q.kind, q.component_count, q.container_index),
            (Category::Uniform, ParamType::F32, 4, 14)
        );
        assert_eq!((q.array_size, q.resource_index), (1, 8));
        assert_eq!(p.primary, vec![0x1122_3344_5566_7788, 0]);
        assert!(p.secondary.is_empty());
        assert_eq!(p.vertex_outputs, Some((0x15, 0, 0)));
        let f = Program::parse(&sample(true)).unwrap();
        assert_eq!(f.fragment_output, Some((ParamType::F16, 4)));
        assert_eq!(declared_size(&sample(true)), Ok(0x100));
        assert_eq!(Program::parse(&[0u8; 0x100]).unwrap_err(), Error::NotGxp);
    }
}
