//! Runtime-loaded EGL 1.4 and OpenGL ES 3.0 bindings (`libEGL.so`, `libGLESv3.so`).
//! Loaded with `dlopen`/`dlsym` so building needs no GLES headers or link libraries.

#![allow(non_camel_case_types, non_snake_case, dead_code)]

use std::ffi::{CStr, c_char, c_void};

pub type EGLDisplay = *mut c_void;
pub type EGLConfig = *mut c_void;
pub type EGLContext = *mut c_void;
pub type EGLSurface = *mut c_void;
pub type EGLNativeDisplayType = *mut c_void;
pub type EGLNativeWindowType = *mut c_void;
pub type EGLBoolean = u32;
pub type EGLint = i32;

pub const EGL_FALSE: EGLBoolean = 0;
pub const EGL_TRUE: EGLBoolean = 1;
pub const EGL_NO_DISPLAY: EGLDisplay = std::ptr::null_mut();
pub const EGL_NO_CONTEXT: EGLContext = std::ptr::null_mut();
pub const EGL_NO_SURFACE: EGLSurface = std::ptr::null_mut();
pub const EGL_DEFAULT_DISPLAY: EGLNativeDisplayType = std::ptr::null_mut();

pub const EGL_RED_SIZE: EGLint = 0x3024;
pub const EGL_GREEN_SIZE: EGLint = 0x3023;
pub const EGL_BLUE_SIZE: EGLint = 0x3022;
pub const EGL_ALPHA_SIZE: EGLint = 0x3021;
pub const EGL_DEPTH_SIZE: EGLint = 0x3025;
pub const EGL_SURFACE_TYPE: EGLint = 0x3033;
pub const EGL_RENDERABLE_TYPE: EGLint = 0x3040;
pub const EGL_WINDOW_BIT: EGLint = 0x0004;
pub const EGL_PBUFFER_BIT: EGLint = 0x0001;
pub const EGL_OPENGL_ES3_BIT: EGLint = 0x0040;
pub const EGL_CONTEXT_CLIENT_VERSION: EGLint = 0x3098;
pub const EGL_WIDTH: EGLint = 0x3057;
pub const EGL_HEIGHT: EGLint = 0x3056;
pub const EGL_NONE: EGLint = 0x3038;

pub type GLenum = u32;
pub type GLboolean = u8;
pub type GLbitfield = u32;
pub type GLint = i32;
pub type GLuint = u32;
pub type GLsizei = i32;
pub type GLfloat = f32;
pub type GLsizeiptr = isize;

pub const GL_FALSE: GLboolean = 0;
pub const GL_TRUE: GLboolean = 1;
pub const GL_NO_ERROR: GLenum = 0;
pub const GL_TRIANGLES: GLenum = 0x0004;
pub const GL_UNSIGNED_BYTE: GLenum = 0x1401;
pub const GL_UNSIGNED_SHORT: GLenum = 0x1403;
pub const GL_UNSIGNED_INT: GLenum = 0x1405;
pub const GL_HALF_FLOAT: GLenum = 0x140B;

pub const GL_DEPTH_BUFFER_BIT: GLbitfield = 0x0000_0100;
pub const GL_COLOR_BUFFER_BIT: GLbitfield = 0x0000_4000;

pub const GL_NEVER: GLenum = 0x0200;
pub const GL_LESS: GLenum = 0x0201;
pub const GL_EQUAL: GLenum = 0x0202;
pub const GL_LEQUAL: GLenum = 0x0203;
pub const GL_GREATER: GLenum = 0x0204;
pub const GL_NOTEQUAL: GLenum = 0x0205;
pub const GL_GEQUAL: GLenum = 0x0206;
pub const GL_ALWAYS: GLenum = 0x0207;

pub const GL_ZERO: GLenum = 0;
pub const GL_ONE: GLenum = 1;
pub const GL_SRC_COLOR: GLenum = 0x0300;
pub const GL_ONE_MINUS_SRC_COLOR: GLenum = 0x0301;
pub const GL_SRC_ALPHA: GLenum = 0x0302;
pub const GL_ONE_MINUS_SRC_ALPHA: GLenum = 0x0303;
pub const GL_DST_ALPHA: GLenum = 0x0304;
pub const GL_ONE_MINUS_DST_ALPHA: GLenum = 0x0305;
pub const GL_DST_COLOR: GLenum = 0x0306;
pub const GL_ONE_MINUS_DST_COLOR: GLenum = 0x0307;
pub const GL_SRC_ALPHA_SATURATE: GLenum = 0x0308;

pub const GL_FUNC_ADD: GLenum = 0x8006;
pub const GL_MIN: GLenum = 0x8007;
pub const GL_MAX: GLenum = 0x8008;
pub const GL_FUNC_SUBTRACT: GLenum = 0x800A;
pub const GL_FUNC_REVERSE_SUBTRACT: GLenum = 0x800B;

pub const GL_CULL_FACE: GLenum = 0x0B44;
pub const GL_DEPTH_TEST: GLenum = 0x0B71;
pub const GL_SCISSOR_TEST: GLenum = 0x0C11;
pub const GL_BLEND: GLenum = 0x0BE2;
pub const GL_FRONT: GLenum = 0x0404;
pub const GL_BACK: GLenum = 0x0405;
pub const GL_CW: GLenum = 0x0900;
pub const GL_CCW: GLenum = 0x0901;

pub const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
pub const GL_PACK_ALIGNMENT: GLenum = 0x0D05;

pub const GL_TEXTURE_2D: GLenum = 0x0DE1;
pub const GL_TEXTURE_CUBE_MAP: GLenum = 0x8513;
pub const GL_TEXTURE_CUBE_MAP_POSITIVE_X: GLenum = 0x8515;
pub const GL_TEXTURE0: GLenum = 0x84C0;
pub const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
pub const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
pub const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
pub const GL_TEXTURE_WRAP_R: GLenum = 0x8072;
pub const GL_NEAREST: GLint = 0x2600;
pub const GL_LINEAR: GLint = 0x2601;
pub const GL_REPEAT: GLint = 0x2901;
pub const GL_CLAMP_TO_EDGE: GLint = 0x812F;
pub const GL_MIRRORED_REPEAT: GLint = 0x8370;

pub const GL_RGBA: GLenum = 0x1908;
pub const GL_RED_INTEGER: GLenum = 0x8D94;
pub const GL_RGBA8: GLenum = 0x8058;
pub const GL_RGBA16F: GLenum = 0x881A;
pub const GL_R32UI: GLenum = 0x8236;
pub const GL_DEPTH_COMPONENT: GLenum = 0x1902;
pub const GL_DEPTH_COMPONENT24: GLenum = 0x81A6;
pub const GL_DEPTH_COMPONENT32F: GLenum = 0x8CAC;
pub const GL_FLOAT: GLenum = 0x1406;

pub const GL_ELEMENT_ARRAY_BUFFER: GLenum = 0x8893;
pub const GL_UNIFORM_BUFFER: GLenum = 0x8A11;
pub const GL_STREAM_DRAW: GLenum = 0x88E0;
pub const GL_DYNAMIC_DRAW: GLenum = 0x88E8;

pub const GL_FRAMEBUFFER: GLenum = 0x8D40;
pub const GL_READ_FRAMEBUFFER: GLenum = 0x8CA8;
pub const GL_DRAW_FRAMEBUFFER: GLenum = 0x8CA9;
pub const GL_COLOR_ATTACHMENT0: GLenum = 0x8CE0;
pub const GL_DEPTH_ATTACHMENT: GLenum = 0x8D00;
pub const GL_FRAMEBUFFER_COMPLETE: GLenum = 0x8CD5;

pub const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
pub const GL_VERTEX_SHADER: GLenum = 0x8B31;
pub const GL_COMPILE_STATUS: GLenum = 0x8B81;
pub const GL_LINK_STATUS: GLenum = 0x8B82;
pub const GL_INFO_LOG_LENGTH: GLenum = 0x8B84;
pub const GL_INVALID_INDEX: GLuint = 0xFFFF_FFFF;

pub const GL_RENDERER: GLenum = 0x1F01;
pub const GL_VERSION: GLenum = 0x1F02;

unsafe fn sym<F: Copy>(lib: *mut c_void, name: &CStr) -> Result<F, String> {
    assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
    // SAFETY: `lib` is a valid dlopen handle and `name` is NUL-terminated.
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if p.is_null() {
        return Err(format!("missing symbol {}", name.to_string_lossy()));
    }
    // SAFETY: caller ensures `F` matches the symbol's C ABI signature.
    Ok(unsafe { std::mem::transmute_copy(&p) })
}

pub struct Egl {
    _lib: *mut c_void,
    pub get_display: unsafe extern "C" fn(EGLNativeDisplayType) -> EGLDisplay,
    pub initialize: unsafe extern "C" fn(EGLDisplay, *mut EGLint, *mut EGLint) -> EGLBoolean,
    pub choose_config:
        unsafe extern "C" fn(EGLDisplay, *const EGLint, *mut EGLConfig, EGLint, *mut EGLint) -> EGLBoolean,
    pub create_context:
        unsafe extern "C" fn(EGLDisplay, EGLConfig, EGLContext, *const EGLint) -> EGLContext,
    pub create_window_surface:
        unsafe extern "C" fn(EGLDisplay, EGLConfig, EGLNativeWindowType, *const EGLint) -> EGLSurface,
    pub create_pbuffer_surface:
        unsafe extern "C" fn(EGLDisplay, EGLConfig, *const EGLint) -> EGLSurface,
    pub destroy_surface: unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean,
    pub destroy_context: unsafe extern "C" fn(EGLDisplay, EGLContext) -> EGLBoolean,
    pub make_current:
        unsafe extern "C" fn(EGLDisplay, EGLSurface, EGLSurface, EGLContext) -> EGLBoolean,
    pub swap_buffers: unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean,
    pub swap_interval: unsafe extern "C" fn(EGLDisplay, EGLint) -> EGLBoolean,
    pub query_surface: unsafe extern "C" fn(EGLDisplay, EGLSurface, EGLint, *mut EGLint) -> EGLBoolean,
    pub get_error: unsafe extern "C" fn() -> EGLint,
}

// SAFETY: function pointers and dlopen handle are immutable and process-wide.
unsafe impl Send for Egl {}
unsafe impl Sync for Egl {}

impl Egl {
    pub fn load() -> Result<Self, String> {
        // SAFETY: loading standard system library.
        let lib = unsafe { libc::dlopen(c"libEGL.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return Err("libEGL.so could not be loaded".into());
        }
        // SAFETY: standard EGL 1.4 C signatures.
        unsafe {
            Ok(Self {
                _lib: lib,
                get_display: sym(lib, c"eglGetDisplay")?,
                initialize: sym(lib, c"eglInitialize")?,
                choose_config: sym(lib, c"eglChooseConfig")?,
                create_context: sym(lib, c"eglCreateContext")?,
                create_window_surface: sym(lib, c"eglCreateWindowSurface")?,
                create_pbuffer_surface: sym(lib, c"eglCreatePbufferSurface")?,
                destroy_surface: sym(lib, c"eglDestroySurface")?,
                destroy_context: sym(lib, c"eglDestroyContext")?,
                make_current: sym(lib, c"eglMakeCurrent")?,
                swap_buffers: sym(lib, c"eglSwapBuffers")?,
                swap_interval: sym(lib, c"eglSwapInterval")?,
                query_surface: sym(lib, c"eglQuerySurface")?,
                get_error: sym(lib, c"eglGetError")?,
            })
        }
    }
}

pub struct Gl {
    _lib: *mut c_void,
    pub get_string: unsafe extern "C" fn(GLenum) -> *const u8,
    pub get_error: unsafe extern "C" fn() -> GLenum,
    pub gen_textures: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_textures: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_texture: unsafe extern "C" fn(GLenum, GLuint),
    pub active_texture: unsafe extern "C" fn(GLenum),
    pub tex_image_2d: unsafe extern "C" fn(GLenum, GLint, GLint, GLsizei, GLsizei, GLint, GLenum, GLenum, *const c_void),
    pub tex_sub_image_2d: unsafe extern "C" fn(GLenum, GLint, GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *const c_void),
    pub tex_parameteri: unsafe extern "C" fn(GLenum, GLenum, GLint),
    pub pixel_storei: unsafe extern "C" fn(GLenum, GLint),
    pub gen_samplers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_samplers: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_sampler: unsafe extern "C" fn(GLuint, GLuint),
    pub sampler_parameteri: unsafe extern "C" fn(GLuint, GLenum, GLint),
    pub gen_buffers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_buffers: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_buffer: unsafe extern "C" fn(GLenum, GLuint),
    pub buffer_data: unsafe extern "C" fn(GLenum, GLsizeiptr, *const c_void, GLenum),
    pub bind_buffer_base: unsafe extern "C" fn(GLenum, GLuint, GLuint),
    pub gen_vertex_arrays: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_vertex_arrays: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_vertex_array: unsafe extern "C" fn(GLuint),
    pub gen_framebuffers: unsafe extern "C" fn(GLsizei, *mut GLuint),
    pub delete_framebuffers: unsafe extern "C" fn(GLsizei, *const GLuint),
    pub bind_framebuffer: unsafe extern "C" fn(GLenum, GLuint),
    pub framebuffer_texture_2d: unsafe extern "C" fn(GLenum, GLenum, GLenum, GLuint, GLint),
    pub check_framebuffer_status: unsafe extern "C" fn(GLenum) -> GLenum,
    pub blit_framebuffer: unsafe extern "C" fn(GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLint, GLbitfield, GLenum),
    pub create_shader: unsafe extern "C" fn(GLenum) -> GLuint,
    pub shader_source: unsafe extern "C" fn(GLuint, GLsizei, *const *const c_char, *const GLint),
    pub compile_shader: unsafe extern "C" fn(GLuint),
    pub get_shaderiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    pub get_shader_info_log: unsafe extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut c_char),
    pub delete_shader: unsafe extern "C" fn(GLuint),
    pub create_program: unsafe extern "C" fn() -> GLuint,
    pub attach_shader: unsafe extern "C" fn(GLuint, GLuint),
    pub link_program: unsafe extern "C" fn(GLuint),
    pub get_programiv: unsafe extern "C" fn(GLuint, GLenum, *mut GLint),
    pub get_program_info_log: unsafe extern "C" fn(GLuint, GLsizei, *mut GLsizei, *mut c_char),
    pub delete_program: unsafe extern "C" fn(GLuint),
    pub use_program: unsafe extern "C" fn(GLuint),
    pub get_uniform_location: unsafe extern "C" fn(GLuint, *const c_char) -> GLint,
    pub uniform1i: unsafe extern "C" fn(GLint, GLint),
    pub get_uniform_block_index: unsafe extern "C" fn(GLuint, *const c_char) -> GLuint,
    pub uniform_block_binding: unsafe extern "C" fn(GLuint, GLuint, GLuint),
    pub viewport: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei),
    pub scissor: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei),
    pub enable: unsafe extern "C" fn(GLenum),
    pub disable: unsafe extern "C" fn(GLenum),
    pub cull_face: unsafe extern "C" fn(GLenum),
    pub front_face: unsafe extern "C" fn(GLenum),
    pub depth_func: unsafe extern "C" fn(GLenum),
    pub depth_mask: unsafe extern "C" fn(GLboolean),
    pub blend_equation_separate: unsafe extern "C" fn(GLenum, GLenum),
    pub blend_func_separate: unsafe extern "C" fn(GLenum, GLenum, GLenum, GLenum),
    pub color_mask: unsafe extern "C" fn(GLboolean, GLboolean, GLboolean, GLboolean),
    pub clear_color: unsafe extern "C" fn(GLfloat, GLfloat, GLfloat, GLfloat),
    pub clear_depthf: unsafe extern "C" fn(GLfloat),
    pub clear: unsafe extern "C" fn(GLbitfield),
    pub draw_arrays: unsafe extern "C" fn(GLenum, GLint, GLsizei),
    pub draw_elements: unsafe extern "C" fn(GLenum, GLsizei, GLenum, *const c_void),
    pub read_pixels: unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei, GLenum, GLenum, *mut c_void),
    pub finish: unsafe extern "C" fn(),
    pub flush: unsafe extern "C" fn(),
}

// SAFETY: function pointers and dlopen handle are immutable and process-wide.
unsafe impl Send for Gl {}
unsafe impl Sync for Gl {}

impl Gl {
    pub fn load() -> Result<Self, String> {
        // SAFETY: loading standard OpenGL ES 3.0 system library.
        let lib = unsafe { libc::dlopen(c"libGLESv3.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if lib.is_null() {
            return Err("libGLESv3.so could not be loaded".into());
        }
        // SAFETY: standard OpenGL ES 3.0 C signatures.
        unsafe {
            Ok(Self {
                _lib: lib,
                get_string: sym(lib, c"glGetString")?,
                get_error: sym(lib, c"glGetError")?,
                gen_textures: sym(lib, c"glGenTextures")?,
                delete_textures: sym(lib, c"glDeleteTextures")?,
                bind_texture: sym(lib, c"glBindTexture")?,
                active_texture: sym(lib, c"glActiveTexture")?,
                tex_image_2d: sym(lib, c"glTexImage2D")?,
                tex_sub_image_2d: sym(lib, c"glTexSubImage2D")?,
                tex_parameteri: sym(lib, c"glTexParameteri")?,
                pixel_storei: sym(lib, c"glPixelStorei")?,
                gen_samplers: sym(lib, c"glGenSamplers")?,
                delete_samplers: sym(lib, c"glDeleteSamplers")?,
                bind_sampler: sym(lib, c"glBindSampler")?,
                sampler_parameteri: sym(lib, c"glSamplerParameteri")?,
                gen_buffers: sym(lib, c"glGenBuffers")?,
                delete_buffers: sym(lib, c"glDeleteBuffers")?,
                bind_buffer: sym(lib, c"glBindBuffer")?,
                buffer_data: sym(lib, c"glBufferData")?,
                bind_buffer_base: sym(lib, c"glBindBufferBase")?,
                gen_vertex_arrays: sym(lib, c"glGenVertexArrays")?,
                delete_vertex_arrays: sym(lib, c"glDeleteVertexArrays")?,
                bind_vertex_array: sym(lib, c"glBindVertexArray")?,
                gen_framebuffers: sym(lib, c"glGenFramebuffers")?,
                delete_framebuffers: sym(lib, c"glDeleteFramebuffers")?,
                bind_framebuffer: sym(lib, c"glBindFramebuffer")?,
                framebuffer_texture_2d: sym(lib, c"glFramebufferTexture2D")?,
                check_framebuffer_status: sym(lib, c"glCheckFramebufferStatus")?,
                blit_framebuffer: sym(lib, c"glBlitFramebuffer")?,
                create_shader: sym(lib, c"glCreateShader")?,
                shader_source: sym(lib, c"glShaderSource")?,
                compile_shader: sym(lib, c"glCompileShader")?,
                get_shaderiv: sym(lib, c"glGetShaderiv")?,
                get_shader_info_log: sym(lib, c"glGetShaderInfoLog")?,
                delete_shader: sym(lib, c"glDeleteShader")?,
                create_program: sym(lib, c"glCreateProgram")?,
                attach_shader: sym(lib, c"glAttachShader")?,
                link_program: sym(lib, c"glLinkProgram")?,
                get_programiv: sym(lib, c"glGetProgramiv")?,
                get_program_info_log: sym(lib, c"glGetProgramInfoLog")?,
                delete_program: sym(lib, c"glDeleteProgram")?,
                use_program: sym(lib, c"glUseProgram")?,
                get_uniform_location: sym(lib, c"glGetUniformLocation")?,
                uniform1i: sym(lib, c"glUniform1i")?,
                get_uniform_block_index: sym(lib, c"glGetUniformBlockIndex")?,
                uniform_block_binding: sym(lib, c"glUniformBlockBinding")?,
                viewport: sym(lib, c"glViewport")?,
                scissor: sym(lib, c"glScissor")?,
                enable: sym(lib, c"glEnable")?,
                disable: sym(lib, c"glDisable")?,
                cull_face: sym(lib, c"glCullFace")?,
                front_face: sym(lib, c"glFrontFace")?,
                depth_func: sym(lib, c"glDepthFunc")?,
                depth_mask: sym(lib, c"glDepthMask")?,
                blend_equation_separate: sym(lib, c"glBlendEquationSeparate")?,
                blend_func_separate: sym(lib, c"glBlendFuncSeparate")?,
                color_mask: sym(lib, c"glColorMask")?,
                clear_color: sym(lib, c"glClearColor")?,
                clear_depthf: sym(lib, c"glClearDepthf")?,
                clear: sym(lib, c"glClear")?,
                draw_arrays: sym(lib, c"glDrawArrays")?,
                draw_elements: sym(lib, c"glDrawElements")?,
                read_pixels: sym(lib, c"glReadPixels")?,
                finish: sym(lib, c"glFinish")?,
                flush: sym(lib, c"glFlush")?,
            })
        }
    }

    pub fn string(&self, name: GLenum) -> String {
        // SAFETY: `glGetString` returns a static NUL-terminated string or null.
        unsafe {
            let p = (self.get_string)(name);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p.cast::<c_char>())
                    .to_string_lossy()
                    .into_owned()
            }
        }
    }
}

pub fn c_str(s: &str) -> std::ffi::CString {
    std::ffi::CString::new(s).unwrap_or_else(|_| c"".to_owned())
}
