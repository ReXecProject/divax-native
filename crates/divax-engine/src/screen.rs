//! Framebuffer scaling helpers and overlay image type.
//!
//! The game is rendered at a quarter-step multiple of the Vita's 960 × 544 frame and always
//! stretched to the window. There is no screen-fit choice: the picture fills the output surface.

/// A picture drawn over the whole window, above the game: premultiplied RGBA, any size (it is
/// stretched to the window).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlay {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Scale a framebuffer dimension by quarter-steps (`scale_q / 4`), rounded to the nearest pixel.
#[inline]
pub fn scale_dim(dim: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(2, 32);
    ((u64::from(dim) * u64::from(q) + 2) / 4).max(1) as u32
}

/// Scale a scissor/viewport origin coordinate by quarter-steps (`scale_q / 4`).
#[inline]
pub fn scale_coord(coord: u32, scale_q: u32) -> u32 {
    let q = scale_q.clamp(2, 32);
    ((u64::from(coord) * u64::from(q)) / 4) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quarter_step_scaling() {
        assert_eq!(scale_dim(960, 7), 1680);
        assert_eq!(scale_coord(544, 6), 816);
        assert_eq!(scale_dim(544, 5), 680);
    }
}
