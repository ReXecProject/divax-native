//! HLSL → DXBC with `d3dcompiler_47.dll` (FXC), part of Windows 10 and 11: no SDK to install.
//! Shader Model 5.1, what naga's HLSL needs and every Direct3D 12 GPU runs.

use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::core::PCSTR;

/// Compile `entry` of `source` for `profile` (`vs_5_1`, `ps_5_1`): the bytecode.
pub fn compile(source: &str, entry: &str, profile: &str) -> Result<Vec<u8>, String> {
    let entry = std::ffi::CString::new(entry).map_err(|e| e.to_string())?;
    let profile = std::ffi::CString::new(profile).map_err(|e| e.to_string())?;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live across the call; the blobs are written by it.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr().cast()),
            PCSTR(profile.as_ptr().cast()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    let text = |blob: &ID3DBlob| {
        // SAFETY: the blob holds its own bytes for as long as it lives.
        let bytes = unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
        };
        String::from_utf8_lossy(bytes).trim_end_matches('\0').trim().to_string()
    };
    match (compiled, code) {
        (Ok(()), Some(code)) => {
            // SAFETY: as above.
            let bytes = unsafe {
                std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
            };
            Ok(bytes.to_vec())
        }
        (result, _) => Err(match errors {
            Some(e) => format!("HLSL: {}", text(&e)),
            None => format!("HLSL: {:?}", result.err()),
        }),
    }
}
