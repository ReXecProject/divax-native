//! Custom interactive 2D scene trait and scene stack manager for `divax-sdk`.

use crate::audio::AudioPlayer;
use crate::canvas::Canvas2D;
use divax_engine::Overlay;
use std::sync::Arc;

/// Unified edge-triggered input passed to custom scenes and gameplay mods.
#[derive(Debug, Clone, Default)]
pub struct SceneInput {
    pub dt_secs: f32,
    pub up: bool,
    pub down: bool,
    pub left: bool,
    pub right: bool,
    pub confirm: bool,
    pub cancel: bool,
    pub triangle: bool,
    pub circle: bool,
    pub cross: bool,
    pub square: bool,
    pub star: bool,
}

impl SceneInput {
    pub fn any_pressed(&self) -> bool {
        self.up
            || self.down
            || self.left
            || self.right
            || self.confirm
            || self.cancel
            || self.triangle
            || self.circle
            || self.cross
            || self.square
            || self.star
    }
}

/// Transition returned from [`Scene::update`].
pub enum SceneAction {
    None,
    Push(Box<dyn Scene>),
    Pop,
    Replace(Box<dyn Scene>),
    CloseAll,
}

/// Interactive custom scene rendered over the game window through `Canvas2D`.
pub trait Scene: Send {
    fn id(&self) -> &str;
    fn on_enter(&mut self, _audio: &AudioPlayer) {}
    fn update(&mut self, input: &SceneInput, audio: &AudioPlayer) -> SceneAction;
    fn render(&self, canvas: &mut Canvas2D);
    fn on_exit(&mut self, _audio: &AudioPlayer) {}
}

/// Stack of active custom scenes; when non-empty, captures input and renders overlay frames.
#[derive(Default)]
pub struct SceneManager {
    stack: Vec<Box<dyn Scene>>,
    dirty: bool,
    cached_overlay: Option<Arc<Overlay>>,
}

impl SceneManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    pub fn depth(&self) -> usize {
        self.stack.len()
    }

    pub fn active_id(&self) -> Option<&str> {
        self.stack.last().map(|s| s.id())
    }

    pub fn push(&mut self, mut scene: Box<dyn Scene>, audio: &AudioPlayer) {
        scene.on_enter(audio);
        self.stack.push(scene);
        self.dirty = true;
    }

    pub fn pop(&mut self, audio: &AudioPlayer) {
        if let Some(mut old) = self.stack.pop() {
            old.on_exit(audio);
            self.dirty = true;
        }
        if self.stack.is_empty() {
            self.cached_overlay = None;
        }
    }

    pub fn clear(&mut self, audio: &AudioPlayer) {
        while let Some(mut old) = self.stack.pop() {
            old.on_exit(audio);
        }
        self.dirty = true;
        self.cached_overlay = None;
    }

    pub fn update(&mut self, input: &SceneInput, audio: &AudioPlayer) {
        let Some(top) = self.stack.last_mut() else {
            return;
        };
        let action = top.update(input, audio);
        self.dirty = true;
        match action {
            SceneAction::None => {}
            SceneAction::Push(next) => self.push(next, audio),
            SceneAction::Pop => self.pop(audio),
            SceneAction::Replace(mut next) => {
                if let Some(mut old) = self.stack.pop() {
                    old.on_exit(audio);
                }
                next.on_enter(audio);
                self.stack.push(next);
            }
            SceneAction::CloseAll => self.clear(audio),
        }
    }

    pub fn overlay(&mut self, width: u32, height: u32) -> Option<Arc<Overlay>> {
        let top = self.stack.last()?;
        if self.dirty || self.cached_overlay.is_none() {
            let mut canvas = Canvas2D::new(width, height);
            top.render(&mut canvas);
            self.cached_overlay = Some(Arc::new(canvas.into_overlay()));
            self.dirty = false;
        }
        self.cached_overlay.clone()
    }
}
